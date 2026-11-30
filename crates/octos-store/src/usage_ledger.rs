//! Durable session usage ledger for profile-level token and cost analytics.
//!
//! One row is written for each completed LLM run. The ledger lives under the
//! profile data directory so session totals and provider/model rollups survive
//! browser refreshes, reconnects, and daemon restarts.
//!
//! Schema versioning is explicit on every event. Version 1 stores raw usage
//! events plus profile/session indexes; older rows without `schema_version`
//! are treated as version 1 during reads so a future backfill can import legacy
//! observations idempotently before a migration tightens the schema.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use eyre::{Result, WrapErr};
use redb::{Database, ReadableTable, TableDefinition, TableHandle};
use serde::{Deserialize, Serialize};
use tracing::debug;
use uuid::Uuid;

pub const USAGE_LEDGER_FILE: &str = "usage_ledger.redb";
pub const USAGE_EVENT_SCHEMA_VERSION: u32 = 1;

const USAGE_EVENTS_TABLE: TableDefinition<'static, &str, &str> =
    TableDefinition::new("usage_events");
const USAGE_PROFILE_INDEX_TABLE: TableDefinition<'static, &str, &str> =
    TableDefinition::new("usage_profile_index");
const USAGE_SESSION_INDEX_TABLE: TableDefinition<'static, &str, &str> =
    TableDefinition::new("usage_session_index");
pub const QOS_EVENT_SCHEMA_VERSION: u32 = 1;
const QOS_EVENTS_TABLE: TableDefinition<'static, &str, &str> =
    TableDefinition::new("qos_attempt_events");
const QOS_PROFILE_INDEX_TABLE: TableDefinition<'static, &str, &str> =
    TableDefinition::new("qos_profile_index");
const QOS_SESSION_INDEX_TABLE: TableDefinition<'static, &str, &str> =
    TableDefinition::new("qos_session_index");

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageCostSource {
    CatalogEstimate,
    ProviderReported,
    #[default]
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageEvent {
    #[serde(default = "default_usage_event_schema_version")]
    pub schema_version: u32,
    pub event_id: String,
    pub timestamp: DateTime<Utc>,
    pub profile_id: String,
    pub session_id: String,
    pub run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    /// Prompt tokens served from the provider's cache (Anthropic
    /// `cache_read_input_tokens`, OpenAI/DeepSeek automatic
    /// `prompt_tokens_details.cached_tokens`).
    ///
    /// Disjoint from `input_tokens` — providers report the cached portion
    /// INSIDE their prompt total, but `TokenUsage` subtracts it at the
    /// provider boundary, so the full prompt is `input_tokens +
    /// cache_read_tokens`. Recorded so cache effectiveness is answerable
    /// after the fact instead of only from a live API probe.
    ///
    /// `#[serde(default)]`: ledger records written before this field
    /// existed decode as 0, which is indistinguishable from a genuinely
    /// uncached run and needs no migration.
    #[serde(default)]
    pub cache_read_tokens: u64,
    /// Prompt tokens WRITTEN to the provider's cache (Anthropic
    /// `cache_creation_input_tokens`). Disjoint from `input_tokens` and
    /// `cache_read_tokens` under the same `TokenUsage` contract — the full
    /// prompt is `input + cache_read + cache_write`. Cache writes bill at a
    /// 1.25x premium on the input rate, so without this field the ledger
    /// could answer the cache-READ half of a caching experiment but never
    /// the write-side cost it paid for it.
    ///
    /// `#[serde(default)]`: rows written before this field existed decode
    /// as 0 — indistinguishable from a run with no cache writes, so no
    /// migration is needed.
    #[serde(default)]
    pub cache_write_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_cost_usd: Option<f64>,
    #[serde(default)]
    pub cost_source: UsageCostSource,
    #[serde(default = "default_usage_channel")]
    pub channel: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribution: Option<String>,
}

impl UsageEvent {
    #[allow(clippy::too_many_arguments)]
    pub fn completed_run(
        profile_id: impl Into<String>,
        session_id: impl Into<String>,
        run_id: impl Into<String>,
        provider: Option<String>,
        model: Option<String>,
        base_url: Option<String>,
        input_tokens: u64,
        output_tokens: u64,
        estimated_cost_usd: Option<f64>,
        cost_source: UsageCostSource,
        channel: impl Into<String>,
        attribution: Option<String>,
    ) -> Self {
        Self {
            schema_version: USAGE_EVENT_SCHEMA_VERSION,
            event_id: Uuid::now_v7().to_string(),
            timestamp: Utc::now(),
            profile_id: profile_id.into(),
            session_id: session_id.into(),
            run_id: run_id.into(),
            provider,
            model,
            base_url,
            input_tokens,
            output_tokens,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            estimated_cost_usd,
            cost_source,
            channel: channel.into(),
            attribution,
        }
    }

    /// Record the cache-served portion of this run's prompt.
    ///
    /// A builder rather than a 13th positional argument: [`Self::completed_run`]
    /// is already `#[allow(clippy::too_many_arguments)]`, and most call sites
    /// have no cache figure to contribute. Those keep the default of 0.
    #[must_use]
    pub fn with_cache_read_tokens(mut self, cache_read_tokens: u64) -> Self {
        self.cache_read_tokens = cache_read_tokens;
        self
    }

    /// Record the cache-write portion of this run's prompt. Same builder
    /// shape (and rationale) as [`Self::with_cache_read_tokens`].
    #[must_use]
    pub fn with_cache_write_tokens(mut self, cache_write_tokens: u64) -> Self {
        self.cache_write_tokens = cache_write_tokens;
        self
    }
}

/// One provider dispatch observation. Deliberately stores no prompt, response
/// text, error message, credentials, or endpoint — only aggregate QoS facts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QosAttemptKind {
    Initial,
    Retry,
    HedgePrimary,
    HedgeAlternate,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QosAttemptEvent {
    #[serde(default = "default_qos_schema_version")]
    pub schema_version: u32,
    pub event_id: String,
    pub timestamp: DateTime<Utc>,
    pub profile_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    pub provider: String,
    pub model: String,
    pub success: bool,
    pub latency_us: u64,
    pub attempt_kind: QosAttemptKind,
}

impl QosAttemptEvent {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        profile_id: impl Into<String>,
        session_id: Option<String>,
        run_id: Option<String>,
        provider: impl Into<String>,
        model: impl Into<String>,
        success: bool,
        latency_us: u64,
        attempt_kind: QosAttemptKind,
    ) -> Self {
        Self {
            schema_version: QOS_EVENT_SCHEMA_VERSION,
            event_id: Uuid::now_v7().to_string(),
            timestamp: Utc::now(),
            profile_id: profile_id.into(),
            session_id,
            run_id,
            provider: provider.into(),
            model: model.into(),
            success,
            latency_us,
            attempt_kind,
        }
    }
}

fn default_qos_schema_version() -> u32 {
    QOS_EVENT_SCHEMA_VERSION
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct QosTotals {
    pub attempts: u64,
    pub successes: u64,
    pub failures: u64,
    pub total_latency_ms: f64,
    pub avg_latency_ms: f64,
    pub p95_latency_ms: f64,
}

impl QosTotals {
    fn from_events(events: &[&QosAttemptEvent]) -> Self {
        let mut totals = Self {
            attempts: events.len() as u64,
            successes: events.iter().filter(|event| event.success).count() as u64,
            failures: events.iter().filter(|event| !event.success).count() as u64,
            total_latency_ms: events
                .iter()
                .map(|event| event.latency_us as f64 / 1000.0)
                .sum(),
            ..Self::default()
        };
        if !events.is_empty() {
            totals.avg_latency_ms = totals.total_latency_ms / totals.attempts as f64;
            let mut latencies: Vec<u64> = events.iter().map(|event| event.latency_us).collect();
            latencies.sort_unstable();
            let index = ((latencies.len() as f64) * 0.95).ceil() as usize;
            totals.p95_latency_ms = latencies[index.min(latencies.len()) - 1] as f64 / 1000.0;
        }
        totals
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct QosRollup {
    pub key: String,
    pub totals: QosTotals,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct QosAnalytics {
    pub totals: QosTotals,
    pub by_day: Vec<QosRollup>,
    pub by_month: Vec<QosRollup>,
    pub by_profile: Vec<QosRollup>,
    pub by_provider: Vec<QosRollup>,
    pub by_model: Vec<QosRollup>,
}

impl QosAnalytics {
    pub fn from_events(events: &[QosAttemptEvent]) -> Self {
        let refs: Vec<&QosAttemptEvent> = events.iter().collect();
        let mut analytics = Self {
            totals: QosTotals::from_events(&refs),
            ..Self::default()
        };
        let mut by_day = BTreeMap::<String, Vec<&QosAttemptEvent>>::new();
        let mut by_month = BTreeMap::<String, Vec<&QosAttemptEvent>>::new();
        let mut by_profile = BTreeMap::<String, Vec<&QosAttemptEvent>>::new();
        let mut by_provider = BTreeMap::<String, Vec<&QosAttemptEvent>>::new();
        let mut by_model = BTreeMap::<String, Vec<&QosAttemptEvent>>::new();
        for event in events {
            by_day
                .entry(event.timestamp.format("%Y-%m-%d").to_string())
                .or_default()
                .push(event);
            by_month
                .entry(event.timestamp.format("%Y-%m").to_string())
                .or_default()
                .push(event);
            by_profile
                .entry(event.profile_id.clone())
                .or_default()
                .push(event);
            by_provider
                .entry(event.provider.clone())
                .or_default()
                .push(event);
            by_model.entry(event.model.clone()).or_default().push(event);
        }
        fn rollups(groups: BTreeMap<String, Vec<&QosAttemptEvent>>) -> Vec<QosRollup> {
            groups
                .into_iter()
                .map(|(key, events)| QosRollup {
                    key,
                    totals: QosTotals::from_events(&events),
                })
                .collect()
        }
        analytics.by_day = rollups(by_day);
        analytics.by_month = rollups(by_month);
        analytics.by_profile = rollups(by_profile);
        analytics.by_provider = rollups(by_provider);
        analytics.by_model = rollups(by_model);
        analytics
    }
}

fn default_usage_event_schema_version() -> u32 {
    USAGE_EVENT_SCHEMA_VERSION
}

fn default_usage_channel() -> String {
    "unknown".to_string()
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageTotals {
    pub run_count: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Cache-served prompt tokens, disjoint from `input_tokens` (see
    /// [`UsageEvent::cache_read_tokens`]). Zero across a whole session
    /// means every round paid full price for its prefix.
    #[serde(default)]
    pub cache_read_tokens: u64,
    /// Cache-WRITTEN prompt tokens (see [`UsageEvent::cache_write_tokens`]),
    /// the 1.25x-premium side of the same ledger dimension.
    #[serde(default)]
    pub cache_write_tokens: u64,
    pub estimated_cost_usd: f64,
}

impl UsageTotals {
    pub fn add_event(&mut self, event: &UsageEvent) {
        self.run_count = self.run_count.saturating_add(1);
        self.input_tokens = self.input_tokens.saturating_add(event.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(event.output_tokens);
        self.cache_read_tokens = self
            .cache_read_tokens
            .saturating_add(event.cache_read_tokens);
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(event.cache_write_tokens);
        if let Some(cost) = event.estimated_cost_usd {
            self.estimated_cost_usd += cost;
        }
    }

    pub fn merge(&mut self, other: &UsageTotals) {
        self.run_count = self.run_count.saturating_add(other.run_count);
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.cache_read_tokens = self
            .cache_read_tokens
            .saturating_add(other.cache_read_tokens);
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(other.cache_write_tokens);
        self.estimated_cost_usd += other.estimated_cost_usd;
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageRollup {
    pub key: String,
    pub totals: UsageTotals,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageAnalytics {
    pub totals: UsageTotals,
    /// QoS history uses the same profile/session/provider/time query shape.
    /// Cross-profile aggregation replaces this field from raw events rather
    /// than trying to merge lossy percentile summaries.
    #[serde(default)]
    pub qos: QosAnalytics,
    pub by_day: Vec<UsageRollup>,
    pub by_month: Vec<UsageRollup>,
    pub by_profile: Vec<UsageRollup>,
    pub by_provider: Vec<UsageRollup>,
    pub by_model: Vec<UsageRollup>,
    pub by_channel: Vec<UsageRollup>,
}

impl UsageAnalytics {
    pub fn from_events(events: &[UsageEvent]) -> Self {
        let mut analytics = Self::default();
        let mut by_day = BTreeMap::<String, UsageTotals>::new();
        let mut by_month = BTreeMap::<String, UsageTotals>::new();
        let mut by_profile = BTreeMap::<String, UsageTotals>::new();
        let mut by_provider = BTreeMap::<String, UsageTotals>::new();
        let mut by_model = BTreeMap::<String, UsageTotals>::new();
        let mut by_channel = BTreeMap::<String, UsageTotals>::new();

        for event in events {
            analytics.totals.add_event(event);
            add_rollup(
                &mut by_day,
                event.timestamp.format("%Y-%m-%d").to_string(),
                event,
            );
            add_rollup(
                &mut by_month,
                event.timestamp.format("%Y-%m").to_string(),
                event,
            );
            add_rollup(&mut by_profile, event.profile_id.clone(), event);
            add_rollup(
                &mut by_provider,
                event
                    .provider
                    .clone()
                    .unwrap_or_else(|| "unknown".to_string()),
                event,
            );
            add_rollup(
                &mut by_model,
                event.model.clone().unwrap_or_else(|| "unknown".to_string()),
                event,
            );
            add_rollup(&mut by_channel, event.channel.clone(), event);
        }

        analytics.by_day = map_rollups(by_day);
        analytics.by_month = map_rollups(by_month);
        analytics.by_profile = map_rollups(by_profile);
        analytics.by_provider = map_rollups(by_provider);
        analytics.by_model = map_rollups(by_model);
        analytics.by_channel = map_rollups(by_channel);
        analytics
    }

    pub fn merge(&mut self, other: UsageAnalytics) {
        // `qos` is populated by the caller after merging raw events; merging
        // already-computed p95 values would be statistically invalid.
        self.totals.merge(&other.totals);
        merge_rollups(&mut self.by_day, other.by_day);
        merge_rollups(&mut self.by_month, other.by_month);
        merge_rollups(&mut self.by_profile, other.by_profile);
        merge_rollups(&mut self.by_provider, other.by_provider);
        merge_rollups(&mut self.by_model, other.by_model);
        merge_rollups(&mut self.by_channel, other.by_channel);
    }
}

fn add_rollup(map: &mut BTreeMap<String, UsageTotals>, key: String, event: &UsageEvent) {
    map.entry(key).or_default().add_event(event);
}

fn map_rollups(map: BTreeMap<String, UsageTotals>) -> Vec<UsageRollup> {
    map.into_iter()
        .map(|(key, totals)| UsageRollup { key, totals })
        .collect()
}

fn merge_rollups(target: &mut Vec<UsageRollup>, incoming: Vec<UsageRollup>) {
    let mut merged = BTreeMap::<String, UsageTotals>::new();
    for rollup in target.drain(..).chain(incoming) {
        merged.entry(rollup.key).or_default().merge(&rollup.totals);
    }
    *target = map_rollups(merged);
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct UsageQuery {
    #[serde(default)]
    pub profile_id: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub from: Option<DateTime<Utc>>,
    #[serde(default)]
    pub to: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageBackfillReport {
    pub imported: u64,
    pub skipped_duplicates: u64,
}

#[derive(Clone)]
pub struct PersistentUsageLedger {
    path: PathBuf,
}

fn parse_stored_json<T: serde::de::DeserializeOwned>(
    table_name: &str,
    key: &str,
    raw: &str,
) -> Result<T> {
    serde_json::from_str(raw)
        .wrap_err_with(|| format!("corrupt usage ledger JSON: table={table_name} key={key}"))
}

/// How long an open waits out a competing holder of the ledger file before
/// giving up, and how often it retries while waiting. The budget bounds the
/// tail latency callers trade for not dropping their event; a long
/// `backfill_events` or analytics scan in the holding process can consume
/// most of it.
const MAX_OPEN_WAIT: Duration = Duration::from_secs(5);
const OPEN_RETRY_BACKOFF: Duration = Duration::from_millis(5);

/// One open serializer per ledger file directory (see
/// [`PersistentUsageLedger::open_database`]). Per-directory keys keep a busy
/// profile's retry loop from queueing unrelated profiles' opens behind it;
/// redb serializes writers per file anyway, so one waiter at a time per file
/// costs no throughput. The map grows one entry per profile data dir.
fn open_serializer(db_path: &Path) -> std::sync::Arc<std::sync::Mutex<()>> {
    static OPEN_SERIALIZERS: std::sync::OnceLock<
        std::sync::Mutex<HashMap<PathBuf, std::sync::Arc<std::sync::Mutex<()>>>>,
    > = std::sync::OnceLock::new();
    // The ledger file may not exist yet on first open, but its directory
    // does (`open_sync` creates it) and every ledger file carries the same
    // name — so the directory identifies the file.
    let dir = db_path.parent().unwrap_or(db_path).to_path_buf();
    let key = std::fs::canonicalize(&dir).unwrap_or(dir);
    let mut serializers = OPEN_SERIALIZERS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    serializers.entry(key).or_default().clone()
}

impl PersistentUsageLedger {
    pub fn open_sync(data_dir: impl AsRef<Path>) -> Result<Self> {
        let data_dir = data_dir.as_ref();
        std::fs::create_dir_all(data_dir).wrap_err("failed to create usage ledger directory")?;
        let db_path = data_dir.join(USAGE_LEDGER_FILE);
        debug!(path = %db_path.display(), "prepared usage ledger");
        Ok(Self { path: db_path })
    }

    pub async fn open(data_dir: impl AsRef<Path>) -> Result<Self> {
        let data_dir = data_dir.as_ref().to_path_buf();
        tokio::task::spawn_blocking(move || Self::open_sync(data_dir)).await?
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub async fn record(&self, event: UsageEvent) -> Result<()> {
        let db_path = self.path.clone();
        tokio::task::spawn_blocking(move || {
            let db = Self::open_database(&db_path)?;
            let body = serde_json::to_string(&event).wrap_err("failed to serialize usage event")?;
            let write_txn = db.begin_write()?;
            {
                let mut table = write_txn.open_table(USAGE_EVENTS_TABLE)?;
                table.insert(event.event_id.as_str(), body.as_str())?;
            }
            Self::append_index(
                &write_txn,
                USAGE_PROFILE_INDEX_TABLE,
                &event.profile_id,
                &event.event_id,
            )?;
            Self::append_index(
                &write_txn,
                USAGE_SESSION_INDEX_TABLE,
                &event.session_id,
                &event.event_id,
            )?;
            write_txn.commit()?;
            Ok::<_, eyre::Report>(())
        })
        .await??;
        Ok(())
    }

    pub async fn record_qos_attempt(&self, event: QosAttemptEvent) -> Result<()> {
        let db_path = self.path.clone();
        tokio::task::spawn_blocking(move || {
            let db = Self::open_database(&db_path)?;
            let body = serde_json::to_string(&event).wrap_err("failed to serialize QoS event")?;
            let write_txn = db.begin_write()?;
            {
                let mut table = write_txn.open_table(QOS_EVENTS_TABLE)?;
                table.insert(event.event_id.as_str(), body.as_str())?;
            }
            Self::append_index(
                &write_txn,
                QOS_PROFILE_INDEX_TABLE,
                &event.profile_id,
                &event.event_id,
            )?;
            if let Some(session_id) = event.session_id.as_deref() {
                Self::append_index(
                    &write_txn,
                    QOS_SESSION_INDEX_TABLE,
                    session_id,
                    &event.event_id,
                )?;
            }
            write_txn.commit()?;
            Ok::<_, eyre::Report>(())
        })
        .await??;
        Ok(())
    }

    pub async fn qos_events(&self, query: UsageQuery) -> Result<Vec<QosAttemptEvent>> {
        let db_path = self.path.clone();
        let mut events = tokio::task::spawn_blocking(move || {
            let db = Self::open_database(&db_path)?;
            let read_txn = db.begin_read()?;
            Self::load_qos_all(&read_txn)
        })
        .await??;
        events.retain(|event| qos_event_matches_query(event, &query));
        events.sort_by(|a, b| {
            a.timestamp
                .cmp(&b.timestamp)
                .then_with(|| a.event_id.cmp(&b.event_id))
        });
        Ok(events)
    }

    pub async fn qos_analytics(&self, query: UsageQuery) -> Result<QosAnalytics> {
        Ok(QosAnalytics::from_events(&self.qos_events(query).await?))
    }

    pub async fn backfill_events(&self, events: Vec<UsageEvent>) -> Result<UsageBackfillReport> {
        let db_path = self.path.clone();
        tokio::task::spawn_blocking(move || {
            let db = Self::open_database(&db_path)?;
            let write_txn = db.begin_write()?;
            let mut imported_events = Vec::new();
            let mut skipped_duplicates = 0_u64;
            {
                let mut table = write_txn.open_table(USAGE_EVENTS_TABLE)?;
                for event in events {
                    if table.get(event.event_id.as_str())?.is_some() {
                        skipped_duplicates = skipped_duplicates.saturating_add(1);
                        continue;
                    }
                    let body = serde_json::to_string(&event)
                        .wrap_err("failed to serialize usage event")?;
                    table.insert(event.event_id.as_str(), body.as_str())?;
                    imported_events.push(event);
                }
            }
            for event in &imported_events {
                Self::append_index(
                    &write_txn,
                    USAGE_PROFILE_INDEX_TABLE,
                    &event.profile_id,
                    &event.event_id,
                )?;
                Self::append_index(
                    &write_txn,
                    USAGE_SESSION_INDEX_TABLE,
                    &event.session_id,
                    &event.event_id,
                )?;
            }
            write_txn.commit()?;
            Ok::<_, eyre::Report>(UsageBackfillReport {
                imported: imported_events.len() as u64,
                skipped_duplicates,
            })
        })
        .await?
    }

    pub async fn list_all(&self) -> Result<Vec<UsageEvent>> {
        let db_path = self.path.clone();
        tokio::task::spawn_blocking(move || {
            let db = Self::open_database(&db_path)?;
            let read_txn = db.begin_read()?;
            Self::load_all(&read_txn)
        })
        .await?
    }

    pub async fn list_for_profile(&self, profile_id: &str) -> Result<Vec<UsageEvent>> {
        self.list_by_index(USAGE_PROFILE_INDEX_TABLE, profile_id)
            .await
    }

    pub async fn list_for_session(&self, session_id: &str) -> Result<Vec<UsageEvent>> {
        self.list_by_index(USAGE_SESSION_INDEX_TABLE, session_id)
            .await
    }

    pub async fn analytics(&self, query: UsageQuery) -> Result<UsageAnalytics> {
        let mut events = if let Some(session_id) = query.session_id.as_deref() {
            self.list_for_session(session_id).await?
        } else if let Some(profile_id) = query.profile_id.as_deref() {
            self.list_for_profile(profile_id).await?
        } else {
            self.list_all().await?
        };
        events.retain(|event| event_matches_query(event, &query));
        events.sort_by(|a, b| {
            a.timestamp
                .cmp(&b.timestamp)
                .then_with(|| a.event_id.cmp(&b.event_id))
        });
        let mut analytics = UsageAnalytics::from_events(&events);
        analytics.qos = self.qos_analytics(query).await?;
        Ok(analytics)
    }

    pub async fn session_totals(&self, session_id: &str) -> Result<UsageTotals> {
        let events = self.list_for_session(session_id).await?;
        Ok(UsageAnalytics::from_events(&events).totals)
    }

    /// Opening the ledger takes an exclusive redb file lock, and handles are
    /// opened per call — so two overlapping operations (concurrent turn
    /// completions in one process, or the serve daemon racing a gateway
    /// subprocess on the same profile ledger) make the loser fail with
    /// `DatabaseAlreadyOpen` and its caller drops the event (#2391). Wait
    /// out the holder — even a several-second backfill or analytics scan —
    /// and surface the error only once [`MAX_OPEN_WAIT`] is exhausted, the
    /// trade being bounded tail latency on the waiting operation instead of
    /// a silently lost billing event. Every other open error bubbles up
    /// immediately.
    fn open_database(db_path: &Path) -> Result<Database> {
        // Serialize opens per file. `Database::create` uses a non-blocking
        // lock attempt, so N concurrent openers retry on aligned wakeups and
        // can starve while a fresh winner emerges each beat; one waiter at a
        // time turns the burst into a queue that wins as soon as the current
        // holder closes. (Poison-tolerant: an open that panicked while
        // holding this must not permanently disable usage recording.)
        let serializer = open_serializer(db_path);
        let _open_serializer = serializer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let deadline = Instant::now() + MAX_OPEN_WAIT;
        let db = loop {
            match Database::create(db_path) {
                Ok(db) => break db,
                Err(redb::DatabaseError::DatabaseAlreadyOpen) if Instant::now() < deadline => {
                    std::thread::sleep(OPEN_RETRY_BACKOFF);
                }
                Err(e) => {
                    return Err(
                        eyre::Report::new(e).wrap_err("failed to open usage ledger database")
                    );
                }
            }
        };
        // `open_table` inside a write transaction creates missing tables,
        // which a fresh file needs exactly once; redoing that transaction on
        // every call costs a no-op commit per record. Pay it only when the
        // tables are not there yet.
        let needs_init = {
            let read_txn = db.begin_read()?;
            read_txn.open_table(USAGE_EVENTS_TABLE).is_err()
                || read_txn.open_table(USAGE_PROFILE_INDEX_TABLE).is_err()
                || read_txn.open_table(USAGE_SESSION_INDEX_TABLE).is_err()
                || read_txn.open_table(QOS_EVENTS_TABLE).is_err()
                || read_txn.open_table(QOS_PROFILE_INDEX_TABLE).is_err()
                || read_txn.open_table(QOS_SESSION_INDEX_TABLE).is_err()
        };
        if needs_init {
            let write_txn = db.begin_write()?;
            {
                let _ = write_txn.open_table(USAGE_EVENTS_TABLE)?;
                let _ = write_txn.open_table(USAGE_PROFILE_INDEX_TABLE)?;
                let _ = write_txn.open_table(USAGE_SESSION_INDEX_TABLE)?;
                let _ = write_txn.open_table(QOS_EVENTS_TABLE)?;
                let _ = write_txn.open_table(QOS_PROFILE_INDEX_TABLE)?;
                let _ = write_txn.open_table(QOS_SESSION_INDEX_TABLE)?;
            }
            write_txn.commit()?;
        }
        Ok(db)
    }

    fn append_index(
        txn: &redb::WriteTransaction,
        table: TableDefinition<'static, &'static str, &'static str>,
        key: &str,
        event_id: &str,
    ) -> Result<()> {
        let mut table = txn.open_table(table)?;
        let mut ids: Vec<String> = table
            .get(key)?
            .map(|value| parse_stored_json(table.name(), key, value.value()))
            .transpose()?
            .unwrap_or_default();
        if !ids.iter().any(|id| id == event_id) {
            ids.push(event_id.to_string());
        }
        let ids_json =
            serde_json::to_string(&ids).wrap_err("failed to serialize usage index entry")?;
        table.insert(key, ids_json.as_str())?;
        Ok(())
    }

    fn load_by_ids(txn: &redb::ReadTransaction, ids: &[String]) -> Result<Vec<UsageEvent>> {
        let table = txn.open_table(USAGE_EVENTS_TABLE)?;
        let mut events = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(json) = table.get(id.as_str())? {
                let event = parse_stored_json(table.name(), id.as_str(), json.value())?;
                events.push(event);
            }
        }
        Ok(events)
    }

    fn load_all(txn: &redb::ReadTransaction) -> Result<Vec<UsageEvent>> {
        let table = txn.open_table(USAGE_EVENTS_TABLE)?;
        let mut events = Vec::new();
        for entry in table.iter()? {
            let (id, json) = entry?;
            let event = parse_stored_json(table.name(), id.value(), json.value())?;
            events.push(event);
        }
        Ok(events)
    }

    fn load_qos_all(txn: &redb::ReadTransaction) -> Result<Vec<QosAttemptEvent>> {
        let table = txn.open_table(QOS_EVENTS_TABLE)?;
        let mut events = Vec::new();
        for entry in table.iter()? {
            let (id, json) = entry?;
            events.push(parse_stored_json(table.name(), id.value(), json.value())?);
        }
        Ok(events)
    }

    async fn list_by_index(
        &self,
        table: TableDefinition<'static, &'static str, &'static str>,
        key: &str,
    ) -> Result<Vec<UsageEvent>> {
        let db_path = self.path.clone();
        let key = key.to_string();
        tokio::task::spawn_blocking(move || {
            let db = Self::open_database(&db_path)?;
            let read_txn = db.begin_read()?;
            let index = read_txn.open_table(table)?;
            let ids: Vec<String> = index
                .get(key.as_str())?
                .map(|value| parse_stored_json(index.name(), key.as_str(), value.value()))
                .transpose()?
                .unwrap_or_default();
            drop(index);
            Self::load_by_ids(&read_txn, &ids)
        })
        .await?
    }
}

fn qos_event_matches_query(event: &QosAttemptEvent, query: &UsageQuery) -> bool {
    if let Some(profile_id) = query.profile_id.as_deref()
        && event.profile_id != profile_id
    {
        return false;
    }
    if let Some(session_id) = query.session_id.as_deref()
        && event.session_id.as_deref() != Some(session_id)
    {
        return false;
    }
    if let Some(provider) = query.provider.as_deref()
        && event.provider != provider
    {
        return false;
    }
    if let Some(from) = query.from
        && event.timestamp < from
    {
        return false;
    }
    if let Some(to) = query.to
        && event.timestamp > to
    {
        return false;
    }
    true
}

fn event_matches_query(event: &UsageEvent, query: &UsageQuery) -> bool {
    if let Some(profile_id) = query.profile_id.as_deref()
        && event.profile_id != profile_id
    {
        return false;
    }
    if let Some(session_id) = query.session_id.as_deref()
        && event.session_id != session_id
    {
        return false;
    }
    if let Some(provider) = query.provider.as_deref()
        && event.provider.as_deref() != Some(provider)
    {
        return false;
    }
    if let Some(from) = query.from
        && event.timestamp < from
    {
        return false;
    }
    if let Some(to) = query.to
        && event.timestamp > to
    {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn legacy_usage_row(event_id: &str) -> serde_json::Value {
        serde_json::json!({
            "schema_version": USAGE_EVENT_SCHEMA_VERSION,
            "event_id": event_id,
            "timestamp": "2026-01-01T00:00:00Z",
            "profile_id": "p",
            "session_id": "s",
            "run_id": "r",
            "input_tokens": 100,
            "output_tokens": 10,
            "cost_source": "unavailable",
            "channel": "test"
        })
    }

    /// Records written before `cache_read_tokens` existed must keep decoding.
    /// `#[serde(default)]` is what makes this a no-migration change, so it is
    /// worth pinning rather than trusting.
    #[test]
    fn should_decode_pre_cache_field_records_as_zero() {
        let legacy = legacy_usage_row("e1");
        let decoded: UsageEvent = serde_json::from_value(legacy).expect("legacy record decodes");
        assert_eq!(decoded.cache_read_tokens, 0);
        assert_eq!(decoded.input_tokens, 100);
    }

    /// Rows written before `cache_write_tokens` existed (including rows that
    /// DO carry `cache_read_tokens` — the shape every deployment wrote
    /// between the two fields landing) must keep decoding, with the write
    /// side defaulting to 0.
    #[test]
    fn should_decode_rows_predating_cache_write_field_as_zero_writes() {
        let mut pre_cache_write = legacy_usage_row("e2");
        pre_cache_write["cache_read_tokens"] = 640.into();
        let decoded: UsageEvent =
            serde_json::from_value(pre_cache_write).expect("pre-cache-write record decodes");
        assert_eq!(decoded.cache_write_tokens, 0);
        assert_eq!(decoded.cache_read_tokens, 640);
        assert_eq!(decoded.input_tokens, 100);
    }

    #[test]
    fn should_round_trip_cache_write_tokens_when_recorded() {
        let event = UsageEvent::completed_run(
            "p",
            "s",
            "r",
            None,
            None,
            None,
            100,
            10,
            None,
            UsageCostSource::Unavailable,
            "test",
            None,
        )
        .with_cache_read_tokens(10_000)
        .with_cache_write_tokens(2_000);
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(json["cache_write_tokens"], 2_000);
        let decoded: UsageEvent = serde_json::from_value(json).unwrap();
        assert_eq!(decoded, event);
        assert_eq!(decoded.cache_write_tokens, 2_000);
    }

    #[allow(clippy::too_many_arguments)]
    fn event(
        profile_id: &str,
        session_id: &str,
        run_id: &str,
        provider: &str,
        model: &str,
        day: &str,
        input_tokens: u64,
        output_tokens: u64,
        cost: f64,
        channel: &str,
    ) -> UsageEvent {
        let mut event = UsageEvent::completed_run(
            profile_id,
            session_id,
            run_id,
            Some(provider.to_string()),
            Some(model.to_string()),
            Some("https://example.invalid/v1".to_string()),
            input_tokens,
            output_tokens,
            Some(cost),
            UsageCostSource::CatalogEstimate,
            channel,
            None,
        );
        event.timestamp = DateTime::parse_from_rfc3339(&format!("{day}T12:00:00Z"))
            .unwrap()
            .with_timezone(&Utc);
        event
    }

    fn appui_event(run_id: &str, input_tokens: u64, output_tokens: u64, cost: f64) -> UsageEvent {
        event(
            "profile-a",
            "session-a",
            run_id,
            "openai",
            "gpt-4.1",
            "2026-05-30",
            input_tokens,
            output_tokens,
            cost,
            "appui",
        )
    }

    #[tokio::test]
    async fn usage_events_survive_reopen_and_roll_up_session_totals() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = PersistentUsageLedger::open(dir.path()).await.unwrap();
        ledger
            .record(appui_event("run-1", 100, 40, 0.012))
            .await
            .unwrap();
        ledger
            .record(appui_event("run-2", 10, 5, 0.001))
            .await
            .unwrap();
        drop(ledger);

        let reopened = PersistentUsageLedger::open(dir.path()).await.unwrap();
        let totals = reopened.session_totals("session-a").await.unwrap();
        assert_eq!(totals.run_count, 2);
        assert_eq!(totals.input_tokens, 110);
        assert_eq!(totals.output_tokens, 45);
        assert!((totals.estimated_cost_usd - 0.013).abs() < f64::EPSILON);
    }

    #[tokio::test]
    async fn analytics_group_by_time_profile_provider_model_and_channel() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = PersistentUsageLedger::open(dir.path()).await.unwrap();
        for event in [
            event(
                "profile-a",
                "session-a",
                "run-1",
                "openai",
                "gpt-4.1",
                "2026-05-01",
                100,
                50,
                0.01,
                "appui",
            ),
            event(
                "profile-a",
                "session-b",
                "run-2",
                "anthropic",
                "claude-sonnet-4",
                "2026-05-31",
                40,
                10,
                0.02,
                "matrix",
            ),
            event(
                "profile-b",
                "session-c",
                "run-3",
                "openai",
                "gpt-4.1",
                "2026-06-01",
                25,
                5,
                0.03,
                "appui",
            ),
        ] {
            ledger.record(event).await.unwrap();
        }

        let analytics = ledger.analytics(UsageQuery::default()).await.unwrap();
        assert_eq!(analytics.totals.run_count, 3);
        assert_eq!(rollup(&analytics.by_month, "2026-05").run_count, 2);
        assert_eq!(rollup(&analytics.by_day, "2026-06-01").input_tokens, 25);
        assert_eq!(rollup(&analytics.by_profile, "profile-a").run_count, 2);
        assert_eq!(rollup(&analytics.by_provider, "openai").run_count, 2);
        assert_eq!(rollup(&analytics.by_model, "gpt-4.1").output_tokens, 55);
        assert_eq!(rollup(&analytics.by_channel, "appui").run_count, 2);
    }

    #[tokio::test]
    async fn backfill_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = PersistentUsageLedger::open(dir.path()).await.unwrap();
        let mut legacy = event(
            "profile-a",
            "session-a",
            "legacy-run",
            "openai",
            "gpt-4.1",
            "2026-05-30",
            12,
            7,
            0.004,
            "backfill",
        );
        legacy.event_id = "legacy-event".to_string();

        let first = ledger.backfill_events(vec![legacy.clone()]).await.unwrap();
        let second = ledger.backfill_events(vec![legacy]).await.unwrap();

        assert_eq!(first.imported, 1);
        assert_eq!(first.skipped_duplicates, 0);
        assert_eq!(second.imported, 0);
        assert_eq!(second.skipped_duplicates, 1);
        assert_eq!(
            ledger.session_totals("session-a").await.unwrap().run_count,
            1
        );
    }

    #[tokio::test]
    async fn legacy_rows_without_schema_version_still_read() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join(USAGE_LEDGER_FILE);
        let db = Database::create(&db_path).unwrap();
        let tx = db.begin_write().unwrap();
        {
            let mut events = tx.open_table(USAGE_EVENTS_TABLE).unwrap();
            events
                .insert(
                    "legacy",
                    r#"{"event_id":"legacy","timestamp":"2026-05-30T12:00:00Z","profile_id":"profile-a","session_id":"session-a","run_id":"run-1","provider":"openai","model":"gpt-4.1","input_tokens":3,"output_tokens":4,"estimated_cost_usd":0.01,"cost_source":"catalog_estimate","channel":"appui"}"#,
                )
                .unwrap();
            let mut sessions = tx.open_table(USAGE_SESSION_INDEX_TABLE).unwrap();
            sessions.insert("session-a", r#"["legacy"]"#).unwrap();
            let mut profiles = tx.open_table(USAGE_PROFILE_INDEX_TABLE).unwrap();
            profiles.insert("profile-a", r#"["legacy"]"#).unwrap();
        }
        tx.commit().unwrap();
        drop(db);

        let ledger = PersistentUsageLedger::open(dir.path()).await.unwrap();
        let events = ledger.list_for_session("session-a").await.unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].schema_version, USAGE_EVENT_SCHEMA_VERSION);
        assert_eq!(events[0].input_tokens, 3);
    }

    #[tokio::test]
    async fn record_retries_while_another_opener_holds_the_file() {
        let dir = tempfile::tempdir().unwrap();
        // A second opener mid-operation — another in-flight record in this
        // process, or the serve daemon racing a gateway turn completion —
        // holds the exclusive redb lock while our record wants to open the
        // file. The record must wait it out instead of dropping the event.
        let holder = Database::create(dir.path().join(USAGE_LEDGER_FILE)).unwrap();
        let ledger = PersistentUsageLedger::open(dir.path()).await.unwrap();
        let recording = {
            let ledger = ledger.clone();
            tokio::spawn(async move { ledger.record(appui_event("run-1", 100, 40, 0.012)).await })
        };
        // Release the lock while the record is still in flight. Wide
        // enough that the spawned record reliably starts (and hits the
        // held lock) even on a loaded CI runner.
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        drop(holder);

        recording.await.unwrap().unwrap();
        assert_eq!(
            ledger.session_totals("session-a").await.unwrap().run_count,
            1
        );
    }

    #[tokio::test]
    async fn open_gives_up_and_surfaces_the_error_once_the_budget_is_exhausted() {
        let dir = tempfile::tempdir().unwrap();
        // A holder that never releases within the budget: the open must
        // surface the lock error (and the record must be lost) instead of
        // waiting forever — the caller's warn-and-drop contract.
        let holder = Database::create(dir.path().join(USAGE_LEDGER_FILE)).unwrap();
        let ledger = PersistentUsageLedger::open(dir.path()).await.unwrap();
        let error = ledger
            .record(appui_event("run-1", 100, 40, 0.012))
            .await
            .expect_err("record must fail once the open budget is exhausted");
        drop(holder);
        assert!(
            error
                .root_cause()
                .to_string()
                .contains("Database already open"),
            "unexpected error: {error:?}"
        );
        assert_eq!(ledger.list_all().await.unwrap().len(), 0);
    }

    #[tokio::test]
    async fn concurrent_records_all_persist() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = PersistentUsageLedger::open(dir.path()).await.unwrap();
        let mut tasks = tokio::task::JoinSet::new();
        for i in 0..32 {
            let ledger = ledger.clone();
            tasks.spawn(async move {
                ledger
                    .record(appui_event(&format!("run-{i}"), 10, 4, 0.001))
                    .await
            });
        }
        while let Some(recording) = tasks.join_next().await {
            recording.unwrap().unwrap();
        }
        assert_eq!(ledger.list_all().await.unwrap().len(), 32);
    }

    fn rollup<'a>(rollups: &'a [UsageRollup], key: &str) -> &'a UsageTotals {
        &rollups
            .iter()
            .find(|rollup| rollup.key == key)
            .unwrap()
            .totals
    }
}

#[cfg(test)]
mod corruption_tests {
    use super::*;

    fn event(run_id: &str) -> UsageEvent {
        UsageEvent::completed_run(
            "profile-a",
            "session-a",
            run_id,
            None,
            None,
            None,
            100,
            50,
            None,
            UsageCostSource::Unavailable,
            "test",
            None,
        )
    }

    fn inject_raw(
        path: &Path,
        table: TableDefinition<'static, &str, &str>,
        key: &str,
        value: &str,
    ) {
        let db = Database::create(path).unwrap();
        let txn = db.begin_write().unwrap();
        {
            let mut table = txn.open_table(table).unwrap();
            table.insert(key, value).unwrap();
        }
        txn.commit().unwrap();
    }

    fn raw_value(
        path: &Path,
        table: TableDefinition<'static, &str, &str>,
        key: &str,
    ) -> Option<String> {
        let db = Database::create(path).unwrap();
        let txn = db.begin_read().unwrap();
        let table = txn.open_table(table).unwrap();
        table
            .get(key)
            .unwrap()
            .map(|value| value.value().to_string())
    }

    fn assert_error_context(error: &eyre::Report, table: &str, key: &str) {
        let message = format!("{error:#}");
        assert!(message.contains("corrupt"), "{message}");
        assert!(message.contains(table), "{message}");
        assert!(message.contains(key), "{message}");
    }

    async fn assert_malformed_index_fails_closed(profile_index: bool) {
        let dir = tempfile::tempdir().unwrap();
        let ledger = PersistentUsageLedger::open(dir.path()).await.unwrap();
        let first = event("first");
        let first_id = first.event_id.clone();
        let first_json = serde_json::to_string(&first).unwrap();
        ledger.record(first).await.unwrap();
        let second = event("second");
        let second_id = second.event_id.clone();

        let (table, table_name, key) = if profile_index {
            (
                USAGE_PROFILE_INDEX_TABLE,
                "usage_profile_index",
                "profile-a",
            )
        } else {
            (
                USAGE_SESSION_INDEX_TABLE,
                "usage_session_index",
                "session-a",
            )
        };
        inject_raw(ledger.path(), table, key, "{bad");

        let read_result = if profile_index {
            ledger.list_for_profile(key).await
        } else {
            ledger.list_for_session(key).await
        };
        let append_result = ledger.record(second).await;
        let index_after = raw_value(ledger.path(), table, key);
        let first_after = raw_value(ledger.path(), USAGE_EVENTS_TABLE, &first_id);
        let second_after = raw_value(ledger.path(), USAGE_EVENTS_TABLE, &second_id);

        assert!(
            read_result.is_err() && append_result.is_err(),
            "read={read_result:?} append={append_result:?} index_after={index_after:?}"
        );
        assert_error_context(&read_result.unwrap_err(), table_name, key);
        assert_error_context(&append_result.unwrap_err(), table_name, key);
        assert_eq!(index_after.as_deref(), Some("{bad"));
        assert_eq!(first_after, Some(first_json));
        assert!(
            second_after.is_none(),
            "failed append committed the second event"
        );

        let (other_table, other_key) = if profile_index {
            (USAGE_SESSION_INDEX_TABLE, "session-a")
        } else {
            (USAGE_PROFILE_INDEX_TABLE, "profile-a")
        };
        let expected_other = serde_json::to_string(&vec![first_id]).unwrap();
        assert_eq!(
            raw_value(ledger.path(), other_table, other_key),
            Some(expected_other)
        );
    }

    #[tokio::test]
    async fn should_fail_closed_on_malformed_profile_index() {
        assert_malformed_index_fails_closed(true).await;
    }

    #[tokio::test]
    async fn should_fail_closed_on_malformed_session_index() {
        assert_malformed_index_fails_closed(false).await;
    }

    #[tokio::test]
    async fn should_fail_closed_on_malformed_event_rows() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = PersistentUsageLedger::open(dir.path()).await.unwrap();
        let first = event("first");
        let first_id = first.event_id.clone();
        ledger.record(first).await.unwrap();
        inject_raw(ledger.path(), USAGE_EVENTS_TABLE, &first_id, "not-json");

        let profile = ledger.list_for_profile("profile-a").await;
        let session = ledger.list_for_session("session-a").await;
        let all = ledger.list_all().await;
        let analytics = ledger.analytics(UsageQuery::default()).await;
        assert!(
            profile.is_err() && session.is_err() && all.is_err() && analytics.is_err(),
            "profile={profile:?} session={session:?} all={all:?} analytics={analytics:?}"
        );
        for result in [profile, session, all] {
            assert_error_context(&result.unwrap_err(), "usage_events", &first_id);
        }
        assert_error_context(&analytics.unwrap_err(), "usage_events", &first_id);
        assert_eq!(
            raw_value(ledger.path(), USAGE_EVENTS_TABLE, &first_id).as_deref(),
            Some("not-json")
        );
    }

    #[tokio::test]
    async fn should_preserve_missing_key_initialization_and_duplicate_dedupe() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = PersistentUsageLedger::open(dir.path()).await.unwrap();
        assert!(ledger.list_for_profile("missing").await.unwrap().is_empty());
        assert!(ledger.list_for_session("missing").await.unwrap().is_empty());

        let first = event("first");
        ledger.record(first.clone()).await.unwrap();
        ledger.record(first.clone()).await.unwrap();
        assert_eq!(ledger.list_for_profile("profile-a").await.unwrap().len(), 1);
        assert_eq!(ledger.list_for_session("session-a").await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn should_persist_and_aggregate_qos_attempts_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = PersistentUsageLedger::open(dir.path()).await.unwrap();
        ledger.record(event("billing")).await.unwrap();
        for (profile, provider, success, latency, day, kind) in [
            (
                "profile-a",
                "openai",
                true,
                100_000,
                "2026-06-01",
                QosAttemptKind::Initial,
            ),
            (
                "profile-a",
                "openai",
                false,
                400_000,
                "2026-06-01",
                QosAttemptKind::Retry,
            ),
            (
                "profile-b",
                "anthropic",
                true,
                200_000,
                "2026-07-01",
                QosAttemptKind::HedgePrimary,
            ),
        ] {
            let mut event = QosAttemptEvent::new(
                profile,
                Some("session-a".into()),
                Some("run-1".into()),
                provider,
                "model",
                success,
                latency,
                kind,
            );
            event.timestamp = DateTime::parse_from_rfc3339(&format!("{day}T12:00:00Z"))
                .unwrap()
                .with_timezone(&Utc);
            ledger.record_qos_attempt(event).await.unwrap();
        }
        drop(ledger);
        let ledger = PersistentUsageLedger::open(dir.path()).await.unwrap();
        let analytics = ledger
            .qos_analytics(UsageQuery {
                profile_id: Some("profile-a".into()),
                ..UsageQuery::default()
            })
            .await
            .unwrap();
        assert_eq!(analytics.totals.attempts, 2);
        assert_eq!(analytics.totals.successes, 1);
        assert_eq!(analytics.totals.failures, 1);
        assert_eq!(analytics.totals.avg_latency_ms, 250.0);
        assert_eq!(analytics.totals.p95_latency_ms, 400.0);
        assert_eq!(analytics.by_day[0].key, "2026-06-01");
        assert_eq!(analytics.by_month[0].key, "2026-06");
        assert_eq!(analytics.by_provider[0].totals.attempts, 2);
        let usage = ledger.analytics(UsageQuery::default()).await.unwrap();
        assert_eq!(usage.totals.run_count, 1);
        let provider = ledger
            .qos_analytics(UsageQuery {
                provider: Some("anthropic".into()),
                ..UsageQuery::default()
            })
            .await
            .unwrap();
        assert_eq!(provider.totals.attempts, 1);
        assert_eq!(provider.by_profile[0].key, "profile-b");
        let session = ledger
            .qos_analytics(UsageQuery {
                session_id: Some("session-a".into()),
                ..UsageQuery::default()
            })
            .await
            .unwrap();
        assert_eq!(session.totals.attempts, 3);
        inject_raw(ledger.path(), QOS_EVENTS_TABLE, "corrupt", "not-json");
        let error = ledger
            .qos_analytics(UsageQuery::default())
            .await
            .unwrap_err();
        assert_error_context(&error, "qos_attempt_events", "corrupt");
    }
}

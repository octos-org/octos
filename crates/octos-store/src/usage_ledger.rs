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

pub mod spend;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::{DateTime, Datelike, NaiveDate, Utc};
use eyre::{Result, WrapErr};
use redb::{Database, ReadableTable, TableDefinition, TableHandle};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tracing::debug;
use uuid::Uuid;

pub const USAGE_LEDGER_FILE: &str = "usage_ledger.redb";
pub(crate) const USAGE_EVENT_SCHEMA_VERSION: u32 = 1;

const USAGE_EVENTS_TABLE: TableDefinition<'static, &str, &str> =
    TableDefinition::new("usage_events");
const USAGE_PROFILE_INDEX_TABLE: TableDefinition<'static, &str, &str> =
    TableDefinition::new("usage_profile_index");
const USAGE_SESSION_INDEX_TABLE: TableDefinition<'static, &str, &str> =
    TableDefinition::new("usage_session_index");
pub(crate) const QOS_EVENT_SCHEMA_VERSION: u32 = 1;
const QOS_EVENTS_TABLE: TableDefinition<'static, &str, &str> =
    TableDefinition::new("qos_attempt_events");
const QOS_PROFILE_INDEX_TABLE: TableDefinition<'static, &str, &str> =
    TableDefinition::new("qos_profile_index");
const QOS_SESSION_INDEX_TABLE: TableDefinition<'static, &str, &str> =
    TableDefinition::new("qos_session_index");

type TableDef = TableDefinition<'static, &'static str, &'static str>;

const USAGE_TABLES: (TableDef, TableDef, TableDef, &str) = (
    USAGE_EVENTS_TABLE,
    USAGE_PROFILE_INDEX_TABLE,
    USAGE_SESSION_INDEX_TABLE,
    "failed to serialize usage event",
);
const QOS_TABLES: (TableDef, TableDef, TableDef, &str) = (
    QOS_EVENTS_TABLE,
    QOS_PROFILE_INDEX_TABLE,
    QOS_SESSION_INDEX_TABLE,
    "failed to serialize QoS event",
);
const ALL_TABLES: [TableDef; 6] = [
    USAGE_EVENTS_TABLE,
    USAGE_PROFILE_INDEX_TABLE,
    USAGE_SESSION_INDEX_TABLE,
    QOS_EVENTS_TABLE,
    QOS_PROFILE_INDEX_TABLE,
    QOS_SESSION_INDEX_TABLE,
];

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

#[derive(Debug, Clone, Default)]
struct QosGroupAccum {
    attempts: u64,
    successes: u64,
    total_latency_us: u128,
    latencies: Vec<u64>,
}

impl QosGroupAccum {
    fn push(&mut self, event: &QosAttemptEvent) {
        self.attempts = self.attempts.saturating_add(1);
        self.successes = self.successes.saturating_add(u64::from(event.success));
        self.total_latency_us = self
            .total_latency_us
            .saturating_add(u128::from(event.latency_us));
        self.latencies.push(event.latency_us);
    }

    fn merge(&mut self, mut other: Self) {
        self.attempts = self.attempts.saturating_add(other.attempts);
        self.successes = self.successes.saturating_add(other.successes);
        self.total_latency_us = self.total_latency_us.saturating_add(other.total_latency_us);
        self.latencies.append(&mut other.latencies);
    }

    fn finish(mut self) -> QosTotals {
        if self.latencies.is_empty() {
            return QosTotals::default();
        }
        let p95_idx =
            (((self.latencies.len() as f64) * 0.95).ceil() as usize).min(self.latencies.len()) - 1;
        let p95_us = *self.latencies.select_nth_unstable(p95_idx).1;
        let total_latency_ms = self.total_latency_us as f64 / 1000.0;
        QosTotals {
            attempts: self.attempts,
            successes: self.successes,
            failures: self.attempts.saturating_sub(self.successes),
            total_latency_ms,
            avg_latency_ms: total_latency_ms / self.attempts as f64,
            p95_latency_ms: p95_us as f64 / 1000.0,
        }
    }
}

/// Streaming QoS accumulator that merges across profiles with exact p95
/// percentiles without retaining full [`QosAttemptEvent`] rows.
#[derive(Debug, Clone, Default)]
pub struct QosAccumulator {
    totals: QosGroupAccum,
    by_day: BTreeMap<NaiveDate, QosGroupAccum>,
    by_month: BTreeMap<(i32, u32), QosGroupAccum>,
    by_profile: BTreeMap<String, QosGroupAccum>,
    by_provider: BTreeMap<String, QosGroupAccum>,
    by_model: BTreeMap<String, QosGroupAccum>,
}

fn push_qos_str(map: &mut BTreeMap<String, QosGroupAccum>, key: &str, event: &QosAttemptEvent) {
    if let Some(group) = map.get_mut(key) {
        group.push(event);
    } else {
        let mut group = QosGroupAccum::default();
        group.push(event);
        map.insert(key.to_owned(), group);
    }
}

fn merge_qos_map<K: Ord>(
    target: &mut BTreeMap<K, QosGroupAccum>,
    incoming: BTreeMap<K, QosGroupAccum>,
) {
    for (key, group) in incoming {
        target.entry(key).or_default().merge(group);
    }
}

fn finish_qos_rollups<K>(
    groups: BTreeMap<K, QosGroupAccum>,
    key_fn: impl Fn(K) -> String,
) -> Vec<QosRollup> {
    groups
        .into_iter()
        .map(|(k, group)| QosRollup {
            key: key_fn(k),
            totals: group.finish(),
        })
        .collect()
}

impl QosAccumulator {
    pub fn push(&mut self, event: &QosAttemptEvent) {
        self.totals.push(event);
        let date = event.timestamp.date_naive();
        self.by_day.entry(date).or_default().push(event);
        self.by_month
            .entry((date.year(), date.month()))
            .or_default()
            .push(event);
        push_qos_str(&mut self.by_profile, &event.profile_id, event);
        push_qos_str(&mut self.by_provider, &event.provider, event);
        push_qos_str(&mut self.by_model, &event.model, event);
    }

    pub fn merge(&mut self, other: Self) {
        self.totals.merge(other.totals);
        merge_qos_map(&mut self.by_day, other.by_day);
        merge_qos_map(&mut self.by_month, other.by_month);
        merge_qos_map(&mut self.by_profile, other.by_profile);
        merge_qos_map(&mut self.by_provider, other.by_provider);
        merge_qos_map(&mut self.by_model, other.by_model);
    }

    pub fn finish(self) -> QosAnalytics {
        QosAnalytics {
            totals: self.totals.finish(),
            by_day: finish_qos_rollups(self.by_day, format_day_key),
            by_month: finish_qos_rollups(self.by_month, format_month_key),
            by_profile: finish_qos_rollups(self.by_profile, std::convert::identity),
            by_provider: finish_qos_rollups(self.by_provider, std::convert::identity),
            by_model: finish_qos_rollups(self.by_model, std::convert::identity),
        }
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

fn format_day_key(date: NaiveDate) -> String {
    format!("{:04}-{:02}-{:02}", date.year(), date.month(), date.day())
}

fn format_month_key((year, month): (i32, u32)) -> String {
    format!("{year:04}-{month:02}")
}

impl QosAnalytics {
    pub fn from_events(events: &[QosAttemptEvent]) -> Self {
        let mut accum = QosAccumulator::default();
        for event in events {
            accum.push(event);
        }
        accum.finish()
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
    pub(crate) fn add_event(&mut self, event: &UsageEvent) {
        self.merge(&Self {
            run_count: 1,
            input_tokens: event.input_tokens,
            output_tokens: event.output_tokens,
            cache_read_tokens: event.cache_read_tokens,
            cache_write_tokens: event.cache_write_tokens,
            estimated_cost_usd: event.estimated_cost_usd.unwrap_or(0.0),
        });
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

#[derive(Default)]
struct UsageAccumulator {
    totals: UsageTotals,
    by_day: BTreeMap<NaiveDate, UsageTotals>,
    by_month: BTreeMap<(i32, u32), UsageTotals>,
    by_profile: BTreeMap<String, UsageTotals>,
    by_provider: BTreeMap<String, UsageTotals>,
    by_model: BTreeMap<String, UsageTotals>,
    by_channel: BTreeMap<String, UsageTotals>,
}

fn add_str_rollup(map: &mut BTreeMap<String, UsageTotals>, key: &str, event: &UsageEvent) {
    if let Some(totals) = map.get_mut(key) {
        totals.add_event(event);
    } else {
        let mut totals = UsageTotals::default();
        totals.add_event(event);
        map.insert(key.to_owned(), totals);
    }
}

impl UsageAccumulator {
    fn push(&mut self, event: &UsageEvent) {
        self.totals.add_event(event);
        let date = event.timestamp.date_naive();
        self.by_day.entry(date).or_default().add_event(event);
        self.by_month
            .entry((date.year(), date.month()))
            .or_default()
            .add_event(event);
        add_str_rollup(&mut self.by_profile, &event.profile_id, event);
        add_str_rollup(
            &mut self.by_provider,
            event.provider.as_deref().unwrap_or("unknown"),
            event,
        );
        add_str_rollup(
            &mut self.by_model,
            event.model.as_deref().unwrap_or("unknown"),
            event,
        );
        add_str_rollup(&mut self.by_channel, &event.channel, event);
    }

    fn finish(self) -> UsageAnalytics {
        UsageAnalytics {
            totals: self.totals,
            qos: QosAnalytics::default(),
            by_day: map_rollups_with(self.by_day, format_day_key),
            by_month: map_rollups_with(self.by_month, format_month_key),
            by_profile: map_rollups_with(self.by_profile, std::convert::identity),
            by_provider: map_rollups_with(self.by_provider, std::convert::identity),
            by_model: map_rollups_with(self.by_model, std::convert::identity),
            by_channel: map_rollups_with(self.by_channel, std::convert::identity),
        }
    }
}

impl UsageAnalytics {
    pub fn from_events(events: &[UsageEvent]) -> Self {
        let mut accum = UsageAccumulator::default();
        for event in events {
            accum.push(event);
        }
        accum.finish()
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

fn map_rollups_with<K>(
    map: BTreeMap<K, UsageTotals>,
    format_key: impl Fn(K) -> String,
) -> Vec<UsageRollup> {
    map.into_iter()
        .map(|(key, totals)| UsageRollup {
            key: format_key(key),
            totals,
        })
        .collect()
}

fn merge_rollups(target: &mut Vec<UsageRollup>, incoming: Vec<UsageRollup>) {
    if incoming.is_empty() {
        return;
    }
    let mut merged = BTreeMap::<String, UsageTotals>::new();
    for rollup in target.drain(..).chain(incoming) {
        merged.entry(rollup.key).or_default().merge(&rollup.totals);
    }
    *target = map_rollups_with(merged, std::convert::identity);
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

    async fn record_event<T: Serialize + Send + 'static>(
        &self,
        tables: (TableDef, TableDef, TableDef, &'static str),
        event_id: String,
        profile_id: String,
        session_id: Option<String>,
        event: T,
    ) -> Result<()> {
        let db_path = self.path.clone();
        tokio::task::spawn_blocking(move || {
            let db = Self::open_database(&db_path)?;
            let body = serde_json::to_string(&event).wrap_err(tables.3)?;
            let write_txn = db.begin_write()?;
            write_txn
                .open_table(tables.0)?
                .insert(event_id.as_str(), body.as_str())?;
            Self::append_index(&write_txn, tables.1, &profile_id, &event_id)?;
            if let Some(session_id) = session_id.as_deref() {
                Self::append_index(&write_txn, tables.2, session_id, &event_id)?;
            }
            write_txn.commit()?;
            Ok::<_, eyre::Report>(())
        })
        .await??;
        Ok(())
    }

    pub async fn record(&self, event: UsageEvent) -> Result<()> {
        let (id, prof, sess) = (
            event.event_id.clone(),
            event.profile_id.clone(),
            Some(event.session_id.clone()),
        );
        self.record_event(USAGE_TABLES, id, prof, sess, event).await
    }

    pub async fn record_qos_attempt(&self, event: QosAttemptEvent) -> Result<()> {
        let (id, prof, sess) = (
            event.event_id.clone(),
            event.profile_id.clone(),
            event.session_id.clone(),
        );
        self.record_event(QOS_TABLES, id, prof, sess, event).await
    }

    async fn read_with<T: Send + 'static>(
        &self,
        f: impl FnOnce(&redb::ReadTransaction) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let db_path = self.path.clone();
        tokio::task::spawn_blocking(move || {
            let db = Self::open_database(&db_path)?;
            let read_txn = db.begin_read()?;
            f(&read_txn)
        })
        .await?
    }

    pub async fn qos_events(&self, query: UsageQuery) -> Result<Vec<QosAttemptEvent>> {
        self.read_with(move |txn| Self::load_qos_filtered(txn, &query))
            .await
    }

    pub async fn list_for_session(&self, session_id: &str) -> Result<Vec<UsageEvent>> {
        let key = session_id.to_string();
        self.read_with(move |txn| {
            let mut events = Vec::new();
            Self::visit_by_index_txn(
                txn,
                USAGE_SESSION_INDEX_TABLE,
                USAGE_EVENTS_TABLE,
                &key,
                |event| events.push(event),
            )?;
            Ok(events)
        })
        .await
    }

    /// Stream usage rollups and raw QoS latency samples in a single redb open
    /// so cross-profile callers can merge exact percentiles without opening
    /// each profile ledger twice or buffering full event vectors.
    pub async fn analytics_parts(
        &self,
        query: UsageQuery,
    ) -> Result<(UsageAnalytics, QosAccumulator)> {
        self.read_with(move |txn| {
            let mut usage = UsageAccumulator::default();
            Self::visit_for_query(txn, USAGE_TABLES, &query, |event: UsageEvent| {
                if event_matches_query(&event, &query) {
                    usage.push(&event);
                }
            })?;
            let mut qos = QosAccumulator::default();
            Self::visit_for_query(txn, QOS_TABLES, &query, |event: QosAttemptEvent| {
                if qos_event_matches_query(&event, &query) {
                    qos.push(&event);
                }
            })?;
            Ok((usage.finish(), qos))
        })
        .await
    }

    pub async fn analytics(&self, query: UsageQuery) -> Result<UsageAnalytics> {
        let (mut analytics, qos) = self.analytics_parts(query).await?;
        analytics.qos = qos.finish();
        Ok(analytics)
    }

    pub async fn session_totals(&self, session_id: &str) -> Result<UsageTotals> {
        let key = session_id.to_string();
        self.read_with(move |txn| {
            let mut totals = UsageTotals::default();
            Self::visit_by_index_txn(
                txn,
                USAGE_SESSION_INDEX_TABLE,
                USAGE_EVENTS_TABLE,
                &key,
                |event: UsageEvent| totals.add_event(&event),
            )?;
            Ok(totals)
        })
        .await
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
            ALL_TABLES.iter().any(|&t| read_txn.open_table(t).is_err())
        };
        if needs_init {
            let write_txn = db.begin_write()?;
            for table in ALL_TABLES {
                let _ = write_txn.open_table(table)?;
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

    fn visit_by_index_txn<T: DeserializeOwned>(
        txn: &redb::ReadTransaction,
        index_table: TableDefinition<'static, &'static str, &'static str>,
        events_table: TableDefinition<'static, &'static str, &'static str>,
        key: &str,
        mut visit: impl FnMut(T),
    ) -> Result<()> {
        let index = txn.open_table(index_table)?;
        let ids: Vec<String> = index
            .get(key)?
            .map(|value| parse_stored_json(index.name(), key, value.value()))
            .transpose()?
            .unwrap_or_default();
        drop(index);
        let table = txn.open_table(events_table)?;
        for id in &ids {
            if let Some(json) = table.get(id.as_str())? {
                visit(parse_stored_json(table.name(), id.as_str(), json.value())?);
            }
        }
        Ok(())
    }

    fn visit_table<T: DeserializeOwned>(
        txn: &redb::ReadTransaction,
        table_def: TableDefinition<'static, &'static str, &'static str>,
        mut visit: impl FnMut(T),
    ) -> Result<()> {
        let table = txn.open_table(table_def)?;
        for entry in table.iter()? {
            let (id, json) = entry?;
            visit(parse_stored_json(table.name(), id.value(), json.value())?);
        }
        Ok(())
    }

    fn visit_for_query<T: DeserializeOwned>(
        txn: &redb::ReadTransaction,
        tables: (TableDef, TableDef, TableDef, &'static str),
        query: &UsageQuery,
        visit: impl FnMut(T),
    ) -> Result<()> {
        if let Some(session_id) = query.session_id.as_deref() {
            Self::visit_by_index_txn(txn, tables.2, tables.0, session_id, visit)
        } else if let Some(profile_id) = query.profile_id.as_deref() {
            Self::visit_by_index_txn(txn, tables.1, tables.0, profile_id, visit)
        } else {
            Self::visit_table(txn, tables.0, visit)
        }
    }

    fn load_qos_filtered(
        txn: &redb::ReadTransaction,
        query: &UsageQuery,
    ) -> Result<Vec<QosAttemptEvent>> {
        let mut events = Vec::new();
        Self::visit_for_query(txn, QOS_TABLES, query, |event: QosAttemptEvent| {
            if qos_event_matches_query(&event, query) {
                events.push(event);
            }
        })?;
        events.sort_by(|a, b| {
            a.timestamp
                .cmp(&b.timestamp)
                .then_with(|| a.event_id.cmp(&b.event_id))
        });
        Ok(events)
    }
}

fn matches_query(
    profile_id: &str,
    session_id: Option<&str>,
    provider: Option<&str>,
    timestamp: DateTime<Utc>,
    query: &UsageQuery,
) -> bool {
    query.profile_id.as_deref().is_none_or(|p| profile_id == p)
        && query
            .session_id
            .as_deref()
            .is_none_or(|s| session_id == Some(s))
        && query
            .provider
            .as_deref()
            .is_none_or(|p| provider == Some(p))
        && query.from.is_none_or(|from| timestamp >= from)
        && query.to.is_none_or(|to| timestamp <= to)
}

fn qos_event_matches_query(event: &QosAttemptEvent, query: &UsageQuery) -> bool {
    matches_query(
        &event.profile_id,
        event.session_id.as_deref(),
        Some(event.provider.as_str()),
        event.timestamp,
        query,
    )
}

fn event_matches_query(event: &UsageEvent, query: &UsageQuery) -> bool {
    matches_query(
        &event.profile_id,
        Some(event.session_id.as_str()),
        event.provider.as_deref(),
        event.timestamp,
        query,
    )
}

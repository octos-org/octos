//! Prometheus metrics endpoint and helpers.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::OnceLock;

use axum::extract::State;
use metrics::{counter, histogram};
use metrics_exporter_prometheus::{PrometheusBuilder, PrometheusHandle};
use serde::Serialize;
use serde_json::{Value, json};

use super::AppState;

static METRICS_HANDLE: OnceLock<PrometheusHandle> = OnceLock::new();

/// Initialize the Prometheus metrics recorder and return a handle for rendering.
pub fn init_metrics() -> PrometheusHandle {
    METRICS_HANDLE
        .get_or_init(|| {
            PrometheusBuilder::new()
                .install_recorder()
                .expect("failed to install Prometheus recorder")
        })
        .clone()
}

/// GET /metrics -- render Prometheus text exposition format.
pub async fn metrics_handler(State(state): State<Arc<AppState>>) -> String {
    match state.metrics_handle {
        Some(ref handle) => handle.render(),
        None => String::new(),
    }
}

#[derive(Debug, PartialEq, Eq)]
struct ParsedMetricSample {
    name: String,
    labels: BTreeMap<String, String>,
    count: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct OperatorSummaryCollection {
    pub running_gateways: usize,
    /// Profiles surfaced by the process manager in a non-running state
    /// (configuration errors). Kept out of `running_gateways` so a broken
    /// config does not read as a live gateway.
    pub configuration_error_gateways: usize,
    pub sources_observed: usize,
    pub sources_with_metrics: usize,
    pub sources_without_metrics: usize,
    pub partial: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct OperatorSummarySource {
    pub scope: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<String>,
    pub scrape_status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scrape_error: Option<String>,
    pub available: bool,
    pub sample_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uptime_secs: Option<i64>,
    pub totals: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct OperatorSummary {
    pub available: bool,
    pub collection: OperatorSummaryCollection,
    pub totals: BTreeMap<String, u64>,
    pub breakdowns: BTreeMap<String, Vec<Value>>,
    pub sources: Vec<OperatorSummarySource>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperatorSummarySourceInput {
    pub scope: String,
    pub profile_id: Option<String>,
    /// Whether the underlying process is actually running. Non-running rows
    /// (e.g. `ProcessState::ConfigurationError`) are surfaced as their own
    /// state instead of being counted as running gateways.
    pub running: bool,
    pub scrape_status: String,
    pub scrape_error: Option<String>,
    pub pid: Option<u32>,
    pub started_at: Option<String>,
    pub uptime_secs: Option<i64>,
    pub metrics_text: Option<String>,
}

pub fn build_operator_summary_from_sources<I>(sources: I) -> OperatorSummary
where
    I: IntoIterator<Item = OperatorSummarySourceInput>,
{
    let mut combined_samples = Vec::new();
    let mut source_rows = Vec::new();
    let mut running_gateways = 0;
    let mut configuration_error_gateways = 0;

    for source in sources {
        let samples = source
            .metrics_text
            .as_deref()
            .map(parse_metric_samples)
            .unwrap_or_default();
        let sample_count = samples.len();
        let totals = build_totals(&samples);

        if source.scope == "gateway" {
            if source.running {
                running_gateways += 1;
            } else {
                // Configuration-error profiles are surfaced by all_statuses()
                // without a live process; count them as their own state.
                configuration_error_gateways += 1;
            }
        }

        combined_samples.extend(samples);
        source_rows.push(OperatorSummarySource {
            scope: source.scope,
            profile_id: source.profile_id,
            scrape_status: source.scrape_status,
            scrape_error: source.scrape_error,
            available: sample_count != 0,
            sample_count,
            pid: source.pid,
            started_at: source.started_at,
            uptime_secs: source.uptime_secs,
            totals,
        });
    }

    source_rows.sort_by(|left, right| {
        left.scope
            .cmp(&right.scope)
            .then_with(|| left.profile_id.cmp(&right.profile_id))
    });

    let sources_observed = source_rows.len();
    let sources_with_metrics = source_rows.iter().filter(|source| source.available).count();
    let sources_without_metrics = sources_observed - sources_with_metrics;

    OperatorSummary {
        available: !combined_samples.is_empty(),
        collection: OperatorSummaryCollection {
            running_gateways,
            configuration_error_gateways,
            sources_observed,
            sources_with_metrics,
            sources_without_metrics,
            partial: sources_without_metrics > 0,
        },
        totals: build_totals(&combined_samples),
        breakdowns: build_breakdowns(&combined_samples),
        sources: source_rows,
    }
}

fn build_totals(samples: &[ParsedMetricSample]) -> BTreeMap<String, u64> {
    BTreeMap::from([
        (
            "retries".to_string(),
            total_for_metric(samples, "octos_retry_total"),
        ),
        (
            "timeouts".to_string(),
            total_for_metric(samples, "octos_timeout_total"),
        ),
        (
            "duplicate_suppressions".to_string(),
            total_for_metric(samples, "octos_result_duplicate_suppressed_total"),
        ),
        (
            "orphaned_child_sessions".to_string(),
            total_for_metric(samples, "octos_child_session_orphan_total"),
        ),
        (
            "workflow_phase_transitions".to_string(),
            total_for_metric(samples, "octos_workflow_phase_transition_total"),
        ),
        (
            "result_deliveries".to_string(),
            total_for_metric(samples, "octos_result_delivery_total"),
        ),
        (
            "session_replays".to_string(),
            total_for_metric(samples, "octos_session_replay_total"),
        ),
        (
            "session_persists".to_string(),
            total_for_metric(samples, "octos_session_persist_total"),
        ),
        (
            "session_rewrites".to_string(),
            total_for_metric(samples, "octos_session_rewrite_total"),
        ),
        (
            "child_session_lifecycle".to_string(),
            total_for_metric(samples, "octos_child_session_lifecycle_total"),
        ),
        (
            "realtime_heartbeat_beats".to_string(),
            total_for_metric(samples, "octos_realtime_heartbeat_beats_total"),
        ),
        (
            "realtime_heartbeat_stalls".to_string(),
            total_for_metric(samples, "octos_realtime_heartbeat_stalls_total"),
        ),
        (
            "workspace_validator_runs".to_string(),
            total_for_metric(samples, "octos_workspace_validator_total"),
        ),
        (
            "workspace_validator_required_failures".to_string(),
            total_for_metric(samples, "octos_workspace_validator_required_failed_total"),
        ),
        (
            "workspace_validator_optional_warnings".to_string(),
            total_for_metric(samples, "octos_workspace_validator_optional_warning_total"),
        ),
        (
            "mcp_server_calls".to_string(),
            total_for_metric(samples, "octos_mcp_server_call_total"),
        ),
        (
            "sub_agent_dispatches".to_string(),
            total_for_metric(samples, "octos_sub_agent_dispatch_total"),
        ),
        // octos-swarm was retired; the key stays so the response shape is unchanged.
        ("swarm_dispatches".to_string(), 0),
        (
            "cost_attributions".to_string(),
            total_for_metric(samples, "octos_cost_attribution_total"),
        ),
        (
            "delegations".to_string(),
            total_for_metric(samples, "octos_delegation_total"),
        ),
        (
            "routing_decisions".to_string(),
            total_for_metric(samples, "octos_routing_decision_total"),
        ),
        (
            "credential_rotations".to_string(),
            total_for_metric(samples, "octos_llm_credential_rotation_total"),
        ),
        (
            "compaction_preservation_violations".to_string(),
            total_for_metric(samples, "octos_compaction_preservation_violations_total"),
        ),
        (
            "loop_errors".to_string(),
            total_for_metric(samples, octos_agent::OCTOS_LOOP_ERROR_TOTAL),
        ),
        (
            "loop_retries".to_string(),
            total_for_metric(samples, octos_agent::OCTOS_LOOP_RETRY_TOTAL),
        ),
    ])
}

fn build_breakdowns(samples: &[ParsedMetricSample]) -> BTreeMap<String, Vec<Value>> {
    BTreeMap::from([
        (
            "retry_reasons".to_string(),
            breakdown(samples, "octos_retry_total", &["reason"]),
        ),
        (
            "timeout_reasons".to_string(),
            breakdown(samples, "octos_timeout_total", &["reason"]),
        ),
        (
            "duplicate_suppressions".to_string(),
            breakdown(
                samples,
                "octos_result_duplicate_suppressed_total",
                &["surface", "reason"],
            ),
        ),
        (
            "child_session_orphans".to_string(),
            breakdown(samples, "octos_child_session_orphan_total", &["reason"]),
        ),
        (
            "workflow_phase_transitions".to_string(),
            breakdown(
                samples,
                "octos_workflow_phase_transition_total",
                &["workflow_kind", "from_phase", "to_phase"],
            ),
        ),
        (
            "result_delivery".to_string(),
            breakdown(
                samples,
                "octos_result_delivery_total",
                &["path", "outcome", "kind"],
            ),
        ),
        (
            "session_replay".to_string(),
            breakdown(samples, "octos_session_replay_total", &["kind", "outcome"]),
        ),
        (
            "session_persist".to_string(),
            breakdown(samples, "octos_session_persist_total", &["outcome"]),
        ),
        (
            "session_rewrite".to_string(),
            breakdown(samples, "octos_session_rewrite_total", &["outcome"]),
        ),
        (
            "child_session_lifecycle".to_string(),
            breakdown(
                samples,
                "octos_child_session_lifecycle_total",
                &["kind", "outcome"],
            ),
        ),
        (
            "workspace_validator_runs".to_string(),
            breakdown(
                samples,
                "octos_workspace_validator_total",
                &["status", "phase", "kind", "required"],
            ),
        ),
        (
            "mcp_server_calls".to_string(),
            breakdown(samples, "octos_mcp_server_call_total", &["tool", "outcome"]),
        ),
        (
            "sub_agent_dispatches".to_string(),
            breakdown(
                samples,
                "octos_sub_agent_dispatch_total",
                &["backend", "outcome"],
            ),
        ),
        // octos-swarm was retired; the key stays so the response shape is unchanged.
        ("swarm_dispatches".to_string(), Vec::new()),
        (
            "cost_attributions".to_string(),
            breakdown(
                samples,
                "octos_cost_attribution_total",
                &["model", "outcome"],
            ),
        ),
        (
            "delegations".to_string(),
            breakdown(samples, "octos_delegation_total", &["depth", "outcome"]),
        ),
        (
            "routing_decisions".to_string(),
            breakdown(samples, "octos_routing_decision_total", &["tier", "lane"]),
        ),
        (
            "credential_rotations".to_string(),
            breakdown(
                samples,
                "octos_llm_credential_rotation_total",
                &["reason", "strategy"],
            ),
        ),
        (
            "compaction_preservation_violations".to_string(),
            breakdown(
                samples,
                "octos_compaction_preservation_violations_total",
                &["phase"],
            ),
        ),
        (
            "loop_errors".to_string(),
            breakdown(
                samples,
                octos_agent::OCTOS_LOOP_ERROR_TOTAL,
                &["variant", "recovery"],
            ),
        ),
        (
            "loop_retries".to_string(),
            breakdown(
                samples,
                octos_agent::OCTOS_LOOP_RETRY_TOTAL,
                &["variant", "decision"],
            ),
        ),
    ])
}

fn total_for_metric(samples: &[ParsedMetricSample], metric: &str) -> u64 {
    samples
        .iter()
        .filter(|sample| sample.name == metric)
        .map(|sample| sample.count)
        .sum()
}

fn breakdown(samples: &[ParsedMetricSample], metric: &str, keys: &[&str]) -> Vec<Value> {
    let mut grouped: BTreeMap<String, (Vec<(String, String)>, u64)> = BTreeMap::new();

    for sample in samples.iter().filter(|sample| sample.name == metric) {
        let dims: Vec<(String, String)> = keys
            .iter()
            .map(|key| {
                (
                    (*key).to_string(),
                    sample
                        .labels
                        .get(*key)
                        .cloned()
                        .unwrap_or_else(|| "unknown".to_string()),
                )
            })
            .collect();
        let group_key = dims
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect::<Vec<_>>()
            .join("|");
        grouped
            .entry(group_key)
            .and_modify(|(_, count)| *count += sample.count)
            .or_insert((dims, sample.count));
    }

    let mut rows: Vec<Value> = grouped
        .into_values()
        .map(|(dims, count)| {
            let mut row = serde_json::Map::new();
            for (key, value) in dims {
                row.insert(key, Value::String(value));
            }
            row.insert("count".to_string(), json!(count));
            Value::Object(row)
        })
        .collect();

    rows.sort_by(|left, right| {
        let left_count = left.get("count").and_then(Value::as_u64).unwrap_or(0);
        let right_count = right.get("count").and_then(Value::as_u64).unwrap_or(0);
        right_count
            .cmp(&left_count)
            .then_with(|| left.to_string().cmp(&right.to_string()))
    });
    rows
}

fn parse_metric_samples(metrics_text: &str) -> Vec<ParsedMetricSample> {
    metrics_text.lines().filter_map(parse_metric_line).collect()
}

fn parse_metric_line(line: &str) -> Option<ParsedMetricSample> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }

    let mut parts = trimmed.split_whitespace();
    let selector = parts.next()?;
    let value = parts.next()?.parse::<f64>().ok()?;

    let (name, labels) = match selector.split_once('{') {
        Some((name, rest)) => {
            let labels_raw = rest.strip_suffix('}')?;
            (name.to_string(), parse_labels(labels_raw))
        }
        None => (selector.to_string(), BTreeMap::new()),
    };

    Some(ParsedMetricSample {
        name,
        labels,
        count: value.max(0.0).round() as u64,
    })
}

fn parse_labels(raw: &str) -> BTreeMap<String, String> {
    split_label_pairs(raw)
        .into_iter()
        .filter_map(|entry| {
            let (key, value) = entry.split_once('=')?;
            Some((
                key.trim().to_string(),
                unescape_label_value(value.trim().trim_matches('"')),
            ))
        })
        .collect()
}

fn split_label_pairs(raw: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut escaped = false;

    for ch in raw.chars() {
        match ch {
            '"' if !escaped => {
                in_quotes = !in_quotes;
                current.push(ch);
            }
            ',' if !in_quotes => {
                if !current.trim().is_empty() {
                    parts.push(current.trim().to_string());
                }
                current.clear();
            }
            '\\' if !escaped => {
                escaped = true;
                current.push(ch);
                continue;
            }
            _ => current.push(ch),
        }
        escaped = false;
    }

    if !current.trim().is_empty() {
        parts.push(current.trim().to_string());
    }
    parts
}

fn unescape_label_value(raw: &str) -> String {
    raw.replace("\\\"", "\"").replace("\\\\", "\\")
}

/// Record a tool call metric.
pub fn record_tool_call(name: &str, success: bool, duration_secs: f64) {
    let labels = [("tool", name.to_string()), ("success", success.to_string())];
    counter!("octos_tool_calls_total", &labels).increment(1);
    histogram!("octos_tool_call_duration_seconds", "tool" => name.to_string())
        .record(duration_secs);
}

/// Record LLM token usage.
pub fn record_llm_tokens(direction: &str, count: u32) {
    counter!("octos_llm_tokens_total", "direction" => direction.to_string())
        .increment(u64::from(count));
}

/// Decorator that records Prometheus metrics for progress events,
/// then delegates to an inner reporter.
pub struct MetricsReporter {
    inner: Arc<dyn octos_agent::ProgressReporter>,
    /// Turn-cumulative counters at the last `CostUpdate` this reporter
    /// metered. `octos_llm_tokens_total` increments by the DELTA between
    /// successive events so responses that emit no cost update of their
    /// own (mid-turn tool iterations, the verifier) are still counted by
    /// the next event that does fire. The reporter is built per turn, so
    /// the counters start at zero with the turn; a smaller-than-last
    /// value (a reporter reused across turns) is treated as a reset.
    last_turn_input_tokens: std::sync::atomic::AtomicU32,
    last_turn_output_tokens: std::sync::atomic::AtomicU32,
    last_turn_cache_read_tokens: std::sync::atomic::AtomicU32,
    last_turn_cache_write_tokens: std::sync::atomic::AtomicU32,
}

impl MetricsReporter {
    pub fn new(inner: Arc<dyn octos_agent::ProgressReporter>) -> Self {
        Self {
            inner,
            last_turn_input_tokens: std::sync::atomic::AtomicU32::new(0),
            last_turn_output_tokens: std::sync::atomic::AtomicU32::new(0),
            last_turn_cache_read_tokens: std::sync::atomic::AtomicU32::new(0),
            last_turn_cache_write_tokens: std::sync::atomic::AtomicU32::new(0),
        }
    }

    /// Delta since the last metered value, treating a decrease as a
    /// turn reset (the new value counts in full).
    fn meter_delta(last: &std::sync::atomic::AtomicU32, now: u32) -> u32 {
        let prev = last.swap(now, std::sync::atomic::Ordering::AcqRel);
        if now >= prev { now - prev } else { now }
    }
}

impl octos_agent::ProgressReporter for MetricsReporter {
    fn report(&self, event: octos_agent::ProgressEvent) {
        match &event {
            octos_agent::ProgressEvent::ToolCompleted {
                name,
                success,
                duration,
                ..
            } => {
                record_tool_call(name, *success, duration.as_secs_f64());
            }
            octos_agent::ProgressEvent::CostUpdate {
                turn_input_tokens,
                turn_output_tokens,
                turn_cache_read_tokens,
                turn_cache_write_tokens,
                ..
            } => {
                // Meter the delta of the TURN-cumulative counters (see
                // the field docs on `MetricsReporter`). The old form
                // added the cumulative session values on every event —
                // multiply-counting earlier responses and overflowing
                // the u32 boundary once those went session-wide u64.
                record_llm_tokens(
                    "input",
                    Self::meter_delta(&self.last_turn_input_tokens, *turn_input_tokens),
                );
                record_llm_tokens(
                    "output",
                    Self::meter_delta(&self.last_turn_output_tokens, *turn_output_tokens),
                );
                record_llm_tokens(
                    "cache_read",
                    Self::meter_delta(&self.last_turn_cache_read_tokens, *turn_cache_read_tokens),
                );
                record_llm_tokens(
                    "cache_write",
                    Self::meter_delta(&self.last_turn_cache_write_tokens, *turn_cache_write_tokens),
                );
            }
            _ => {}
        }
        self.inner.report(event);
    }

    /// Issue #960 fix: forward the inner reporter's bound `thread_id` so
    /// `agent/execution.rs`'s spawn_only intercept (which calls
    /// `reporter.thread_id()` to capture `bg_originating_thread_id` and
    /// `bg_originating_client_message_id`) sees the value the standalone
    /// turn bound at construction time
    /// (`BoundedChannelReporter::with_thread_id(turn_id.0.to_string())`)
    /// instead of falling through to the default `None`. Without this
    /// override the `MetricsReporter` decorator silently strips the
    /// thread binding and the `turn/spawn_complete` envelope's
    /// `response_to_client_message_id` lands as `None`, leaving the SPA
    /// reducer's thread-map lookup to miss and the new bubble to drop.
    fn thread_id(&self) -> Option<&str> {
        self.inner.thread_id()
    }
}

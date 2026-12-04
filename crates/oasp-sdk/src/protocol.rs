//! Typed wire structures for OASP/1.0-draft (ADR 0003 / `oasp-1.0-draft.schema.json`).

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;

pub const OASP_PROTOCOL_VERSION: &str = "oasp/1.0-draft";
pub const PROFILE_CORE_V1: &str = "oasp.core.v1";
pub const PROFILE_SCHED_V1: &str = "oasp.sched.v1";
pub const PROFILE_GROUP_V1: &str = "oasp.group.v1";
pub const PROFILE_MULTIMODAL_V1: &str = "oasp.multimodal.v1";

pub const DEFAULT_PROFILES: &[&str] = &[
    PROFILE_CORE_V1,
    PROFILE_SCHED_V1,
    PROFILE_GROUP_V1,
    PROFILE_MULTIMODAL_V1,
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkloadClass {
    Interactive,
    Control,
    #[default]
    Agent,
    Batch,
    Background,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Modality {
    #[default]
    Llm,
    Vlm,
    Asr,
    Tts,
    Embed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum KvTier {
    #[serde(rename = "l1")]
    L1,
    #[serde(rename = "l1.5")]
    L15,
    #[serde(rename = "l2")]
    L2,
    #[serde(rename = "l2_striped_ssd")]
    L2StripedSsd,
    #[serde(rename = "cold")]
    Cold,
    #[serde(rename = "evicted")]
    Evicted,
    #[serde(untagged)]
    Other(String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeadlinePolicy {
    #[default]
    BestEffort,
    DropIfMissed,
    AbortIfMissed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreemptionMode {
    None,
    #[default]
    PauseInSlot,
    CheckpointL15,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StarvationPolicy {
    #[default]
    WrrFloor,
    StrictPriority,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningEffort {
    None,
    Low,
    Medium,
    High,
    Max,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WarmMode {
    #[default]
    Eager,
    Lazy,
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CtxHintState {
    Active,
    ToolWait,
    Prefetch,
    Cold,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheOnComplete {
    #[default]
    Keep,
    Drop,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Acl {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub share_with: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Schedule {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<WorkloadClass>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttft_deadline_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_deadline_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_policy: Option<DeadlinePolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preemptible: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preemption_mode: Option<PreemptionMode>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveSchedule {
    pub class: WorkloadClass,
    pub priority: u8,
    pub preemptible: bool,
    pub clamped: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CachePolicy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin_ttl_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_complete: Option<CacheOnComplete>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semantic_boundaries: Option<Vec<Value>>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct GenerationParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_constraint: Option<Value>,
}

// ---- Handshake & Telemetry ----

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientInfo {
    pub name: String,
    pub version: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerInfo {
    pub name: String,
    pub version: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelemetryConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_state_interval_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kv_residency_push: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloParams {
    pub protocol: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<ClientInfo>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub profiles: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub binary_transports: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telemetry: Option<TelemetryConfig>,
}

impl Default for HelloParams {
    fn default() -> Self {
        Self {
            protocol: OASP_PROTOCOL_VERSION.to_string(),
            client: Some(ClientInfo {
                name: "oasp-sdk".to_string(),
                version: env!("CARGO_PKG_VERSION").to_string(),
            }),
            profiles: DEFAULT_PROFILES.iter().map(|s| (*s).to_string()).collect(),
            binary_transports: Vec::new(),
            telemetry: Some(TelemetryConfig {
                engine_state_interval_ms: Some(0),
                kv_residency_push: None,
            }),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerLimits {
    pub replay_capacity_events: u64,
    pub replay_ttl_ms: u64,
    pub idempotency_ttl_ms: u64,
    pub max_class: WorkloadClass,
    pub max_priority: u8,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelInfo {
    pub id: String,
    #[serde(default)]
    pub modality: Modality,
    #[serde(default)]
    pub context_window: Option<u64>,
    #[serde(default)]
    pub kv_tiers: Vec<KvTier>,
    #[serde(default)]
    pub preemption_modes: Vec<PreemptionMode>,
    #[serde(default)]
    pub supports_constraints: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct KvOccupancy {
    #[serde(default)]
    pub l1_entries: u64,
    #[serde(default)]
    pub l1_tokens: u64,
    #[serde(default)]
    pub l1_pct: f64,
    #[serde(default)]
    pub l15_entries: u64,
    #[serde(default)]
    pub l2_entries: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineCounters {
    #[serde(default)]
    pub preemptions_total: u64,
    #[serde(default)]
    pub deadlines_dropped_total: u64,
    #[serde(default)]
    pub cancellations_total: u64,
    #[serde(default)]
    pub starvation_promotions_total: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReplicaState {
    pub id: String,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub active_slots: u64,
    #[serde(default = "default_max_slots")]
    pub max_slots: u64,
    #[serde(default)]
    pub waiting_count: u64,
    #[serde(default)]
    pub prefill_queue_tokens: u64,
    #[serde(default)]
    pub starvation_policy: Option<StarvationPolicy>,
    #[serde(default)]
    pub preemption_mode: Option<PreemptionMode>,
    #[serde(default)]
    pub estimated_ttft_ms: HashMap<String, u64>,
    #[serde(default)]
    pub kv_occupancy: Option<KvOccupancy>,
    #[serde(default)]
    pub counters: Option<EngineCounters>,
    #[serde(default)]
    pub stored_contexts: Option<u64>,
    #[serde(default)]
    pub stored_responses: Option<u64>,
    #[serde(default)]
    pub overload: bool,
}

fn default_max_slots() -> u64 {
    1
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EngineState {
    pub ts_ms: u64,
    #[serde(default)]
    pub engine_epoch_id: Option<String>,
    #[serde(default)]
    pub replicas: Vec<ReplicaState>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HelloResult {
    pub protocol: String,
    pub engine_epoch_id: String,
    pub principal_id: String,
    #[serde(default)]
    pub server: Option<ServerInfo>,
    #[serde(default)]
    pub accepted_profiles: Vec<String>,
    pub limits: ServerLimits,
    #[serde(default)]
    pub models: Vec<ModelInfo>,
    #[serde(default)]
    pub engine_state: Option<EngineState>,
}

// ---- Context Tree (`ctx.*`) ----

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<KvTier>,
    pub ttl_ms: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CtxForkParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_ctx_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub items: Option<Vec<Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warm: Option<WarmMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin: Option<PinSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semantic_boundaries: Option<Vec<Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acl: Option<Acl>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CtxForkResult {
    pub ctx_id: String,
    #[serde(default)]
    pub parent_ctx_id: Option<String>,
    #[serde(default)]
    pub owner_principal_id: Option<String>,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub token_count: u64,
    #[serde(default)]
    pub cached_tokens: u64,
    #[serde(default)]
    pub tier: Option<KvTier>,
    #[serde(default)]
    pub replica_id: Option<String>,
    #[serde(default)]
    pub pinned_until_ms: Option<u64>,
    #[serde(default)]
    pub deduplicated: bool,
    #[serde(default)]
    pub semantic_checkpoint: Option<Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CtxInspectResult {
    pub ctx_id: String,
    #[serde(default)]
    pub parent_ctx_id: Option<String>,
    #[serde(default)]
    pub owner_principal_id: Option<String>,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub token_count: u64,
    #[serde(default)]
    pub tier: Option<KvTier>,
    #[serde(default)]
    pub replica_id: Option<String>,
    #[serde(default)]
    pub pinned_until_ms: Option<u64>,
    #[serde(default)]
    pub children_count: usize,
    #[serde(default)]
    pub created_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CtxPinParams {
    pub ctx_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<KvTier>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CtxPinResult {
    pub ok: bool,
    pub ctx_id: String,
    #[serde(default)]
    pub tier: Option<KvTier>,
    #[serde(default)]
    pub pinned_until_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CtxUnpinResult {
    pub ok: bool,
    pub ctx_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CtxHintParams {
    pub ctx_id: String,
    pub state: CtxHintState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eta_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_tier: Option<KvTier>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CtxHintResult {
    pub ok: bool,
    pub ctx_id: String,
    #[serde(default)]
    pub current_tier: Option<KvTier>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CtxDropParams {
    pub ctx_id: String,
    #[serde(default)]
    pub cascade: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CtxDropResult {
    pub deleted: bool,
    #[serde(default)]
    pub dropped_ids: Vec<String>,
    #[serde(default)]
    pub freed_tokens_est: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KvResidencyEvent {
    pub ctx_id: String,
    #[serde(default)]
    pub replica_id: Option<String>,
    #[serde(default)]
    pub prev_tier: Option<KvTier>,
    pub tier: KvTier,
    #[serde(default)]
    pub token_count: u64,
    #[serde(default)]
    pub ts_ms: u64,
}

// ---- Tasks & Events (`task.*`) ----

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskSubmitParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modality: Option<Modality>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ctx_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// Input delta: either a string or an array of Responses input items (messages / function_call_output).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<Schedule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache: Option<CachePolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<GenerationParams>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acl: Option<Acl>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskSubmitResult {
    pub task_id: String,
    #[serde(default)]
    pub replica_id: Option<String>,
    pub state: String,
    #[serde(default)]
    pub deduplicated: bool,
    pub effective_schedule: EffectiveSchedule,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskReprioritizeParams {
    pub task_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<WorkloadClass>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskReprioritizeResult {
    pub task_id: String,
    pub priority: u8,
    pub class: WorkloadClass,
    pub clamped: bool,
    pub updated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskCancelResult {
    pub task_id: String,
    pub cancelled: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskAttachResult {
    pub task_id: String,
    pub state: String,
    pub earliest_seq: u64,
    pub latest_seq: u64,
    pub replayed: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct InputTokensDetails {
    #[serde(default)]
    pub cached_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct OutputTokensDetails {
    #[serde(default)]
    pub reasoning_tokens: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskUsage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
    #[serde(default)]
    pub input_tokens_details: InputTokensDetails,
    #[serde(default)]
    pub output_tokens_details: OutputTokensDetails,
    #[serde(default)]
    pub kv_tier: Option<KvTier>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskTiming {
    #[serde(default)]
    pub ttft_ms: u64,
    #[serde(default)]
    pub total_ms: u64,
    #[serde(default)]
    pub decode_ms: u64,
    #[serde(default)]
    pub tok_per_s: f64,
}

/// Typed `task/event` notification payload delivered on a `TaskStream`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TaskEvent {
    #[serde(rename = "type")]
    pub event_type: String,
    #[serde(default)]
    pub task_id: String,
    #[serde(default)]
    pub group_id: Option<String>,
    #[serde(default)]
    pub seq: u64,
    #[serde(default)]
    pub ts_ms: u64,
    /// For `task.delta`: `"text" | "reasoning" | "tool_call_start" | "tool_call_args" | "tool_call"`.
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub delta: Option<String>,
    #[serde(default)]
    pub item: Option<Value>,
    #[serde(default)]
    pub item_id: Option<String>,
    #[serde(default)]
    pub call_id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub arguments: Option<String>,
    /// For `task.completed`: `"completed" | "incomplete"`.
    #[serde(default)]
    pub status: Option<Value>,
    #[serde(default)]
    pub output_ctx_id: Option<String>,
    #[serde(default)]
    pub output: Option<Vec<Value>>,
    #[serde(default)]
    pub usage: Option<TaskUsage>,
    #[serde(default)]
    pub timing: Option<TaskTiming>,
    /// For `task.failed` / `task.deadline_missed` / `task.cancelled`.
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub code: Option<i32>,
    /// For `task.prefilling` / `task.preempted`.
    #[serde(default)]
    pub tokens_done: Option<u64>,
    #[serde(default)]
    pub tokens_total: Option<u64>,
    #[serde(default)]
    pub priority: Option<u8>,
}

impl TaskEvent {
    pub fn is_terminal(&self) -> bool {
        matches!(
            self.event_type.as_str(),
            "task.completed" | "task.failed" | "task.cancelled" | "task.deadline_missed"
        )
    }

    /// Extract concatenated assistant text from a `task.completed` event's `output` array.
    pub fn completed_text(&self) -> String {
        let mut out = String::new();
        let Some(items) = self.output.as_ref() else {
            return out;
        };
        for item in items {
            if item.get("type").and_then(Value::as_str) == Some("message")
                && let Some(parts) = item.get("content").and_then(Value::as_array)
            {
                for part in parts {
                    if let Some(t) = part.get("text").and_then(Value::as_str) {
                        out.push_str(t);
                    }
                }
            }
        }
        out
    }

    /// Extract concatenated reasoning text from a `task.completed` event's `output` array.
    pub fn completed_reasoning(&self) -> String {
        let mut out = String::new();
        let Some(items) = self.output.as_ref() else {
            return out;
        };
        for item in items {
            if item.get("type").and_then(Value::as_str) == Some("reasoning")
                && let Some(parts) = item.get("content").and_then(Value::as_array)
            {
                for part in parts {
                    if let Some(t) = part.get("text").and_then(Value::as_str) {
                        out.push_str(t);
                    }
                }
            }
        }
        out
    }
}

// ---- Groups (`group.*`) ----

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GroupPolicy {
    All,
    Race,
    Quorum(usize),
}

impl Serialize for GroupPolicy {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::All => serializer.serialize_str("all"),
            Self::Race => serializer.serialize_str("race"),
            Self::Quorum(k) => {
                use serde::ser::SerializeMap;
                let mut m = serializer.serialize_map(Some(1))?;
                m.serialize_entry("quorum", k)?;
                m.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for GroupPolicy {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let v = Value::deserialize(deserializer)?;
        match v {
            Value::String(s) if s == "all" => Ok(Self::All),
            Value::String(s) if s == "race" => Ok(Self::Race),
            Value::Object(map) => {
                let k = map
                    .get("quorum")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| serde::de::Error::custom("expected {quorum: k}"))?;
                Ok(Self::Quorum(k as usize))
            }
            other => Err(serde::de::Error::custom(format!(
                "invalid group policy: {other}"
            ))),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GroupCreateParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    pub policy: GroupPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_members: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_ctx_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub straggler_boost: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrency: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_schedule: Option<Schedule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancel_on_fail: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acl: Option<Acl>,
}

impl GroupCreateParams {
    pub fn new(policy: GroupPolicy) -> Self {
        Self {
            idempotency_key: None,
            policy,
            expected_members: None,
            shared_ctx_id: None,
            straggler_boost: None,
            max_concurrency: None,
            deadline_ms: None,
            default_schedule: None,
            cancel_on_fail: None,
            acl: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GroupCreateResult {
    pub group_id: String,
    pub policy: GroupPolicy,
    #[serde(default)]
    pub expected_members: Option<usize>,
    pub sealed: bool,
    pub state: String,
    #[serde(default)]
    pub shared_ctx_id: Option<String>,
    #[serde(default)]
    pub straggler_boost: bool,
    #[serde(default)]
    pub max_concurrency: Option<usize>,
    #[serde(default)]
    pub deduplicated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupSealResult {
    pub group_id: String,
    pub sealed: bool,
    pub total_members: usize,
    pub state: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GroupStatusResult {
    pub group_id: String,
    pub policy: GroupPolicy,
    pub state: String,
    #[serde(default)]
    pub expected_members: Option<usize>,
    pub sealed: bool,
    pub satisfied: bool,
    pub total: usize,
    pub active: usize,
    pub completed: usize,
    pub failed: usize,
    pub cancelled: usize,
    #[serde(default)]
    pub winner_task_ids: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupCancelResult {
    pub group_id: String,
    pub state: String,
    #[serde(default)]
    pub cancelled_task_ids: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GroupEvent {
    #[serde(rename = "type")]
    pub event_type: String,
    pub group_id: String,
    #[serde(default)]
    pub policy: Option<GroupPolicy>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub winner_task_ids: Vec<String>,
    #[serde(default)]
    pub cancelled_task_ids: Vec<String>,
    #[serde(default)]
    pub ts_ms: u64,
}

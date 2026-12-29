mod catalog;
mod embedding;
mod fallback;
mod http;
pub mod oasp;
pub mod vertex;
mod wire;

use futures::{future::BoxFuture, stream::BoxStream};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{ops::AddAssign, sync::Arc, time::Duration};

pub use catalog::{
    ModelLimits, catalog_model_id, default_effort_for_model, fit_output_cap, model_limits,
};
pub use embedding::{EmbedQueueFull, EmbeddingPriority, EmbeddingProvider, OpenAIEmbedder};
pub use fallback::{FallbackEvent, FallbackProvider, NamedProvider};
pub use http::{HttpProvider, build_http_client};
pub use vertex::ServiceAccount;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    OpenAi,
    OpenAiResponses,
    Anthropic,
    Gemini,
    VertexGemini,
    VertexAnthropic,
    Oasp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Effort {
    #[serde(alias = "none")]
    Off,
    Low,
    Medium,
    High,
    #[serde(alias = "xhigh")]
    Max,
}

/// Scheduling workload class hint for native OASP engines (`oasp.sched.v1`).
/// Providers without native scheduling ignore this field.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkloadClass {
    Interactive,
    Control,
    #[default]
    Agent,
    Batch,
    Background,
}

/// Correlated work-group completion policy (`oasp.group.v1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkGroupPolicy {
    All,
    Race,
    Quorum(usize),
}

/// Parameters for creating a correlated server-side work group (`group.create`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkGroupSpec {
    pub policy: WorkGroupPolicy,
    pub expected_members: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_ctx_id: Option<String>,
    pub straggler_boost: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrency: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_ms: Option<u64>,
    #[serde(default)]
    pub cancel_on_fail: bool,
}

impl WorkGroupSpec {
    pub fn all(expected_members: usize, straggler_boost: bool) -> Self {
        Self {
            policy: WorkGroupPolicy::All,
            expected_members,
            shared_ctx_id: None,
            straggler_boost,
            max_concurrency: None,
            deadline_ms: None,
            cancel_on_fail: false,
        }
    }
}

/// Normalized engine-load telemetry reported by `engine/state.get`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EngineLoadSnapshot {
    pub active_slots: u64,
    pub max_slots: u64,
    pub waiting_count: u64,
    pub prefill_queue_tokens: u64,
    pub l1_occupancy_pct: Option<f64>,
    pub overload: bool,
}

/// Provider-agnostic summary of a materialized semantic KV anchor (`oasp.semantic.v1`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnchorInfo {
    pub boundary_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ctx_id: Option<String>,
    pub token_pos: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    pub has_state: bool,
}

/// Semantic role of a message boundary for KV-cache tiering and recurrent/SWA
/// state checkpointing (`oasp.semantic.v1`). Providers without semantic support
/// ignore these hints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SemanticBoundaryKindHint {
    /// Fixed system prompt, tool schemas, or read-only repository / codebase context
    /// (`tier = "l2"`, `keep_state = true`).
    ImmutablePrefix,
    /// Multi-turn user checkpoint, planning milestone, or subagent fork point
    /// (`tier = "l1.5"`, `keep_state = true`, stays in Host RAM without SSD churn).
    BranchPoint,
    /// Normal tool-call / tool-result turn boundary (`keep_state = true`).
    ToolTurn,
    /// Transient / failed command output, verbose test dump, or scratch retry
    /// (`tier = "none"`, `keep_state = false`, skipped on L2/L3 spill).
    Ephemeral,
}

/// Message-level semantic boundary hint attached to [`Options::semantic_boundaries`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemanticBoundaryHint {
    pub boundary_id: String,
    /// `None` targets the system prompt + tool schema prefix; `Some(i)` targets
    /// the inclusive end of `Request::messages[i]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_index: Option<usize>,
    pub kind: SemanticBoundaryKindHint,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_state: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin_ttl_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Options {
    /// Positive values are sent unchanged. Zero selects the model default.
    pub max_output_tokens: u32,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub top_k: Option<u32>,
    pub effort: Option<Effort>,
    /// Mark one-shot throwaway requests (such as compaction summaries) so
    /// semantic-KV providers skip L2 RAM / L3 SSD spillover.
    #[serde(default)]
    pub ephemeral: bool,
    /// Optional scheduling class hint (`interactive`, `agent`, `batch`, `background`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload_class: Option<WorkloadClass>,
    /// Optional message-level semantic KV-cache boundaries populated by the harness.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub semantic_boundaries: Vec<SemanticBoundaryHint>,
}

impl Options {
    /// A missing limit delegates to the provider for uncataloged models.
    pub(crate) fn output_budget(&self, model: &str) -> Option<u32> {
        match self.max_output_tokens {
            0 => model_limits(model).map(ModelLimits::default_max_output_tokens),
            n => Some(n),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    User,
    Assistant,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Message {
    pub role: Role,
    pub blocks: Vec<Block>,
}

impl Message {
    pub fn text(role: Role, text: impl Into<String>) -> Self {
        Self {
            role,
            blocks: vec![Block::Text { text: text.into() }],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Block {
    Text {
        text: String,
    },
    Image {
        media_type: String,
        data: String,
    },
    Reasoning {
        text: String,
        signature: Option<String>,
    },
    /// One Responses output item. Only the originating provider can replay it.
    /// Each provider owns its model allocation, shared by its stream clones.
    ResponsesReasoning {
        #[serde(skip)]
        route: Option<Arc<str>>,
        id: Option<String>,
        summary: Vec<String>,
        content: Vec<String>,
        encrypted_content: Option<String>,
    },
    RedactedReasoning {
        data: String,
    },
    ToolCall(ToolCall),
    ToolResult {
        id: String,
        name: String,
        content: Vec<Block>,
        is_error: bool,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
    #[serde(default)]
    pub signature: Option<String>,
    #[serde(default)]
    pub invalid_arguments: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Debug, Clone)]
pub struct Request {
    pub system: String,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSpec>,
    pub options: Options,
    /// A context from [`SessionControl::create_context`] that this request
    /// continues. A provider that keeps none ignores it.
    pub context_id: Option<String>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// Fresh input tokens, excluding cache hits.
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
}

impl AddAssign for Usage {
    fn add_assign(&mut self, rhs: Self) {
        self.input_tokens = self.input_tokens.saturating_add(rhs.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(rhs.output_tokens);
        self.cache_read_tokens = self.cache_read_tokens.saturating_add(rhs.cache_read_tokens);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    Refused,
}

#[derive(Debug)]
pub enum Event {
    TextDelta(String),
    ReasoningDelta(String),
    ToolCall(ToolCall),
    /// Cumulative usage reported so far for this attempt.
    Usage(Usage),
    /// Restart the model draft after a transport failure.
    Reset,
    /// What the provider measured about this attempt, as it reports it.
    /// `request_bytes` is the size of the request the reply answers: the JSON
    /// body over HTTP, the params of `task.submit` over OASP. Over HTTP there
    /// is one for every attempt the server accepted, so a reply whose stream
    /// broke and was asked for again has several: the last is the request
    /// that was answered, their sum what was sent. Over OASP only the task
    /// that completed reports.
    Telemetry(Value),
    /// Complete assistant blocks in provider order for use in the next request.
    Done {
        reason: StopReason,
        blocks: Vec<Block>,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("provider returned HTTP {status}: {message}")]
    Http { status: u16, message: String },
    #[error("provider stream interrupted: {0}")]
    Interrupted(String),
    /// An accepted draft went idle after producing output. Leave recovery
    /// to the caller so the transport does not silently replay that draft.
    #[error("the model stream timed out after partial output")]
    StreamIdle,
    /// An accepted draft broke mid-stream after producing output. Leave
    /// parameter-degrading recovery to the caller rather than silently
    /// replaying identical parameters on the transport layer.
    #[error("the model stream was interrupted after partial output: {0}")]
    StreamAborted(String),
    #[error("provider protocol error: {0}")]
    Protocol(String),
}

impl Error {
    pub fn rejects_images(&self) -> bool {
        let message = match self {
            Self::Http {
                status: 400 | 413 | 422,
                message,
            }
            | Self::Protocol(message) => message,
            _ => return false,
        };
        let message = message.to_ascii_lowercase();
        message.contains("multimodal")
            || message.contains("vision")
            || (message.contains("image")
                && [
                    "at most",
                    "too many",
                    "unsupported",
                    "limit",
                    "not support",
                    "invalid",
                    "too large",
                ]
                .iter()
                .any(|term| message.contains(term)))
    }

    /// True when an error message unambiguously signals prompt/context-window overflow
    /// (OpenAI/vLLM/Ascend `context_length_exceeded`, DeepSeek `payload_too_large`,
    /// Anthropic `prompt is too long`, OASP `-32015`/`-32022`).
    pub fn is_context_overflow_message(message: &str) -> bool {
        let lower = message.to_ascii_lowercase();
        [
            "context_length_exceeded",
            "context_length",
            "context window",
            "context length",
            "maximum context",
            "exceeds max_model_len",
            "exceeds maximum context",
            "prompt is too long",
            "input is too long",
            "payload_too_large",
            "request entity too large",
            "length limit exceeded",
        ]
        .iter()
        .any(|term| lower.contains(term))
    }

    /// True when the provider or an upstream proxy returned HTTP 413 Payload Too Large.
    pub fn is_payload_too_large(&self) -> bool {
        matches!(self, Self::Http { status: 413, .. })
    }

    pub fn context_overflow(&self) -> bool {
        if self.is_payload_too_large() {
            return true;
        }
        let message = match self {
            Self::Http {
                status: 400 | 422,
                message,
            }
            | Self::Protocol(message) => message,
            _ => return false,
        };
        Self::is_context_overflow_message(message)
    }

    /// True when the error is transient (408/429/499/5xx/529 or interrupted/network failure)
    /// and eligible for same-provider retry. 499 is what a relay answers when the
    /// connection behind it was closed before a reply.
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::Interrupted(_)
                | Self::Http {
                    status: 408 | 429 | 499..=599,
                    ..
                }
        )
    }

    /// True when [`FallbackProvider`] should fail over to a backup route.
    ///
    /// Includes all transient/retryable errors plus route-specific auth, billing, quota,
    /// and missing-model errors (`401`/`402`/`403`/`404` or quota exhaustion messages)
    /// that a different provider route can still satisfy.
    pub fn should_failover(&self) -> bool {
        if self.is_retryable() {
            return true;
        }
        match self {
            Self::Http {
                status: 401..=404, ..
            } => true,
            Self::Http { message, .. } => {
                let lower = message.to_ascii_lowercase();
                [
                    "insufficient_quota",
                    "quota exceeded",
                    "credit balance is too low",
                    "billing hard limit",
                    "out of credits",
                ]
                .iter()
                .any(|needle| lower.contains(needle))
            }
            _ => false,
        }
    }
}

pub trait LlmProvider: Send + Sync {
    fn stream(&self, request: Request) -> BoxStream<'static, Result<Event, Error>>;

    /// Limits of the model selected for the next request. A provider that
    /// does not own the model selection leaves it to its caller.
    fn model_limits(&self) -> BoxFuture<'_, Option<ModelLimits>> {
        Box::pin(async { None })
    }

    /// Initial budget for an unset request on this route, before any failover ceiling.
    fn default_max_output_tokens(&self) -> Option<u32> {
        None
    }

    /// Control over contexts the provider keeps on its side between
    /// requests. A provider that keeps none has none.
    fn control(&self) -> Option<&dyn SessionControl> {
        None
    }
}

/// Serializable handle to a provider's server-side context, for resuming across
/// process boundaries on the same engine epoch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextSnapshot {
    pub server_ctx_id: String,
    pub engine_epoch_id: String,
    pub known_messages: usize,
    /// Lowercase hex SHA-256 digest of the `(system, tools)` prefix resident on
    /// the server when this snapshot was captured.
    #[serde(default)]
    pub system_tools_sha256: String,
}

/// Compute a deterministic lowercase hex SHA-256 digest of `(system, tools)` so
/// cross-process context resumption never reuses a server KV prefix whose
/// instructions or tool declarations have drifted.
pub fn system_tools_digest(system: &str, tools: &[ToolSpec]) -> String {
    use sha2::{Digest, Sha256};

    fn hash_len_str(hasher: &mut Sha256, s: &str) {
        hasher.update((s.len() as u64).to_le_bytes());
        hasher.update(s.as_bytes());
    }

    fn hash_json(hasher: &mut Sha256, value: &Value) {
        match value {
            Value::Null => hasher.update(b"n"),
            Value::Bool(b) => hasher.update([b'b', u8::from(*b)]),
            Value::Number(num) => {
                hasher.update(b"d");
                hash_len_str(hasher, &num.to_string());
            }
            Value::String(s) => {
                hasher.update(b"s");
                hash_len_str(hasher, s);
            }
            Value::Array(items) => {
                hasher.update(b"a");
                hasher.update((items.len() as u64).to_le_bytes());
                for item in items {
                    hash_json(hasher, item);
                }
            }
            Value::Object(map) => {
                hasher.update(b"o");
                hasher.update((map.len() as u64).to_le_bytes());
                let mut entries: Vec<(&String, &Value)> = map.iter().collect();
                entries.sort_by_key(|(a, _)| *a);
                for (k, v) in entries {
                    hash_len_str(hasher, k);
                    hash_json(hasher, v);
                }
            }
        }
    }

    let mut hasher = Sha256::new();
    hasher.update(b"octos-system-tools-v1\0");
    hash_len_str(&mut hasher, system);
    hasher.update((tools.len() as u64).to_le_bytes());
    for tool in tools {
        hash_len_str(&mut hasher, &tool.name);
        hash_len_str(&mut hasher, &tool.description);
        hash_json(&mut hasher, &tool.parameters);
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Contexts a provider keeps between requests, for a caller that knows when
/// a session begins and ends. A context is named in [`Request::context_id`].
/// Nothing a caller does may depend on these succeeding: a request with a
/// context the provider no longer has is answered all the same.
pub trait SessionControl: Send + Sync {
    /// A new context, or one that continues from where `parent` is.
    fn create_context<'a>(
        &'a self,
        parent: Option<&'a str>,
    ) -> BoxFuture<'a, Result<String, Error>>;

    /// Create a new context seeded from a server-side system-only root context
    /// (`instructions` + `tools`, zero conversation messages), reusing a cached
    /// root when the same `(system, tools)` was already warmed on this provider.
    /// Returns `Ok(None)` when the provider does not support system-root warmup.
    fn create_context_with_system_root<'a>(
        &'a self,
        _system: &'a str,
        _tools: &'a [ToolSpec],
    ) -> BoxFuture<'a, Result<Option<String>, Error>> {
        Box::pin(async { Ok(None) })
    }

    /// The context is no longer needed.
    fn drop_context<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), Error>>;

    /// Keep the context ready for this long although nothing uses it.
    fn pin_context<'a>(&'a self, id: &'a str, ttl: Duration) -> BoxFuture<'a, Result<(), Error>>;

    /// Release an explicit pin on `id` so the engine may tier or evict its KV blocks.
    fn unpin_context<'a>(&'a self, _id: &'a str) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async { Ok(()) })
    }

    /// The context will be used again once the tools of the last reply
    /// have run, in about `eta`.
    fn hint_tool_wait<'a>(&'a self, id: &'a str, eta: Duration)
    -> BoxFuture<'a, Result<(), Error>>;

    /// Proactively promote a context (or its latest semantic anchor) from L2/L3
    /// back into L1 device memory so the next turn resumes with minimal TTFT.
    fn prefetch_context<'a>(&'a self, _id: &'a str) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async { Ok(()) })
    }

    /// Fork a new logical context directly from a registered semantic anchor
    /// (`boundary_id`) so peers and subagents can share KV state without recompute.
    fn fork_from_anchor<'a>(
        &'a self,
        _boundary_id: &'a str,
        _system: String,
        _tools: Vec<ToolSpec>,
        _sent: Vec<Message>,
    ) -> BoxFuture<'a, Result<Option<String>, Error>> {
        Box::pin(async { Ok(None) })
    }

    /// List registered semantic anchors on the engine, optionally scoped to `id`.
    fn list_anchors<'a>(
        &'a self,
        _id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Vec<AnchorInfo>, Error>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    /// Proactively promote a specific semantic anchor (`boundary_id`) to L1 HBM.
    fn prefetch_anchor<'a>(&'a self, _boundary_id: &'a str) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async { Ok(()) })
    }

    /// Drop (and optionally unpin) a semantic anchor by `boundary_id`.
    fn drop_anchor<'a>(
        &'a self,
        _boundary_id: &'a str,
        _unpin: bool,
    ) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async { Ok(()) })
    }

    /// Return the latest materialized semantic anchors cached locally for `id`.
    fn context_anchors(&self, _id: &str) -> Vec<AnchorInfo> {
        Vec::new()
    }

    /// Query live engine queue depth, slot occupancy, and KV pressure (`engine/state.get`).
    fn engine_load(&self) -> BoxFuture<'_, Result<Option<EngineLoadSnapshot>, Error>> {
        Box::pin(async { Ok(None) })
    }

    /// Whether this provider negotiated `oasp.semantic.v1` semantic KV boundaries.
    fn supports_semantic_v1(&self) -> bool {
        false
    }

    /// Snapshot the server-side continuation state of `id`, if available.
    fn snapshot_context(&self, _id: &str) -> Option<ContextSnapshot> {
        None
    }

    /// Seed `id` with a persisted server-side context snapshot and the matching
    /// `(system, tools, sent)` prefix already resident on the server.
    fn seed_context(
        &self,
        _id: &str,
        _snapshot: ContextSnapshot,
        _system: String,
        _tools: Vec<ToolSpec>,
        _sent: Vec<Message>,
    ) {
    }

    /// Create a correlated server-side work group (`policy: all`) for a fan-out
    /// workflow so the inference engine can co-schedule members and apply
    /// `straggler_boost` to tail tasks. Returns `Ok(None)` when unsupported.
    fn create_work_group<'a>(
        &'a self,
        expected_members: usize,
        straggler_boost: bool,
    ) -> BoxFuture<'a, Result<Option<String>, Error>> {
        self.create_work_group_with_spec(WorkGroupSpec::all(expected_members, straggler_boost))
    }

    /// Create a correlated server-side work group supporting `all`, `race`, or `quorum(k)`.
    fn create_work_group_with_spec<'a>(
        &'a self,
        _spec: WorkGroupSpec,
    ) -> BoxFuture<'a, Result<Option<String>, Error>> {
        Box::pin(async { Ok(None) })
    }

    /// Associate a logical context `id` with a previously created `group_id` so
    /// subsequent requests on that context carry the group tag.
    fn bind_context_group(&self, _id: &str, _group_id: &str) {}

    /// Seal a previously created work group so no further members can join.
    fn seal_work_group<'a>(&'a self, _group_id: &'a str) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async { Ok(()) })
    }

    /// Cancel all active tasks in a work group.
    fn cancel_work_group<'a>(
        &'a self,
        _group_id: &'a str,
        _reason: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async { Ok(()) })
    }

    /// Query the current status of a server-side work group.
    fn work_group_status<'a>(
        &'a self,
        _group_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<Value>, Error>> {
        Box::pin(async { Ok(None) })
    }

    /// Reprioritize an in-flight task (`task.reprioritize`).
    fn reprioritize_task<'a>(
        &'a self,
        _task_id: &'a str,
        _class: Option<WorkloadClass>,
        _priority: Option<u8>,
    ) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async { Ok(()) })
    }
}

pub(crate) fn redact_secrets(endpoint: &url::Url, api_key: Option<&str>, message: &str) -> String {
    let mut out = message.to_owned();
    if let Some(key) = api_key {
        if !key.is_empty() {
            out = out.replace(key, "[redacted]");
        }
        let trimmed = key.trim();
        if !trimmed.is_empty() && trimmed != key {
            out = out.replace(trimmed, "[redacted]");
        }
    }
    let user = endpoint.username();
    if let Some(password) = endpoint.password().filter(|p| !p.is_empty()) {
        if !user.is_empty() {
            out = out.replace(&format!("{user}:{password}@"), "[redacted]@");
        }
        out = out.replace(password, "[redacted]");
    }
    if !user.is_empty() {
        out = out.replace(&format!("{user}@"), "[redacted]@");
    }
    if let Some(query) = endpoint.query().filter(|q| !q.is_empty()) {
        out = out.replace(&format!("?{query}"), "?[redacted]");
        if query != "alt=sse" {
            out = out.replace(query, "[redacted]");
        }
        for part in query.split('&') {
            if let Some((raw_k, raw_v)) = part.split_once('=')
                && !raw_v.is_empty()
                && !(raw_k == "alt" && raw_v == "sse")
            {
                out = out.replace(part, &format!("{raw_k}=[redacted]"));
            }
        }
        for (k, v) in endpoint.query_pairs() {
            if !v.is_empty() && !(k == "alt" && v == "sse") {
                out = out.replace(&format!("{k}={v}"), &format!("{k}=[redacted]"));
            }
        }
    }
    out
}

pub(crate) fn redact_error(endpoint: &url::Url, api_key: Option<&str>, error: Error) -> Error {
    match error {
        Error::Http { status, message } => Error::Http {
            status,
            message: redact_secrets(endpoint, api_key, &message),
        },
        Error::Interrupted(message) => {
            Error::Interrupted(redact_secrets(endpoint, api_key, &message))
        }
        Error::StreamIdle => Error::StreamIdle,
        Error::StreamAborted(message) => {
            Error::StreamAborted(redact_secrets(endpoint, api_key, &message))
        }
        Error::Protocol(message) => Error::Protocol(redact_secrets(endpoint, api_key, &message)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_drafts_are_not_replayed_by_the_transport() {
        assert!(!Error::StreamIdle.is_retryable());
        assert!(!Error::StreamIdle.should_failover());
        assert!(!Error::StreamAborted("reset".into()).is_retryable());
        assert!(!Error::StreamAborted("reset".into()).should_failover());
        assert!(Error::Interrupted("connection closed".into()).is_retryable());
    }

    #[test]
    fn bare_http_413_is_payload_too_large_and_context_overflow() {
        for body in [
            "",
            "Content Too Large",
            "<html><head><title>413</title></head><body><h1>413</h1></body></html>",
            "Request body exceeds proxy limit",
        ] {
            let err = Error::Http {
                status: 413,
                message: body.into(),
            };
            assert!(err.is_payload_too_large(), "body={body:?}");
            assert!(err.context_overflow(), "body={body:?}");
        }

        let bad_request = Error::Http {
            status: 400,
            message: "invalid parameter".into(),
        };
        assert!(!bad_request.is_payload_too_large());
        assert!(!bad_request.context_overflow());

        let server_err = Error::Http {
            status: 500,
            message: "context_length_exceeded".into(),
        };
        assert!(!server_err.is_payload_too_large());
        assert!(!server_err.context_overflow());
    }
}

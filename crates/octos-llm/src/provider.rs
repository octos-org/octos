//! LLM provider trait.

use async_trait::async_trait;
use eyre::Result;
use octos_core::Message;

use crate::config::ChatConfig;
use crate::context;
use crate::types::{ChatResponse, ChatStream, ProviderMetadata, StreamEvent, ToolSpec};

/// Trait for LLM providers.
///
/// This is intentionally minimal to reduce abstraction overhead.
/// Each provider implements the specifics of its API.

#[async_trait]
pub trait LlmProvider: Send + Sync {
    /// Send a chat completion request.
    async fn chat(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        config: &ChatConfig,
    ) -> Result<ChatResponse>;

    /// Stream a chat completion response.
    /// Default: falls back to non-streaming chat() and emits events.
    async fn chat_stream(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        config: &ChatConfig,
    ) -> Result<ChatStream> {
        let response = self.chat(messages, tools, config).await?;
        let mut events: Vec<StreamEvent> = Vec::new();
        if let Some(text) = response.content.clone() {
            events.push(StreamEvent::TextDelta(text));
        }
        for (i, tc) in response.tool_calls.iter().enumerate() {
            events.push(StreamEvent::ToolCallDelta {
                index: i,
                id: Some(tc.id.clone()),
                name: Some(tc.name.clone()),
                arguments_delta: tc.arguments.to_string(),
            });
        }
        events.push(StreamEvent::Usage(response.usage));
        events.push(StreamEvent::Done(response.stop_reason));
        Ok(Box::pin(futures::stream::iter(events)))
    }

    /// Live `(context_window, max_output)` limits discovered from the serving
    /// endpoint's `/models` metadata route, when available.
    ///
    /// Takes precedence over static `model_catalog.json` entries so vendor
    /// capacity updates and stricter per-route caps take effect automatically.
    fn probed_model_limits(&self) -> (Option<u32>, Option<u32>) {
        (None, None)
    }

    /// Effective `(context_window, max_output)` for wire requests, preferring live
    /// endpoint metadata learned from `/models` and falling back to the static
    /// catalog field-by-field. Returns `None` when neither source advertises an
    /// output limit (so optional wire limits stay omitted).
    fn resolved_output_limits(&self) -> Option<(u32, u32)> {
        let (probed_window, probed_output) = self.probed_model_limits();
        let catalog = context::native_output_limits(self.provider_name(), self.model_id());
        let output = probed_output.or_else(|| catalog.map(|(_, output)| output))?;
        let window = probed_window
            .or_else(|| catalog.map(|(window, _)| window))
            .unwrap_or(0);
        Some((window, output))
    }

    /// Get the context window size in tokens for this model.
    fn context_window(&self) -> u32 {
        if let Some(window) = self.probed_model_limits().0 {
            return window;
        }
        context::context_window_tokens(self.model_id())
    }

    /// Complete any asynchronous initialization that feeds the SYNC
    /// accessors (notably [`Self::context_window`] and [`Self::max_output_tokens`]).
    /// Default: no-op.
    ///
    /// The agent loop and the prompt-context bridges await this before
    /// their first window-dependent decision of a turn, so providers that
    /// learn their true limits asynchronously — local context probes and
    /// `/models` metadata discovery — resolve BEFORE compaction or sizing
    /// reads the limits, not after the first chat. Implementations must
    /// return immediately once resolved and be bounded (a few seconds at most)
    /// when not. Wrappers delegate.
    async fn ensure_ready(&self) {}

    /// Get the maximum output tokens this model supports per call.
    fn max_output_tokens(&self) -> u32 {
        self.resolved_output_limits().map_or_else(
            || context::max_output_tokens(self.model_id()),
            |(_, output)| output,
        )
    }

    /// Resolve at the leaf so fallback requests use the model that actually serves them.
    /// Leave an unknown optional wire limit to the endpoint. Explicit budgets for
    /// short tasks remain meaningful even for an unlisted model.
    fn request_output_tokens(
        &self,
        config: &ChatConfig,
        messages: &[Message],
        tools: &[ToolSpec],
    ) -> Option<u32> {
        let Some((window, native)) = self.resolved_output_limits() else {
            return config.max_tokens;
        };
        let limit = config.max_tokens.unwrap_or(native).min(native);
        Some(context::fit_output(
            limit,
            window,
            self.estimate_request_tokens(messages, tools),
        ))
    }

    /// Whether a user message's images are sent to the model as images.
    ///
    /// `false` only where this provider is KNOWN to replace them with a text
    /// note instead (an OpenAI-compatible model configured `lacks_vision`).
    /// `true` is not a promise that the model sees them: an endpoint that
    /// rejects image input is still discovered at request time, and that
    /// request is retried once without the images. Code that must say
    /// truthfully what a request carries asks this first. Wrappers delegate;
    /// a provider with several lanes answers for all of them.
    fn accepts_image_input(&self) -> bool {
        true
    }

    /// #2143 part 3: estimate the token size of the REQUEST this provider would
    /// build from `messages` + `tools`, INCLUDING provider-specific
    /// serialization overhead (a separate system block, per-message
    /// content-block framing, cache-control metadata) that the flat estimator
    /// omits. The route-fit guard calls this instead of summing messages/tools
    /// itself, so the ~12.5% safety margin no longer has to stand in for that
    /// overhead. The default is the provider-agnostic base estimate; concrete
    /// providers override to tighten it, and WRAPPERS DELEGATE to their inner
    /// provider so the override survives the RetryProvider / context-override /
    /// local-probe stack the router dispatches through.
    fn estimate_request_tokens(
        &self,
        messages: &[Message],
        tools: &[crate::types::ToolSpec],
    ) -> u32 {
        context::estimate_request_tokens_base(messages, tools)
    }

    /// Get the model identifier.
    fn model_id(&self) -> &str;

    /// Get the provider name (e.g., "anthropic", "openai").
    fn provider_name(&self) -> &str;

    /// Get structured metadata for the active provider instance.
    fn provider_metadata(&self) -> ProviderMetadata {
        ProviderMetadata::new(self.provider_name(), self.model_id(), None)
    }

    /// Get structured metadata for a concrete provider slot, when the caller
    /// knows which slot produced the response.
    ///
    /// `provider_index` is a FLAT index over the leaf lanes of the whole
    /// composition tree (see [`LlmProvider::provider_lane_count`]): a
    /// composite maps it onto its own slot by the slots' lane counts and
    /// forwards the remainder, so a chain inside a fallback (or the reverse)
    /// still resolves the lane that served the response.
    fn provider_metadata_for_index(&self, _provider_index: Option<usize>) -> ProviderMetadata {
        self.provider_metadata()
    }

    /// Number of concrete serving lanes reachable through this provider: 1
    /// for an adapter, the sum over its slots for a composite, the inner
    /// count for a wrapper. Together with `provider_metadata_for_index` it
    /// makes `ChatResponse.provider_index` (and the `StreamEvent::ProviderIndex`
    /// prefix) a flat index over the leaf lanes of the whole composition.
    fn provider_lane_count(&self) -> usize {
        1
    }

    /// Whether this runtime consumes semantic checkpoint hints from
    /// `ChatConfig.prompt_cache_context`. Hosted providers and ordinary
    /// OpenAI-compatible servers leave this false; experimental local/hybrid
    /// engines opt in explicitly. Transparent wrappers delegate to their
    /// concrete provider. A failover/hedging composite returns true when any
    /// reachable lane can consume the hints; unsupported concrete lanes still
    /// ignore this provider-neutral configuration rather than serializing it.
    fn supports_semantic_checkpoint_hints(&self) -> bool {
        false
    }

    /// Export provider QoS metrics as JSON (for adaptive routers).
    /// Returns `None` for simple providers; overridden by `AdaptiveRouter`.
    fn export_metrics(&self) -> Option<serde_json::Value> {
        None
    }

    /// Report a late failure (e.g. empty response detected after stream consumption).
    /// The adaptive router uses this to update failure metrics so subsequent calls
    /// may failover to a different provider.
    fn report_late_failure(&self) {}

    /// Report streaming throughput metrics after a stream is fully consumed.
    /// Used by the adaptive router to update throughput scoring.
    fn report_stream_metrics(&self, _output_tokens: u32, _stream_duration_us: u64) {}

    /// Best-effort hint that the current conversation's KV prefix is about to
    /// be resumed (e.g. after a tool batch finishes). No-op on stateless APIs.
    fn hint_context_prefetch(&self) {}

    /// Release any server-side KV continuation anchors tracked by this provider
    /// (e.g. after compaction replaces the prefix or when a session closes).
    fn drop_context_anchors(&self) {}

    /// Optional OASP session handle for stateful context-tree (`ctx.*`),
    /// task reprioritization, and correlated group operations.
    #[cfg(feature = "oasp")]
    fn oasp_session(&self) -> Option<crate::oasp::OaspSessionHandle> {
        None
    }

    /// Wire protocol this provider speaks, rendered into lane-attributed
    /// transport errors and failover summaries (`api_style=…`). `None` for
    /// opaque third-party implementations; transparent wrappers delegate to
    /// their inner provider and composites report their current lane.
    fn api_style(&self) -> Option<ApiStyle> {
        None
    }
}

/// Wire protocol an adapter speaks. Rendered as `api_style=<name>` so a
/// failing lane is attributed to its configured provider label and protocol
/// instead of a hardcoded vendor name (a `zai-coding` lane speaks
/// `anthropic_messages` but is not "Anthropic").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApiStyle {
    AnthropicMessages,
    OpenAiChatCompletions,
    OpenAiResponses,
    GeminiGenerateContent,
    OpenRouterChatCompletions,
    Oasp,
}

impl ApiStyle {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AnthropicMessages => "anthropic_messages",
            Self::OpenAiChatCompletions => "openai_chat_completions",
            Self::OpenAiResponses => "openai_responses",
            Self::GeminiGenerateContent => "gemini_generate_content",
            Self::OpenRouterChatCompletions => "openrouter_chat_completions",
            Self::Oasp => "oasp",
        }
    }
}

impl std::fmt::Display for ApiStyle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// `provider/model (api_style=…)` — the lane identity used by transport
/// errors and failover summaries; `provider/model` when the style is unknown.
pub fn lane_label(provider: &str, model: &str, api_style: Option<ApiStyle>) -> String {
    match api_style {
        Some(style) => format!("{provider}/{model} (api_style={style})"),
        None => format!("{provider}/{model}"),
    }
}

/// Context for a request that never produced an HTTP response:
/// `failed to send [streaming] request to <lane_label>`. Every adapter uses
/// this so the message names the concrete lane the user configured.
pub fn transport_error_message(
    streaming: bool,
    provider: &str,
    model: &str,
    api_style: ApiStyle,
) -> String {
    let request = if streaming {
        "streaming request"
    } else {
        "request"
    };
    format!(
        "failed to send {request} to {}",
        lane_label(provider, model, Some(api_style))
    )
}

/// Android child processes can fail before receiving any HTTP response. Keep
/// diagnostics useful without logging an endpoint, credential, request or raw
/// error chain. The original error still propagates unchanged to the caller.
pub(crate) fn log_android_transport_failure(error: &reqwest::Error, streaming: bool) {
    #[cfg(any(target_os = "android", test))]
    {
        let diagnostic = transport_diagnostic(error);
        tracing::warn!(
            target: "octos::llm::transport",
            streaming,
            timeout = diagnostic.timeout,
            connect = diagnostic.connect,
            io_kind = ?diagnostic.io_kind,
            raw_os_error = ?diagnostic.raw_os_error,
            "HTTP transport failed"
        );
    }
    #[cfg(not(any(target_os = "android", test)))]
    let _ = (error, streaming);
}

#[cfg(any(target_os = "android", test))]
struct TransportDiagnostic {
    timeout: bool,
    connect: bool,
    io_kind: Option<std::io::ErrorKind>,
    raw_os_error: Option<i32>,
}

#[cfg(any(target_os = "android", test))]
fn transport_diagnostic(error: &reqwest::Error) -> TransportDiagnostic {
    use std::error::Error;

    let mut diagnostic = TransportDiagnostic {
        timeout: error.is_timeout(),
        connect: error.is_connect(),
        io_kind: None,
        raw_os_error: None,
    };
    let mut cause = error.source();
    while let Some(current) = cause {
        if let Some(io) = current.downcast_ref::<std::io::Error>() {
            diagnostic.io_kind = Some(io.kind());
            diagnostic.raw_os_error = io.raw_os_error();
            break;
        }
        cause = current.source();
    }
    diagnostic
}

/// Operational stages an adapter can fail at once the request left the
/// builder; rendered by [`operational_error_message`] with the same lane
/// label as transport errors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OperationalStage {
    SerializeRequest,
    BuildRequestBody,
    ReadResponseBody,
    ParseResponse,
    NoChoices,
    NoCandidates,
}

/// Uniform wording for adapter-side operational failures, naming the
/// concrete lane instead of a vendor, e.g.
/// `failed to parse response from zai-coding/glm-5.3 (api_style=anthropic_messages)`.
/// Official endpoints keep their vendor default label (`openai`, `anthropic`,
/// `gemini`, `openrouter`), so the vendor word appears exactly when the lane
/// really is that vendor.
pub fn operational_error_message(
    stage: OperationalStage,
    provider: &str,
    model: &str,
    api_style: ApiStyle,
) -> String {
    let lane = lane_label(provider, model, Some(api_style));
    match stage {
        OperationalStage::SerializeRequest => format!("failed to serialize request for {lane}"),
        OperationalStage::BuildRequestBody => format!("failed to build request body for {lane}"),
        OperationalStage::ReadResponseBody => format!("failed to read response body from {lane}"),
        OperationalStage::ParseResponse => format!("failed to parse response from {lane}"),
        OperationalStage::NoChoices => format!("no choices in response from {lane}"),
        OperationalStage::NoCandidates => format!("no candidates in response from {lane}"),
    }
}

/// One lane's failure captured by a composite provider before it moves on
/// (or gives up), so the final error names every lane that failed.
#[derive(Clone, Debug)]
pub struct LaneFailure {
    pub lane: String,
    pub error: String,
}

impl LaneFailure {
    /// Capture `error` as raised by `provider`, with the full cause chain
    /// (`{error:#}`) so the summary stays self-sufficient when only the
    /// top-level `Display` reaches the client.
    pub fn capture(provider: &dyn LlmProvider, error: &eyre::Report) -> Self {
        Self {
            lane: lane_label(
                provider.provider_name(),
                provider.model_id(),
                provider.api_style(),
            ),
            error: format!("{error:#}"),
        }
    }
}

/// Every eligible lane was tried.
pub(crate) const LANES_EXHAUSTED: &str = "all lanes failed";
/// The call policy forbade failover after the first failure.
pub(crate) const LANE_FAILED_FAIL_FAST: &str = "lane failed (fail-fast policy, no failover)";
/// The failure kind is not failover-worthy (`RetryProvider::should_failover`).
pub(crate) const LANE_FAILED_NOT_FAILOVER_WORTHY: &str =
    "lane failed (not failover-worthy, no failover)";

/// `<outcome>: <lane>: <error>; <lane>: <error>` — self-sufficient on its own.
pub fn lane_failure_summary(outcome: &str, failures: &[LaneFailure]) -> String {
    let rendered = failures
        .iter()
        .map(|failure| format!("{}: {}", failure.lane, failure.error))
        .collect::<Vec<_>>()
        .join("; ");
    format!("{outcome}: {rendered}")
}

/// Wrap `carrier` — the lane error whose typed cause chain must stay
/// classifiable (`RetryProvider::should_failover` / `is_retryable_error`
/// walk `chain()`) — with a summary naming every failed lane as the
/// top-level message: `{err}` shows the summary, `{err:#}` appends the
/// carrier's own chain.
pub fn attribute_lane_failures(
    carrier: eyre::Report,
    outcome: &str,
    failures: &[LaneFailure],
) -> eyre::Report {
    carrier.wrap_err(lane_failure_summary(outcome, failures))
}

pub(crate) fn endpoint_label_from_base_url(url: &str) -> Option<String> {
    let host = url
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .split('/')
        .next()?
        .trim();
    if host.is_empty() {
        return None;
    }
    Some(host.trim_start_matches("www.").to_string())
}

/// Truncate an API error body to avoid leaking verbose internal details.
/// Keeps the first 200 chars which typically contain the error message/code.
pub(crate) fn truncate_error_body(body: &str) -> String {
    // Truncate on a char boundary, not a raw byte index: API error bodies are
    // often non-ASCII (e.g. Chinese providers like zhipu/minimax/moonshot), and
    // slicing at byte 200 mid-codepoint would panic.
    match body.char_indices().nth(200) {
        Some((cut, _)) => format!("{}... ({} bytes total)", &body[..cut], body.len()),
        None => body.to_string(),
    }
}

/// Default LLM request timeout in seconds, applied as a reqwest **total**
/// request deadline — for **non-streaming** requests only.
///
/// Streaming responses must NOT use a total timeout: it would cap a healthy,
/// actively-streaming generation regardless of progress (a slow local model
/// writing a large output gets cut off mid-stream). Streaming clients are
/// built by [`build_streaming_http_client`] instead, which bounds connect and
/// per-read stalls but never the total generation time. The tunable
/// stream-timeout system (TTFT / inter-chunk idle / overall wall-clock cap)
/// lives in `octos-agent`'s `streaming.rs` on the response body.
pub const DEFAULT_LLM_TIMEOUT_SECS: u64 = 300;
/// Default per-read idle timeout for **streaming** clients, in seconds.
///
/// Applied via reqwest's `.read_timeout()`, which **resets after every read**.
/// It bounds the initial header-wait and any genuine stall, but a stream that
/// keeps producing tokens is never capped, no matter how long the full
/// generation runs — mirroring Pi's `timeoutMs`-as-stream-idleness model.
pub(crate) const DEFAULT_LLM_STREAM_IDLE_TIMEOUT_SECS: u64 = 300;
/// Default LLM connect timeout in seconds.
/// Reduced from 30s: if a provider can't connect in 10s, fail over sooner.
pub const DEFAULT_LLM_CONNECT_TIMEOUT_SECS: u64 = 10;
/// Default embedding request timeout in seconds.
pub const DEFAULT_EMBEDDING_TIMEOUT_SECS: u64 = 60;
/// Default embedding connect timeout in seconds.
pub const DEFAULT_EMBEDDING_CONNECT_TIMEOUT_SECS: u64 = 15;

/// Build a `reqwest::Client` with a **total** request timeout.
/// The total timeout acts as a safety net for **non-streaming** requests —
/// individual callers can override with per-request `.timeout()` for tighter
/// or looser limits.
///
/// Do NOT use this for streaming: a total timeout caps the whole response and
/// kills a healthy, actively-streaming generation once it exceeds the deadline.
/// Use [`build_streaming_http_client`] for stream requests instead.
pub fn build_http_client(timeout_secs: u64, connect_timeout_secs: u64) -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(timeout_secs))
        .connect_timeout(std::time::Duration::from_secs(connect_timeout_secs))
        .pool_idle_timeout(std::time::Duration::from_secs(90))
        .build()
        .expect("failed to build HTTP client")
}

/// Build a `reqwest::Client` for **streaming** requests.
///
/// Unlike [`build_http_client`], this sets **no total request timeout** — a
/// stream that keeps producing tokens must never be cut off, however long the
/// full generation runs. Instead it bounds stalls with `.read_timeout()`, which
/// applies per read and **resets after each successful read**, so it catches a
/// never-arriving header or a genuinely stalled stream without capping healthy
/// progress. The tunable, typed stream-timeout system (TTFT / inter-chunk idle
/// / overall wall-clock cap → `StreamError::IdleTimeout`) lives in
/// `octos-agent`'s `streaming.rs` on top of this.
pub(crate) fn build_streaming_http_client(connect_timeout_secs: u64) -> reqwest::Client {
    reqwest::Client::builder()
        .read_timeout(std::time::Duration::from_secs(
            DEFAULT_LLM_STREAM_IDLE_TIMEOUT_SECS,
        ))
        .connect_timeout(std::time::Duration::from_secs(connect_timeout_secs))
        .pool_idle_timeout(std::time::Duration::from_secs(90))
        .build()
        .expect("failed to build streaming HTTP client")
}

/// Shared test doubles for wrapper-forwarding tests. `TwoLaneStub` mimics a
/// composite whose slot 1 is a different lane (what `ProviderChain` /
/// `AdaptiveRouter` report after failover); `StubLane` is a concrete lane that
/// either always succeeds or always fails with an HTTP 500.
/// Flat-lane bookkeeping shared by the composites (`ProviderChain`,
/// `FallbackProvider`, `AdaptiveRouter`): the first flat lane index owned by
/// slot `slot`, given every slot's [`LlmProvider::provider_lane_count`].
pub(crate) fn lane_offset_for_slot(lane_counts: &[usize], slot: usize) -> usize {
    lane_counts.iter().take(slot).sum()
}

/// Inverse of [`lane_offset_for_slot`]: the `(slot, inner_index)` a flat
/// lane index belongs to, or `None` when it is out of range.
pub(crate) fn slot_for_lane_index(lane_counts: &[usize], index: usize) -> Option<(usize, usize)> {
    let mut offset = 0usize;
    for (slot, count) in lane_counts.iter().enumerate() {
        if index < offset + count {
            return Some((slot, index - offset));
        }
        offset += count;
    }
    None
}

pub(crate) fn build_http_clients(
    timeout_secs: u64,
    connect_timeout_secs: u64,
) -> (reqwest::Client, reqwest::Client) {
    (
        build_http_client(timeout_secs, connect_timeout_secs),
        build_streaming_http_client(connect_timeout_secs),
    )
}

pub(crate) fn default_http_clients() -> (reqwest::Client, reqwest::Client) {
    build_http_clients(DEFAULT_LLM_TIMEOUT_SECS, DEFAULT_LLM_CONNECT_TIMEOUT_SECS)
}

pub(crate) async fn response_http_error(
    response: reqwest::Response,
    provider: &str,
    model: &str,
    api_style: ApiStyle,
) -> eyre::Report {
    let status = response.status();
    let retry_after = crate::error::LlmError::parse_retry_after_secs(response.headers());
    let text = response.text().await.unwrap_or_default();
    let body = truncate_error_body(&text);
    crate::error::LlmError::from_status_with_label(
        status.as_u16(),
        &body,
        format!("{provider}/{model}"),
    )
    .with_retry_after(retry_after)
    .with_api_style(api_style)
    .into()
}

pub(crate) fn parse_tool_arguments(
    arguments: &str,
    truncated: bool,
    call_id: &str,
    name: &str,
    provider: &str,
    model: &str,
    api_style: ApiStyle,
) -> Result<serde_json::Value> {
    serde_json::from_str(arguments).map_err(|error| {
        let detail = format!(
            "{} malformed tool arguments: {error}",
            operational_error_message(OperationalStage::ParseResponse, provider, model, api_style)
        );
        if truncated {
            eyre::Report::new(crate::error::StreamError::TruncatedToolCall {
                tool_id: call_id.to_owned(),
                tool_name: name.to_owned(),
                error: detail,
            })
        } else {
            eyre::Report::new(crate::error::StreamError::MalformedArgs {
                tool_id: call_id.to_owned(),
                tool_name: name.to_owned(),
                error: detail,
            })
        }
    })
}

pub(crate) fn parse_sse_json_or_error(
    event: &crate::sse::SseEvent,
    label: &str,
) -> std::result::Result<serde_json::Value, StreamEvent> {
    // Detect error events from the SSE layer (network failures, etc.)
    if event.event.as_deref() == Some("error") {
        let msg = serde_json::from_str::<serde_json::Value>(&event.data)
            .ok()
            .and_then(|v| {
                v["error"]["message"]
                    .as_str()
                    .or_else(|| v["error"].as_str())
                    .map(String::from)
            })
            .unwrap_or_else(|| event.data.clone());
        return Err(StreamEvent::Error(msg));
    }
    let data: serde_json::Value = serde_json::from_str(&event.data)
        .map_err(|e| StreamEvent::Error(format!("invalid {label} SSE JSON: {e}")))?;
    // Provider-level error in JSON payload (e.g. DashScope {"error":{"message":"..."}})
    if let Some(err) = data.get("error") {
        let msg = err["message"]
            .as_str()
            .or_else(|| err.as_str())
            .unwrap_or("unknown error");
        return Err(StreamEvent::Error(msg.to_string()));
    }
    Ok(data)
}

/// Delegate sync [`LlmProvider`] methods to `$inner`. Kept sync-only so it
/// composes cleanly inside `#[async_trait]` blocks.
macro_rules! delegate_llm_method {
    ($self:ident => $inner:expr; probed_model_limits) => {
        fn probed_model_limits(&$self) -> (Option<u32>, Option<u32>) { ($inner).probed_model_limits() }
    };
    ($self:ident => $inner:expr; context_window) => {
        fn context_window(&$self) -> u32 { ($inner).context_window() }
    };
    ($self:ident => $inner:expr; max_output_tokens) => {
        fn max_output_tokens(&$self) -> u32 { ($inner).max_output_tokens() }
    };
    ($self:ident => $inner:expr; estimate_request_tokens) => {
        fn estimate_request_tokens(&$self, m: &[octos_core::Message], t: &[crate::types::ToolSpec]) -> u32 {
            ($inner).estimate_request_tokens(m, t)
        }
    };
    ($self:ident => $inner:expr; accepts_image_input) => {
        fn accepts_image_input(&$self) -> bool { ($inner).accepts_image_input() }
    };
    ($self:ident => $inner:expr; model_id) => {
        fn model_id(&$self) -> &str { ($inner).model_id() }
    };
    ($self:ident => $inner:expr; provider_name) => {
        fn provider_name(&$self) -> &str { ($inner).provider_name() }
    };
    ($self:ident => $inner:expr; provider_metadata) => {
        fn provider_metadata(&$self) -> crate::types::ProviderMetadata { ($inner).provider_metadata() }
    };
    ($self:ident => $inner:expr; provider_metadata_for_index) => {
        fn provider_metadata_for_index(&$self, i: Option<usize>) -> crate::types::ProviderMetadata {
            ($inner).provider_metadata_for_index(i)
        }
    };
    ($self:ident => $inner:expr; provider_lane_count) => {
        fn provider_lane_count(&$self) -> usize { ($inner).provider_lane_count() }
    };
    ($self:ident => $inner:expr; api_style) => {
        fn api_style(&$self) -> Option<crate::provider::ApiStyle> { ($inner).api_style() }
    };
    ($self:ident => $inner:expr; supports_semantic_checkpoint_hints) => {
        fn supports_semantic_checkpoint_hints(&$self) -> bool {
            ($inner).supports_semantic_checkpoint_hints()
        }
    };
    ($self:ident => $inner:expr; hint_context_prefetch) => {
        fn hint_context_prefetch(&$self) { ($inner).hint_context_prefetch(); }
    };
    ($self:ident => $inner:expr; drop_context_anchors) => {
        fn drop_context_anchors(&$self) { ($inner).drop_context_anchors(); }
    };
    ($self:ident => $inner:expr; oasp_session) => {
        #[cfg(feature = "oasp")]
        fn oasp_session(&$self) -> Option<crate::oasp::OaspSessionHandle> {
            ($inner).oasp_session()
        }
    };
    ($self:ident => $inner:expr; export_metrics) => {
        fn export_metrics(&$self) -> Option<serde_json::Value> { ($inner).export_metrics() }
    };
    ($self:ident => $inner:expr; report_late_failure) => {
        fn report_late_failure(&$self) { ($inner).report_late_failure(); }
    };
    ($self:ident => $inner:expr; report_stream_metrics) => {
        fn report_stream_metrics(&$self, o: u32, d: u64) { ($inner).report_stream_metrics(o, d); }
    };
}

macro_rules! delegate_llm_methods {
    ($self:ident => $inner:expr; $($m:ident),* $(,)?) => {
        $( crate::provider::delegate_llm_method!($self => $inner; $m); )*
    };
}

pub(crate) use {delegate_llm_method, delegate_llm_methods};

/// Prefix `stream` with the flat lane index of the serving slot and
/// translate any `ProviderIndex` event a nested composite emits later into
/// the same flat space (`offset + inner`), so the consumer's "last index
/// wins" rule resolves the leaf lane through any composition depth.
pub(crate) fn stream_with_lane_offset(
    offset: usize,
    stream: crate::types::ChatStream,
) -> crate::types::ChatStream {
    use futures::StreamExt;
    Box::pin(
        futures::stream::once(async move { crate::types::StreamEvent::ProviderIndex(offset) })
            .chain(stream.map(move |event| match event {
                crate::types::StreamEvent::ProviderIndex(inner) => {
                    crate::types::StreamEvent::ProviderIndex(offset + inner)
                }
                other => other,
            })),
    )
}

/// Run `tasks` concurrently in order; when `provider` is backed by an OASP
/// runtime, binds them to a correlated `GroupPolicy::All` group with
/// `straggler_boost = true` and `Batch` scheduling.
pub async fn run_correlated_batch<F, T>(
    provider: &dyn LlmProvider,
    max_concurrency: Option<usize>,
    tasks: Vec<F>,
) -> Vec<T>
where
    F: std::future::Future<Output = T>,
{
    #[cfg(feature = "oasp")]
    if let Some(session) = provider.oasp_session() {
        return session.run_all_batch(max_concurrency, None, 0, tasks).await;
    }
    #[cfg(not(feature = "oasp"))]
    let _ = provider;
    use futures::StreamExt;
    let limit = max_concurrency.unwrap_or(tasks.len()).max(1);
    futures::stream::iter(tasks).buffered(limit).collect().await
}

/// Run `tasks` concurrently and return the first `Ok(T)`; when `provider` is
/// backed by an OASP runtime, binds them to a `GroupPolicy::Race` group so the
/// engine cancels losing siblings in-slot.
pub async fn run_correlated_race<F, T, E>(
    provider: &dyn LlmProvider,
    tasks: Vec<F>,
) -> std::result::Result<T, Vec<E>>
where
    F: std::future::Future<Output = std::result::Result<T, E>>,
{
    #[cfg(feature = "oasp")]
    if let Some(session) = provider.oasp_session() {
        return session.run_race(None, 0, tasks).await;
    }
    #[cfg(not(feature = "oasp"))]
    let _ = provider;
    use futures::stream::{FuturesUnordered, StreamExt};
    let mut pending: FuturesUnordered<F> = tasks.into_iter().collect();
    let mut errors = Vec::new();
    while let Some(res) = pending.next().await {
        match res {
            Ok(val) => return Ok(val),
            Err(err) => errors.push(err),
        }
    }
    Err(errors)
}

/// Run `tasks` concurrently until `quorum` succeed (or quorum becomes
/// unreachable); when `provider` is backed by an OASP runtime, binds them to a
/// `GroupPolicy::Quorum(quorum)` group with `cancel_on_fail = true`.
pub async fn run_correlated_quorum<F, T, E>(
    provider: &dyn LlmProvider,
    quorum: usize,
    tasks: Vec<F>,
) -> std::result::Result<Vec<T>, Vec<E>>
where
    F: std::future::Future<Output = std::result::Result<T, E>>,
{
    #[cfg(feature = "oasp")]
    if let Some(session) = provider.oasp_session() {
        return session.run_quorum(quorum, None, 0, tasks).await;
    }
    #[cfg(not(feature = "oasp"))]
    let _ = provider;
    use futures::stream::{FuturesUnordered, StreamExt};
    if quorum == 0 {
        return Ok(Vec::new());
    }
    let mut remaining = tasks.len();
    if remaining < quorum {
        return Err(Vec::new());
    }
    let mut pending: FuturesUnordered<F> = tasks.into_iter().collect();
    let mut winners = Vec::with_capacity(quorum);
    let mut errors = Vec::new();
    while let Some(res) = pending.next().await {
        remaining -= 1;
        match res {
            Ok(val) => {
                winners.push(val);
                if winners.len() >= quorum {
                    return Ok(winners);
                }
            }
            Err(err) => {
                errors.push(err);
                if winners.len() + remaining < quorum {
                    break;
                }
            }
        }
    }
    Err(errors)
}

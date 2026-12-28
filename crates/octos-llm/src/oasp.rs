//! Thin `octos-llm` adapter over [`oasp_sdk`] (`OASP/1.0-draft`).
//!
//! Speaks `oasp/hello` -> `task.submit` -> `task/event` (`task.delta`, `task.completed`,
//! `task.failed`, `task.cancelled`, `task.deadline_missed`) over WebSocket (`ws://`/`wss://`)
//! or same-host Unix Domain Socket (`unix://...`). One connection carries every task of a
//! provider. A caller that asks for a context ([`SessionControl`]) has later requests sent as
//! that context plus what is new (`ctx_id` + `delta`); `ctx.fork`, `ctx.pin`, `ctx.hint`,
//! `ctx.drop`, `task.cancel`, `task.attach`, and correlated `group.*` operations are delegated
//! to `oasp-sdk`.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use futures::future::BoxFuture;
use oasp_sdk::{
    CachePolicy, ClientInfo, CtxForkParams, CtxHintParams, CtxHintState, CtxPinParams,
    GenerationParams, HelloParams, Modality, OaspClient, OaspError, OaspErrorCode,
    ReasoningEffort, Schedule, TaskEvent, TaskSubmitParams, TaskUsage, WarmMode, WorkloadClass,
};
pub use oasp_sdk::{
    CtxAnchorDropParams, CtxAnchorDropResult, CtxAnchorListResult, CtxAnchorPrefetchParams,
    CtxAnchorPrefetchResult, GroupCancelResult, GroupCreateParams, GroupCreateResult, GroupEvent,
    GroupPolicy, GroupSealResult, GroupStatusResult, KvTier, OASP_PROTOCOL_VERSION, OaspEndpoint,
    PROFILE_SEMANTIC_V1, SemanticAnchor, SemanticAutoAnchor, SemanticAutoConfig, SemanticBoundary,
    SemanticBoundaryKind, SemanticCheckpoint,
};
use serde_json::{Value, json};
use tokio::sync::{Mutex as AsyncMutex, broadcast, mpsc};
use url::Url;

use crate::{
    Block, ContextSnapshot, Effort, Error, Event, Message, ModelLimits, Request, Role,
    SemanticBoundaryKindHint, SessionControl, StopReason, ToolCall, ToolSpec, Usage,
};

pub const OASP_CODE_PERMISSION_DENIED: i64 = -32003;
pub const OASP_CODE_CONTEXT_NOT_FOUND: i64 = -32010;
pub const OASP_CODE_TASK_NOT_FOUND: i64 = -32011;
pub const OASP_CODE_GROUP_NOT_FOUND: i64 = -32012;
pub const OASP_CODE_GROUP_CLOSED: i64 = -32014;
pub const OASP_CODE_DEADLINE_MISSED: i64 = -32020;
pub const OASP_CODE_UNSUPPORTED_MODALITY: i64 = -32030;
pub const OASP_CODE_CONTEXT_LENGTH_EXCEEDED: i64 = -32015;
pub const OASP_CODE_OVERLOADED_SHED: i64 = -32021;
pub const OASP_CODE_CONTEXT_WINDOW_EXCEEDED: i64 = -32022;
pub const OASP_CODE_CONSTRAINT_INVALID: i64 = -32031;
pub const OASP_CODE_PREEMPTED_UNRECOVERABLE: i64 = -32040;

const RPC_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_HELD_CONTEXTS: usize = 128;
const MAX_SYSTEM_ROOTS: usize = 16;

/// Normalize an HTTP/HTTPS/WS/WSS base URL into an OASP WebSocket endpoint (`.../v1/oasp/ws`).
pub fn normalize_ws_url(base_url: &str) -> Result<Url, Error> {
    let endpoint =
        OaspEndpoint::parse(base_url, None).map_err(|e| Error::Protocol(e.to_string()))?;
    match endpoint {
        OaspEndpoint::WebSocket { url, .. } => {
            Url::parse(&url).map_err(|e| Error::Protocol(e.to_string()))
        }
        #[cfg(unix)]
        OaspEndpoint::UnixSocket { .. } => Err(Error::Protocol(
            "OASP WebSocket URL must use http/https/ws/wss".into(),
        )),
    }
}

/// Parse an OASP WebSocket (`http/https/ws/wss`) or Unix Domain Socket (`unix://...` / path)
/// endpoint alongside a `Url` used for secret redaction.
pub(crate) fn parse_endpoint(
    base_url: &str,
    api_key: Option<String>,
) -> Result<(OaspEndpoint, Url), Error> {
    let endpoint =
        OaspEndpoint::parse(base_url, api_key).map_err(|e| Error::Protocol(e.to_string()))?;
    let redaction_url = match &endpoint {
        OaspEndpoint::WebSocket { url, .. } => {
            Url::parse(url).map_err(|e| Error::Protocol(e.to_string()))?
        }
        #[cfg(unix)]
        OaspEndpoint::UnixSocket { .. } => {
            Url::parse("http://localhost/oasp-unix").expect("static fallback URL is valid")
        }
    };
    Ok((endpoint, redaction_url))
}

fn encode_tools(tools: &[ToolSpec]) -> Option<Vec<Value>> {
    if tools.is_empty() {
        return None;
    }
    Some(
        tools
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "name": t.name,
                    "description": t.description,
                    "parameters": t.parameters,
                    "strict": false
                })
            })
            .collect(),
    )
}

fn estimate_system_tools_tokens(system: &str, tools: &[ToolSpec]) -> u64 {
    let mut bytes = system.len();
    for t in tools {
        bytes += t.name.len() + t.description.len() + t.parameters.to_string().len() + 32;
    }
    ((bytes as u64) / 4).max(1)
}

fn estimate_messages_tokens(messages: &[Message]) -> u64 {
    let mut bytes = 0usize;
    for msg in messages {
        for block in &msg.blocks {
            match block {
                Block::Text { text } => bytes += text.len(),
                Block::Reasoning { text, .. } => bytes += text.len(),
                Block::ToolCall(tc) => bytes += tc.name.len() + tc.arguments.to_string().len(),
                Block::ToolResult { name, content, .. } => {
                    bytes += name.len();
                    for inner in content {
                        if let Block::Text { text } = inner {
                            bytes += text.len();
                        }
                    }
                }
                _ => bytes += 64,
            }
        }
    }
    ((bytes as u64) / 4).max(1)
}

fn has_tool_result(messages: &[Message]) -> bool {
    messages.iter().any(|m| {
        m.blocks
            .iter()
            .any(|b| matches!(b, Block::ToolResult { .. }))
    })
}

fn parse_kv_tier_hint(raw: &str) -> Option<KvTier> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "none" | "ephemeral" | "skip" => Some(KvTier::None),
        "l1" | "hbm" => Some(KvTier::L1),
        "l1.5" | "l15" | "ram" | "l2_ram" => Some(KvTier::L15),
        "l2" | "ssd" | "nvme" | "l3" => Some(KvTier::L2),
        "cold" => Some(KvTier::Cold),
        _ => None,
    }
}

/// Count how many OpenAI Chat messages `OminiX-API`'s `responses_input_to_messages`
/// emits for one `octos_llm::Message` encoded via [`encode_message`].
fn chat_messages_for(msg: &Message) -> usize {
    match msg.role {
        Role::User => {
            let mut tool_results = 0usize;
            let mut has_user_item = false;
            for block in &msg.blocks {
                match block {
                    Block::Text { text } if !text.is_empty() => has_user_item = true,
                    Block::Image { .. } => has_user_item = true,
                    Block::ToolResult { content, .. } => {
                        tool_results += 1;
                        if content.iter().any(|b| matches!(b, Block::Image { .. })) {
                            has_user_item = true;
                        }
                    }
                    _ => {}
                }
            }
            tool_results + usize::from(has_user_item)
        }
        Role::Assistant => {
            let has_visible = msg.blocks.iter().any(|b| match b {
                Block::Text { text } => !text.is_empty(),
                Block::ToolCall(_) => true,
                _ => false,
            });
            usize::from(has_visible)
        }
    }
}

/// Map `input.options.semantic_boundaries` onto chat-message-aligned `oasp_sdk::SemanticBoundary`
/// entries matching the full reconstructed engine `messages` array (`[system?, ...chat_messages]`).
fn map_semantic_boundaries(input: &Request) -> Vec<SemanticBoundary> {
    if input.options.semantic_boundaries.is_empty() {
        return Vec::new();
    }
    let mut chat_cursor = 0usize;
    let system_idx = if !input.system.is_empty() {
        chat_cursor = 1;
        Some(0usize)
    } else {
        None
    };
    let mut end_indices: Vec<Option<usize>> = Vec::with_capacity(input.messages.len());
    for msg in &input.messages {
        let count = chat_messages_for(msg);
        if count > 0 {
            end_indices.push(Some(chat_cursor + count - 1));
            chat_cursor += count;
        } else {
            end_indices.push(None);
        }
    }

    let mut out = Vec::with_capacity(input.options.semantic_boundaries.len());
    for hint in &input.options.semantic_boundaries {
        if hint.boundary_id.trim().is_empty() {
            continue;
        }
        let resolved_idx = match hint.message_index {
            None => system_idx,
            Some(i) => end_indices.get(i).copied().flatten(),
        };
        let Some(chat_idx) = resolved_idx else {
            continue;
        };
        let kind = match hint.kind {
            SemanticBoundaryKindHint::ImmutablePrefix => SemanticBoundaryKind::ImmutablePrefix,
            SemanticBoundaryKindHint::BranchPoint => SemanticBoundaryKind::BranchPoint,
            SemanticBoundaryKindHint::ToolTurn => SemanticBoundaryKind::ToolTurn,
            SemanticBoundaryKindHint::Ephemeral => SemanticBoundaryKind::Ephemeral,
        };
        let tier = hint
            .tier
            .as_deref()
            .and_then(parse_kv_tier_hint)
            .or(Some(match hint.kind {
                SemanticBoundaryKindHint::ImmutablePrefix => KvTier::L2,
                SemanticBoundaryKindHint::BranchPoint => KvTier::L15,
                SemanticBoundaryKindHint::ToolTurn => KvTier::L1,
                SemanticBoundaryKindHint::Ephemeral => KvTier::None,
            }));
        let keep_state = hint.keep_state.or(Some(!matches!(
            hint.kind,
            SemanticBoundaryKindHint::Ephemeral
        )));
        out.push(SemanticBoundary {
            boundary_id: hint.boundary_id.clone(),
            message_index: Some(chat_idx),
            kind: Some(kind),
            tier,
            keep_state,
            pin_ttl_ms: hint.pin_ttl_ms,
            ..Default::default()
        });
    }
    out
}

fn build_cache_policy(
    input: &Request,
    reuse: Option<&Reuse>,
    delta_slice: &[Message],
    semantic_v1: bool,
) -> CachePolicy {
    if input.options.ephemeral {
        let est = estimate_system_tools_tokens(&input.system, &input.tools)
            + estimate_messages_tokens(&input.messages);
        return CachePolicy {
            read: Some(true),
            write: Some(false),
            semantic_boundaries: semantic_v1
                .then(|| vec![SemanticBoundary::ephemeral("ephemeral_turn", est)]),
            semantic_auto: None,
            ..Default::default()
        };
    }

    if !semantic_v1 {
        return CachePolicy {
            read: Some(true),
            write: Some(true),
            ..Default::default()
        };
    }

    let explicit = map_semantic_boundaries(input);
    let boundaries = if !explicit.is_empty() {
        explicit
    } else {
        let mut auto_bounds = Vec::new();
        let total_est = estimate_system_tools_tokens(&input.system, &input.tools)
            + estimate_messages_tokens(&input.messages);
        match reuse {
            None => {
                if let Some(ctx_tag) = input.context_id.as_deref()
                    && (!input.system.is_empty() || !input.tools.is_empty())
                {
                    let sys_est = estimate_system_tools_tokens(&input.system, &input.tools);
                    auto_bounds.push(
                        SemanticBoundary::immutable_prefix(format!("sys_{ctx_tag}"), sys_est)
                            .with_message_index(0),
                    );
                }
            }
            Some(_) => {
                if let Some(ctx_tag) = input.context_id.as_deref() {
                    let msg_count = input.messages.len();
                    if has_tool_result(delta_slice) {
                        auto_bounds.push(SemanticBoundary::tool_turn(
                            format!("tool_{ctx_tag}_{msg_count}"),
                            total_est,
                        ));
                    } else {
                        auto_bounds.push(SemanticBoundary {
                            boundary_id: format!("turn_{ctx_tag}_{msg_count}"),
                            prefix_token_estimate: Some(total_est),
                            kind: Some(SemanticBoundaryKind::TurnEnd),
                            keep_state: Some(true),
                            ..Default::default()
                        });
                    }
                }
            }
        }
        auto_bounds
    };

    CachePolicy {
        read: Some(true),
        write: Some(true),
        semantic_boundaries: (!boundaries.is_empty()).then_some(boundaries),
        semantic_auto: Some(SemanticAutoConfig::default_agentic()),
        ..Default::default()
    }
}
fn build_submit_params_typed(
    model: &str,
    input: &Request,
    overrides: &Overrides,
    reuse: Option<&Reuse>,
    idempotency_key: Option<String>,
    semantic_v1: bool,
) -> TaskSubmitParams {
    let max_out = input.options.output_budget(model);
    let delta_slice = match reuse {
        Some(Reuse::Held(_, known)) => &input.messages[*known..],
        Some(Reuse::Shared(_)) | None => &input.messages[..],
    };
    let mut delta = Vec::new();
    for msg in delta_slice {
        encode_message(msg, &mut delta);
    }

    let reasoning_effort = input.options.effort.map(|effort| match effort {
        Effort::Off => ReasoningEffort::None,
        Effort::Low => ReasoningEffort::Low,
        Effort::Medium => ReasoningEffort::Medium,
        Effort::High => ReasoningEffort::High,
        Effort::Max => ReasoningEffort::Max,
    });
    let tools = encode_tools(&input.tools);
    let generation = GenerationParams {
        max_output_tokens: max_out,
        temperature: overrides.temperature.or(input.options.temperature),
        top_p: input.options.top_p,
        top_k: input.options.top_k,
        seed: overrides.seed,
        reasoning_effort,
        tools,
        ..Default::default()
    };

    let schedule = if overrides.class.is_some() || overrides.priority.is_some() {
        Some(Schedule {
            class: overrides.class,
            priority: overrides.priority,
            ..Default::default()
        })
    } else {
        None
    };

    let (ctx_id, instructions) = match reuse {
        Some(Reuse::Held(server, _)) | Some(Reuse::Shared(server)) => (Some(server.clone()), None),
        None => (
            None,
            if input.system.is_empty() {
                None
            } else {
                Some(input.system.clone())
            },
        ),
    };

    TaskSubmitParams {
        idempotency_key,
        modality: Some(Modality::Llm),
        model: Some(model.to_string()),
        ctx_id,
        instructions,
        delta: Some(Value::Array(delta)),
        group_id: overrides.group.clone(),
        schedule,
        cache: Some(build_cache_policy(input, reuse, delta_slice, semantic_v1)),
        generation: Some(generation),
        ..Default::default()
    }
}

/// Encode an `octos_llm::Request` into OASP `task.submit` params JSON.
pub fn build_submit_params(model: &str, input: &Request) -> Value {
    let typed = build_submit_params_typed(model, input, &Overrides::default(), None, None, false);
    serde_json::to_value(typed).expect("TaskSubmitParams always serializes to JSON")
}

/// Encode an `octos_llm::Request` into OASP `task.submit` params JSON with explicit
/// `oasp.semantic.v1` profile negotiation state.
pub fn build_submit_params_with_semantics(
    model: &str,
    input: &Request,
    semantic_v1: bool,
) -> Value {
    let typed =
        build_submit_params_typed(model, input, &Overrides::default(), None, None, semantic_v1);
    serde_json::to_value(typed).expect("TaskSubmitParams always serializes to JSON")
}

fn encode_message(msg: &Message, out: &mut Vec<Value>) {
    match msg.role {
        Role::User => {
            let (mut parts, mut text_buf, mut has_img) = (Vec::new(), String::new(), false);
            for block in &msg.blocks {
                match block {
                    Block::Text { text } if !text.is_empty() => {
                        text_buf.push_str(text);
                        parts.push(json!({"type": "input_text", "text": text}));
                    }
                    Block::Image { media_type, data } => {
                        has_img = true;
                        parts.push(json!({"type": "input_image", "image_url": format!("data:{media_type};base64,{data}")}));
                    }
                    Block::ToolResult { id, content, .. } => {
                        let mut lines = Vec::new();
                        for inner in content {
                            match inner {
                                Block::Text { text } => lines.push(text.as_str()),
                                Block::Image { media_type, data } => {
                                    has_img = true;
                                    parts.push(json!({"type": "input_image", "image_url": format!("data:{media_type};base64,{data}")}));
                                }
                                _ => {}
                            }
                        }
                        out.push(json!({"type": "function_call_output", "call_id": id, "output": lines.join("\n")}));
                    }
                    _ => {}
                }
            }
            if !has_img && !text_buf.is_empty() {
                out.push(json!({"role": "user", "content": text_buf}));
            } else if !parts.is_empty() {
                out.push(json!({"role": "user", "content": parts}));
            }
        }
        Role::Assistant => {
            let (mut reasoning, mut text, mut calls) = (String::new(), String::new(), Vec::new());
            for block in &msg.blocks {
                match block {
                    Block::Reasoning { text: r, .. } => reasoning.push_str(r),
                    Block::Text { text: t } => text.push_str(t),
                    Block::ToolCall(c) => calls.push(c),
                    _ => {}
                }
            }
            if !reasoning.is_empty() {
                out.push(json!({"type": "reasoning", "content": [{"type": "reasoning_text", "text": reasoning}]}));
            }
            if !text.is_empty() {
                out.push(json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": text}]}));
            }
            for c in calls {
                out.push(json!({"type": "function_call", "call_id": c.id, "name": c.name, "arguments": c.arguments.to_string()}));
            }
        }
    }
}

/// Map OASP JSON-RPC errors into `octos_llm::Error` (overflow -> 400, transient -> 408/429/503).
pub fn map_rpc_error(code: i64, message: &str) -> Error {
    let lower = message.to_ascii_lowercase();
    let status = match code {
        OASP_CODE_CONTEXT_LENGTH_EXCEEDED | OASP_CODE_CONTEXT_WINDOW_EXCEEDED => {
            return Error::Http {
                status: 400,
                message: prefix_overflow(message),
            };
        }
        OASP_CODE_OVERLOADED_SHED => 429,
        OASP_CODE_DEADLINE_MISSED => 408,
        OASP_CODE_PREEMPTED_UNRECOVERABLE => 503,
        OASP_CODE_PERMISSION_DENIED => 401,
        // Asking again as it was asked gets the same answer: a context or a
        // task the server no longer has, a group that takes no more members.
        OASP_CODE_CONTEXT_NOT_FOUND | OASP_CODE_TASK_NOT_FOUND => 404,
        OASP_CODE_GROUP_NOT_FOUND | OASP_CODE_GROUP_CLOSED => 409,
        -32602 if Error::is_context_overflow_message(message) || lower.contains("too large") => {
            return Error::Http {
                status: 400,
                message: prefix_overflow(message),
            };
        }
        OASP_CODE_CONSTRAINT_INVALID | OASP_CODE_UNSUPPORTED_MODALITY | -32602 => 400,
        _ if Error::is_context_overflow_message(message) || lower.contains("too large") => {
            return Error::Http {
                status: 400,
                message: prefix_overflow(message),
            };
        }
        _ => {
            return Error::Http {
                status: 502,
                message: format!("OASP RPC {code}: {message}"),
            };
        }
    };
    Error::Http {
        status,
        message: message.to_string(),
    }
}

fn map_sdk_error(err: OaspError) -> (Error, Option<Duration>) {
    match err {
        OaspError::Rpc(rpc) => (
            map_rpc_error(i64::from(rpc.code), &rpc.message),
            rpc.retry_after_ms().map(Duration::from_millis),
        ),
        OaspError::HttpStatus { status, body } => (
            Error::Http {
                status,
                message: body,
            },
            None,
        ),
        OaspError::Transport(msg) => (
            Error::Interrupted(format!("OASP transport error: {msg}")),
            None,
        ),
        OaspError::Closed => (Error::Interrupted("OASP connection closed".into()), None),
        OaspError::Timeout => (Error::Interrupted("OASP RPC timed out".into()), None),
        OaspError::Protocol(msg) => (Error::Protocol(msg), None),
        OaspError::Json(err) => (Error::Protocol(err.to_string()), None),
    }
}

fn classify_terminal_task_event(ev: &TaskEvent) -> Error {
    let msg = ev
        .message
        .as_deref()
        .or(ev.reason.as_deref())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("OASP task ended with {}", ev.event_type));
    if ev.event_type == "task.deadline_missed" {
        return Error::Http {
            status: 408,
            message: msg,
        };
    }
    if let Some(code) = ev.code {
        return map_rpc_error(i64::from(code), &msg);
    }
    if ev.is_overloaded_shed() {
        return map_rpc_error(OASP_CODE_OVERLOADED_SHED, &msg);
    }
    if ev.is_context_length_exceeded() {
        return map_rpc_error(OASP_CODE_CONTEXT_WINDOW_EXCEEDED, &msg);
    }
    // The server stopped the task on purpose and gave no code for it, as it
    // does to the members of a group another member has won: the same
    // request is not sent again.
    if ev.event_type == "task.cancelled" {
        return Error::Http {
            status: 409,
            message: format!("OASP task cancelled: {msg}"),
        };
    }
    if Error::is_context_overflow_message(&msg) || msg.to_ascii_lowercase().contains("too large") {
        return Error::Http {
            status: 400,
            message: prefix_overflow(&msg),
        };
    }
    Error::Http {
        status: 502,
        message: msg,
    }
}

/// Classify OASP terminal failure events (`task.failed`, `task.cancelled`, `task.deadline_missed`).
pub fn classify_terminal_error(ev: &Value) -> Error {
    if let Ok(typed) = serde_json::from_value::<TaskEvent>(ev.clone()) {
        return classify_terminal_task_event(&typed);
    }
    let kind = str_field(ev, "type");
    let msg = ev
        .get("message")
        .or_else(|| ev.get("reason"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("OASP task ended with {kind}"));
    if kind == "task.deadline_missed" {
        return Error::Http {
            status: 408,
            message: msg,
        };
    }
    if let Some(code) = ev.get("code").and_then(Value::as_i64) {
        return map_rpc_error(code, &msg);
    }
    if kind == "task.cancelled" {
        return Error::Http {
            status: 409,
            message: format!("OASP task cancelled: {msg}"),
        };
    }
    if Error::is_context_overflow_message(&msg) || msg.to_ascii_lowercase().contains("too large") {
        return Error::Http {
            status: 400,
            message: prefix_overflow(&msg),
        };
    }
    Error::Http {
        status: 502,
        message: msg,
    }
}

fn prefix_overflow(msg: &str) -> String {
    if Error::is_context_overflow_message(msg) {
        msg.to_string()
    } else {
        format!("context_length_exceeded: {msg}")
    }
}

/// Stateful decoder for OASP `task/event` notifications.
#[derive(Default)]
pub struct OaspDecoder {
    last_seq: u64,
    requested_max_output: u32,
    text: String,
    reasoning: String,
    tool_calls: Vec<(String, String, String, String)>,
}

impl OaspDecoder {
    /// Construct a decoder aware of the requested `max_output_tokens` cap so truncated
    /// tool-call JSON at the output boundary is classified as `StopReason::MaxTokens` even
    /// when a gateway emits `status: "completed"`.
    pub fn with_max_output(max_output: u32) -> Self {
        Self {
            requested_max_output: max_output,
            ..Self::default()
        }
    }
    /// Decode one raw JSON `task/event` payload. Returns `Ok(true)` once terminal `Event::Done` is emitted.
    pub fn push(&mut self, ev: &Value, out: &mut Vec<Event>) -> Result<bool, Error> {
        let typed: TaskEvent = serde_json::from_value(ev.clone())
            .map_err(|e| Error::Protocol(format!("invalid OASP task/event payload: {e}")))?;
        self.push_event(&typed, out)
    }

    /// Decode one typed `oasp_sdk::TaskEvent`. Returns `Ok(true)` once terminal `Event::Done` is emitted.
    pub fn push_event(&mut self, ev: &TaskEvent, out: &mut Vec<Event>) -> Result<bool, Error> {
        if ev.seq > 0 {
            if ev.seq <= self.last_seq {
                return Ok(false);
            }
            self.last_seq = ev.seq;
        }
        match ev.event_type.as_str() {
            "task.delta" => {
                match ev.kind.as_deref() {
                    Some("text") => {
                        if let Some(d) = ev.delta.as_deref().filter(|s| !s.is_empty()) {
                            self.text.push_str(d);
                            out.push(Event::TextDelta(d.to_string()));
                        }
                    }
                    Some("reasoning") => {
                        if let Some(d) = ev
                            .delta
                            .as_deref()
                            .or(ev.reasoning_content.as_deref())
                            .filter(|s| !s.is_empty())
                        {
                            self.reasoning.push_str(d);
                            out.push(Event::ReasoningDelta(d.to_string()));
                        }
                    }
                    Some("tool_call_start") => {
                        if let Some(item) = ev
                            .item
                            .as_ref()
                            .filter(|i| str_field(i, "type") == "function_call")
                        {
                            let iid = str_field(item, "id").to_string();
                            let cid = item
                                .get("call_id")
                                .and_then(Value::as_str)
                                .unwrap_or(&iid)
                                .to_string();
                            self.tool_calls.push((
                                iid,
                                cid,
                                str_field(item, "name").into(),
                                str_field(item, "arguments").into(),
                            ));
                        }
                    }
                    Some("tool_call_args") => {
                        if let (Some(iid), Some(d)) = (ev.item_id.as_deref(), ev.delta.as_deref())
                            && let Some(slot) =
                                self.tool_calls.iter_mut().find(|(id, ..)| id == iid)
                        {
                            slot.3.push_str(d);
                        }
                    }
                    Some("tool_call") => {
                        let iid = ev.item_id.clone().unwrap_or_default();
                        let cid = ev
                            .call_id
                            .as_deref()
                            .filter(|s| !s.is_empty())
                            .unwrap_or(&iid)
                            .to_string();
                        let name = ev.name.as_deref().unwrap_or("");
                        let args = ev.arguments.as_deref().unwrap_or("");
                        if let Some(slot) = self.tool_calls.iter_mut().find(|(id, call_id, ..)| {
                            (!iid.is_empty() && id == &iid) || (!cid.is_empty() && call_id == &cid)
                        }) {
                            if !iid.is_empty() {
                                slot.0 = iid;
                            }
                            if !cid.is_empty() {
                                slot.1 = cid;
                            }
                            if !name.is_empty() {
                                slot.2 = name.into();
                            }
                            if !args.is_empty() {
                                slot.3 = args.into();
                            }
                        } else {
                            self.tool_calls.push((iid, cid, name.into(), args.into()));
                        }
                    }
                    _ => {}
                }
                Ok(false)
            }
            "task.completed" => {
                let (out_text, out_reason, out_calls) = extract_completed_output(ev);
                let final_text = if !self.text.is_empty() {
                    std::mem::take(&mut self.text)
                } else {
                    if !out_text.is_empty() {
                        out.push(Event::TextDelta(out_text.clone()));
                    }
                    out_text
                };
                let final_reason = if !self.reasoning.is_empty() {
                    std::mem::take(&mut self.reasoning)
                } else {
                    if !out_reason.is_empty() {
                        out.push(Event::ReasoningDelta(out_reason.clone()));
                    }
                    out_reason
                };
                let calls = if !out_calls.is_empty() {
                    out_calls
                } else {
                    std::mem::take(&mut self.tool_calls)
                        .into_iter()
                        .enumerate()
                        .map(|(i, (_, cid, name, raw))| {
                            parse_tool_call(
                                if cid.is_empty() {
                                    format!("call_{i}")
                                } else {
                                    cid
                                },
                                name,
                                &raw,
                            )
                        })
                        .collect()
                };
                let usage = ev.usage.as_ref().map(convert_usage);
                let out_tokens = usage.as_ref().map_or(0, |u| u.output_tokens);
                if let Some(u) = usage {
                    out.push(Event::Usage(u));
                }
                let mut blocks = Vec::new();
                if !final_reason.is_empty() {
                    blocks.push(Block::Reasoning {
                        text: final_reason,
                        signature: None,
                    });
                }
                if !final_text.is_empty() {
                    blocks.push(Block::Text { text: final_text });
                }
                let has_calls = !calls.is_empty();
                let has_invalid_call = calls.iter().any(|c| c.invalid_arguments);
                for call in calls {
                    out.push(Event::ToolCall(call.clone()));
                    blocks.push(Block::ToolCall(call));
                }
                let truncated_tool_at_cap = self.requested_max_output > 0
                    && out_tokens >= u64::from(self.requested_max_output)
                    && has_invalid_call;
                let reason = if ev.is_incomplete() || truncated_tool_at_cap {
                    StopReason::MaxTokens
                } else if has_calls {
                    StopReason::ToolUse
                } else {
                    StopReason::EndTurn
                };
                out.push(Event::Done { reason, blocks });
                Ok(true)
            }
            "task.failed" | "task.cancelled" | "task.deadline_missed" => {
                Err(classify_terminal_task_event(ev))
            }
            _ => Ok(false),
        }
    }
}

fn str_field<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn parse_tool_call(id: String, name: String, raw_args: &str) -> ToolCall {
    let invalid_name = name.is_empty();
    let trimmed = raw_args.trim();
    if trimmed.is_empty() {
        return ToolCall {
            id,
            name,
            arguments: json!({}),
            signature: None,
            invalid_arguments: invalid_name,
        };
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(arguments) if arguments.is_object() => ToolCall {
            id,
            name,
            arguments,
            signature: None,
            invalid_arguments: invalid_name,
        },
        _ => ToolCall {
            id,
            name,
            arguments: json!({}),
            signature: None,
            invalid_arguments: true,
        },
    }
}

fn extract_completed_output(ev: &TaskEvent) -> (String, String, Vec<ToolCall>) {
    let (mut text, mut reasoning, mut calls) = (String::new(), String::new(), Vec::new());
    if let Some(r) = ev.reasoning_content.as_deref() {
        reasoning.push_str(r);
    }
    for item in ev.output.iter().flatten() {
        match str_field(item, "type") {
            "message" => {
                for p in item
                    .get("content")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    if let Some(t) = p.get("text").and_then(Value::as_str) {
                        text.push_str(t);
                    }
                }
                if let Some(r) = item.get("reasoning_content").and_then(Value::as_str) {
                    reasoning.push_str(r);
                }
            }
            "reasoning" => {
                if let Some(parts) = item
                    .get("content")
                    .or_else(|| item.get("summary"))
                    .and_then(Value::as_array)
                {
                    for p in parts {
                        if let Some(t) = p.get("text").and_then(Value::as_str) {
                            reasoning.push_str(t);
                        }
                    }
                } else if let Some(t) = item.get("text").and_then(Value::as_str) {
                    reasoning.push_str(t);
                }
            }
            "function_call" => {
                let name = str_field(item, "name");
                if name.is_empty() {
                    continue;
                }
                let id = item
                    .get("call_id")
                    .or_else(|| item.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let call = match item.get("arguments") {
                    Some(Value::String(s)) => parse_tool_call(id, name.into(), s),
                    Some(obj) if obj.is_object() => ToolCall {
                        id,
                        name: name.into(),
                        arguments: obj.clone(),
                        signature: None,
                        invalid_arguments: false,
                    },
                    Some(Value::Null) | None => parse_tool_call(id, name.into(), ""),
                    Some(_) => ToolCall {
                        id,
                        name: name.into(),
                        arguments: json!({}),
                        signature: None,
                        invalid_arguments: true,
                    },
                };
                calls.push(call);
            }
            _ => {}
        }
    }
    (text, reasoning, calls)
}

fn convert_usage(u: &TaskUsage) -> Usage {
    let cached = u.input_tokens_details.cached_tokens;
    Usage {
        input_tokens: u.input_tokens.saturating_sub(cached),
        output_tokens: u.output_tokens,
        cache_read_tokens: cached,
    }
}

fn next_idempotency_key() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    use std::sync::OnceLock;
    use std::time::{SystemTime, UNIX_EPOCH};

    static PREFIX: OnceLock<String> = OnceLock::new();
    static NEXT: AtomicU64 = AtomicU64::new(1);

    let prefix = PREFIX.get_or_init(|| {
        let pid = std::process::id();
        let boot_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u32(pid);
        hasher.write_u128(boot_ns);
        let nonce = hasher.finish();
        format!("octos-{pid}-{boot_ns:x}-{nonce:016x}")
    });
    format!("{prefix}-{}", NEXT.fetch_add(1, Ordering::Relaxed))
}

/// A server-side context as the caller holds it: the context the last reply
/// left, and the messages it holds, which are the request that reply
/// answered and the reply. A request that begins with exactly those is sent
/// as that context plus what is new.
#[derive(Clone, Default)]
struct Held {
    server: Option<String>,
    /// The contexts of the line `server` ends, oldest first: one a reply.
    /// They are dropped one by one, so that a context someone forked from
    /// this line is left alone.
    line: Vec<String>,
    system: String,
    tools: Vec<ToolSpec>,
    sent: Vec<Message>,
    /// Engine epoch recorded for a cross-process seeded context, verified when
    /// the connection negotiates `oasp/hello`.
    seeded_epoch: Option<String>,
    /// Optional OASP correlated work group attached to this context.
    group_id: Option<String>,
    /// Engine-materialized semantic anchors observed for this context (`oasp.semantic.v1`).
    anchors: Vec<SemanticAnchor>,
    last_used: u64,
}

/// Cached server-side system-only root context (`instructions` + `tools`, zero
/// conversation messages) shared across subagents with identical prompts/tools.
struct SystemRoot {
    system: String,
    tools: Vec<ToolSpec>,
    server_ctx_id: String,
    boundary_id: Option<String>,
    engine_epoch_id: String,
    last_used: u64,
}

enum Reuse {
    /// Continue a server context held by this provider (`ctx_id`, already-sent count).
    Held(String, usize),
    /// Chain Turn 1 off an externally pre-warmed root context (`OASP_SHARED_CTX_ID`).
    Shared(String),
}

impl Reuse {
    fn ctx_id(&self) -> &str {
        match self {
            Self::Held(id, _) | Self::Shared(id) => id,
        }
    }

    fn known(&self) -> usize {
        match self {
            Self::Held(_, known) => *known,
            Self::Shared(_) => 0,
        }
    }
}

/// What the process sets for every OASP task, whatever asks for it:
///
/// - `OASP_GROUP_ID`: the group the task is submitted to, as a field only.
/// - `OASP_SHARED_CTX_ID`: an externally pre-warmed root context for Turn 1
///   (falls back to a whole request with `instructions` if the server refuses it).
/// - `OASP_SEED` (an integer) and `OASP_TEMPERATURE` (a number not below 0):
///   sampling, in place of what a request carries.
/// - `OASP_SCHEDULE_CLASS` (`control`, `interactive`, `agent`, `batch` or
///   `background`) and `OASP_PRIORITY` (0 to 255): scheduling.
///
/// A variable that is empty is as one not set. One that cannot be read as
/// what it stands for is not applied, as on `main`, and said so on stderr.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Overrides {
    group: Option<String>,
    shared_ctx: Option<String>,
    seed: Option<i64>,
    temperature: Option<f64>,
    class: Option<WorkloadClass>,
    priority: Option<u8>,
}

fn parse_workload_class(raw: &str) -> Option<WorkloadClass> {
    match raw.to_ascii_lowercase().as_str() {
        "control" => Some(WorkloadClass::Control),
        "interactive" => Some(WorkloadClass::Interactive),
        "agent" => Some(WorkloadClass::Agent),
        "batch" => Some(WorkloadClass::Batch),
        "background" => Some(WorkloadClass::Background),
        _ => None,
    }
}

impl Overrides {
    pub(crate) fn from_env() -> Self {
        let (set, ignored) = Self::read(|name| std::env::var(name).ok());
        // Said once: a server makes a provider for every session.
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            for name in ignored {
                eprintln!("{name} is not applied: its value is not one it can take");
            }
        });
        set
    }

    /// What is set, and the names of the variables whose values were not
    /// ones they can take.
    fn read(var: impl Fn(&str) -> Option<String>) -> (Self, Vec<&'static str>) {
        let mut ignored = Vec::new();
        let set = |name: &str| {
            var(name)
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        };
        let mut known = |name: &'static str, read: &dyn Fn(&str) -> bool| {
            let value = set(name)?;
            if !read(&value) {
                ignored.push(name);
                return None;
            }
            Some(value)
        };
        let seed = known("OASP_SEED", &|v| v.parse::<i64>().is_ok());
        let temperature = known("OASP_TEMPERATURE", &|v| {
            v.parse::<f64>().is_ok_and(|t| t.is_finite() && t >= 0.0)
        });
        let class = known("OASP_SCHEDULE_CLASS", &|v| {
            parse_workload_class(v).is_some()
        });
        let priority = known("OASP_PRIORITY", &|v| v.parse::<u8>().is_ok());
        let set = Self {
            group: set("OASP_GROUP_ID"),
            shared_ctx: set("OASP_SHARED_CTX_ID"),
            seed: seed.and_then(|v| v.parse().ok()),
            temperature: temperature.and_then(|v| v.parse().ok()),
            class: class.and_then(|v| parse_workload_class(&v)),
            priority: priority.and_then(|v| v.parse().ok()),
        };
        (set, ignored)
    }
}

// Model IDs are scoped to this connection. A different deployment of the
// same model can have a smaller context than the model's catalog entry.
fn advertised_model<'a>(
    hello: &'a oasp_sdk::HelloResult,
    model: &str,
) -> Option<&'a oasp_sdk::ModelInfo> {
    hello
        .models
        .iter()
        .find(|entry| entry.id.eq_ignore_ascii_case(model))
}

fn advertised_output(entry: &oasp_sdk::ModelInfo) -> Option<u32> {
    entry
        .max_output_tokens
        .and_then(|n| u32::try_from(n).ok())
        .filter(|&n| n > 0)
}

fn limits_from_hello(
    hello: &oasp_sdk::HelloResult,
    model: &str,
    mut limits: ModelLimits,
) -> ModelLimits {
    let Some(entry) = advertised_model(hello, model) else {
        return limits;
    };
    if let Some(window) = entry
        .context_window
        .and_then(|n| usize::try_from(n).ok())
        .filter(|&n| n > 0)
    {
        limits.context_window = window;
    }
    if let Some(output) = advertised_output(entry) {
        limits.max_output_tokens = output;
    }
    limits
}

/// OASP over one long-lived `oasp-sdk` connection (WebSocket or Unix Domain Socket):
/// tasks, contexts ([`SessionControl`]), and correlated task groups (`all`/`race`/`quorum`).
/// [`HttpProvider`](crate::HttpProvider) owns one for `Protocol::Oasp` and adds its retries
/// around [`OaspProvider::attempt`].
pub struct OaspProvider {
    endpoint: OaspEndpoint,
    redaction_url: Url,
    api_key: Option<Arc<str>>,
    model: Arc<str>,
    client: AsyncMutex<Option<OaspClient>>,
    epoch: Mutex<Option<String>>,
    semantic_v1: AtomicBool,
    held: Mutex<HashMap<String, Held>>,
    system_roots: Mutex<Vec<SystemRoot>>,
    held_tick: AtomicU64,
    set: Overrides,
}

impl OaspProvider {
    pub(crate) fn new(
        endpoint: OaspEndpoint,
        redaction_url: Url,
        api_key: Option<Arc<str>>,
        model: Arc<str>,
        set: Overrides,
    ) -> Self {
        Self {
            set,
            endpoint,
            redaction_url,
            api_key,
            model,
            client: AsyncMutex::default(),
            epoch: Mutex::default(),
            semantic_v1: AtomicBool::new(false),
            held: Mutex::default(),
            system_roots: Mutex::default(),
            held_tick: AtomicU64::new(1),
        }
    }

    pub(crate) fn with_shared_ctx(&self, ctx_id: String) -> Self {
        let mut set = self.set.clone();
        let trimmed = ctx_id.trim();
        if !trimmed.is_empty() {
            set.shared_ctx = Some(trimmed.to_string());
        }
        Self::new(
            self.endpoint.clone(),
            self.redaction_url.clone(),
            self.api_key.clone(),
            self.model.clone(),
            set,
        )
    }

    fn redact_error(&self, error: Error) -> Error {
        crate::redact_error(&self.redaction_url, self.api_key.as_deref(), error)
    }

    fn next_held_tick(&self) -> u64 {
        self.held_tick.fetch_add(1, Ordering::Relaxed)
    }

    fn next_context_id() -> String {
        // Unique across providers, so a context is never mistaken for
        // one of another route.
        static NEXT: AtomicU64 = AtomicU64::new(1);
        format!("ctx-{}", NEXT.fetch_add(1, Ordering::Relaxed))
    }

    /// Verify any cross-process seeded contexts against the live engine epoch.
    fn reconcile_seeded_epoch(&self, current_epoch: &str) {
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        for entry in held.values_mut() {
            if let Some(expected) = entry.seeded_epoch.take()
                && expected != current_epoch
            {
                entry.server = None;
                entry.line.clear();
            }
        }
    }

    /// The model requested on this OASP connection.
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Use the same connection for capability negotiation and generation.
    /// The stream owns transport errors, retries and route failover.
    pub async fn model_limits(&self) -> ModelLimits {
        let catalog = crate::model_limits(&self.model).unwrap_or_default();
        let Ok(client) = self.client().await else {
            return catalog;
        };
        limits_from_hello(client.hello(), &self.model, catalog)
    }

    /// Return the current engine epoch ID negotiated on `oasp/hello`, if known.
    pub fn engine_epoch_id(&self) -> Option<String> {
        self.epoch.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Return `true` when the connected OASP endpoint accepted `oasp.semantic.v1`.
    pub fn supports_semantic_v1(&self) -> bool {
        self.semantic_v1.load(Ordering::Relaxed)
    }

    /// Return the semantic anchors most recently materialized for logical context `id`.
    pub fn context_anchors(&self, id: &str) -> Vec<SemanticAnchor> {
        self.held
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .map(|h| h.anchors.clone())
            .unwrap_or_default()
    }

    /// The SDK client, reconnecting when the previous link has closed.
    /// When the engine restarts (`engine_epoch_id` changes), all cached server
    /// continuation handles and warmed system roots are invalidated immediately.
    async fn client(&self) -> Result<OaspClient, (Error, Option<Duration>)> {
        let mut slot = self.client.lock().await;
        if let Some(client) = slot.as_ref().filter(|c| !c.is_closed()) {
            self.reconcile_seeded_epoch(client.engine_epoch_id());
            return Ok(client.clone());
        }
        let hello = HelloParams {
            client: Some(ClientInfo {
                name: "octos-llm".into(),
                version: env!("CARGO_PKG_VERSION").into(),
            }),
            ..HelloParams::default()
        };
        let client = OaspClient::connect_with_timeout(self.endpoint.clone(), hello, RPC_TIMEOUT)
            .await
            .map_err(|e| {
                let (err, retry) = map_sdk_error(e);
                (self.redact_error(err), retry)
            })?;
        let has_semantic_v1 = client
            .hello()
            .accepted_profiles
            .iter()
            .any(|p| p == PROFILE_SEMANTIC_V1);
        self.semantic_v1.store(has_semantic_v1, Ordering::Relaxed);
        let new_epoch = client.engine_epoch_id();
        let epoch_changed = if !new_epoch.is_empty() {
            let mut epoch_slot = self.epoch.lock().unwrap_or_else(|e| e.into_inner());
            let changed = epoch_slot.as_deref().is_some_and(|prev| prev != new_epoch);
            *epoch_slot = Some(new_epoch.to_string());
            changed
        } else {
            false
        };
        if epoch_changed {
            {
                let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
                for entry in held.values_mut() {
                    entry.server = None;
                    entry.line.clear();
                    entry.seeded_epoch = None;
                    entry.anchors.clear();
                }
            }
            self.system_roots
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
        }
        self.reconcile_seeded_epoch(new_epoch);
        *slot = Some(client.clone());
        Ok(client)
    }

    /// List semantic anchors registered on the OASP engine (`ctx.anchors`),
    /// optionally scoped to one server `ctx_id`.
    pub async fn list_anchors(&self, ctx_id: Option<&str>) -> Result<CtxAnchorListResult, Error> {
        let client = self.client().await.map_err(|(e, _)| e)?;
        client
            .ctx_anchors(ctx_id)
            .await
            .map_err(|e| self.redact_error(map_sdk_error(e).0))
    }

    /// Proactively promote a semantic anchor from L2/L3 into L1 HBM (`ctx.anchor.prefetch`).
    pub async fn prefetch_anchor(
        &self,
        params: CtxAnchorPrefetchParams,
    ) -> Result<CtxAnchorPrefetchResult, Error> {
        let client = self.client().await.map_err(|(e, _)| e)?;
        client
            .ctx_anchor_prefetch(params)
            .await
            .map_err(|e| self.redact_error(map_sdk_error(e).0))
    }

    /// Drop (and optionally unpin) a semantic anchor by `boundary_id` (`ctx.anchor.drop`).
    pub async fn drop_anchor(
        &self,
        params: CtxAnchorDropParams,
    ) -> Result<CtxAnchorDropResult, Error> {
        let client = self.client().await.map_err(|(e, _)| e)?;
        client
            .ctx_anchor_drop(params)
            .await
            .map_err(|e| self.redact_error(map_sdk_error(e).0))
    }

    /// Fork a new logical context directly from a registered semantic `boundary_id`
    /// (`ctx.fork` with `parent_ctx_id` / `anchor_id`), returning a logical `context_id`
    /// ready for subsequent `Request`s.
    pub async fn fork_from_anchor(
        &self,
        boundary_id: &str,
        system: String,
        tools: Vec<ToolSpec>,
        sent: Vec<Message>,
    ) -> Result<String, Error> {
        let client = self.client().await.map_err(|(e, _)| e)?;
        let forked = client
            .ctx_fork(CtxForkParams {
                parent_ctx_id: Some(boundary_id.to_string()),
                anchor_id: Some(boundary_id.to_string()),
                model: Some(self.model.to_string()),
                semantic_auto: self
                    .supports_semantic_v1()
                    .then(SemanticAutoConfig::default_agentic),
                ..Default::default()
            })
            .await
            .map_err(|e| self.redact_error(map_sdk_error(e).0))?;
        let id = Self::next_context_id();
        let held = Held {
            server: Some(forked.ctx_id.clone()),
            line: vec![forked.ctx_id],
            system,
            tools,
            sent,
            seeded_epoch: None,
            group_id: None,
            anchors: forked.anchors,
            last_used: 0,
        };
        self.insert_held(id.clone(), held).await;
        Ok(id)
    }

    /// Create an OASP correlated task group (`all`, `race`, or `quorum`).
    pub async fn create_group(
        &self,
        params: GroupCreateParams,
    ) -> Result<GroupCreateResult, Error> {
        let client = self.client().await.map_err(|(e, _)| e)?;
        client
            .group_create(params)
            .await
            .map_err(|e| self.redact_error(map_sdk_error(e).0))
    }

    /// Seal a group so no further members can join.
    pub async fn seal_group(&self, group_id: &str) -> Result<GroupSealResult, Error> {
        let client = self.client().await.map_err(|(e, _)| e)?;
        client
            .group_seal(group_id)
            .await
            .map_err(|e| self.redact_error(map_sdk_error(e).0))
    }

    /// Query the current status of a task group.
    pub async fn group_status(&self, group_id: &str) -> Result<GroupStatusResult, Error> {
        let client = self.client().await.map_err(|(e, _)| e)?;
        client
            .group_status(group_id)
            .await
            .map_err(|e| self.redact_error(map_sdk_error(e).0))
    }

    /// Cancel all active tasks in a group.
    pub async fn cancel_group(
        &self,
        group_id: &str,
        reason: Option<&str>,
    ) -> Result<GroupCancelResult, Error> {
        let client = self.client().await.map_err(|(e, _)| e)?;
        client
            .group_cancel(group_id, reason)
            .await
            .map_err(|e| self.redact_error(map_sdk_error(e).0))
    }

    /// Subscribe to server-pushed `group/event` notifications on the live connection.
    pub async fn subscribe_group_events(&self) -> Result<broadcast::Receiver<GroupEvent>, Error> {
        let client = self.client().await.map_err(|(e, _)| e)?;
        Ok(client.subscribe_group_events())
    }

    /// Return the negotiated OASP capability profiles from `oasp/hello`.
    pub async fn accepted_profiles(&self) -> Result<Vec<String>, Error> {
        let client = self.client().await.map_err(|(e, _)| e)?;
        Ok(client.hello().accepted_profiles.clone())
    }

    /// The server context this request continues: either one this provider
    /// already holds (with the count of messages already on the server), or an
    /// externally pre-warmed root context (`OASP_SHARED_CTX_ID`) on Turn 1.
    fn reuse(&self, request: &Request) -> Option<Reuse> {
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(id) = request.context_id.as_ref()
            && let Some(entry) = held.get_mut(id)
        {
            if let Some(server) = entry.server.clone() {
                let known = entry.sent.len();
                if entry.system == request.system
                    && entry.tools == request.tools
                    && request.messages.len() > known
                    && request.messages[..known] == entry.sent[..]
                {
                    entry.last_used = self.next_held_tick();
                    return Some(Reuse::Held(server, known));
                }
            }
            if entry.line.is_empty()
                && let Some(shared) = self.set.shared_ctx.clone()
            {
                entry.last_used = self.next_held_tick();
                return Some(Reuse::Shared(shared));
            }
            return None;
        }
        if request.context_id.is_none()
            && request.messages.len() == 1
            && let Some(shared) = self.set.shared_ctx.clone()
        {
            return Some(Reuse::Shared(shared));
        }
        None
    }

    /// Run one task to its end, forwarding what it yields. A request that
    /// continues a held context is sent as that context and the new
    /// messages; when the server will not take it that way, it is sent whole.
    pub(crate) async fn attempt(
        &self,
        request: &Request,
        tx: &mpsc::Sender<Result<Event, Error>>,
    ) -> Result<(), (Error, Option<Duration>)> {
        // Ensure the connection (and its negotiated `engine_epoch_id`) is up to
        // date BEFORE deciding whether to reuse a cached server context so a
        // server restart immediately drops stale continuation handles.
        let client = self
            .client()
            .await
            .map_err(|(error, retry)| (self.redact_error(error), retry))?;
        let Some(reuse) = self.reuse(request) else {
            return self
                .run(client, request, None, tx)
                .await
                .map_err(|(error, retry, _)| (self.redact_error(error), retry));
        };
        let reused_system_root = match &reuse {
            Reuse::Held(server, 0) => Some(server.clone()),
            _ => None,
        };
        let (error, retry, forwarded) = match self.run(client, request, Some(reuse), tx).await {
            Ok(()) => return Ok(()),
            Err(failed) => failed,
        };
        if forwarded {
            return Err((self.redact_error(error), retry));
        }
        // Transient overload/network errors and auth/group refusals do not mean the
        // held server context is gone: preserve warm KV cache for the retry.
        let settled = matches!(
            error,
            Error::Http {
                status: 401 | 409,
                ..
            }
        );
        if error.is_retryable() || settled {
            return Err((self.redact_error(error), retry));
        }
        // For context overflow or server refusal of the continued context, clear the
        // held continuation before returning or retrying whole so the next attempt
        // does not lean on that context.
        if let Some(id) = &request.context_id
            && let Some(held) = self
                .held
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_mut(id)
        {
            // Its line is kept by name, to be freed when a reply replaces it.
            *held = Held {
                line: std::mem::take(&mut held.line),
                group_id: held.group_id.clone(),
                last_used: self.next_held_tick(),
                ..Held::default()
            };
        }
        if error.context_overflow() {
            return Err((self.redact_error(error), retry));
        }
        if let Some(stale_root) = reused_system_root {
            self.system_roots
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|entry| entry.server_ctx_id != stale_root);
        }
        let client = self
            .client()
            .await
            .map_err(|(error, retry)| (self.redact_error(error), retry))?;
        self.run(client, request, None, tx)
            .await
            .map_err(|(error, retry, _)| (self.redact_error(error), retry))
    }

    /// The error comes with an optional server-specified retry delay and whether
    /// anything had been forwarded before it.
    async fn run(
        &self,
        mut client: OaspClient,
        request: &Request,
        reuse: Option<Reuse>,
        tx: &mpsc::Sender<Result<Event, Error>>,
    ) -> Result<(), (Error, Option<Duration>, bool)> {
        let before = |(error, retry)| (error, retry, false);
        let submit_epoch = client.engine_epoch_id().to_string();
        let semantic_v1 = client
            .hello()
            .accepted_profiles
            .iter()
            .any(|p| p == PROFILE_SEMANTIC_V1);
        let mut params = build_submit_params_typed(
            &self.model,
            request,
            &self.set,
            reuse.as_ref(),
            Some(next_idempotency_key()),
            semantic_v1 || self.supports_semantic_v1(),
        );
        // A truncation retry can raise the request budget, and a failover
        // can switch deployments after the caller chose its turn budget.
        if let Some(cap) = advertised_model(client.hello(), &self.model).and_then(advertised_output)
            && let Some(max) = params
                .generation
                .as_mut()
                .and_then(|g| g.max_output_tokens.as_mut())
        {
            *max = (*max).min(cap);
        }
        if let Some(ctx_group) = request.context_id.as_deref().and_then(|id| {
            self.held
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(id)
                .and_then(|entry| entry.group_id.clone())
        }) {
            params.group_id = Some(ctx_group);
        }
        let requested_max_output = params
            .generation
            .as_ref()
            .and_then(|g| g.max_output_tokens)
            .unwrap_or(0);
        // How much is sent for this reply: the JSON of the params of
        // task.submit, which on a continued context hold only what is new.
        let sent = serde_json::to_string(&params).map(|s| s.len()).unwrap_or(0);
        let handle = client
            .task_submit(params)
            .await
            .map_err(|e| before(map_sdk_error(e)))?;
        let task = handle.submit.task_id.clone();
        // Stops the task when this future is dropped before the task ended,
        // as it is when nobody listens to the stream any more.
        let mut running = Running {
            client: client.clone(),
            task: task.clone(),
            live: true,
        };
        let mut incoming = if handle.submit.deduplicated && !task.is_empty() {
            client
                .task_attach(&task, 0)
                .await
                .map_err(|e| before(map_sdk_error(e)))?
                .events
        } else {
            handle.events
        };

        let (mut decoder, mut out, mut forwarded, mut attached) = (
            OaspDecoder::with_max_output(requested_max_output),
            Vec::new(),
            false,
            false,
        );
        // The context the task left, from its last event.
        let mut left = None;
        let mut left_anchors: Vec<SemanticAnchor> = Vec::new();
        loop {
            let next = tokio::time::timeout(RPC_TIMEOUT, incoming.next_event()).await;
            let event = match next {
                Err(_) => {
                    let error = if forwarded {
                        Error::StreamIdle
                    } else {
                        Error::Interrupted("OASP stream read timed out".into())
                    };
                    return Err((error, None, forwarded));
                }
                Ok(Some(event)) => event,
                // The connection went away. The task may still be running:
                // ask once, on a new connection, for the events after the last.
                Ok(None) if !attached && !task.is_empty() => {
                    attached = true;
                    client = self
                        .client()
                        .await
                        .map_err(|(error, retry)| (error, retry, forwarded))?;
                    let reconnect_epoch = client.engine_epoch_id();
                    if !submit_epoch.is_empty()
                        && !reconnect_epoch.is_empty()
                        && reconnect_epoch != submit_epoch
                    {
                        running.live = false;
                        return Err((
                            Error::Interrupted(format!(
                                "OASP engine restarted ({submit_epoch} -> {reconnect_epoch}) during stream"
                            )),
                            None,
                            forwarded,
                        ));
                    }
                    running.client = client.clone();
                    match client.task_attach(&task, decoder.last_seq).await {
                        Ok(reattached) => {
                            incoming = reattached.events;
                            continue;
                        }
                        Err(sdk_err) => {
                            if sdk_err.rpc_code() == Some(OaspErrorCode::TaskNotFound) {
                                // Server lost the in-flight task across reconnect (-32011):
                                // classify as retryable interruption so the caller can retry fresh.
                                running.live = false;
                                return Err((
                                    Error::Interrupted(format!(
                                        "OASP task missing on attach: {sdk_err}"
                                    )),
                                    None,
                                    forwarded,
                                ));
                            }
                            let (mapped, retry) = map_sdk_error(sdk_err);
                            return Err((mapped, retry, forwarded));
                        }
                    }
                }
                Ok(None) => {
                    let message = "OASP stream closed before task.completed";
                    return Err((Error::Interrupted(message.into()), None, forwarded));
                }
            };
            let pushed = decoder.push_event(&event, &mut out);
            // An event the decoder ends on, well or badly, ended the task.
            if matches!(pushed, Ok(true) | Err(_)) {
                running.live = false;
            }
            let done = pushed.map_err(|e| (e, None, forwarded))?;
            if done {
                // Telemetry is sent only after the remote task has ended.
                let context = event.output_ctx_id.as_deref();
                left = context.map(str::to_string);
                let checkpoint = event
                    .usage
                    .as_ref()
                    .and_then(|u| u.semantic_checkpoint.clone());
                if let Some(ref cp) = checkpoint
                    && !cp.anchors.is_empty()
                {
                    left_anchors = cp.anchors.clone();
                }
                let timing_val = event
                    .timing
                    .as_ref()
                    .and_then(|t| serde_json::to_value(t).ok())
                    .unwrap_or(Value::Null);
                let mut telemetry = json!({
                    "task_id": task,
                    "output_ctx_id": context,
                    "continued_ctx_id": reuse.as_ref().map(Reuse::ctx_id),
                    "messages_sent": request.messages.len() - reuse.as_ref().map_or(0, Reuse::known),
                    "max_output_tokens": requested_max_output,
                    "model": self.model(),
                    "reattached": attached,
                    "request_bytes": sent,
                    "timing": timing_val,
                });
                if let Some(ref cp) = checkpoint
                    && let Some(obj) = telemetry.as_object_mut()
                {
                    obj.insert(
                        "semantic_checkpoint".into(),
                        json!({
                            "restored_boundary_id": cp.restored_boundary_id,
                            "restored_prefix_tokens": cp.restored_prefix_tokens,
                            "re_prefill_tokens": cp.re_prefill_tokens,
                            "anchor_count": cp.anchors.len(),
                        }),
                    );
                }
                if tx.send(Ok(Event::Telemetry(telemetry))).await.is_err() {
                    return Ok(());
                }
            }
            for item in out.drain(..) {
                // The context now holds the request and this reply.
                if let (Event::Done { blocks, .. }, Some(id)) = (&item, &request.context_id)
                    && let Some(server) = left.take()
                    && let Some(held) = self
                        .held
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get_mut(id)
                {
                    // A reply to a whole request starts a new line; the one
                    // it replaces, as after a rewritten history, is freed.
                    if reuse.is_none() {
                        self.free(client.clone(), std::mem::take(&mut held.line));
                    }
                    held.line.push(server.clone());
                    held.server = Some(server);
                    held.system.clone_from(&request.system);
                    held.tools.clone_from(&request.tools);
                    held.sent.clone_from(&request.messages);
                    held.sent.push(Message {
                        role: Role::Assistant,
                        blocks: blocks.clone(),
                    });
                    held.seeded_epoch = None;
                    if !left_anchors.is_empty() {
                        held.anchors = std::mem::take(&mut left_anchors);
                    }
                    held.last_used = self.next_held_tick();
                }
                forwarded = true;
                if tx.send(Ok(item)).await.is_err() {
                    // This return and the outer send.closed() branch both drop
                    // Running. It cancels a live task exactly once.
                    return Ok(());
                }
            }
            if done {
                return Ok(());
            }
        }
    }
}

/// A task in flight. Dropped while still live, it asks the server to stop it.
struct Running {
    client: OaspClient,
    task: String,
    live: bool,
}

impl Drop for Running {
    fn drop(&mut self) {
        if !self.live || self.task.is_empty() {
            return;
        }
        let (client, task) = (self.client.clone(), std::mem::take(&mut self.task));
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ = client.task_cancel(&task, None).await;
            });
        }
    }
}

impl OaspProvider {
    /// Drop a line of contexts on the server, without waiting for the
    /// answer; a request does not wait for it and does not fail with it.
    fn free(&self, client: OaspClient, line: Vec<String>) {
        if line.is_empty() {
            return;
        }
        tokio::spawn(async move {
            let _ = Self::drop_line(&client, line).await;
        });
    }

    /// Drop the contexts of a line strictly newest-to-oldest so each child is
    /// removed before its parent (avoiding `"ctx has children"` rejections).
    /// A refusal on one context does not stop dropping older ones; the first
    /// refusal is returned to the caller.
    async fn drop_line(client: &OaspClient, line: Vec<String>) -> Result<(), Error> {
        let mut first_error = None;
        for context in line.into_iter().rev() {
            if let Err(err) = client.ctx_drop(&context, false).await
                && first_error.is_none()
            {
                first_error = Some(map_sdk_error(err).0);
            }
        }
        match first_error {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    /// The server context a caller's context stands for, once a reply has left one.
    fn server(&self, id: &str) -> Option<String> {
        let mut map = self.held.lock().unwrap_or_else(|e| e.into_inner());
        let held = map.get_mut(id)?;
        let server = held.server.clone()?;
        held.last_used = self.next_held_tick();
        Some(server)
    }

    async fn insert_held(&self, id: String, mut held: Held) {
        let evicted = {
            let mut map = self.held.lock().unwrap_or_else(|e| e.into_inner());
            let mut evicted = Vec::new();
            while map.len() >= MAX_HELD_CONTEXTS {
                let Some(oldest) = map
                    .iter()
                    .min_by_key(|(_, entry)| entry.last_used)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                if let Some(removed) = map.remove(&oldest)
                    && !removed.line.is_empty()
                {
                    evicted.push(removed.line);
                }
            }
            held.last_used = self.next_held_tick();
            map.insert(id, held);
            evicted
        };
        if !evicted.is_empty()
            && let Some(client) = self
                .client
                .lock()
                .await
                .as_ref()
                .filter(|c| !c.is_closed())
                .cloned()
        {
            for line in evicted {
                self.free(client.clone(), line);
            }
        }
    }
}

impl SessionControl for OaspProvider {
    fn create_context<'a>(
        &'a self,
        parent: Option<&'a str>,
    ) -> BoxFuture<'a, Result<String, Error>> {
        Box::pin(async move {
            let id = Self::next_context_id();
            let parent = parent.and_then(|parent| {
                let mut map = self.held.lock().unwrap_or_else(|e| e.into_inner());
                let entry = map.get_mut(parent)?;
                entry.last_used = self.next_held_tick();
                Some(entry.clone())
            });
            let mut held = Held::default();
            // A fresh context needs no call: the first reply creates it.
            if let Some(Held {
                server: Some(server),
                system,
                tools,
                sent,
                ..
            }) = parent
            {
                let client = self.client().await.map_err(|(e, _)| e)?;
                let sem = self.supports_semantic_v1()
                    || client
                        .hello()
                        .accepted_profiles
                        .iter()
                        .any(|p| p == PROFILE_SEMANTIC_V1);
                let est =
                    estimate_system_tools_tokens(&system, &tools) + estimate_messages_tokens(&sent);
                let forked = client
                    .ctx_fork(CtxForkParams {
                        parent_ctx_id: Some(server),
                        semantic_boundaries: sem.then(|| {
                            vec![SemanticBoundary::branch_point(
                                format!("octos_branch_{id}"),
                                est,
                            )]
                        }),
                        semantic_auto: sem.then(SemanticAutoConfig::default_agentic),
                        ..Default::default()
                    })
                    .await
                    .map_err(|e| self.redact_error(map_sdk_error(e).0))?;
                held = Held {
                    server: Some(forked.ctx_id.clone()),
                    line: vec![forked.ctx_id],
                    system,
                    tools,
                    sent,
                    seeded_epoch: None,
                    group_id: None,
                    anchors: forked.anchors,
                    last_used: 0,
                };
            }
            self.insert_held(id.clone(), held).await;
            Ok(id)
        })
    }

    fn create_context_with_system_root<'a>(
        &'a self,
        system: &'a str,
        tools: &'a [ToolSpec],
    ) -> BoxFuture<'a, Result<Option<String>, Error>> {
        Box::pin(async move {
            let client = self.client().await.map_err(|(e, _)| e)?;
            let sem = self.supports_semantic_v1();
            let epoch = client.engine_epoch_id().to_string();
            let cached = {
                let mut roots = self.system_roots.lock().unwrap_or_else(|e| e.into_inner());
                roots
                    .iter_mut()
                    .find(|entry| {
                        entry.engine_epoch_id == epoch
                            && entry.system == system
                            && entry.tools == tools
                    })
                    .map(|entry| {
                        entry.last_used = self.next_held_tick();
                        (entry.server_ctx_id.clone(), entry.boundary_id.clone())
                    })
            };
            let (root_ctx_id, root_anchors) = match cached {
                Some((root_ctx_id, boundary_id)) => {
                    let anchors = boundary_id
                        .map(|bid| {
                            vec![SemanticAnchor {
                                boundary_id: bid,
                                ctx_id: Some(root_ctx_id.clone()),
                                kind: Some(SemanticBoundaryKind::ImmutablePrefix),
                                tier: Some(KvTier::L2),
                                has_state: true,
                                ..Default::default()
                            }]
                        })
                        .unwrap_or_default();
                    (root_ctx_id, anchors)
                }
                None => {
                    let semantic_v1 = sem
                        || client
                            .hello()
                            .accepted_profiles
                            .iter()
                            .any(|p| p == PROFILE_SEMANTIC_V1);
                    let tick = self.next_held_tick();
                    let declared_boundary = semantic_v1.then(|| format!("octos_sys_root_{tick}"));
                    let sys_est = estimate_system_tools_tokens(system, tools);
                    let forked = client
                        .ctx_fork(CtxForkParams {
                            model: Some(self.model.to_string()),
                            instructions: (!system.is_empty()).then(|| system.to_string()),
                            tools: encode_tools(tools),
                            warm: Some(WarmMode::Eager),
                            semantic_boundaries: declared_boundary.as_ref().map(|bid| {
                                vec![
                                    SemanticBoundary::immutable_prefix(bid.clone(), sys_est)
                                        .with_message_index(0),
                                ]
                            }),
                            semantic_auto: semantic_v1.then(SemanticAutoConfig::default_agentic),
                            ..Default::default()
                        })
                        .await
                        .map_err(|e| self.redact_error(map_sdk_error(e).0))?;
                    if forked.ctx_id.is_empty() {
                        return Ok(None);
                    }
                    let root_ctx_id = forked.ctx_id;
                    let materialized_boundary = forked
                        .anchors
                        .first()
                        .map(|a| a.boundary_id.clone())
                        .or(declared_boundary);
                    let mut evicted_roots: Vec<String> = Vec::new();
                    {
                        let mut roots = self.system_roots.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(existing) = roots
                            .iter_mut()
                            .find(|entry| entry.system == system && entry.tools == tools)
                        {
                            let old =
                                std::mem::replace(&mut existing.server_ctx_id, root_ctx_id.clone());
                            if !old.is_empty() && old != root_ctx_id {
                                evicted_roots.push(old);
                            }
                            existing.boundary_id = materialized_boundary;
                            existing.engine_epoch_id = epoch;
                            existing.last_used = tick;
                        } else {
                            while roots.len() >= MAX_SYSTEM_ROOTS {
                                if let Some((oldest_idx, _)) = roots
                                    .iter()
                                    .enumerate()
                                    .min_by_key(|(_, entry)| entry.last_used)
                                {
                                    let removed = roots.swap_remove(oldest_idx);
                                    if !removed.server_ctx_id.is_empty() {
                                        evicted_roots.push(removed.server_ctx_id);
                                    }
                                } else {
                                    break;
                                }
                            }
                            roots.push(SystemRoot {
                                system: system.to_string(),
                                tools: tools.to_vec(),
                                server_ctx_id: root_ctx_id.clone(),
                                boundary_id: materialized_boundary,
                                engine_epoch_id: epoch,
                                last_used: tick,
                            });
                        }
                    }
                    for evicted in evicted_roots {
                        let _ = tokio::time::timeout(
                            Duration::from_secs(5),
                            client.ctx_drop(&evicted, false),
                        )
                        .await;
                    }
                    (root_ctx_id, forked.anchors)
                }
            };
            let id = Self::next_context_id();
            // Keep `line` empty so dropping the child context only drops its
            // own Turn 1..N outputs and never drops the shared system root.
            let held = Held {
                server: Some(root_ctx_id),
                line: Vec::new(),
                system: system.to_string(),
                tools: tools.to_vec(),
                sent: Vec::new(),
                seeded_epoch: None,
                group_id: None,
                anchors: root_anchors,
                last_used: 0,
            };
            self.insert_held(id.clone(), held).await;
            Ok(Some(id))
        })
    }

    fn drop_context<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            let held = self
                .held
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(id);
            if let Some(held) = held.filter(|held| !held.line.is_empty()) {
                let client = self.client().await.map_err(|(e, _)| e)?;
                Self::drop_line(&client, held.line)
                    .await
                    .map_err(|e| self.redact_error(e))?;
            }
            Ok(())
        })
    }

    fn pin_context<'a>(&'a self, id: &'a str, ttl: Duration) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            if let Some(server) = self.server(id) {
                let client = self.client().await.map_err(|(e, _)| e)?;
                client
                    .ctx_pin(CtxPinParams {
                        ctx_id: server,
                        tier: None,
                        ttl_ms: Some(ttl.as_millis() as u64),
                    })
                    .await
                    .map_err(|e| self.redact_error(map_sdk_error(e).0))?;
            }
            Ok(())
        })
    }

    fn hint_tool_wait<'a>(
        &'a self,
        id: &'a str,
        eta: Duration,
    ) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            if let Some(server) = self.server(id) {
                let client = self.client().await.map_err(|(e, _)| e)?;
                client
                    .ctx_hint(CtxHintParams {
                        ctx_id: server,
                        state: CtxHintState::ToolWait,
                        eta_ms: Some(eta.as_millis() as u64),
                        target_tier: None,
                    })
                    .await
                    .map_err(|e| self.redact_error(map_sdk_error(e).0))?;
            }
            Ok(())
        })
    }

    fn prefetch_context<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            let target = {
                let mut map = self.held.lock().unwrap_or_else(|e| e.into_inner());
                map.get_mut(id).and_then(|entry| {
                    let server = entry.server.clone()?;
                    entry.last_used = self.next_held_tick();
                    let boundary_id = entry.anchors.last().map(|a| a.boundary_id.clone());
                    Some((server, boundary_id))
                })
            };
            let Some((server, boundary_id)) = target else {
                return Ok(());
            };
            let client = self.client().await.map_err(|(e, _)| e)?;
            if !self.supports_semantic_v1() {
                return Ok(());
            }
            client
                .ctx_anchor_prefetch(CtxAnchorPrefetchParams {
                    boundary_id,
                    ctx_id: Some(server),
                    target_tier: Some(KvTier::L1),
                    pin_ttl_ms: Some(60_000),
                })
                .await
                .map_err(|e| self.redact_error(map_sdk_error(e).0))?;
            Ok(())
        })
    }

    fn snapshot_context(&self, id: &str) -> Option<ContextSnapshot> {
        let (server_ctx_id, known_messages, system_tools_sha256, seeded_epoch) = {
            let held = self.held.lock().unwrap_or_else(|e| e.into_inner());
            let entry = held.get(id)?;
            let server = entry.server.clone()?;
            let digest = crate::system_tools_digest(&entry.system, &entry.tools);
            (server, entry.sent.len(), digest, entry.seeded_epoch.clone())
        };
        let engine_epoch_id = self
            .epoch
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .or(seeded_epoch)
            .unwrap_or_default();
        Some(ContextSnapshot {
            server_ctx_id,
            engine_epoch_id,
            known_messages,
            system_tools_sha256,
        })
    }

    fn seed_context(
        &self,
        id: &str,
        snapshot: ContextSnapshot,
        system: String,
        tools: Vec<ToolSpec>,
        sent: Vec<Message>,
    ) {
        if snapshot.server_ctx_id.is_empty()
            || snapshot.known_messages != sent.len()
            || snapshot.system_tools_sha256.is_empty()
            || snapshot.system_tools_sha256 != crate::system_tools_digest(&system, &tools)
        {
            return;
        }
        if let Some(current_epoch) = self
            .epoch
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_deref()
            && current_epoch != snapshot.engine_epoch_id
        {
            return;
        }
        let tick = self.next_held_tick();
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        let entry = held.entry(id.to_string()).or_default();
        entry.server = Some(snapshot.server_ctx_id);
        entry.line.clear();
        entry.system = system;
        entry.tools = tools;
        entry.sent = sent;
        entry.seeded_epoch = Some(snapshot.engine_epoch_id);
        entry.last_used = tick;
    }

    fn create_work_group<'a>(
        &'a self,
        expected_members: usize,
        straggler_boost: bool,
    ) -> BoxFuture<'a, Result<Option<String>, Error>> {
        Box::pin(async move {
            let result = self
                .create_group(GroupCreateParams {
                    expected_members: (expected_members > 0).then_some(expected_members),
                    straggler_boost: Some(straggler_boost),
                    ..GroupCreateParams::new(GroupPolicy::All)
                })
                .await?;
            Ok((!result.group_id.is_empty()).then_some(result.group_id))
        })
    }

    fn bind_context_group(&self, id: &str, group_id: &str) {
        if group_id.is_empty() {
            return;
        }
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = held.get_mut(id) {
            entry.group_id = Some(group_id.to_string());
        }
    }

    fn seal_work_group<'a>(&'a self, group_id: &'a str) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            if !group_id.is_empty() {
                let _ = self.seal_group(group_id).await?;
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{HttpProvider, LlmProvider, Options, Protocol, ToolSpec};
    use futures::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message as WsMessage;

    #[test]
    fn normalizes_http_and_ws_oasp_urls() {
        assert_eq!(
            normalize_ws_url("http://127.0.0.1:8000").unwrap().as_str(),
            "ws://127.0.0.1:8000/v1/oasp/ws"
        );
        assert_eq!(
            normalize_ws_url("https://llm.example.com/v1")
                .unwrap()
                .as_str(),
            "wss://llm.example.com/v1/oasp/ws"
        );
        assert_eq!(
            normalize_ws_url("ws://localhost:9000/v1/oasp/ws")
                .unwrap()
                .as_str(),
            "ws://localhost:9000/v1/oasp/ws"
        );
    }

    #[test]
    fn hello_limits_belong_to_the_selected_deployment() {
        let hello: oasp_sdk::HelloResult = serde_json::from_value(json!({
            "models": [
                { "id": "small", "context_window": 32768, "max_output_tokens": 8192 },
                { "id": "DeepSeek-V4.1-Flash", "context_window": 1048576 },
                { "id": "partial", "context_window": 0, "max_output_tokens": 2048 }
            ]
        }))
        .unwrap();
        let base = ModelLimits {
            context_window: 131_072,
            max_output_tokens: 128_000,
        };
        let small = limits_from_hello(&hello, "small", base);
        assert_eq!(
            (
                small.context_window,
                small.max_output_for_effort(Some(Effort::High))
            ),
            (32_768, 8_192)
        );
        let large = limits_from_hello(&hello, "deepseek-v4.1-flash", base);
        assert_eq!(large.context_window, 1_048_576);
        assert_eq!(large.max_output_tokens, base.max_output_tokens);
        assert_eq!(large.max_output_for_effort(Some(Effort::Medium)), 32_768);
        assert_eq!(
            limits_from_hello(&hello, "partial", base),
            ModelLimits {
                max_output_tokens: 2_048,
                ..base
            }
        );
        assert_eq!(limits_from_hello(&hello, "other", base), base);
        // A reconnect can change limits even when the model ID stays the same.
        let restarted: oasp_sdk::HelloResult = serde_json::from_value(json!({
            "models": [{ "id": "small", "context_window": 8192 }]
        }))
        .unwrap();
        let small = limits_from_hello(&restarted, "small", base);
        assert_eq!(small.context_window, 8_192);
        assert_eq!(small.max_output_for_effort(None), 8_192);
        assert_eq!(small.max_output_tokens, base.max_output_tokens);
    }

    #[test]
    fn encodes_oasp_request_with_reasoning_tools_and_effort() {
        let req = Request {
            system: "Be concise".into(),
            messages: vec![
                Message::text(Role::User, "check main.rs"),
                Message {
                    role: Role::Assistant,
                    blocks: vec![
                        Block::Reasoning {
                            text: "Inspecting".into(),
                            signature: None,
                        },
                        Block::ToolCall(ToolCall {
                            id: "call_1".into(),
                            name: "read_file".into(),
                            arguments: json!({"path": "main.rs"}),
                            signature: None,
                            invalid_arguments: false,
                        }),
                    ],
                },
                Message {
                    role: Role::User,
                    blocks: vec![Block::ToolResult {
                        id: "call_1".into(),
                        name: "read_file".into(),
                        content: vec![Block::Text {
                            text: "fn main() {}".into(),
                        }],
                        is_error: false,
                    }],
                },
            ],
            tools: vec![ToolSpec {
                name: "read_file".into(),
                description: "Read".into(),
                parameters: json!({"type": "object"}),
            }],
            options: Options {
                max_output_tokens: 4096,
                effort: Some(Effort::High),
                ..Options::default()
            },
            context_id: None,
        };
        let p = build_submit_params("deepseek-r1", &req);
        assert_eq!(p["model"], "deepseek-r1");
        assert_eq!(p["instructions"], "Be concise");
        assert_eq!(p["generation"]["reasoning_effort"], "high");
        let delta = p["delta"].as_array().unwrap();
        assert_eq!(
            (
                &delta[0]["role"],
                &delta[1]["type"],
                &delta[2]["type"],
                &delta[3]["type"]
            ),
            (
                &json!("user"),
                &json!("reasoning"),
                &json!("function_call"),
                &json!("function_call_output")
            )
        );
    }

    #[test]
    fn decodes_streaming_reasoning_text_tool_calls_and_cache_usage() {
        let (mut dec, mut evs) = (OaspDecoder::default(), Vec::new());
        for frame in [
            json!({"type": "task.delta", "seq": 1, "kind": "reasoning", "delta": "thinking..."}),
            json!({"type": "task.delta", "seq": 1, "kind": "reasoning", "delta": "dup"}),
            json!({"type": "task.delta", "seq": 2, "kind": "text", "delta": "Checking now."}),
            json!({"type": "task.delta", "seq": 3, "kind": "tool_call_start", "item": {"type": "function_call", "id": "fc_1", "call_id": "call_9", "name": "read_file", "arguments": "{\"path\":"}}),
            json!({"type": "task.delta", "seq": 4, "kind": "tool_call_args", "item_id": "fc_1", "delta": "\"lib.rs\"}"}),
        ] {
            assert!(!dec.push(&frame, &mut evs).unwrap());
        }
        assert!(dec.push(&json!({"type": "task.completed", "seq": 5, "status": "completed", "usage": {"input_tokens": 1000, "output_tokens": 120, "input_tokens_details": {"cached_tokens": 700, "cache_write_tokens": 100}}}), &mut evs).unwrap());
        assert!(
            evs.iter()
                .any(|e| matches!(e, Event::ReasoningDelta(r) if r == "thinking..."))
        );
        assert!(
            evs.iter()
                .any(|e| matches!(e, Event::TextDelta(t) if t == "Checking now."))
        );
        assert!(evs.iter().any(|e| matches!(e, Event::Usage(u) if u.input_tokens == 300 && u.output_tokens == 120 && u.cache_read_tokens == 700)));
        assert!(evs.iter().any(|e| matches!(e, Event::Done { reason: StopReason::ToolUse, blocks } if blocks.iter().any(|b| matches!(b, Block::ToolCall(tc) if tc.id == "call_9" && tc.arguments["path"] == "lib.rs")))));
    }

    #[test]
    fn decoder_maps_truncated_tool_args_at_output_cap_to_max_tokens() {
        let mut dec = OaspDecoder::with_max_output(16_384);
        let mut evs = Vec::new();
        assert!(!dec.push(&json!({"type": "task.delta", "seq": 1, "kind": "tool_call_start", "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "write_file", "arguments": ""}}), &mut evs).unwrap());
        assert!(!dec.push(&json!({"type": "task.delta", "seq": 2, "kind": "tool_call_args", "item_id": "fc_1", "delta": "{\"path\":\"report.md\",\"content\":\"unterminated"}), &mut evs).unwrap());
        assert!(dec.push(&json!({"type": "task.completed", "seq": 3, "status": "completed", "usage": {"input_tokens": 5000, "output_tokens": 16384}}), &mut evs).unwrap());
        assert!(evs.iter().any(|e| matches!(
            e,
            Event::Done {
                reason: StopReason::MaxTokens,
                blocks
            } if blocks.iter().any(|b| matches!(b, Block::ToolCall(tc) if tc.invalid_arguments))
        )));
    }

    #[tokio::test]
    async fn what_the_process_sets_goes_on_every_task() {
        let var = |pairs: &'static [(&str, &str)]| {
            move |name: &str| {
                let found = pairs.iter().find(|(key, _)| *key == name);
                found.map(|(_, value)| value.to_string())
            }
        };
        // What a variable cannot take is not applied, and the rest is.
        let (unset, ignored) = Overrides::read(var(&[
            ("OASP_GROUP_ID", " "),
            ("OASP_SHARED_CTX_ID", " "),
            ("OASP_SEED", "x"),
            ("OASP_TEMPERATURE", "1e309"),
            ("OASP_SCHEDULE_CLASS", "urgent"),
            ("OASP_PRIORITY", "256"),
        ]));
        let names = [
            "OASP_SEED",
            "OASP_TEMPERATURE",
            "OASP_SCHEDULE_CLASS",
            "OASP_PRIORITY",
        ];
        assert_eq!((&unset, &ignored[..]), (&Overrides::default(), &names[..]));
        let mut req_defaults = ask(None, &[(USER, "zero")]);
        (req_defaults.options.temperature, req_defaults.options.top_p) = (Some(1.0), Some(0.9));
        let typed = build_submit_params_typed("qwen4", &req_defaults, &unset, None, None, false);
        let generation = typed.generation.unwrap();
        assert_eq!(generation.temperature, Some(1.0));
        assert_eq!(generation.top_p, Some(0.9));

        let (set, ignored) = Overrides::read(var(&[
            ("OASP_GROUP_ID", "grp"),
            ("OASP_SEED", "777"),
            ("OASP_TEMPERATURE", "0.3"),
            ("OASP_SCHEDULE_CLASS", "Interactive"),
            ("OASP_PRIORITY", "210"),
        ]));
        assert!(ignored.is_empty());
        // As a server is sent it, with what the request asks for besides.
        let (provider, calls) = serve_with(Some(set), answering()).await;
        let mut request = ask(None, &[(USER, "one")]);
        (request.options.temperature, request.options.top_p) = (Some(1.0), Some(0.9));
        let _: Vec<_> = provider.stream(request).collect().await;
        let params = &called(&calls, "task.submit")[0].1;
        assert_eq!(params["group_id"], "grp");
        assert_eq!(params["generation"]["seed"], 777);
        assert_eq!(params["generation"]["temperature"], json!(0.3));
        assert!(params["generation"].get("top_p").is_some());
        assert_eq!(
            params["schedule"],
            json!({"class": "interactive", "priority": 210})
        );
    }

    #[tokio::test]
    async fn shared_ctx_id_chains_turn_one_falls_back_on_missing_and_is_never_dropped() {
        let shared = Overrides {
            shared_ctx: Some("ctx-shared-root".into()),
            ..Overrides::default()
        };
        // (a) Turn 1 uses shared_ctx without instructions, Turn 2 chains off Turn 1's output_ctx_id,
        // and drop_context only drops Turn 1/2 contexts (never the external shared root).
        let (provider, calls) = serve_with(Some(shared.clone()), answering()).await;
        let control = provider.control().unwrap();
        let ctx = control.create_context(None).await.unwrap();
        let mut req1 = ask(Some(&ctx), &[(USER, "one")]);
        req1.system = "system prompt".into();
        let _: Vec<_> = provider.stream(req1).collect().await;
        let mut req2 = ask(
            Some(&ctx),
            &[(USER, "one"), (ASSISTANT, "ok"), (USER, "two")],
        );
        req2.system = "system prompt".into();
        let _: Vec<_> = provider.stream(req2).collect().await;
        control.drop_context(&ctx).await.unwrap();

        let submits = called(&calls, "task.submit");
        assert_eq!(submits[0].1["ctx_id"], "ctx-shared-root");
        assert!(submits[0].1.get("instructions").is_none());
        assert_eq!(submits[1].1["ctx_id"], "srv1");
        assert_eq!(submits[1].1["delta"].as_array().unwrap().len(), 1);
        let drops = called(&calls, "ctx.drop");
        let dropped: Vec<&str> = drops
            .iter()
            .filter_map(|(_, p)| p["ctx_id"].as_str())
            .collect();
        assert!(!dropped.contains(&"ctx-shared-root"));
        assert!(dropped.contains(&"srv1"));
        assert!(dropped.contains(&"srv2"));

        // (b) If the server returns -32010 (context not found) for shared_ctx, retry whole with instructions.
        let (provider2, calls2) = serve_with(Some(shared), |_, req| {
            if req["method"] == "task.submit" && req["params"]["ctx_id"] == "ctx-shared-root" {
                vec![Do::Send(json!({
                    "jsonrpc": "2.0",
                    "id": req["id"],
                    "error": {"code": -32010, "message": "context not found"},
                }))]
            } else {
                vec![
                    result(req, json!({"task_id": "t-ok"})),
                    text("t-ok", 1, "ok"),
                    completed("t-ok", 2, "srv-fresh"),
                ]
            }
        })
        .await;
        let mut req = ask(None, &[(USER, "one")]);
        req.system = "system prompt".into();
        let events: Vec<_> = provider2.stream(req).collect().await;
        assert!(events.iter().any(|e| matches!(e, Ok(Event::Done { .. }))));
        let submits2 = called(&calls2, "task.submit");
        assert_eq!(submits2.len(), 2);
        assert_eq!(submits2[0].1["ctx_id"], "ctx-shared-root");
        assert!(submits2[0].1.get("instructions").is_none());
        assert!(submits2[1].1.get("ctx_id").is_none());
        assert_eq!(submits2[1].1["instructions"], "system prompt");
    }

    #[test]
    fn classifies_oasp_and_deepseek_overflow_and_retryable_errors() {
        let e1 = map_rpc_error(OASP_CODE_CONTEXT_LENGTH_EXCEEDED, "too many tokens");
        assert!(e1.context_overflow() && !e1.is_retryable());
        assert!(map_rpc_error(OASP_CODE_CONTEXT_WINDOW_EXCEEDED, "window full").context_overflow());
        assert!(
            classify_terminal_error(
                &json!({"type": "task.failed", "message": "DeepSeek payload_too_large"})
            )
            .context_overflow()
        );
        assert!(map_rpc_error(OASP_CODE_OVERLOADED_SHED, "busy").is_retryable());
        assert!(classify_terminal_error(&json!({"type": "task.deadline_missed"})).is_retryable());
        // Codes as the protocol numbers them: -32020 is the missed deadline,
        // and what cannot succeed when asked again is not asked again.
        assert!(map_rpc_error(-32020, "ttft deadline unachievable").is_retryable());
        for code in [-32003, -32010, -32011, -32012, -32014, -32030] {
            let error = map_rpc_error(code, "no");
            assert!(!error.is_retryable() && !error.context_overflow(), "{code}");
        }
        let shed = json!({"type": "task.cancelled", "code": OASP_CODE_OVERLOADED_SHED});
        assert!(classify_terminal_error(&shed).is_retryable());
        let cancelled = json!({"type": "task.cancelled", "reason": "group_resolved"});
        assert!(!classify_terminal_error(&cancelled).is_retryable());
        for (code, message) in [
            (
                -32602,
                "Prompt has 110496 tokens, which exceeds max_model_len=110464",
            ),
            (-32602, "request payload too large"),
            (
                -32603,
                "upstream failed: context_length_exceeded (110496 > 110464)",
            ),
        ] {
            assert!(map_rpc_error(code, message).context_overflow(), "{code}");
        }
    }

    #[tokio::test]
    async fn loopback_websocket_oasp_provider_roundtrip() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let _ = ws.next().await.unwrap().unwrap();
            ws.send(WsMessage::Text(
                json!({"jsonrpc": "2.0", "id": 1, "result": {"protocol": OASP_PROTOCOL_VERSION}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            let _ = ws.next().await.unwrap().unwrap();
            ws.send(WsMessage::Text(
                json!({"jsonrpc": "2.0", "id": 2, "result": {"task_id": "t_1"}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            ws.send(WsMessage::Text(json!({"jsonrpc": "2.0", "method": "task/event", "params": {"type": "task.delta", "task_id": "t_1", "seq": 1, "kind": "text", "delta": "hi from oasp"}}).to_string().into())).await.unwrap();
            ws.send(WsMessage::Text(json!({"jsonrpc": "2.0", "method": "task/event", "params": {"type": "task.completed", "task_id": "t_1", "seq": 2, "status": "completed", "usage": {"input_tokens": 50, "output_tokens": 10, "input_tokens_details": {"cached_tokens": 20}}}}).to_string().into())).await.unwrap();
        });
        let provider = HttpProvider::new(
            Protocol::Oasp,
            &format!("http://{addr}"),
            Some("test-key".into()),
            "qwen4",
        )
        .unwrap();
        let req = Request {
            system: "sys".into(),
            messages: vec![Message::text(Role::User, "hello")],
            tools: Vec::new(),
            options: Options::default(),
            context_id: None,
        };
        let evs: Vec<_> = provider.stream(req).collect().await;
        assert!(
            evs.iter()
                .any(|e| matches!(e, Ok(Event::TextDelta(t)) if t == "hi from oasp"))
        );
        assert!(evs.iter().any(|e| matches!(e, Ok(Event::Usage(u)) if u.input_tokens == 30 && u.cache_read_tokens == 20)));
        assert!(evs.iter().any(|e| matches!(
            e,
            Ok(Event::Done {
                reason: StopReason::EndTurn,
                ..
            })
        )));
        server.await.unwrap();
    }

    /// What a scripted server does about a call.
    enum Do {
        Send(Value),
        Pause(Duration),
        Close,
    }

    type Calls = Arc<Mutex<Vec<(usize, Value)>>>;

    fn result(call: &Value, result: Value) -> Do {
        Do::Send(json!({"jsonrpc": "2.0", "id": call["id"], "result": result}))
    }

    fn event(params: Value) -> Do {
        Do::Send(json!({"jsonrpc": "2.0", "method": "task/event", "params": params}))
    }

    fn text(task: &str, seq: u64, text: &str) -> Do {
        event(
            json!({"type": "task.delta", "task_id": task, "seq": seq, "kind": "text", "delta": text}),
        )
    }

    fn completed(task: &str, seq: u64, context: &str) -> Do {
        event(
            json!({"type": "task.completed", "task_id": task, "seq": seq, "status": "completed",
            "output_ctx_id": context, "timing": {"queue_ms": 3},
            "usage": {"input_tokens": 5, "output_tokens": 1}}),
        )
    }

    /// A server that greets, records every call with the number of the
    /// connection it came on, and answers the rest as `script` says.
    async fn serve(
        script: impl Fn(usize, &Value) -> Vec<Do> + Send + Sync + 'static,
    ) -> (HttpProvider, Calls) {
        serve_with(None, script).await
    }

    async fn serve_with(
        set: Option<Overrides>,
        script: impl Fn(usize, &Value) -> Vec<Do> + Send + Sync + 'static,
    ) -> (HttpProvider, Calls) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let calls = Calls::default();
        let (seen, script) = (calls.clone(), Arc::new(script));
        tokio::spawn(async move {
            for connection in 0.. {
                let (tcp, _) = listener.accept().await.unwrap();
                let (seen, script) = (seen.clone(), script.clone());
                tokio::spawn(async move {
                    // Says so when the client is gone, however the task ends.
                    struct Gone(Calls, usize);
                    impl Drop for Gone {
                        fn drop(&mut self) {
                            let gone = json!({"method": "(closed)"});
                            self.0.lock().unwrap().push((self.1, gone));
                        }
                    }
                    let _gone = Gone(seen.clone(), connection);
                    let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
                    while let Some(Ok(WsMessage::Text(frame))) = ws.next().await {
                        let call: Value = serde_json::from_str(&frame).unwrap();
                        seen.lock().unwrap().push((connection, call.clone()));
                        let replies = match call["method"].as_str() {
                            Some("oasp/hello") => vec![result(&call, json!({}))],
                            _ => script(connection, &call),
                        };
                        for reply in replies {
                            match reply {
                                Do::Send(frame) => {
                                    let frame = WsMessage::Text(frame.to_string().into());
                                    ws.send(frame).await.unwrap();
                                }
                                Do::Pause(time) => tokio::time::sleep(time).await,
                                Do::Close => return,
                            }
                        }
                    }
                });
            }
        });
        let base = format!("http://{address}");
        let provider = HttpProvider::with(Protocol::Oasp, &base, None, "qwen4".into(), set);
        (provider.unwrap(), calls)
    }

    #[test]
    fn oasp_output_budget_uses_catalog_or_explicit_request() {
        let mut req = ask(None, &[(USER, "test")]);
        for (model, requested, expected) in [
            ("gaac/deepseek-v4.1-flash", 0, Some(262_144)),
            ("custom-unknown", 0, None),
            ("custom-unknown", 131_072, Some(131_072)),
        ] {
            req.options.max_output_tokens = requested;
            let params =
                build_submit_params_typed(model, &req, &Overrides::default(), None, None, false);
            assert_eq!(params.generation.unwrap().max_output_tokens, expected);
        }
    }

    fn ask(context: Option<&str>, messages: &[(Role, &str)]) -> Request {
        Request {
            system: "sys".into(),
            messages: messages
                .iter()
                .map(|(role, text)| Message::text(*role, *text))
                .collect(),
            tools: Vec::new(),
            options: Options::default(),
            context_id: context.map(str::to_string),
        }
    }

    fn called(calls: &Calls, method: &str) -> Vec<(usize, Value)> {
        let calls = calls.lock().unwrap();
        let of_method = calls.iter().filter(|(_, call)| call["method"] == method);
        of_method
            .map(|(connection, call)| (*connection, call["params"].clone()))
            .collect()
    }

    /// Answers the nth submit as task `tN` leaving context `srvN`.
    fn answering() -> impl Fn(usize, &Value) -> Vec<Do> + Send + Sync + 'static {
        let submits = AtomicU64::new(0);
        move |_, call| match call["method"].as_str() {
            Some("task.submit") => {
                let n = submits.fetch_add(1, Ordering::Relaxed) + 1;
                let task = format!("t{n}");
                vec![
                    result(call, json!({"task_id": task})),
                    text(&task, 1, "ok"),
                    completed(&task, 2, &format!("srv{n}")),
                ]
            }
            Some("ctx.fork") => vec![result(call, json!({"ctx_id": "forked"}))],
            _ => vec![result(call, json!({"ok": true}))],
        }
    }

    const USER: Role = Role::User;
    const ASSISTANT: Role = Role::Assistant;

    #[tokio::test]
    async fn a_request_that_continues_a_context_sends_only_what_is_new() {
        let (provider, calls) = serve(answering()).await;
        let control = provider.control().unwrap();
        let context = control.create_context(None).await.unwrap();
        let context = Some(context.as_str());

        let first: Vec<_> = provider
            .stream(ask(context, &[(USER, "one")]))
            .collect()
            .await;
        assert!(first.iter().any(|e| matches!(e, Ok(Event::Done { .. }))));
        let turns = [(USER, "one"), (ASSISTANT, "ok"), (USER, "two")];
        let second: Vec<_> = provider.stream(ask(context, &turns)).collect().await;
        let telemetry = second.iter().find_map(|e| match e {
            Ok(Event::Telemetry(telemetry)) => Some(telemetry.clone()),
            _ => None,
        });
        let telemetry = telemetry.unwrap();
        assert_eq!(telemetry["continued_ctx_id"], "srv1");
        assert_eq!(telemetry["messages_sent"], 1);
        assert_eq!(telemetry["timing"]["queue_ms"], 3);
        // A history that is not the one the context holds is sent whole:
        // here the second reply is not the one the server gave.
        let other = [
            (USER, "one"),
            (ASSISTANT, "ok"),
            (USER, "two"),
            (ASSISTANT, "no"),
            (USER, "x"),
        ];
        let _: Vec<_> = provider.stream(ask(context, &other)).collect().await;
        // So is a request that names no context.
        let _: Vec<_> = provider.stream(ask(None, &turns)).collect().await;

        let submits = called(&calls, "task.submit");
        assert!(submits.iter().all(|(connection, _)| *connection == 0));
        assert_eq!(called(&calls, "oasp/hello").len(), 1);
        assert!(submits[0].1.get("ctx_id").is_none());
        assert_eq!(submits[0].1["instructions"], "sys");
        assert_eq!(submits[0].1["cache"], json!({"read": true, "write": true}));
        assert_eq!(submits[1].1["ctx_id"], "srv1");
        assert!(
            submits[1].1.get("instructions").is_none(),
            "continued context must omit redundant instructions"
        );
        assert_eq!(submits[1].1["cache"], json!({"read": true, "write": true}));
        let delta = submits[1].1["delta"].as_array().unwrap();
        assert_eq!(delta.len(), 1);
        assert_eq!(telemetry["request_bytes"], submits[1].1.to_string().len());
        assert!(delta[0].to_string().contains("two") && !delta[0].to_string().contains("one"));
        assert!(submits[2].1.get("ctx_id").is_none());
        assert_eq!(submits[2].1["instructions"], "sys");
        assert_eq!(submits[2].1["delta"].as_array().unwrap().len(), 5);
        assert!(submits[3].1.get("ctx_id").is_none());
        assert_eq!(submits[3].1["instructions"], "sys");
        // The line that whole request replaced is freed: its two
        // contexts, the newer first, and nothing that descends from them.
        let freed = async {
            while called(&calls, "ctx.drop").len() < 2 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), freed)
            .await
            .unwrap();
        let freed: Vec<_> = called(&calls, "ctx.drop")
            .into_iter()
            .map(|c| c.1)
            .collect();
        let dropped = |context: &str| json!({"ctx_id": context, "cascade": false});
        assert_eq!(freed[..2], [dropped("srv2"), dropped("srv1")]);
    }

    async fn until(calls: &Calls, method: &str) {
        let seen = async {
            while called(calls, method).is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), seen)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn the_connection_ends_with_the_provider() {
        let (provider, calls) = serve(answering()).await;
        let _: Vec<_> = provider.stream(ask(None, &[(USER, "one")])).collect().await;
        assert!(called(&calls, "(closed)").is_empty());
        drop(provider);
        until(&calls, "(closed)").await;
    }

    #[tokio::test]
    async fn a_task_whose_starter_left_before_it_was_named_is_cancelled() {
        let (provider, calls) = serve(|_, call| match call["method"].as_str() {
            Some("task.submit") => vec![
                Do::Pause(Duration::from_millis(200)),
                result(call, json!({"task_id": "late"})),
            ],
            _ => vec![result(call, json!({"ok": true}))],
        })
        .await;
        let stream = provider.stream(ask(None, &[(USER, "one")]));
        until(&calls, "task.submit").await;
        drop(stream);
        until(&calls, "task.cancel").await;
        assert_eq!(called(&calls, "task.cancel")[0].1["task_id"], "late");
    }

    #[tokio::test]
    async fn contexts_are_forked_pinned_hinted_and_dropped_on_the_server() {
        let (provider, calls) = serve(answering()).await;
        let control = provider.control().unwrap();
        let wait = Duration::from_secs(2);
        // A context no reply has filled yet is known to the client alone.
        let fresh = control.create_context(None).await.unwrap();
        control.pin_context(&fresh, wait).await.unwrap();
        control.hint_tool_wait(&fresh, wait).await.unwrap();
        control.drop_context(&fresh).await.unwrap();
        assert!(calls.lock().unwrap().is_empty());

        let parent = control.create_context(None).await.unwrap();
        let request = ask(Some(&parent), &[(USER, "one")]);
        let _: Vec<_> = provider.stream(request).collect().await;
        let child = control.create_context(Some(&parent)).await.unwrap();
        control.pin_context(&parent, wait).await.unwrap();
        control.hint_tool_wait(&parent, wait).await.unwrap();
        control.drop_context(&parent).await.unwrap();
        assert_eq!(
            called(&calls, "ctx.fork")[0].1,
            json!({"parent_ctx_id": "srv1"})
        );
        assert_eq!(
            called(&calls, "ctx.pin")[0].1,
            json!({"ctx_id": "srv1", "ttl_ms": 2000})
        );
        let hint = json!({"ctx_id": "srv1", "state": "tool_wait", "eta_ms": 2000});
        assert_eq!(called(&calls, "ctx.hint")[0].1, hint);
        assert_eq!(
            called(&calls, "ctx.drop")[0].1,
            json!({"ctx_id": "srv1", "cascade": false})
        );

        // The child continues from where the parent was.
        let turns = [(USER, "one"), (ASSISTANT, "ok"), (USER, "two")];
        let _: Vec<_> = provider.stream(ask(Some(&child), &turns)).collect().await;
        assert_eq!(called(&calls, "task.submit")[1].1["ctx_id"], "forked");
    }

    #[tokio::test]
    async fn a_stream_nobody_listens_to_cancels_its_task() {
        let (provider, calls) = serve(|_, call| match call["method"].as_str() {
            Some("task.submit") => vec![result(call, json!({"task_id": "t1"})), text("t1", 1, "a")],
            _ => vec![result(call, json!({"ok": true}))],
        })
        .await;
        let mut stream = provider.stream(ask(None, &[(USER, "one")]));
        assert!(matches!(stream.next().await, Some(Ok(Event::TextDelta(_)))));
        drop(stream);
        let cancelled = async {
            while called(&calls, "task.cancel").is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), cancelled)
            .await
            .unwrap();
        assert_eq!(called(&calls, "task.cancel")[0].1, json!({"task_id": "t1"}));
    }

    /// A server that answers every request continuing a context with `refusal`.
    async fn refusing(
        code: i64,
        message: &'static str,
    ) -> (HttpProvider, Calls, Vec<Result<Event, Error>>) {
        let answer = answering();
        let (provider, calls) = serve(move |connection, call| {
            if call["method"] == "task.submit" && call["params"].get("ctx_id").is_some() {
                let error = json!({"code": code, "message": message});
                return vec![Do::Send(
                    json!({"jsonrpc": "2.0", "id": call["id"], "error": error}),
                )];
            }
            answer(connection, call)
        })
        .await;
        let context = provider
            .control()
            .unwrap()
            .create_context(None)
            .await
            .unwrap();
        let context = Some(context.as_str());
        let _: Vec<_> = provider
            .stream(ask(context, &[(USER, "one")]))
            .collect()
            .await;
        let turns = [(USER, "one"), (ASSISTANT, "ok"), (USER, "two")];
        let second: Vec<_> = provider.stream(ask(context, &turns)).collect().await;
        (provider, calls, second)
    }

    #[tokio::test]
    async fn a_context_the_server_refuses_is_replaced_by_the_whole_request() {
        let (_provider, calls, second) = refusing(-32010, "ctx_id not found").await;
        assert!(second.iter().all(Result::is_ok));
        assert!(second.iter().any(|e| matches!(e, Ok(Event::Done { .. }))));
        let submits = called(&calls, "task.submit");
        assert_eq!(submits.len(), 3);
        assert_eq!(submits[1].1["ctx_id"], "srv1");
        assert!(submits[1].1.get("instructions").is_none());
        assert!(submits[2].1.get("ctx_id").is_none());
        assert_eq!(submits[2].1["instructions"], "sys");
        assert_eq!(submits[2].1["delta"].as_array().unwrap().len(), 3);
        // The line the server would not continue is freed by the new reply.
        until(&calls, "ctx.drop").await;
        let freed = json!({"ctx_id": "srv1", "cascade": false});
        assert_eq!(called(&calls, "ctx.drop")[0].1, freed);

        // Too long for the model, it is no shorter sent whole: the caller is
        // told, and the request is sent once.
        let (_provider, calls, second) = refusing(-32022, "context window exceeded").await;
        assert!(matches!(&second[..], [Err(error)] if error.context_overflow()));
        assert_eq!(called(&calls, "task.submit").len(), 2);
        // So is one of a group that takes no more members.
        let (_provider, calls, second) = refusing(-32014, "group closed").await;
        assert!(matches!(
            &second[..],
            [Err(Error::Http { status: 409, .. })]
        ));
        assert_eq!(called(&calls, "task.submit").len(), 2);
    }

    #[tokio::test]
    async fn a_context_the_server_will_not_drop_does_not_keep_the_older_ones() {
        let answer = answering();
        let (provider, calls) = serve(move |connection, call| {
            if call["method"] == "ctx.drop" && call["params"]["ctx_id"] == "srv2" {
                let error = json!({"code": -32602, "message": "ctx has children"});
                return vec![Do::Send(
                    json!({"jsonrpc": "2.0", "id": call["id"], "error": error}),
                )];
            }
            answer(connection, call)
        })
        .await;
        let control = provider.control().unwrap();
        let context = control.create_context(None).await.unwrap();
        let _: Vec<_> = provider
            .stream(ask(Some(&context), &[(USER, "one")]))
            .collect()
            .await;
        let turns = [(USER, "one"), (ASSISTANT, "ok"), (USER, "two")];
        let _: Vec<_> = provider.stream(ask(Some(&context), &turns)).collect().await;
        // The refusal is reported, and the older context was still asked for.
        assert!(control.drop_context(&context).await.is_err());
        let freed: Vec<_> = called(&calls, "ctx.drop")
            .into_iter()
            .map(|c| c.1)
            .collect();
        let dropped = |context: &str| json!({"ctx_id": context, "cascade": false});
        assert_eq!(freed, [dropped("srv2"), dropped("srv1")]);
    }

    #[tokio::test]
    async fn a_task_cut_off_by_a_lost_connection_is_attached_again() {
        let (provider, calls) = serve(|connection, call| match call["method"].as_str() {
            Some("task.submit") => vec![
                result(call, json!({"task_id": "t1"})),
                text("t1", 1, "par"),
                Do::Close,
            ],
            Some("task.attach") => {
                assert_eq!(connection, 1);
                // The reply does not name the task; the events still arrive.
                vec![
                    result(call, json!({"state": "running"})),
                    text("t1", 2, "tial"),
                    completed("t1", 3, "srv1"),
                ]
            }
            _ => vec![result(call, json!({"ok": true}))],
        })
        .await;
        let events: Vec<_> = provider.stream(ask(None, &[(USER, "one")])).collect().await;
        let said: String = events
            .iter()
            .filter_map(|e| match e {
                Ok(Event::TextDelta(text)) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(said, "partial");
        assert!(events.iter().all(Result::is_ok));
        assert!(events.iter().any(|e| matches!(e, Ok(Event::Done { .. }))));
        assert_eq!(
            called(&calls, "task.attach")[0].1,
            json!({"task_id": "t1", "after_seq": 1})
        );
        assert!(called(&calls, "task.cancel").is_empty());
    }

    #[tokio::test]
    async fn wss_tls_connector_initializes_without_crypto_provider_panic() {
        assert_eq!(
            normalize_ws_url("https://example.com").unwrap().as_str(),
            "wss://example.com/v1/oasp/ws"
        );
        // Accept TCP then immediately close so tokio-tungstenite actually enters
        // rustls::ClientConfig::builder() and resolves a single CryptoProvider.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let acceptor = tokio::spawn(async move {
            let _ = listener.accept().await;
        });
        let (ep, redaction_url) = parse_endpoint(&format!("https://{addr}"), None).unwrap();
        let provider = OaspProvider::new(
            ep,
            redaction_url,
            None,
            "qwen4".into(),
            Overrides::default(),
        );
        let (err, _) = provider
            .client()
            .await
            .err()
            .expect("closed TLS endpoint must fail cleanly instead of succeeding");
        acceptor.await.unwrap();
        assert!(matches!(err, Error::Interrupted(_)), "{err:?}");
    }

    #[tokio::test]
    async fn completed_and_failed_tasks_clean_up_routes_tasks_and_handle_ping() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (pong_tx, pong_rx) = tokio::sync::oneshot::channel::<Vec<u8>>();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let mut submits = 0u64;
            let mut pong_tx = Some(pong_tx);
            while let Some(Ok(frame)) = ws.next().await {
                match frame {
                    WsMessage::Pong(p) => {
                        if let Some(tx) = pong_tx.take() {
                            let _ = tx.send(p.to_vec());
                        }
                        continue;
                    }
                    WsMessage::Text(text) => {
                        let call: Value = serde_json::from_str(&text).unwrap();
                        match call["method"].as_str() {
                            Some("oasp/hello") => {
                                ws.send(WsMessage::Text(
                                    json!({"jsonrpc": "2.0", "id": call["id"], "result": {}})
                                        .to_string()
                                        .into(),
                                ))
                                .await
                                .unwrap();
                            }
                            Some("task.submit") => {
                                submits += 1;
                                let task = format!("t_{submits}");
                                ws.send(WsMessage::Ping(b"keepalive".to_vec().into()))
                                    .await
                                    .unwrap();
                                ws.send(WsMessage::Text(
                                    json!({"jsonrpc": "2.0", "id": call["id"], "result": {"task_id": task}})
                                        .to_string()
                                        .into(),
                                ))
                                .await
                                .unwrap();
                                if submits == 1 {
                                    ws.send(WsMessage::Text(
                                        json!({"jsonrpc": "2.0", "method": "task/event", "params": {
                                            "type": "task.completed", "task_id": task, "seq": 1,
                                            "status": "completed",
                                            "output": [{"type": "message", "content": [{"type": "output_text", "text": "done"}]}],
                                            "usage": {"input_tokens": 5, "output_tokens": 1}
                                        }})
                                        .to_string()
                                        .into(),
                                    ))
                                    .await
                                    .unwrap();
                                } else {
                                    ws.send(WsMessage::Text(
                                        json!({"jsonrpc": "2.0", "method": "task/event", "params": {
                                            "type": "task.failed", "task_id": task, "seq": 1,
                                            "code": OASP_CODE_PERMISSION_DENIED,
                                            "message": "denied"
                                        }})
                                        .to_string()
                                        .into(),
                                    ))
                                    .await
                                    .unwrap();
                                }
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }
        });

        let (ep, redaction_url) = parse_endpoint(&format!("http://{addr}"), None).unwrap();
        let provider = OaspProvider::new(
            ep,
            redaction_url,
            None,
            "qwen4".into(),
            Overrides::default(),
        );
        let (tx, mut rx) = mpsc::channel(32);
        provider
            .attempt(&ask(None, &[(USER, "one")]), &tx)
            .await
            .unwrap();
        while rx.try_recv().is_ok() {}

        let (err, _) = provider
            .attempt(&ask(None, &[(USER, "two")]), &tx)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Http { status: 401, .. }), "{err:?}");
        let pong = tokio::time::timeout(Duration::from_secs(2), pong_rx)
            .await
            .expect("server Ping must be answered with Pong")
            .unwrap();
        assert_eq!(pong, b"keepalive");
        drop(provider);
        server.await.unwrap();
    }

    #[test]
    fn decoder_incomplete_tool_call_non_object_args_and_dedup() {
        // 1. Truncated tool call with status == "incomplete" must return StopReason::MaxTokens,
        //    and non-object JSON args must be marked invalid_arguments = true.
        let (mut dec, mut evs) = (OaspDecoder::default(), Vec::new());
        dec.push(
            &json!({
                "type": "task.delta", "seq": 1, "kind": "tool_call_start",
                "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "read_file", "arguments": "[1, 2]"}
            }),
            &mut evs,
        )
        .unwrap();
        // Duplicate summary delta with matching item_id/call_id updates rather than pushes a duplicate.
        dec.push(
            &json!({
                "type": "task.delta", "seq": 2, "kind": "tool_call",
                "item_id": "fc_1", "call_id": "call_1", "name": "read_file", "arguments": "[1, 2, 3]"
            }),
            &mut evs,
        )
        .unwrap();
        assert!(
            dec.push(
                &json!({
                    "type": "task.completed", "seq": 3, "status": "incomplete",
                    "usage": {
                        "input_tokens": 500,
                        "output_tokens": 50,
                        "input_tokens_details": {"cached_tokens": 100, "cache_write_tokens": 80}
                    }
                }),
                &mut evs,
            )
            .unwrap()
        );
        let calls: Vec<_> = evs
            .iter()
            .filter_map(|e| match e {
                Event::ToolCall(tc) => Some(tc),
                _ => None,
            })
            .collect();
        assert_eq!(
            calls.len(),
            1,
            "tool_call delta must deduplicate: {calls:?}"
        );
        assert!(
            calls[0].invalid_arguments,
            "non-object JSON must be invalid"
        );
        assert!(matches!(
            evs.last(),
            Some(Event::Done {
                reason: StopReason::MaxTokens,
                ..
            })
        ));
        assert!(evs.iter().any(|e| matches!(
            e,
            Event::Usage(u) if u.input_tokens == 400 && u.cache_read_tokens == 100
        )));

        // 2. Non-object JSON arguments in task.completed output array also mark invalid_arguments.
        let (mut dec2, mut evs2) = (OaspDecoder::default(), Vec::new());
        assert!(
            dec2.push(
                &json!({
                    "type": "task.completed", "seq": 1, "status": "completed",
                    "output": [
                        {"type": "function_call", "call_id": "c1", "name": "f", "arguments": [1, 2]}
                    ]
                }),
                &mut evs2,
            )
            .unwrap()
        );
        assert!(evs2.iter().any(|e| matches!(
            e,
            Event::ToolCall(tc) if tc.id == "c1" && tc.invalid_arguments
        )));
    }

    #[tokio::test]
    async fn replayed_task_completed_does_not_emit_duplicate_telemetry() {
        let (provider, _calls) = serve(|_, call| match call["method"].as_str() {
            Some("task.submit") => vec![
                result(call, json!({"task_id": "t1"})),
                text("t1", 1, "hi"),
                text("t1", 2, "!"),
                // Stale replayed task.completed (seq 1 <= last_seq 2) must be ignored.
                completed("t1", 1, "stale_srv"),
                completed("t1", 3, "real_srv"),
            ],
            _ => vec![result(call, json!({"ok": true}))],
        })
        .await;
        let events: Vec<_> = provider.stream(ask(None, &[(USER, "hi")])).collect().await;
        let telemetries: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                Ok(Event::Telemetry(t)) => Some(t),
                _ => None,
            })
            .collect();
        assert_eq!(telemetries.len(), 1, "{telemetries:?}");
        assert_eq!(telemetries[0]["output_ctx_id"], "real_srv");
    }

    #[tokio::test]
    async fn held_contexts_are_capped_at_max_held_contexts() {
        let (ep, redaction_url) = parse_endpoint("http://127.0.0.1:1", None).unwrap();
        let provider = OaspProvider::new(
            ep,
            redaction_url,
            None,
            "qwen4".into(),
            Overrides::default(),
        );
        let mut ids = Vec::new();
        for _ in 0..(MAX_HELD_CONTEXTS + 16) {
            ids.push(provider.create_context(None).await.unwrap());
        }
        let held = provider.held.lock().unwrap();
        assert_eq!(held.len(), MAX_HELD_CONTEXTS);
        // Oldest entries evicted, newest retained.
        assert!(!held.contains_key(&ids[0]));
        assert!(held.contains_key(ids.last().unwrap()));
    }

    #[tokio::test]
    async fn session_control_and_connect_errors_redact_credentials_and_url_secrets() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            while let Some(Ok(WsMessage::Text(frame))) = ws.next().await {
                let call: Value = serde_json::from_str(&frame).unwrap();
                let resp = match call["method"].as_str() {
                    Some("oasp/hello") => {
                        json!({"jsonrpc": "2.0", "id": call["id"], "result": {}})
                    }
                    Some("task.submit") => {
                        ws.send(WsMessage::Text(
                            json!({"jsonrpc": "2.0", "id": call["id"], "result": {"task_id": "t1"}})
                                .to_string()
                                .into(),
                        ))
                        .await
                        .unwrap();
                        json!({
                            "jsonrpc": "2.0", "method": "task/event",
                            "params": {
                                "type": "task.completed", "task_id": "t1", "seq": 1,
                                "status": "completed", "output_ctx_id": "srv1",
                                "output": [{"type": "message", "content": [{"type": "output_text", "text": "ok"}]}]
                            }
                        })
                    }
                    _ => json!({
                        "jsonrpc": "2.0", "id": call["id"],
                        "error": {
                            "code": OASP_CODE_PERMISSION_DENIED,
                            "message": "rejected key sk-oasp-secret for ws://alice:pw-secret@host/v1/oasp/ws?token=q-secret"
                        }
                    }),
                };
                ws.send(WsMessage::Text(resp.to_string().into()))
                    .await
                    .unwrap();
            }
        });

        let url = format!("http://alice:pw-secret@{addr}/v1?token=q-secret");
        let provider =
            HttpProvider::new(Protocol::Oasp, &url, Some("sk-oasp-secret".into()), "qwen4")
                .unwrap();
        let control = provider.control().unwrap();
        let ctx = control.create_context(None).await.unwrap();
        let _: Vec<_> = provider
            .stream(ask(Some(&ctx), &[(USER, "hi")]))
            .collect()
            .await;

        let errs = [
            control
                .pin_context(&ctx, Duration::from_secs(5))
                .await
                .unwrap_err(),
            control
                .hint_tool_wait(&ctx, Duration::from_secs(5))
                .await
                .unwrap_err(),
            control.create_context(Some(&ctx)).await.unwrap_err(),
            control.drop_context(&ctx).await.unwrap_err(),
        ];
        for err in errs {
            let msg = err.to_string();
            assert!(!msg.contains("sk-oasp-secret"), "leaked api_key: {msg}");
            assert!(!msg.contains("pw-secret"), "leaked password: {msg}");
            assert!(!msg.contains("q-secret"), "leaked query token: {msg}");
            assert!(!msg.contains("alice"), "leaked username: {msg}");
        }
        drop(provider);
        server.await.unwrap();

        // Also verify WS connect failure redacts URL userinfo/query + key.
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_addr = closed.local_addr().unwrap();
        let bad_srv = tokio::spawn(async move {
            let (mut tcp, _) = closed.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = tokio::io::AsyncReadExt::read(&mut tcp, &mut buf).await;
            let body = "unauthorized sk-conn-secret";
            let resp = format!(
                "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = tokio::io::AsyncWriteExt::write_all(&mut tcp, resp.as_bytes()).await;
        });
        let (bad_ep, bad_url) = parse_endpoint(
            &format!("http://bob:conn-pw@{closed_addr}/v1?token=conn-tok"),
            Some("sk-conn-secret".into()),
        )
        .unwrap();
        let bad_provider = OaspProvider::new(
            bad_ep,
            bad_url,
            Some("sk-conn-secret".into()),
            "qwen4".into(),
            Overrides::default(),
        );
        let connect_err = bad_provider.client().await.err().unwrap().0.to_string();
        bad_srv.await.unwrap();
        assert!(!connect_err.contains("sk-conn-secret"), "{connect_err}");
        assert!(!connect_err.contains("conn-pw"), "{connect_err}");
        assert!(!connect_err.contains("conn-tok"), "{connect_err}");
        assert!(!connect_err.contains("bob"), "{connect_err}");
    }

    #[tokio::test]
    async fn task_attach_captures_early_events_and_recovers_from_task_not_found() {
        // 1. Server streams replayed task/event frames BEFORE replying to task.attach.
        let (provider, _calls) = serve(|connection, call| match call["method"].as_str() {
            Some("task.submit") => vec![
                result(call, json!({"task_id": "t-early"})),
                text("t-early", 1, "hel"),
                Do::Close,
            ],
            Some("task.attach") => {
                assert_eq!(connection, 1);
                vec![
                    text("t-early", 2, "lo"),
                    completed("t-early", 3, "srv-early"),
                    result(call, json!({"state": "completed"})),
                ]
            }
            _ => vec![result(call, json!({"ok": true}))],
        })
        .await;
        let events: Vec<_> = provider.stream(ask(None, &[(USER, "hi")])).collect().await;
        let mut combined = String::new();
        for ev in &events {
            if let Ok(Event::TextDelta(t)) = ev {
                combined.push_str(t);
            }
        }
        assert_eq!(combined, "hello");
        assert!(events.iter().any(|e| matches!(e, Ok(Event::Done { .. }))));

        // 2. Server returns -32011 (TaskNotFound / 404) on task.attach -> retries fresh task.submit.
        let submits = Arc::new(AtomicU64::new(0));
        let submits_ref = submits.clone();
        let (provider2, calls2) = serve(move |_, call| match call["method"].as_str() {
            Some("task.submit") => {
                let n = submits_ref.fetch_add(1, Ordering::Relaxed) + 1;
                if n == 1 {
                    vec![
                        result(call, json!({"task_id": "t-lost"})),
                        text("t-lost", 1, "stale"),
                        Do::Close,
                    ]
                } else {
                    vec![
                        result(call, json!({"task_id": "t-fresh"})),
                        text("t-fresh", 1, "recovered"),
                        completed("t-fresh", 2, "srv-fresh"),
                    ]
                }
            }
            Some("task.attach") => vec![Do::Send(json!({
                "jsonrpc": "2.0",
                "id": call["id"],
                "error": {"code": -32011, "message": "task not found"}
            }))],
            _ => vec![result(call, json!({"ok": true}))],
        })
        .await;
        let events2: Vec<_> = provider2
            .stream(ask(None, &[(USER, "retry")]))
            .collect()
            .await;
        assert!(events2.iter().any(|e| matches!(e, Ok(Event::Reset))));
        assert!(events2.iter().any(|e| matches!(
            e,
            Ok(Event::Done { blocks, .. }) if blocks.iter().any(|b| matches!(b, Block::Text { text } if text == "recovered"))
        )));
        assert_eq!(called(&calls2, "task.submit").len(), 2);
    }

    #[tokio::test]
    async fn transient_overload_preserves_held_context_and_tools_change_invalidates_it() {
        let overload_once = Arc::new(AtomicU64::new(0));
        let overload_ref = overload_once.clone();
        let answer = answering();
        let (provider, calls) = serve(move |connection, call| {
            if call["method"] == "task.submit"
                && call["params"].get("ctx_id").is_some()
                && overload_ref.fetch_add(1, Ordering::Relaxed) == 0
            {
                return vec![Do::Send(json!({
                    "jsonrpc": "2.0",
                    "id": call["id"],
                    "error": {"code": -32021, "message": "server overloaded"}
                }))];
            }
            answer(connection, call)
        })
        .await;

        let control = provider.control().unwrap();
        let ctx = control.create_context(None).await.unwrap();
        let tool_a = crate::ToolSpec {
            name: "read_file".into(),
            description: "read".into(),
            parameters: json!({"type": "object"}),
        };
        let tool_b = crate::ToolSpec {
            name: "mcp__srv__search".into(),
            description: "search".into(),
            parameters: json!({"type": "object"}),
        };

        // Turn 1 with [tool_a] -> creates srv1.
        let mut r1 = ask(Some(&ctx), &[(USER, "one")]);
        r1.tools = vec![tool_a.clone()];
        let _: Vec<_> = provider.stream(r1).collect().await;

        // Turn 2 with same [tool_a] hits transient -32021 on first try -> retry MUST keep ctx_id="srv1".
        let mut r2 = ask(
            Some(&ctx),
            &[(USER, "one"), (ASSISTANT, "ok"), (USER, "two")],
        );
        r2.tools = vec![tool_a.clone()];
        let ev2: Vec<_> = provider.stream(r2).collect().await;
        assert!(ev2.iter().any(|e| matches!(e, Ok(Event::Done { .. }))));

        // Turn 3 adds tool_b -> tools changed, so MUST send whole request without ctx_id.
        let mut r3 = ask(
            Some(&ctx),
            &[
                (USER, "one"),
                (ASSISTANT, "ok"),
                (USER, "two"),
                (ASSISTANT, "ok"),
                (USER, "three"),
            ],
        );
        r3.tools = vec![tool_a, tool_b];
        let ev3: Vec<_> = provider.stream(r3).collect().await;
        assert!(ev3.iter().any(|e| matches!(e, Ok(Event::Done { .. }))));

        let submits = called(&calls, "task.submit");
        assert_eq!(submits.len(), 4);
        assert!(submits[0].1.get("ctx_id").is_none());
        assert_eq!(submits[1].1["ctx_id"], "srv1"); // failed with -32021
        assert_eq!(submits[2].1["ctx_id"], "srv1"); // retry preserved warm ctx_id
        assert!(
            submits[3].1.get("ctx_id").is_none(),
            "changing request.tools must invalidate held context prefix"
        );
    }

    #[tokio::test]
    async fn drop_line_drops_children_before_parents_sequentially() {
        let srv2_dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let srv2_flag = srv2_dropped.clone();
        let answer = answering();
        let (provider, calls) = serve(move |connection, call| {
            if call["method"] == "ctx.drop" {
                let id = call["params"]["ctx_id"].as_str().unwrap_or("");
                if id == "srv2" {
                    srv2_flag.store(true, Ordering::SeqCst);
                    return vec![
                        Do::Pause(Duration::from_millis(30)),
                        result(call, json!({"ok": true})),
                    ];
                }
                if id == "srv1" && !srv2_flag.load(Ordering::SeqCst) {
                    return vec![Do::Send(json!({
                        "jsonrpc": "2.0",
                        "id": call["id"],
                        "error": {"code": -32602, "message": "ctx has children"}
                    }))];
                }
            }
            answer(connection, call)
        })
        .await;

        let control = provider.control().unwrap();
        let ctx = control.create_context(None).await.unwrap();
        let _: Vec<_> = provider
            .stream(ask(Some(&ctx), &[(USER, "one")]))
            .collect()
            .await;
        let _: Vec<_> = provider
            .stream(ask(
                Some(&ctx),
                &[(USER, "one"), (ASSISTANT, "ok"), (USER, "two")],
            ))
            .collect()
            .await;

        control
            .drop_context(&ctx)
            .await
            .expect("sequential child-first drop_line must not trigger ctx has children");
        let drops: Vec<_> = called(&calls, "ctx.drop")
            .into_iter()
            .map(|(_, p)| p["ctx_id"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(drops, vec!["srv2", "srv1"]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_domain_socket_oasp_provider_roundtrip() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("oasp.sock");
        let listener = tokio::net::UnixListener::bind(&sock_path).unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read_half, mut write_half) = stream.into_split();
            let mut lines = BufReader::new(read_half).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if line.trim().is_empty() {
                    continue;
                }
                let call: Value = serde_json::from_str(&line).unwrap();
                let frames: Vec<Value> = match call["method"].as_str() {
                    Some("oasp/hello") => vec![json!({
                        "jsonrpc": "2.0", "id": call["id"],
                        "result": { "protocol": OASP_PROTOCOL_VERSION, "engine_epoch_id": "ep_uds_1" }
                    })],
                    Some("task.submit") => vec![
                        json!({
                            "jsonrpc": "2.0", "id": call["id"],
                            "result": { "task_id": "tsk_uds_1" }
                        }),
                        json!({
                            "jsonrpc": "2.0", "method": "task/event",
                            "params": { "type": "task.delta", "task_id": "tsk_uds_1", "seq": 1, "kind": "text", "delta": "from-uds" }
                        }),
                        json!({
                            "jsonrpc": "2.0", "method": "task/event",
                            "params": { "type": "task.completed", "task_id": "tsk_uds_1", "seq": 2, "status": "completed", "output_ctx_id": "srv_uds_1" }
                        }),
                    ],
                    _ => vec![
                        json!({ "jsonrpc": "2.0", "id": call["id"], "result": { "ok": true } }),
                    ],
                };
                for f in frames {
                    let mut raw = f.to_string();
                    raw.push('\n');
                    write_half.write_all(raw.as_bytes()).await.unwrap();
                }
            }
        });

        let url = format!("unix://{}", sock_path.display());
        let provider = HttpProvider::new(Protocol::Oasp, &url, None, "qwen4").unwrap();
        let events: Vec<_> = provider
            .stream(ask(None, &[(USER, "hello uds")]))
            .collect()
            .await;
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Ok(Event::TextDelta(t)) if t == "from-uds")),
            "{events:?}"
        );
        assert_eq!(
            provider.oasp().unwrap().engine_epoch_id().as_deref(),
            Some("ep_uds_1")
        );
        drop(provider);
        let _ = server.await;
    }

    #[tokio::test]
    async fn engine_epoch_change_invalidates_held_contexts_and_groups_and_dedup_work() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let calls = Calls::default();
        let seen = calls.clone();
        let conn_count = Arc::new(AtomicU64::new(0));
        let conn_counter = conn_count.clone();

        tokio::spawn(async move {
            loop {
                let Ok((tcp, _)) = listener.accept().await else {
                    break;
                };
                let conn_id = conn_counter.fetch_add(1, Ordering::Relaxed) as usize;
                let seen = seen.clone();
                tokio::spawn(async move {
                    let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
                    let mut submit_n = 0usize;
                    while let Some(Ok(WsMessage::Text(frame))) = ws.next().await {
                        let call: Value = serde_json::from_str(&frame).unwrap();
                        seen.lock().unwrap().push((conn_id, call.clone()));
                        match call["method"].as_str() {
                            Some("oasp/hello") => {
                                let epoch = if conn_id == 0 { "ep_1" } else { "ep_2" };
                                ws.send(WsMessage::Text(
                                    json!({
                                        "jsonrpc": "2.0", "id": call["id"],
                                        "result": { "protocol": OASP_PROTOCOL_VERSION, "engine_epoch_id": epoch }
                                    })
                                    .to_string()
                                    .into(),
                                ))
                                .await
                                .unwrap();
                            }
                            Some("task.submit") => {
                                submit_n += 1;
                                // On connection 0, submit 1 returns normal; submit 2 triggers dedup replay
                                // and then closes connection so next call reconnects with new epoch ep_2.
                                if conn_id == 0 && submit_n == 1 {
                                    for f in [
                                        json!({"jsonrpc":"2.0","id":call["id"],"result":{"task_id":"t_ep1","deduplicated":true}}),
                                    ] {
                                        ws.send(WsMessage::Text(f.to_string().into()))
                                            .await
                                            .unwrap();
                                    }
                                } else {
                                    for f in [
                                        json!({"jsonrpc":"2.0","id":call["id"],"result":{"task_id":"t_ep2"}}),
                                        json!({"jsonrpc":"2.0","method":"task/event","params":{"type":"task.delta","task_id":"t_ep2","seq":1,"kind":"text","delta":"fresh-after-epoch"}}),
                                        json!({"jsonrpc":"2.0","method":"task/event","params":{"type":"task.completed","task_id":"t_ep2","seq":2,"status":"completed","output_ctx_id":"srv_ep2"}}),
                                    ] {
                                        ws.send(WsMessage::Text(f.to_string().into()))
                                            .await
                                            .unwrap();
                                    }
                                }
                            }
                            Some("task.attach") => {
                                let tid = call["params"]["task_id"].as_str().unwrap().to_string();
                                for f in [
                                    json!({"jsonrpc":"2.0","method":"task/event","params":{"type":"task.delta","task_id":tid,"seq":1,"kind":"text","delta":"dedup-replayed"}}),
                                    json!({"jsonrpc":"2.0","method":"task/event","params":{"type":"task.completed","task_id":tid,"seq":2,"status":"completed","output_ctx_id":"srv_ep1"}}),
                                    json!({"jsonrpc":"2.0","id":call["id"],"result":{"task_id":tid,"state":"completed","replayed":2}}),
                                ] {
                                    ws.send(WsMessage::Text(f.to_string().into()))
                                        .await
                                        .unwrap();
                                }
                            }
                            Some("group.create") => {
                                ws.send(WsMessage::Text(
                                    json!({
                                        "jsonrpc":"2.0","id":call["id"],
                                        "result":{"group_id":"grp_1","policy":call["params"]["policy"],"sealed":false,"state":"open"}
                                    })
                                    .to_string()
                                    .into(),
                                ))
                                .await
                                .unwrap();
                            }
                            Some("group.seal") => {
                                ws.send(WsMessage::Text(
                                    json!({"jsonrpc":"2.0","id":call["id"],"result":{"group_id":"grp_1","sealed":true,"total_members":0,"state":"sealed"}})
                                        .to_string()
                                        .into(),
                                ))
                                .await
                                .unwrap();
                            }
                            Some("group.status") => {
                                ws.send(WsMessage::Text(
                                    json!({"jsonrpc":"2.0","id":call["id"],"result":{"group_id":"grp_1","policy":"race","state":"active","sealed":true,"satisfied":false,"total":0,"active":0,"completed":0,"failed":0,"cancelled":0}})
                                        .to_string()
                                        .into(),
                                ))
                                .await
                                .unwrap();
                            }
                            Some("group.cancel") => {
                                ws.send(WsMessage::Text(
                                    json!({"jsonrpc":"2.0","id":call["id"],"result":{"group_id":"grp_1","state":"cancelled","cancelled_task_ids":[]}})
                                        .to_string()
                                        .into(),
                                ))
                                .await
                                .unwrap();
                                // Drop connection 0 after group.cancel to simulate engine restart -> ep_2.
                                return;
                            }
                            _ => {}
                        }
                    }
                });
            }
        });

        let provider =
            HttpProvider::new(Protocol::Oasp, &format!("http://{addr}"), None, "qwen4").unwrap();
        let oasp = provider.oasp().unwrap();
        let control = provider.control().unwrap();
        let ctx = control.create_context(None).await.unwrap();

        // 1. Deduplicated task.submit triggers task.attach(tid, 0) replay + sends idempotency_key.
        let evs1: Vec<_> = provider
            .stream(ask(Some(&ctx), &[(USER, "first")]))
            .collect()
            .await;
        assert!(
            evs1.iter()
                .any(|e| matches!(e, Ok(Event::TextDelta(t)) if t == "dedup-replayed")),
            "{evs1:?}"
        );
        assert_eq!(oasp.engine_epoch_id().as_deref(), Some("ep_1"));

        // 2. Group lifecycle (Race / All / Quorum) via oasp-sdk.
        let grp = oasp
            .create_group(GroupCreateParams::new(GroupPolicy::Race))
            .await
            .unwrap();
        assert_eq!(grp.group_id, "grp_1");
        assert!(oasp.seal_group("grp_1").await.unwrap().sealed);
        assert_eq!(
            oasp.group_status("grp_1").await.unwrap().policy,
            GroupPolicy::Race
        );
        let _ = oasp.cancel_group("grp_1", Some("done")).await.unwrap();
        // Give the server closure a tick to mark connection closed.
        tokio::time::sleep(Duration::from_millis(20)).await;

        // 3. Reconnect hits engine_epoch_id = "ep_2": cached ctx from ep_1 MUST be invalidated
        //    so Turn 2 sends a fresh full request without stale ctx_id = "srv_ep1"!
        let evs2: Vec<_> = provider
            .stream(ask(
                Some(&ctx),
                &[
                    (USER, "first"),
                    (ASSISTANT, "dedup-replayed"),
                    (USER, "second"),
                ],
            ))
            .collect()
            .await;
        assert!(
            evs2.iter()
                .any(|e| matches!(e, Ok(Event::TextDelta(t)) if t == "fresh-after-epoch")),
            "{evs2:?}"
        );
        assert_eq!(oasp.engine_epoch_id().as_deref(), Some("ep_2"));

        let submits = called(&calls, "task.submit");
        assert_eq!(submits.len(), 2);
        assert!(submits[0].1.get("idempotency_key").is_some());
        assert!(
            submits[1].1.get("ctx_id").is_none(),
            "epoch change must clear stale held server ctx_id before submit: {}",
            submits[1].1
        );
    }

    #[tokio::test]
    async fn overloaded_shed_propagates_structured_retry_after_ms() {
        let (provider, _calls) = serve(|_, call| match call["method"].as_str() {
            Some("task.submit") => vec![Do::Send(json!({
                "jsonrpc": "2.0",
                "id": call["id"],
                "error": {
                    "code": OASP_CODE_OVERLOADED_SHED,
                    "message": "shed under memory pressure",
                    "data": { "retry_after_ms": 2500 }
                }
            }))],
            _ => vec![result(call, json!({"ok": true}))],
        })
        .await;
        let oasp = provider.oasp().unwrap();
        let (tx, _rx) = mpsc::channel(8);
        let (err, retry_after) = oasp
            .attempt(&ask(None, &[(USER, "hi")]), &tx)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Http { status: 429, .. }), "{err:?}");
        assert_eq!(retry_after, Some(Duration::from_millis(2500)));
    }

    #[test]
    fn idempotency_keys_include_process_unique_prefix_and_increment() {
        let k1 = next_idempotency_key();
        let k2 = next_idempotency_key();
        assert_ne!(k1, k2);
        let pid_prefix = format!("octos-{}-", std::process::id());
        assert!(
            k1.starts_with(&pid_prefix),
            "expected PID-scoped prefix {pid_prefix}, got {k1}"
        );
        let parts1: Vec<&str> = k1.split('-').collect();
        let parts2: Vec<&str> = k2.split('-').collect();
        // Format: octos-<pid>-<boot_hex>-<rand16>-<seq> (never bare octos-1).
        assert_eq!(parts1.len(), 5, "{k1}");
        assert_eq!(parts1[..4], parts2[..4]);
        let seq1: u64 = parts1[4].parse().unwrap();
        let seq2: u64 = parts2[4].parse().unwrap();
        assert!(
            seq2 > seq1,
            "expected strictly increasing seq: {k1} -> {k2}"
        );
    }

    #[tokio::test]
    async fn fallback_to_oasp_backup_keeps_stateful_ctx_id_and_omits_instructions() {
        struct FailingPrimary;
        impl LlmProvider for FailingPrimary {
            fn stream(
                &self,
                _request: Request,
            ) -> futures::stream::BoxStream<'static, Result<Event, Error>> {
                Box::pin(futures::stream::iter(vec![Err(Error::Http {
                    status: 503,
                    message: "primary unavailable".into(),
                })]))
            }
        }

        let (backup, calls) = serve(answering()).await;
        let fp = crate::FallbackProvider::new(
            crate::NamedProvider::new("http/primary", Arc::new(FailingPrimary)),
            vec![crate::NamedProvider::new("oasp/backup", Arc::new(backup))],
        );
        let control = fp.control().expect("OASP backup exposes SessionControl");
        let ctx = control.create_context(None).await.unwrap();

        let first: Vec<_> = fp.stream(ask(Some(&ctx), &[(USER, "one")])).collect().await;
        assert!(first.iter().any(|e| matches!(e, Ok(Event::Done { .. }))));
        let turns = [(USER, "one"), (ASSISTANT, "ok"), (USER, "two")];
        let second: Vec<_> = fp.stream(ask(Some(&ctx), &turns)).collect().await;
        assert!(second.iter().any(|e| matches!(e, Ok(Event::Done { .. }))));
        control.drop_context(&ctx).await.unwrap();

        let submits = called(&calls, "task.submit");
        assert_eq!(submits.len(), 2);
        assert!(submits[0].1.get("ctx_id").is_none());
        assert_eq!(submits[0].1["instructions"], "sys");
        assert_eq!(submits[0].1["cache"], json!({"read": true, "write": true}));
        assert_eq!(submits[1].1["ctx_id"], "srv1");
        assert!(submits[1].1.get("instructions").is_none());
        assert_eq!(submits[1].1["cache"], json!({"read": true, "write": true}));
        assert_eq!(submits[1].1["delta"].as_array().unwrap().len(), 1);
        let drops = called(&calls, "ctx.drop");
        let dropped: Vec<&str> = drops
            .iter()
            .filter_map(|(_, p)| p["ctx_id"].as_str())
            .collect();
        assert_eq!(dropped, vec!["srv2", "srv1"]);
    }

    #[tokio::test]
    async fn system_root_warmup_reuses_root_protects_from_child_drop_and_evicts_on_32010() {
        let fork_count = Arc::new(AtomicU64::new(0));
        let submit_count = Arc::new(AtomicU64::new(0));
        let expire_root_1 = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let fc = fork_count.clone();
        let sc = submit_count.clone();
        let expire = expire_root_1.clone();

        let (provider, calls) = serve(move |_, call| match call["method"].as_str() {
            Some("ctx.fork") => {
                let n = fc.fetch_add(1, Ordering::Relaxed) + 1;
                vec![result(call, json!({"ctx_id": format!("root_{n}")}))]
            }
            Some("task.submit") => {
                if expire.load(Ordering::SeqCst)
                    && call["params"]["ctx_id"].as_str() == Some("root_1")
                {
                    return vec![Do::Send(json!({
                        "jsonrpc": "2.0",
                        "id": call["id"],
                        "error": {"code": OASP_CODE_CONTEXT_NOT_FOUND, "message": "context expired"}
                    }))];
                }
                let n = sc.fetch_add(1, Ordering::Relaxed) + 1;
                let task = format!("t{n}");
                vec![
                    result(call, json!({"task_id": task})),
                    text(&task, 1, "ok"),
                    completed(&task, 2, &format!("srv{n}")),
                ]
            }
            _ => vec![result(call, json!({"ok": true}))],
        })
        .await;

        let control = provider.control().unwrap();
        let tool = ToolSpec {
            name: "read_file".into(),
            description: "Read file".into(),
            parameters: json!({"type": "object"}),
        };
        let tools = vec![tool];

        // 1. Subagent 1 warms system root via ctx.fork(instructions, tools, warm="eager").
        let child1 = control
            .create_context_with_system_root("subagent-sys", &tools)
            .await
            .unwrap()
            .expect("OASP supports system-root warmup");
        let mut req1 = ask(Some(&child1), &[(USER, "task one")]);
        req1.system = "subagent-sys".into();
        req1.tools = tools.clone();
        let ev1: Vec<_> = provider.stream(req1).collect().await;
        assert!(ev1.iter().any(|e| matches!(e, Ok(Event::Done { .. }))));

        // Dropping child1 drops ONLY child1's srv1 and NEVER root_1.
        control.drop_context(&child1).await.unwrap();

        // 2. Subagent 2 with identical (system, tools) reuses cached root_1 with ZERO extra ctx.fork.
        let child2 = control
            .create_context_with_system_root("subagent-sys", &tools)
            .await
            .unwrap()
            .expect("cached root_1 reused");
        let mut req2 = ask(Some(&child2), &[(USER, "task two")]);
        req2.system = "subagent-sys".into();
        req2.tools = tools.clone();
        let ev2: Vec<_> = provider.stream(req2).collect().await;
        assert!(ev2.iter().any(|e| matches!(e, Ok(Event::Done { .. }))));
        control.drop_context(&child2).await.unwrap();

        // 3. Server evicts root_1 (-32010): Subagent 3 retries whole with instructions and
        //    removes stale root_1 from cache so Subagent 4 warms fresh root_2.
        let child3 = control
            .create_context_with_system_root("subagent-sys", &tools)
            .await
            .unwrap()
            .unwrap();
        expire_root_1.store(true, Ordering::SeqCst);
        let mut req3 = ask(Some(&child3), &[(USER, "task three")]);
        req3.system = "subagent-sys".into();
        req3.tools = tools.clone();
        let ev3: Vec<_> = provider.stream(req3).collect().await;
        assert!(ev3.iter().any(|e| matches!(e, Ok(Event::Done { .. }))));
        control.drop_context(&child3).await.unwrap();

        let child4 = control
            .create_context_with_system_root("subagent-sys", &tools)
            .await
            .unwrap()
            .unwrap();
        let mut req4 = ask(Some(&child4), &[(USER, "task four")]);
        req4.system = "subagent-sys".into();
        req4.tools = tools.clone();
        let ev4: Vec<_> = provider.stream(req4).collect().await;
        assert!(ev4.iter().any(|e| matches!(e, Ok(Event::Done { .. }))));
        control.drop_context(&child4).await.unwrap();

        let forks = called(&calls, "ctx.fork");
        assert_eq!(
            forks.len(),
            2,
            "expected exactly 2 ctx.fork calls (initial + after -32010 eviction), got {forks:?}"
        );
        assert_eq!(forks[0].1["model"], "qwen4");
        assert_eq!(forks[0].1["instructions"], "subagent-sys");
        assert_eq!(forks[0].1["warm"], "eager");
        assert_eq!(forks[0].1["tools"].as_array().unwrap().len(), 1);
        assert_eq!(forks[0].1["tools"][0]["name"], "read_file");

        let submits = called(&calls, "task.submit");
        assert_eq!(submits.len(), 5);
        // Subagent 1: uses root_1, omits instructions.
        assert_eq!(submits[0].1["ctx_id"], "root_1");
        assert!(submits[0].1.get("instructions").is_none());
        // Subagent 2: reuses root_1, omits instructions.
        assert_eq!(submits[1].1["ctx_id"], "root_1");
        assert!(submits[1].1.get("instructions").is_none());
        // Subagent 3: tries root_1 (-32010), then retries whole with instructions.
        assert_eq!(submits[2].1["ctx_id"], "root_1");
        assert!(submits[2].1.get("instructions").is_none());
        assert!(submits[3].1.get("ctx_id").is_none());
        assert_eq!(submits[3].1["instructions"], "subagent-sys");
        // Subagent 4: uses newly warmed root_2 without instructions.
        assert_eq!(submits[4].1["ctx_id"], "root_2");
        assert!(submits[4].1.get("instructions").is_none());

        let drops: Vec<String> = called(&calls, "ctx.drop")
            .into_iter()
            .filter_map(|(_, p)| p["ctx_id"].as_str().map(str::to_string))
            .collect();
        assert!(!drops.iter().any(|id| id == "root_1" || id == "root_2"));
        assert_eq!(drops, vec!["srv1", "srv2", "srv3", "srv4"]);
    }

    #[tokio::test]
    async fn cross_process_snapshot_and_seed_resume_on_same_epoch_and_invalidate_on_restart() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let calls = Calls::default();
        let seen = calls.clone();
        let epoch_state = Arc::new(Mutex::new("ep_1".to_string()));
        let epoch_srv = epoch_state.clone();
        let submits = Arc::new(AtomicU64::new(0));
        let submits_srv = submits.clone();
        let conn_count = Arc::new(AtomicU64::new(0));

        tokio::spawn(async move {
            loop {
                let Ok((tcp, _)) = listener.accept().await else {
                    break;
                };
                let conn_id = conn_count.fetch_add(1, Ordering::Relaxed) as usize;
                let seen = seen.clone();
                let epoch_srv = epoch_srv.clone();
                let submits_srv = submits_srv.clone();
                tokio::spawn(async move {
                    let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
                    while let Some(Ok(WsMessage::Text(frame))) = ws.next().await {
                        let call: Value = serde_json::from_str(&frame).unwrap();
                        seen.lock().unwrap().push((conn_id, call.clone()));
                        let replies = match call["method"].as_str() {
                            Some("oasp/hello") => {
                                let ep = epoch_srv.lock().unwrap().clone();
                                vec![result(
                                    &call,
                                    json!({ "protocol": OASP_PROTOCOL_VERSION, "engine_epoch_id": ep }),
                                )]
                            }
                            Some("task.submit") => {
                                let n = submits_srv.fetch_add(1, Ordering::Relaxed) + 1;
                                let task = format!("t{n}");
                                vec![
                                    result(&call, json!({"task_id": task})),
                                    text(&task, 1, "ok"),
                                    completed(&task, 2, &format!("srv{n}")),
                                ]
                            }
                            _ => vec![result(&call, json!({"ok": true}))],
                        };
                        for r in replies {
                            if let Do::Send(val) = r {
                                ws.send(WsMessage::Text(val.to_string().into()))
                                    .await
                                    .unwrap();
                            }
                        }
                    }
                });
            }
        });

        let base = format!("http://{addr}");

        // Process 1: completes Turn 1 and snapshots (srv1, ep_1, 2).
        let p1 = HttpProvider::new(Protocol::Oasp, &base, None, "qwen4").unwrap();
        let c1 = p1.control().unwrap();
        let ctx1 = c1.create_context(None).await.unwrap();
        let ev1: Vec<_> = p1
            .stream(ask(Some(&ctx1), &[(USER, "hello")]))
            .collect()
            .await;
        assert!(ev1.iter().any(|e| matches!(e, Ok(Event::Done { .. }))));
        let snap1 = c1
            .snapshot_context(&ctx1)
            .expect("OASP context snapshot available after Turn 1");
        let sys_digest = crate::system_tools_digest("sys", &[]);
        assert_eq!(
            snap1,
            ContextSnapshot {
                server_ctx_id: "srv1".into(),
                engine_epoch_id: "ep_1".into(),
                known_messages: 2,
                system_tools_sha256: sys_digest.clone(),
            }
        );
        drop(p1);

        // Process 2 (same epoch ep_1): seeds context from snap1 -> Turn 2 sends ctx_id="srv1",
        // omits instructions, and sends ONLY the 1 new message!
        let p2 = HttpProvider::new(Protocol::Oasp, &base, None, "qwen4").unwrap();
        let c2 = p2.control().unwrap();
        let ctx2 = c2.create_context(None).await.unwrap();
        let prior = vec![
            Message::text(Role::User, "hello"),
            Message::text(Role::Assistant, "ok"),
        ];
        c2.seed_context(
            &ctx2,
            snap1.clone(),
            "sys".into(),
            Vec::new(),
            prior.clone(),
        );
        let ev2: Vec<_> = p2
            .stream(ask(
                Some(&ctx2),
                &[(USER, "hello"), (ASSISTANT, "ok"), (USER, "follow-up")],
            ))
            .collect()
            .await;
        assert!(ev2.iter().any(|e| matches!(e, Ok(Event::Done { .. }))));
        let snap2 = c2.snapshot_context(&ctx2).unwrap();
        assert_eq!(
            snap2,
            ContextSnapshot {
                server_ctx_id: "srv2".into(),
                engine_epoch_id: "ep_1".into(),
                known_messages: 4,
                system_tools_sha256: sys_digest,
            }
        );
        drop(p2);

        // Process 2b (same epoch ep_1, changed system prompt or tools): seed MUST be
        // rejected so Turn 2b sends full instructions + history instead of reusing stale KV!
        let p2b = HttpProvider::new(Protocol::Oasp, &base, None, "qwen4").unwrap();
        let c2b = p2b.control().unwrap();
        let ctx2b = c2b.create_context(None).await.unwrap();
        c2b.seed_context(
            &ctx2b,
            snap1.clone(),
            "sys-updated".into(),
            Vec::new(),
            prior.clone(),
        );
        let mut req2b = ask(
            Some(&ctx2b),
            &[
                (USER, "hello"),
                (ASSISTANT, "ok"),
                (USER, "after-prompt-edit"),
            ],
        );
        req2b.system = "sys-updated".into();
        let ev2b: Vec<_> = p2b.stream(req2b).collect().await;
        assert!(ev2b.iter().any(|e| matches!(e, Ok(Event::Done { .. }))));
        drop(p2b);

        let p2c = HttpProvider::new(Protocol::Oasp, &base, None, "qwen4").unwrap();
        let c2c = p2c.control().unwrap();
        let ctx2c = c2c.create_context(None).await.unwrap();
        let added_tool = vec![ToolSpec {
            name: "mcp__new".into(),
            description: "Added MCP tool".into(),
            parameters: json!({"type": "object"}),
        }];
        c2c.seed_context(&ctx2c, snap1, "sys".into(), added_tool.clone(), prior);
        let mut req2c = ask(
            Some(&ctx2c),
            &[(USER, "hello"), (ASSISTANT, "ok"), (USER, "after-mcp-add")],
        );
        req2c.tools = added_tool;
        let ev2c: Vec<_> = p2c.stream(req2c).collect().await;
        assert!(ev2c.iter().any(|e| matches!(e, Ok(Event::Done { .. }))));
        drop(p2c);

        // Process 3 (server restarted -> ep_2 != ep_1): seeded srv2 MUST be invalidated on connect
        // so Turn 3 sends full history + instructions with NO stale ctx_id!
        *epoch_state.lock().unwrap() = "ep_2".into();
        let p3 = HttpProvider::new(Protocol::Oasp, &base, None, "qwen4").unwrap();
        let c3 = p3.control().unwrap();
        let ctx3 = c3.create_context(None).await.unwrap();
        let prior2 = vec![
            Message::text(Role::User, "hello"),
            Message::text(Role::Assistant, "ok"),
            Message::text(Role::User, "follow-up"),
            Message::text(Role::Assistant, "ok"),
        ];
        c3.seed_context(&ctx3, snap2, "sys".into(), Vec::new(), prior2);
        let ev3: Vec<_> = p3
            .stream(ask(
                Some(&ctx3),
                &[
                    (USER, "hello"),
                    (ASSISTANT, "ok"),
                    (USER, "follow-up"),
                    (ASSISTANT, "ok"),
                    (USER, "after-restart"),
                ],
            ))
            .collect()
            .await;
        assert!(ev3.iter().any(|e| matches!(e, Ok(Event::Done { .. }))));
        drop(p3);

        let all_submits = called(&calls, "task.submit");
        assert_eq!(all_submits.len(), 5);
        // Turn 1: fresh whole request.
        assert!(all_submits[0].1.get("ctx_id").is_none());
        assert_eq!(all_submits[0].1["instructions"], "sys");
        // Turn 2 (Process 2, same epoch + matching system/tools): continued srv1, 1-message delta.
        assert_eq!(all_submits[1].1["ctx_id"], "srv1");
        assert!(all_submits[1].1.get("instructions").is_none());
        assert_eq!(all_submits[1].1["delta"].as_array().unwrap().len(), 1);
        // Turn 2b (system prompt changed): seed rejected -> full instructions + 3 messages.
        assert!(all_submits[2].1.get("ctx_id").is_none());
        assert_eq!(all_submits[2].1["instructions"], "sys-updated");
        assert_eq!(all_submits[2].1["delta"].as_array().unwrap().len(), 3);
        // Turn 2c (tools changed): seed rejected -> full instructions + 3 messages.
        assert!(all_submits[3].1.get("ctx_id").is_none());
        assert_eq!(all_submits[3].1["instructions"], "sys");
        assert_eq!(all_submits[3].1["delta"].as_array().unwrap().len(), 3);
        // Turn 3 (Process 3, restarted epoch ep_2): invalidated srv2, whole history + instructions.
        assert!(all_submits[4].1.get("ctx_id").is_none());
        assert_eq!(all_submits[4].1["instructions"], "sys");
        assert_eq!(all_submits[4].1["delta"].as_array().unwrap().len(), 5);
    }

    #[tokio::test]
    async fn http_provider_with_oasp_shared_ctx_seeds_turn_one_without_env() {
        let (provider, calls) = serve(answering()).await;
        let provider = provider.with_oasp_shared_ctx("cli-root-ctx");
        let control = provider.control().unwrap();
        let ctx = control.create_context(None).await.unwrap();
        let ev: Vec<_> = provider
            .stream(ask(Some(&ctx), &[(USER, "hi")]))
            .collect()
            .await;
        assert!(ev.iter().any(|e| matches!(e, Ok(Event::Done { .. }))));
        let submits = called(&calls, "task.submit");
        assert_eq!(submits.len(), 1);
        assert_eq!(submits[0].1["ctx_id"], "cli-root-ctx");
        assert!(submits[0].1.get("instructions").is_none());
    }

    #[test]
    fn semantic_boundaries_align_chat_message_indices_and_gate_on_profile() {
        use crate::{SemanticBoundaryHint, SemanticBoundaryKindHint};

        let mut req = Request {
            system: "fixed system prompt".into(),
            messages: vec![
                Message::text(Role::User, "inspect the repo"),
                Message {
                    role: Role::Assistant,
                    blocks: vec![
                        Block::Reasoning {
                            text: "let me read two files".into(),
                            signature: None,
                        },
                        Block::ToolCall(ToolCall {
                            id: "c1".into(),
                            name: "read_file".into(),
                            arguments: json!({"path": "a.rs"}),
                            signature: None,
                            invalid_arguments: false,
                        }),
                        Block::ToolCall(ToolCall {
                            id: "c2".into(),
                            name: "read_file".into(),
                            arguments: json!({"path": "b.rs"}),
                            signature: None,
                            invalid_arguments: false,
                        }),
                    ],
                },
                Message {
                    role: Role::User,
                    blocks: vec![
                        Block::ToolResult {
                            id: "c1".into(),
                            name: "read_file".into(),
                            content: vec![Block::Text {
                                text: "fn a() {}".into(),
                            }],
                            is_error: false,
                        },
                        Block::ToolResult {
                            id: "c2".into(),
                            name: "read_file".into(),
                            content: vec![Block::Text {
                                text: "fn b() {}".into(),
                            }],
                            is_error: false,
                        },
                    ],
                },
                Message {
                    role: Role::Assistant,
                    blocks: vec![Block::ToolCall(ToolCall {
                        id: "c3".into(),
                        name: "exec_command".into(),
                        arguments: json!({"cmd": "cargo test"}),
                        signature: None,
                        invalid_arguments: false,
                    })],
                },
                Message {
                    role: Role::User,
                    blocks: vec![Block::ToolResult {
                        id: "c3".into(),
                        name: "exec_command".into(),
                        content: vec![Block::Text {
                            text: "error: compile failed".into(),
                        }],
                        is_error: true,
                    }],
                },
            ],
            tools: Vec::new(),
            options: crate::Options {
                semantic_boundaries: vec![
                    SemanticBoundaryHint {
                        boundary_id: "sys_prefix".into(),
                        message_index: None,
                        kind: SemanticBoundaryKindHint::ImmutablePrefix,
                        tier: Some("l2".into()),
                        keep_state: Some(true),
                        pin_ttl_ms: None,
                    },
                    SemanticBoundaryHint {
                        boundary_id: "repo_read_2".into(),
                        message_index: Some(2),
                        kind: SemanticBoundaryKindHint::ImmutablePrefix,
                        tier: Some("l2".into()),
                        keep_state: Some(true),
                        pin_ttl_ms: None,
                    },
                    SemanticBoundaryHint {
                        boundary_id: "pre_ephemeral_3".into(),
                        message_index: Some(3),
                        kind: SemanticBoundaryKindHint::BranchPoint,
                        tier: Some("l1.5".into()),
                        keep_state: Some(true),
                        pin_ttl_ms: None,
                    },
                    SemanticBoundaryHint {
                        boundary_id: "ephemeral_err_4".into(),
                        message_index: Some(4),
                        kind: SemanticBoundaryKindHint::Ephemeral,
                        tier: Some("none".into()),
                        keep_state: Some(false),
                        pin_ttl_ms: None,
                    },
                ],
                ..crate::Options::default()
            },
            context_id: None,
        };

        // Without negotiated oasp.semantic.v1 profile, semantic fields stay omitted.
        let off = build_submit_params_with_semantics("ds4f", &req, false);
        assert!(off["cache"].get("semantic_boundaries").is_none());
        assert!(off["cache"].get("semantic_auto").is_none());

        // With oasp.semantic.v1 negotiated, chat indices account for:
        // [0]=system, [1]=user, [2]=assistant(2 calls), [3]=tool(c1), [4]=tool(c2),
        // [5]=assistant(c3), [6]=tool(c3).
        let on = build_submit_params_with_semantics("ds4f", &req, true);
        let bounds = on["cache"]["semantic_boundaries"].as_array().unwrap();
        assert_eq!(bounds.len(), 4);
        assert_eq!(bounds[0]["boundary_id"], "sys_prefix");
        assert_eq!(bounds[0]["message_index"], 0);
        assert_eq!(bounds[0]["kind"], "immutable_prefix");
        assert_eq!(bounds[0]["tier"], "l2");
        assert_eq!(bounds[0]["keep_state"], true);

        assert_eq!(bounds[1]["boundary_id"], "repo_read_2");
        assert_eq!(bounds[1]["message_index"], 4);
        assert_eq!(bounds[1]["kind"], "immutable_prefix");
        assert_eq!(bounds[1]["tier"], "l2");

        assert_eq!(bounds[2]["boundary_id"], "pre_ephemeral_3");
        assert_eq!(bounds[2]["message_index"], 5);
        assert_eq!(bounds[2]["kind"], "branch_point");
        assert_eq!(bounds[2]["tier"], "l1.5");
        assert_eq!(bounds[2]["keep_state"], true);

        assert_eq!(bounds[3]["boundary_id"], "ephemeral_err_4");
        assert_eq!(bounds[3]["message_index"], 6);
        assert_eq!(bounds[3]["kind"], "ephemeral");
        assert_eq!(bounds[3]["tier"], "none");
        assert_eq!(bounds[3]["keep_state"], false);

        // Even under delta continuation (`Reuse::Held`), indices remain aligned to full history.
        let reuse = Reuse::Held("srv_ctx_1".into(), 3);
        let cont = build_submit_params_typed(
            "ds4f",
            &req,
            &Overrides::default(),
            Some(&reuse),
            None,
            true,
        );
        let cont_val = serde_json::to_value(cont).unwrap();
        let cont_bounds = cont_val["cache"]["semantic_boundaries"].as_array().unwrap();
        assert_eq!(cont_bounds[3]["message_index"], 6);
        assert_eq!(cont_bounds[3]["kind"], "ephemeral");

        // Without system prompt, indices shift cleanly by -1 and system boundary is omitted.
        req.system.clear();
        let no_sys = build_submit_params_with_semantics("ds4f", &req, true);
        let no_sys_bounds = no_sys["cache"]["semantic_boundaries"].as_array().unwrap();
        assert_eq!(no_sys_bounds.len(), 3);
        assert_eq!(no_sys_bounds[0]["boundary_id"], "repo_read_2");
        assert_eq!(no_sys_bounds[0]["message_index"], 3);
    }

    #[test]
    fn semantic_cache_policy_tags_immutable_prefix_tool_turn_and_ephemeral() {
        // 1. Fresh context turn with semantic_v1 -> ImmutablePrefix (L2) + default_agentic auto-anchors.
        let fresh = ask(Some("ctx-1"), &[(USER, "analyze report")]);
        let p = build_submit_params_typed("dsv41", &fresh, &Overrides::default(), None, None, true);
        let cache = p.cache.expect("cache policy");
        assert_eq!(cache.read, Some(true));
        assert_eq!(cache.write, Some(true));
        let bounds = cache.semantic_boundaries.expect("semantic boundaries");
        assert_eq!(bounds.len(), 1);
        assert_eq!(bounds[0].boundary_id, "sys_ctx-1");
        assert_eq!(bounds[0].kind, Some(SemanticBoundaryKind::ImmutablePrefix));
        assert_eq!(bounds[0].tier, Some(KvTier::L2));
        assert_eq!(bounds[0].message_index, Some(0));
        let auto = cache.semantic_auto.expect("semantic_auto");
        assert_eq!(auto.retain_before_thinking, Some(true));
        assert_eq!(auto.retain_gap_tokens, Some(256));

        // 2. Continued turn with ToolResult -> ToolTurn (L1).
        let mut tool_req = ask(Some("ctx-1"), &[(USER, "analyze report")]);
        tool_req.messages.push(Message {
            role: Role::User,
            blocks: vec![Block::ToolResult {
                id: "call_1".into(),
                name: "web_search".into(),
                content: vec![Block::Text {
                    text: "search hits".into(),
                }],
                is_error: false,
            }],
        });
        let reuse = Reuse::Held("srv_1".into(), 1);
        let p_tool = build_submit_params_typed(
            "dsv41",
            &tool_req,
            &Overrides::default(),
            Some(&reuse),
            None,
            true,
        );
        let tool_bounds = p_tool.cache.unwrap().semantic_boundaries.unwrap();
        assert_eq!(tool_bounds[0].kind, Some(SemanticBoundaryKind::ToolTurn));
        assert_eq!(tool_bounds[0].tier, Some(KvTier::L1));

        // 3. Ephemeral compaction summary -> write=false + Ephemeral (KvTier::None), no semantic_auto.
        let mut eph = ask(None, &[(USER, "summarize older history")]);
        eph.options.ephemeral = true;
        let p_eph =
            build_submit_params_typed("dsv41", &eph, &Overrides::default(), None, None, true);
        let eph_cache = p_eph.cache.unwrap();
        assert_eq!(eph_cache.write, Some(false));
        assert!(eph_cache.semantic_auto.is_none());
        let eph_bounds = eph_cache.semantic_boundaries.unwrap();
        assert_eq!(eph_bounds[0].kind, Some(SemanticBoundaryKind::Ephemeral));
        assert_eq!(eph_bounds[0].tier, Some(KvTier::None));
    }

    #[tokio::test]
    async fn semantic_v1_anchors_fork_prefetch_drop_and_telemetry_roundtrip() {
        let seen = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let seen_srv = seen.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            while let Some(Ok(WsMessage::Text(txt))) = ws.next().await {
                let frame: Value = serde_json::from_str(txt.as_str()).unwrap();
                let id = frame["id"].clone();
                let method = frame["method"].as_str().unwrap_or("").to_string();
                let params = frame["params"].clone();
                seen_srv
                    .lock()
                    .unwrap()
                    .push((method.clone(), params.clone()));
                match method.as_str() {
                    "oasp/hello" => {
                        let resp = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "protocol": OASP_PROTOCOL_VERSION,
                                "engine_epoch_id": "ep_sem_1",
                                "accepted_profiles": [
                                    oasp_sdk::PROFILE_CORE_V1,
                                    PROFILE_SEMANTIC_V1
                                ],
                                "models": [{"id": "dsv41"}]
                            }
                        });
                        ws.send(WsMessage::Text(resp.to_string().into()))
                            .await
                            .unwrap();
                    }
                    "ctx.fork" => {
                        let bid = params
                            .pointer("/semantic_boundaries/0/boundary_id")
                            .and_then(Value::as_str)
                            .or_else(|| params.get("anchor_id").and_then(Value::as_str))
                            .unwrap_or("anchor_1");
                        let ctx_id = if params.get("anchor_id").is_some() {
                            "ctx_anchor_child"
                        } else if params.get("parent_ctx_id").is_some() {
                            "ctx_branch_1"
                        } else {
                            "ctx_sys_root_1"
                        };
                        let resp = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "ctx_id": ctx_id,
                                "parent_ctx_id": params.get("parent_ctx_id").cloned().unwrap_or(Value::Null),
                                "anchors": [{
                                    "boundary_id": bid,
                                    "ctx_id": ctx_id,
                                    "token_pos": 256,
                                    "aligned_tokens": 256,
                                    "kind": "immutable_prefix",
                                    "tier": "l2",
                                    "has_state": true,
                                    "auto_detected": false
                                }]
                            }
                        });
                        ws.send(WsMessage::Text(resp.to_string().into()))
                            .await
                            .unwrap();
                    }
                    "ctx.anchors" => {
                        let resp = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "anchors": [{
                                    "boundary_id": "octos_sys_root_1",
                                    "ctx_id": "ctx_sys_root_1",
                                    "token_pos": 256,
                                    "aligned_tokens": 256,
                                    "kind": "immutable_prefix",
                                    "tier": "l2",
                                    "has_state": true,
                                    "auto_detected": false
                                }]
                            }
                        });
                        ws.send(WsMessage::Text(resp.to_string().into()))
                            .await
                            .unwrap();
                    }
                    "ctx.anchor.prefetch" => {
                        let resp = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "ok": true,
                                "boundary_id": params.get("boundary_id").cloned().unwrap_or(Value::Null),
                                "ctx_id": params.get("ctx_id").cloned().unwrap_or(Value::Null),
                                "hydrated_chunks": 4,
                                "hydrated_tokens": 1024,
                                "tier": "l1",
                                "elapsed_ms": 12
                            }
                        });
                        ws.send(WsMessage::Text(resp.to_string().into()))
                            .await
                            .unwrap();
                    }
                    "ctx.anchor.drop" => {
                        let resp = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "ok": true,
                                "deleted": true,
                                "boundary_id": params["boundary_id"]
                            }
                        });
                        ws.send(WsMessage::Text(resp.to_string().into()))
                            .await
                            .unwrap();
                    }
                    "task.submit" => {
                        ws.send(WsMessage::Text(
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {"task_id": "tsk_sem_1", "status": "queued"}
                            })
                            .to_string()
                            .into(),
                        ))
                        .await
                        .unwrap();
                        ws.send(WsMessage::Text(json!({
                            "jsonrpc": "2.0",
                            "method": "task/event",
                            "params": {
                                "type": "task.completed",
                                "task_id": "tsk_sem_1",
                                "seq": 1,
                                "status": "completed",
                                "output_ctx_id": "ctx_out_1",
                                "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "SEM_OK"}]}],
                                "usage": {
                                    "input_tokens": 512,
                                    "output_tokens": 8,
                                    "input_tokens_details": {"cached_tokens": 480},
                                    "semantic_checkpoint": {
                                        "restored_boundary_id": "octos_sys_root_1",
                                        "restored_prefix_tokens": 480,
                                        "re_prefill_tokens": 32,
                                        "anchors": [{
                                            "boundary_id": "turn_1",
                                            "ctx_id": "ctx_out_1",
                                            "token_pos": 520,
                                            "aligned_tokens": 512,
                                            "kind": "turn_end",
                                            "tier": "l1",
                                            "has_state": true,
                                            "auto_detected": true
                                        }]
                                    }
                                }
                            }
                        }).to_string().into())).await.unwrap();
                    }
                    _ => {
                        ws.send(WsMessage::Text(
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {"deleted": true}
                            })
                            .to_string()
                            .into(),
                        ))
                        .await
                        .unwrap();
                    }
                }
            }
        });

        let base = format!("ws://{addr}/v1/oasp/ws");
        let http = HttpProvider::new(Protocol::Oasp, &base, None, "dsv41").unwrap();
        let oasp = http.oasp().expect("OASP provider");
        let ctrl = http.control().expect("SessionControl");

        // 1. System-root warmup registers ImmutablePrefix (L2) + semantic_auto.
        let root_ctx = ctrl
            .create_context_with_system_root("sys prompt", &[])
            .await
            .unwrap()
            .expect("system root created");
        assert!(oasp.supports_semantic_v1());

        // 2. Submit turn -> surfaces semantic_checkpoint in Telemetry and updates context anchors.
        let evs: Vec<_> = http
            .stream(ask(Some(&root_ctx), &[(USER, "hello")]))
            .collect()
            .await;
        assert!(evs.iter().any(|e| matches!(
            e,
            Ok(Event::Telemetry(v))
                if v["semantic_checkpoint"]["restored_boundary_id"] == "octos_sys_root_1"
                && v["semantic_checkpoint"]["restored_prefix_tokens"] == 480
        )));
        assert_eq!(oasp.context_anchors(&root_ctx).len(), 1);
        assert_eq!(oasp.context_anchors(&root_ctx)[0].boundary_id, "turn_1");

        // 3. Prefetch via SessionControl promotes latest anchor to L1.
        ctrl.prefetch_context(&root_ctx).await.unwrap();

        // 4. Direct anchor RPCs: list, fork_from_anchor, drop.
        let listed = oasp.list_anchors(Some("ctx_sys_root_1")).await.unwrap();
        assert_eq!(listed.anchors.len(), 1);
        let child_ctx = oasp
            .fork_from_anchor("octos_sys_root_1", "sys prompt".into(), vec![], vec![])
            .await
            .unwrap();
        assert!(!child_ctx.is_empty());
        let dropped = oasp
            .drop_anchor(CtxAnchorDropParams {
                boundary_id: "octos_sys_root_1".into(),
                unpin: true,
            })
            .await
            .unwrap();
        assert!(dropped.ok && dropped.deleted);

        // Verify ctx.fork included semantic_boundaries & semantic_auto.
        let recorded = seen.lock().unwrap().clone();
        let first_fork = recorded
            .iter()
            .find(|(m, _)| m == "ctx.fork")
            .expect("ctx.fork called");
        assert_eq!(
            first_fork.1["semantic_boundaries"][0]["kind"],
            "immutable_prefix"
        );
        assert_eq!(first_fork.1["semantic_boundaries"][0]["tier"], "l2");
        assert!(first_fork.1.get("semantic_auto").is_some());

        server.abort();
    }

    #[tokio::test]
    #[ignore = "requires live OASP v0.3.0 endpoint (OASP_LIVE_URL, OASP_LIVE_MODEL)"]
    async fn live_oasp_semantic_v1_octos_provider_verification() {
        let base = std::env::var("OASP_LIVE_URL")
            .unwrap_or_else(|_| "ws://100.119.99.27:8088/v1/oasp/ws".into());
        let model =
            std::env::var("OASP_LIVE_MODEL").unwrap_or_else(|_| "DeepSeek-V4.1-Flash".into());
        let http =
            HttpProvider::new(Protocol::Oasp, &base, Some("ominix-local".into()), &model).unwrap();
        let oasp = http.oasp().expect("OASP provider");
        let ctrl = http.control().expect("SessionControl");

        // 1. Warm immutable system root (L2 SSD) + verify semantic_v1 negotiated.
        let salt = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let sys_prompt = (0..140)
            .map(|i| format!("octos_sem_{salt}_policy_{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        let root_ctx = ctrl
            .create_context_with_system_root(&sys_prompt, &[])
            .await
            .expect("create_context_with_system_root")
            .expect("root context created");
        assert!(
            oasp.supports_semantic_v1(),
            "live endpoint must negotiate oasp.semantic.v1"
        );
        let root_anchors = oasp.context_anchors(&root_ctx);
        assert!(
            !root_anchors.is_empty(),
            "system root should materialize an ImmutablePrefix anchor"
        );
        let root_bid = root_anchors[0].boundary_id.clone();

        // 2. Query server anchors, prefetch to L1, and fork directly by boundary_id.
        let listed = oasp.list_anchors(None).await.expect("list_anchors");
        assert!(
            listed.anchors.iter().any(|a| a.boundary_id == root_bid),
            "server ctx.anchors must include {root_bid}"
        );
        ctrl.prefetch_context(&root_ctx)
            .await
            .expect("prefetch_context");

        let forked_ctx = oasp
            .fork_from_anchor(&root_bid, sys_prompt.clone(), vec![], vec![])
            .await
            .expect("fork_from_anchor");

        // 3. Run real turn on anchor-forked context + ephemeral throwaway turn.
        let mut req = Request {
            system: sys_prompt.clone(),
            messages: vec![Message::text(
                Role::User,
                "Reply with exactly: OCTOS_SEM_OK",
            )],
            tools: Vec::new(),
            options: Options {
                max_output_tokens: 64,
                effort: Some(Effort::Off),
                ..Default::default()
            },
            context_id: Some(forked_ctx.clone()),
        };
        let evs: Vec<_> = http.stream(req.clone()).collect().await;
        assert!(
            evs.iter().any(|e| matches!(e, Ok(Event::Done { .. }))),
            "forked turn completed: {evs:?}"
        );

        req.context_id = None;
        req.options.ephemeral = true;
        req.messages = vec![Message::text(Role::User, "Reply with exactly: EPH_OK")];
        let eph_evs: Vec<_> = http.stream(req).collect().await;
        assert!(
            eph_evs.iter().any(|e| matches!(e, Ok(Event::Done { .. }))),
            "ephemeral turn completed: {eph_evs:?}"
        );

        // 4. Clean up forked child + anchor.
        let _ = ctrl.drop_context(&forked_ctx).await;
        let _ = ctrl.drop_context(&root_ctx).await;
        let _ = oasp
            .drop_anchor(CtxAnchorDropParams {
                boundary_id: root_bid,
                unpin: true,
            })
            .await;
    }
}

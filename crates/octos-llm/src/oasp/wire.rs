use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use oasp_sdk::{
    CachePolicy, GenerationParams, KvTier, Modality, OaspEndpoint, OaspError, ReasoningEffort,
    Schedule, SemanticAutoConfig, SemanticBoundary, SemanticBoundaryKind, TaskEvent,
    TaskSubmitParams, TaskUsage,
};
use serde_json::{Value, json};
use url::Url;

use super::{
    OASP_CODE_CONSTRAINT_INVALID, OASP_CODE_CONTEXT_LENGTH_EXCEEDED, OASP_CODE_CONTEXT_NOT_FOUND,
    OASP_CODE_CONTEXT_WINDOW_EXCEEDED, OASP_CODE_DEADLINE_MISSED, OASP_CODE_GROUP_CLOSED,
    OASP_CODE_GROUP_NOT_FOUND, OASP_CODE_OVERLOADED_SHED, OASP_CODE_PERMISSION_DENIED,
    OASP_CODE_PREEMPTED_UNRECOVERABLE, OASP_CODE_TASK_NOT_FOUND, OASP_CODE_UNSUPPORTED_MODALITY,
    Overrides, Reuse,
};
use crate::{
    Block, Effort, Error, Event, Message, Request, Role, SemanticBoundaryKindHint, StopReason,
    ToolCall, ToolSpec, Usage,
};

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

pub(super) fn encode_tools(tools: &[ToolSpec]) -> Option<Vec<Value>> {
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

pub(super) fn estimate_system_tools_tokens(system: &str, tools: &[ToolSpec]) -> u64 {
    let mut bytes = system.len();
    for t in tools {
        bytes += t.name.len() + t.description.len() + t.parameters.to_string().len() + 32;
    }
    ((bytes as u64) / 4).max(1)
}

pub(super) fn estimate_messages_tokens(messages: &[Message]) -> u64 {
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

pub(super) fn has_tool_result(messages: &[Message]) -> bool {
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
pub(super) fn build_submit_params_typed(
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

    let request_class = input.options.workload_class.map(|c| match c {
        crate::WorkloadClass::Interactive => oasp_sdk::WorkloadClass::Interactive,
        crate::WorkloadClass::Control => oasp_sdk::WorkloadClass::Control,
        crate::WorkloadClass::Agent => oasp_sdk::WorkloadClass::Agent,
        crate::WorkloadClass::Batch => oasp_sdk::WorkloadClass::Batch,
        crate::WorkloadClass::Background => oasp_sdk::WorkloadClass::Background,
    });
    let effective_class = overrides.class.or(request_class);
    let schedule = if effective_class.is_some() || overrides.priority.is_some() {
        Some(Schedule {
            class: effective_class,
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

pub(super) fn map_sdk_error(err: OaspError) -> (Error, Option<Duration>) {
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
    pub(super) last_seq: u64,
    requested_max_output: u32,
    text: String,
    text_streamed: bool,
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
                            // A gateway can stream a tool delimiter before it recognizes
                            // a function call. Keep leading punctuation provisional until
                            // message content arrives or the completed items resolve it.
                            if self.text_streamed {
                                out.push(Event::TextDelta(d.to_owned()));
                            } else if d
                                .bytes()
                                .any(|b| !b.is_ascii_whitespace() && !b.is_ascii_punctuation())
                            {
                                self.text_streamed = true;
                                out.push(Event::TextDelta(self.text.clone()));
                            }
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
                let final_text = if self.text_streamed {
                    std::mem::take(&mut self.text)
                } else {
                    // A message may legitimately consist entirely of symbols. Preserve
                    // it as well as streams from engines that omit completed output.
                    let text = if out_text.is_empty() && out_calls.is_empty() {
                        std::mem::take(&mut self.text)
                    } else {
                        out_text
                    };
                    if !text.is_empty() {
                        out.push(Event::TextDelta(text.clone()));
                    }
                    text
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

pub(super) fn convert_usage(u: &TaskUsage) -> Usage {
    let cached = u.input_tokens_details.cached_tokens;
    Usage {
        input_tokens: u.input_tokens.saturating_sub(cached),
        output_tokens: u.output_tokens,
        cache_read_tokens: cached,
    }
}

pub(super) fn next_idempotency_key() -> String {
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

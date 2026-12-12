//! Minimal zero-SDK OASP/1.0-draft WebSocket JSON-RPC provider module.
//!
//! Speaks `oasp/hello` -> `task.submit` -> `task/event` (`task.delta`, `task.completed`,
//! `task.failed`, `task.cancelled`, `task.deadline_missed`) over `ws://.../v1/oasp/ws`.

use std::time::Duration;

use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::{Message as WsMessage, client::IntoClientRequest};
use url::Url;

use crate::{Block, Effort, Error, Event, Message, Request, Role, StopReason, ToolCall, Usage};

pub const OASP_PROTOCOL_VERSION: &str = "oasp/1.0-draft";
pub const OASP_CODE_PERMISSION_DENIED: i64 = -32012;
pub const OASP_CODE_DEADLINE_MISSED: i64 = -32014;
pub const OASP_CODE_CONTEXT_LENGTH_EXCEEDED: i64 = -32015;
pub const OASP_CODE_OVERLOADED_SHED: i64 = -32021;
pub const OASP_CODE_CONTEXT_WINDOW_EXCEEDED: i64 = -32022;
pub const OASP_CODE_CONSTRAINT_INVALID: i64 = -32031;
pub const OASP_CODE_PREEMPTED_UNRECOVERABLE: i64 = -32040;

const RPC_TIMEOUT: Duration = Duration::from_secs(300);

/// Normalize an HTTP/HTTPS/WS/WSS base URL into an OASP WebSocket endpoint (`.../v1/oasp/ws`).
pub fn normalize_ws_url(base_url: &str) -> Result<Url, Error> {
    let mut url = Url::parse(base_url).map_err(|e| Error::Protocol(e.to_string()))?;
    match url.scheme() {
        "http" => {
            let _ = url.set_scheme("ws");
        }
        "https" => {
            let _ = url.set_scheme("wss");
        }
        "ws" | "wss" => {}
        _ => {
            return Err(Error::Protocol(
                "OASP URL must use http/https/ws/wss".into(),
            ));
        }
    }
    let path = url.path().trim_end_matches('/');
    let target = if path.is_empty() {
        "/v1/oasp/ws".into()
    } else if path.ends_with("/ws") {
        path.into()
    } else if path.ends_with("/v1") {
        format!("{path}/oasp/ws")
    } else {
        format!("{path}/v1/oasp/ws")
    };
    url.set_path(&target);
    Ok(url)
}

/// Encode an `octos_llm::Request` into OASP `task.submit` params.
pub fn build_submit_params(model: &str, input: &Request) -> Value {
    let max_out = input.options.max_output_tokens;
    let mut delta = Vec::new();
    for msg in &input.messages {
        encode_message(msg, &mut delta);
    }
    let mut generation = json!({"max_output_tokens": if max_out == 0 { 8192 } else { max_out }});
    if let Some(t) = input.options.temperature {
        generation["temperature"] = json!(t);
    }
    if let Some(p) = input.options.top_p {
        generation["top_p"] = json!(p);
    }
    if let Some(k) = input.options.top_k {
        generation["top_k"] = json!(k);
    }
    if let Some(effort) = input.options.effort {
        generation["reasoning_effort"] = json!(match effort {
            Effort::Off => "none",
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High => "high",
            Effort::Max => "max",
        });
    }
    if !input.tools.is_empty() {
        generation["tools"] = json!(
            input
                .tools
                .iter()
                .map(|t| json!({
                    "type": "function", "name": t.name, "description": t.description,
                    "parameters": t.parameters, "strict": false
                }))
                .collect::<Vec<_>>()
        );
    }
    let mut params =
        json!({"modality": "llm", "model": model, "delta": delta, "generation": generation});
    if !input.system.is_empty() {
        params["instructions"] = json!(input.system);
    }
    params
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
        OASP_CODE_CONSTRAINT_INVALID | -32602 => 400,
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

/// Classify OASP terminal failure events (`task.failed`, `task.cancelled`, `task.deadline_missed`).
pub fn classify_terminal_error(ev: &Value) -> Error {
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
    text: String,
    reasoning: String,
    tool_calls: Vec<(String, String, String, String)>,
}

impl OaspDecoder {
    /// Decode one `task/event` payload. Returns `Ok(true)` once terminal `Event::Done` is emitted.
    pub fn push(&mut self, ev: &Value, out: &mut Vec<Event>) -> Result<bool, Error> {
        let seq = ev.get("seq").and_then(Value::as_u64).unwrap_or(0);
        if seq > 0 {
            if seq <= self.last_seq {
                return Ok(false);
            }
            self.last_seq = seq;
        }
        match str_field(ev, "type") {
            "task.delta" => {
                match ev.get("kind").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(d) = ev
                            .get("delta")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            self.text.push_str(d);
                            out.push(Event::TextDelta(d.to_string()));
                        }
                    }
                    Some("reasoning") => {
                        if let Some(d) = ev
                            .get("delta")
                            .or_else(|| ev.get("reasoning_content"))
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            self.reasoning.push_str(d);
                            out.push(Event::ReasoningDelta(d.to_string()));
                        }
                    }
                    Some("tool_call_start") => {
                        if let Some(item) = ev
                            .get("item")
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
                        if let (Some(iid), Some(d)) = (
                            ev.get("item_id").and_then(Value::as_str),
                            ev.get("delta").and_then(Value::as_str),
                        ) && let Some(slot) =
                            self.tool_calls.iter_mut().find(|(id, ..)| id == iid)
                        {
                            slot.3.push_str(d);
                        }
                    }
                    Some("tool_call") => {
                        let iid = str_field(ev, "item_id").to_string();
                        let cid = ev
                            .get("call_id")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .unwrap_or(&iid)
                            .to_string();
                        self.tool_calls.push((
                            iid,
                            cid,
                            str_field(ev, "name").into(),
                            str_field(ev, "arguments").into(),
                        ));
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
                if let Some(u) = parse_usage(ev.get("usage")) {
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
                for call in calls {
                    out.push(Event::ToolCall(call.clone()));
                    blocks.push(Block::ToolCall(call));
                }
                let reason = if has_calls {
                    StopReason::ToolUse
                } else if ev.get("status").and_then(Value::as_str) == Some("incomplete") {
                    StopReason::MaxTokens
                } else {
                    StopReason::EndTurn
                };
                out.push(Event::Done { reason, blocks });
                Ok(true)
            }
            "task.failed" | "task.cancelled" | "task.deadline_missed" => {
                Err(classify_terminal_error(ev))
            }
            _ => Ok(false),
        }
    }
}

fn str_field<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn parse_tool_call(id: String, name: String, raw_args: &str) -> ToolCall {
    let trimmed = raw_args.trim();
    if trimmed.is_empty() {
        return ToolCall {
            id,
            name,
            arguments: json!({}),
            signature: None,
            invalid_arguments: false,
        };
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(arguments) => ToolCall {
            id,
            name,
            arguments,
            signature: None,
            invalid_arguments: false,
        },
        Err(_) => ToolCall {
            id,
            name,
            arguments: json!({}),
            signature: None,
            invalid_arguments: true,
        },
    }
}

fn extract_completed_output(ev: &Value) -> (String, String, Vec<ToolCall>) {
    let (mut text, mut reasoning, mut calls) = (String::new(), String::new(), Vec::new());
    if let Some(r) = ev.get("reasoning_content").and_then(Value::as_str) {
        reasoning.push_str(r);
    }
    for item in ev
        .get("output")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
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
                    _ => parse_tool_call(id, name.into(), ""),
                };
                calls.push(call);
            }
            _ => {}
        }
    }
    (text, reasoning, calls)
}

fn parse_usage(v: Option<&Value>) -> Option<Usage> {
    let u = v?;
    let raw_in = u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
    let output_tokens = u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
    let details = u.get("input_tokens_details");
    let cached = details
        .and_then(|d| d.get("cached_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let write = details
        .and_then(|d| d.get("cache_write_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    Some(Usage {
        input_tokens: raw_in.saturating_sub(cached).saturating_sub(write),
        output_tokens,
        cache_read_tokens: cached,
    })
}

/// Execute one OASP WebSocket turn (`oasp/hello` -> `task.submit` -> `task/event` stream).
pub(crate) async fn run_ws_attempt(
    endpoint: &Url,
    api_key: Option<&str>,
    model: &str,
    request: &Request,
    tx: &mpsc::Sender<Result<Event, Error>>,
) -> Result<(), Error> {
    let mut ws_req = endpoint
        .as_str()
        .into_client_request()
        .map_err(|e| Error::Protocol(e.to_string()))?;
    if let Some(key) = api_key.filter(|k| !k.trim().is_empty()) {
        let hv = format!("Bearer {}", key.trim())
            .parse()
            .map_err(|_| Error::Protocol("invalid API key header".into()))?;
        ws_req.headers_mut().insert("Authorization", hv);
    }
    let (mut ws, _) = tokio::time::timeout(
        Duration::from_secs(20),
        tokio_tungstenite::connect_async(ws_req),
    )
    .await
    .map_err(|_| Error::Interrupted("OASP WebSocket connect timed out".into()))?
    .map_err(|e| Error::Interrupted(format!("OASP WebSocket connect failed: {e}")))?;

    let hello = json!({"jsonrpc": "2.0", "id": 1, "method": "oasp/hello", "params": {
        "protocol": OASP_PROTOCOL_VERSION,
        "client": {"name": "octos-llm", "version": env!("CARGO_PKG_VERSION")},
        "profiles": ["core/v1", "llm/v1"],
    }});
    ws.send(WsMessage::Text(hello.to_string().into()))
        .await
        .map_err(|e| Error::Interrupted(e.to_string()))?;
    let mut early = Vec::new();
    wait_rpc_result(&mut ws, 1, &mut early).await?;

    let submit = json!({"jsonrpc": "2.0", "id": 2, "method": "task.submit", "params": build_submit_params(model, request)});
    ws.send(WsMessage::Text(submit.to_string().into()))
        .await
        .map_err(|e| Error::Interrupted(e.to_string()))?;
    let submit_res = wait_rpc_result(&mut ws, 2, &mut early).await?;
    let task_id = submit_res
        .get("task_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let (mut decoder, mut emitted) = (OaspDecoder::default(), Vec::new());
    for ev in early {
        if matches_task(&ev, &task_id) {
            let done = decoder.push(&ev, &mut emitted)?;
            for item in emitted.drain(..) {
                if tx.send(Ok(item)).await.is_err() {
                    return Ok(());
                }
            }
            if done {
                return Ok(());
            }
        }
    }

    while let Some(frame) = tokio::time::timeout(RPC_TIMEOUT, ws.next())
        .await
        .map_err(|_| Error::Interrupted("OASP stream read timed out".into()))?
    {
        let text = match frame.map_err(|e| Error::Interrupted(e.to_string()))? {
            WsMessage::Text(t) => t,
            WsMessage::Ping(p) => {
                let _ = ws.send(WsMessage::Pong(p)).await;
                continue;
            }
            WsMessage::Close(_) => break,
            _ => continue,
        };
        let val: Value = serde_json::from_str(&text)
            .map_err(|e| Error::Interrupted(format!("invalid OASP JSON: {e}")))?;
        if val.get("method").and_then(Value::as_str) == Some("task/event")
            && let Some(params) = val.get("params")
            && matches_task(params, &task_id)
        {
            let done = decoder.push(params, &mut emitted)?;
            for item in emitted.drain(..) {
                if tx.send(Ok(item)).await.is_err() {
                    return Ok(());
                }
            }
            if done {
                let _ = ws.close(None).await;
                return Ok(());
            }
        }
    }
    Err(Error::Interrupted(
        "OASP stream closed before task.completed".into(),
    ))
}

fn matches_task(ev: &Value, task_id: &str) -> bool {
    task_id.is_empty() || ev.get("task_id").and_then(Value::as_str) == Some(task_id)
}

async fn wait_rpc_result<S>(
    ws: &mut S,
    expected_id: u64,
    early: &mut Vec<Value>,
) -> Result<Value, Error>
where
    S: futures::Stream<Item = Result<WsMessage, tokio_tungstenite::tungstenite::Error>>
        + futures::Sink<WsMessage, Error = tokio_tungstenite::tungstenite::Error>
        + Unpin,
{
    while let Some(frame) = tokio::time::timeout(RPC_TIMEOUT, ws.next())
        .await
        .map_err(|_| Error::Interrupted("OASP RPC timed out".into()))?
    {
        let text = match frame.map_err(|e| Error::Interrupted(e.to_string()))? {
            WsMessage::Text(t) => t,
            WsMessage::Ping(p) => {
                let _ = ws.send(WsMessage::Pong(p)).await;
                continue;
            }
            WsMessage::Close(_) => break,
            _ => continue,
        };
        let val: Value = serde_json::from_str(&text)
            .map_err(|e| Error::Interrupted(format!("invalid OASP RPC: {e}")))?;
        if val.get("id").and_then(Value::as_u64) == Some(expected_id) {
            if let Some(err) = val.get("error") {
                return Err(map_rpc_error(
                    err.get("code").and_then(Value::as_i64).unwrap_or(-32603),
                    err.get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("OASP RPC error"),
                ));
            }
            return Ok(val.get("result").cloned().unwrap_or(Value::Null));
        }
        if val.get("method").and_then(Value::as_str) == Some("task/event")
            && let Some(params) = val.get("params")
        {
            early.push(params.clone());
        }
    }
    Err(Error::Interrupted(format!(
        "OASP closed waiting for RPC id={expected_id}"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{HttpProvider, LlmProvider, Options, Protocol, ToolSpec};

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
        assert!(evs.iter().any(|e| matches!(e, Event::Usage(u) if u.input_tokens == 200 && u.output_tokens == 120 && u.cache_read_tokens == 700)));
        assert!(evs.iter().any(|e| matches!(e, Event::Done { reason: StopReason::ToolUse, blocks } if blocks.iter().any(|b| matches!(b, Block::ToolCall(tc) if tc.id == "call_9" && tc.arguments["path"] == "lib.rs")))));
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
}

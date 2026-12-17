//! Minimal zero-SDK OASP/1.0-draft WebSocket JSON-RPC provider module.
//!
//! Speaks `oasp/hello` -> `task.submit` -> `task/event` (`task.delta`, `task.completed`,
//! `task.failed`, `task.cancelled`, `task.deadline_missed`) over `ws://.../v1/oasp/ws`.
//! One connection carries every task of a provider. A caller that asks for a
//! context ([`SessionControl`]) has later requests sent as that context plus
//! what is new (`ctx_id` + `delta`); `ctx.fork`, `ctx.pin`, `ctx.hint`,
//! `ctx.drop`, `task.cancel` and `task.attach` are used on its behalf.

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use futures::{
    SinkExt, StreamExt,
    future::BoxFuture,
    stream::{SplitSink, SplitStream},
};
use serde_json::{Value, json};
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot};
use tokio_tungstenite::tungstenite::{Message as WsMessage, client::IntoClientRequest};
use url::Url;

use crate::{
    Block, Effort, Error, Event, Message, Request, Role, SessionControl, StopReason, ToolCall,
    Usage,
};

pub const OASP_PROTOCOL_VERSION: &str = "oasp/1.0-draft";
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
        // Asking again as it was asked gets the same answer: a context or a
        // task the server no longer has, a group that takes no more members.
        OASP_CODE_CONTEXT_NOT_FOUND | OASP_CODE_TASK_NOT_FOUND => 404,
        OASP_CODE_GROUP_NOT_FOUND | OASP_CODE_GROUP_CLOSED => 409,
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
    // The server stopped the task on purpose and gave no code for it, as it
    // does to the members of a group another member has won: the same
    // request is not sent again.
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
type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// One connection, shared by every call and task of a provider. A reader task
/// hands each reply to the call that waits for it and each `task/event` to
/// the stream of its task.
struct Link {
    sink: AsyncMutex<SplitSink<Socket, WsMessage>>,
    next_id: AtomicU64,
    routes: Mutex<Routes>,
    /// Dropped with the link, which ends the reader and with it the connection.
    _owned: oneshot::Sender<()>,
}

/// Where the events of a task a call starts will go, and the task's name
/// when the caller knows it already, as it does when attaching.
type Starting = (Option<String>, mpsc::UnboundedSender<Value>);

#[derive(Default)]
struct Routes {
    replies: HashMap<u64, oneshot::Sender<Result<Value, Error>>>,
    /// The events of a task go here from the moment the reply to the call
    /// that started or attached it names the task.
    starting: HashMap<u64, Starting>,
    tasks: HashMap<String, mpsc::UnboundedSender<Value>>,
    /// Calls that would have started a task but whose caller left before the reply.
    abandoned: HashSet<u64>,
    closed: bool,
}

impl Link {
    async fn open(endpoint: &Url, api_key: Option<&str>) -> Result<Arc<Self>, Error> {
        let mut request = endpoint
            .as_str()
            .into_client_request()
            .map_err(|e| Error::Protocol(e.to_string()))?;
        if let Some(key) = api_key.filter(|k| !k.trim().is_empty()) {
            let value = format!("Bearer {}", key.trim())
                .parse()
                .map_err(|_| Error::Protocol("invalid API key header".into()))?;
            request.headers_mut().insert("Authorization", value);
        }
        let connect = tokio_tungstenite::connect_async(request);
        let (socket, _) = tokio::time::timeout(Duration::from_secs(20), connect)
            .await
            .map_err(|_| Error::Interrupted("OASP WebSocket connect timed out".into()))?
            .map_err(|e| Error::Interrupted(format!("OASP WebSocket connect failed: {e}")))?;
        let (sink, source) = socket.split();
        let (owned, dropped) = oneshot::channel();
        let link = Arc::new(Self {
            sink: AsyncMutex::new(sink),
            next_id: AtomicU64::new(1),
            routes: Mutex::default(),
            _owned: owned,
        });
        tokio::spawn(Self::read(Arc::downgrade(&link), source, dropped));
        let hello = json!({
            "protocol": OASP_PROTOCOL_VERSION,
            "client": {"name": "octos-llm", "version": env!("CARGO_PKG_VERSION")},
            "profiles": ["core/v1", "llm/v1"],
        });
        link.call("oasp/hello", hello, None).await?;
        Ok(link)
    }

    /// Runs until the server closes the connection or nothing holds the
    /// link any more; the connection ends with it either way.
    async fn read(
        link: Weak<Self>,
        mut source: SplitStream<Socket>,
        mut dropped: oneshot::Receiver<()>,
    ) {
        loop {
            let frame = tokio::select! {
                _ = &mut dropped => return,
                frame = source.next() => frame,
            };
            let (Some(Ok(frame)), Some(link)) = (frame, link.upgrade()) else {
                break;
            };
            let text = match frame {
                WsMessage::Text(text) => text,
                WsMessage::Ping(payload) => {
                    let _ = link.sink.lock().await.send(WsMessage::Pong(payload)).await;
                    continue;
                }
                WsMessage::Close(_) => break,
                _ => continue,
            };
            let Ok(message) = serde_json::from_str::<Value>(&text) else {
                break;
            };
            // A task whose starter has left is stopped as soon as it is named.
            let mut orphan = None;
            {
                let routes = &mut *link.routes.lock().unwrap();
                if message.get("method").and_then(Value::as_str) == Some("task/event") {
                    let task = str_field(&message["params"], "task_id");
                    if let Some(events) = routes.tasks.get(task)
                        && events.send(message["params"].clone()).is_err()
                    {
                        routes.tasks.remove(task);
                    }
                } else if let Some(id) = message.get("id").and_then(Value::as_u64) {
                    let reply = match message.get("error") {
                        Some(error) => Err(map_rpc_error(
                            error.get("code").and_then(Value::as_i64).unwrap_or(-32603),
                            error
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("OASP RPC error"),
                        )),
                        None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
                    };
                    let named = reply
                        .as_ref()
                        .ok()
                        .map(|result| str_field(result, "task_id"))
                        .filter(|task| !task.is_empty());
                    match routes.starting.remove(&id) {
                        // A reply that does not name the task leaves the
                        // name the caller gave.
                        Some((known, events)) if reply.is_ok() => {
                            if let Some(task) = named.map(str::to_string).or(known) {
                                routes.tasks.insert(task, events);
                            }
                        }
                        Some(_) => {}
                        None => {
                            if let (true, Some(task)) = (routes.abandoned.remove(&id), named) {
                                orphan = Some(task.to_string());
                            }
                        }
                    }
                    if let Some(waiting) = routes.replies.remove(&id) {
                        let _ = waiting.send(reply);
                    }
                }
            }
            if let Some(task) = orphan {
                tokio::spawn(async move {
                    let _ = link
                        .call("task.cancel", json!({"task_id": task}), None)
                        .await;
                });
            }
        }
        // Dropping the senders tells every call and task that the link is gone.
        if let Some(link) = link.upgrade() {
            let routes = &mut *link.routes.lock().unwrap();
            routes.closed = true;
            routes.replies.clear();
            routes.starting.clear();
            routes.tasks.clear();
        }
    }

    fn closed(&self) -> bool {
        self.routes.lock().unwrap().closed
    }

    /// Call a method and wait for its result. `events` receives the events
    /// of the task the call starts or attaches.
    async fn call(
        &self,
        method: &str,
        params: Value,
        events: Option<Starting>,
    ) -> Result<Value, Error> {
        /// Takes the call's entries back when the caller stops waiting,
        /// whether it returned, gave up or was dropped. A task the reply
        /// would have started is then stopped when the reply names it.
        struct Waiting<'a>(&'a Link, u64);
        impl Drop for Waiting<'_> {
            fn drop(&mut self) {
                let routes = &mut *self.0.routes.lock().unwrap();
                routes.replies.remove(&self.1);
                if routes.starting.remove(&self.1).is_some() && !routes.closed {
                    routes.abandoned.insert(self.1);
                }
            }
        }
        let gone = || Error::Interrupted("OASP connection closed".into());
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (reply, waiting) = oneshot::channel();
        {
            let routes = &mut *self.routes.lock().unwrap();
            if routes.closed {
                return Err(gone());
            }
            routes.replies.insert(id, reply);
            if let Some(events) = events {
                routes.starting.insert(id, events);
            }
        }
        let _waiting = Waiting(self, id);
        let frame = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let sent = self
            .sink
            .lock()
            .await
            .send(WsMessage::Text(frame.to_string().into()))
            .await;
        sent.map_err(|e| Error::Interrupted(e.to_string()))?;
        match tokio::time::timeout(RPC_TIMEOUT, waiting).await {
            Ok(Ok(reply)) => reply,
            Ok(Err(_)) => Err(gone()),
            Err(_) => Err(Error::Interrupted("OASP RPC timed out".into())),
        }
    }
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
    sent: Vec<Message>,
}

/// What the process sets for every OASP task, whatever asks for it:
///
/// - `OASP_GROUP_ID`: the group the task is submitted to, as a field only.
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
    seed: Option<i64>,
    temperature: Option<f32>,
    class: Option<String>,
    priority: Option<u8>,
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
        const CLASSES: [&str; 5] = ["control", "interactive", "agent", "batch", "background"];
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
            v.parse::<f32>().is_ok_and(|t| t.is_finite() && t >= 0.0)
        });
        let class = known("OASP_SCHEDULE_CLASS", &|v| {
            CLASSES.contains(&v.to_ascii_lowercase().as_str())
        });
        let priority = known("OASP_PRIORITY", &|v| v.parse::<u8>().is_ok());
        let set = Self {
            group: set("OASP_GROUP_ID"),
            seed: seed.and_then(|v| v.parse().ok()),
            temperature: temperature.and_then(|v| v.parse().ok()),
            class: class.map(|v| v.to_ascii_lowercase()),
            priority: priority.and_then(|v| v.parse().ok()),
        };
        (set, ignored)
    }

    /// Put on the parameters of a task what is set for every task.
    fn apply(&self, params: &mut Value) {
        if let Some(group) = &self.group {
            params["group_id"] = json!(group);
        }
        if let Some(seed) = self.seed {
            params["generation"]["seed"] = json!(seed);
        }
        if let Some(temperature) = self.temperature {
            params["generation"]["temperature"] = json!(temperature);
        }
        if let Some(class) = &self.class {
            params["schedule"]["class"] = json!(class);
        }
        if let Some(priority) = self.priority {
            params["schedule"]["priority"] = json!(priority);
        }
    }
}

/// OASP over one long-lived connection: tasks, and the contexts a caller
/// asks to keep between them. [`HttpProvider`](crate::HttpProvider) owns one
/// for `Protocol::Oasp` and adds its retries around [`OaspProvider::attempt`].
pub struct OaspProvider {
    endpoint: Url,
    api_key: Option<Arc<str>>,
    model: Arc<str>,
    link: AsyncMutex<Option<Arc<Link>>>,
    held: Mutex<HashMap<String, Held>>,
    set: Overrides,
}

impl OaspProvider {
    pub(crate) fn new(
        endpoint: Url,
        api_key: Option<Arc<str>>,
        model: Arc<str>,
        set: Overrides,
    ) -> Self {
        Self {
            set,
            endpoint,
            api_key,
            model,
            link: AsyncMutex::default(),
            held: Mutex::default(),
        }
    }

    /// The connection, opened again when the last one has closed.
    async fn link(&self) -> Result<Arc<Link>, Error> {
        let slot = &mut *self.link.lock().await;
        if let Some(link) = slot.as_ref().filter(|link| !link.closed()) {
            return Ok(link.clone());
        }
        let link = Link::open(&self.endpoint, self.api_key.as_deref()).await?;
        *slot = Some(link.clone());
        Ok(link)
    }

    /// The server context this request continues and how many of its
    /// messages that context already holds.
    fn continues(&self, request: &Request) -> Option<(String, usize)> {
        let held = self.held.lock().unwrap();
        let held = held.get(request.context_id.as_ref()?)?;
        let server = held.server.clone()?;
        let known = held.sent.len();
        let same = held.system == request.system
            && request.messages.len() > known
            && request.messages[..known] == held.sent[..];
        same.then_some((server, known))
    }

    /// Run one task to its end, forwarding what it yields. A request that
    /// continues a held context is sent as that context and the new
    /// messages; when the server will not take it that way, it is sent whole.
    pub(crate) async fn attempt(
        &self,
        request: &Request,
        tx: &mpsc::Sender<Result<Event, Error>>,
    ) -> Result<(), Error> {
        let Some(reuse) = self.continues(request) else {
            return self
                .run(request, None, tx)
                .await
                .map_err(|(error, _)| error);
        };
        let (error, forwarded) = match self.run(request, Some(reuse), tx).await {
            Ok(()) => return Ok(()),
            Err(failed) => failed,
        };
        if forwarded {
            return Err(error);
        }
        // Whatever the reason, the next try does not lean on that context.
        // That is done here, before the error is returned, so that a caller
        // who shortens the history and asks again cannot be given it.
        if let Some(id) = &request.context_id
            && let Some(held) = self.held.lock().unwrap().get_mut(id)
        {
            // Its line is kept by name, to be freed when a reply replaces it.
            *held = Held {
                line: std::mem::take(&mut held.line),
                ..Held::default()
            };
        }
        // Sent whole, a request too long for the model is as long as it was;
        // and one the server will not take from this caller, or stopped with
        // its group, is not about the context it was sent on.
        let settled = matches!(
            error,
            Error::Http {
                status: 401 | 409,
                ..
            }
        );
        if error.is_retryable() || error.context_overflow() || settled {
            return Err(error);
        }
        self.run(request, None, tx)
            .await
            .map_err(|(error, _)| error)
    }

    /// The error comes with whether anything had been forwarded before it.
    async fn run(
        &self,
        request: &Request,
        reuse: Option<(String, usize)>,
        tx: &mpsc::Sender<Result<Event, Error>>,
    ) -> Result<(), (Error, bool)> {
        let before = |error| (error, false);
        let mut link = self.link().await.map_err(before)?;
        let mut params = build_submit_params(&self.model, request);
        self.set.apply(&mut params);
        if let Some((server, known)) = &reuse {
            let mut delta = Vec::new();
            for message in &request.messages[*known..] {
                encode_message(message, &mut delta);
            }
            params["ctx_id"] = json!(server);
            params["delta"] = json!(delta);
        }
        // How much is sent for this reply: the JSON of the params of
        // task.submit, which on a continued context hold only what is new.
        let sent = params.to_string().len();
        let (events, mut incoming) = mpsc::unbounded_channel();
        let submitted = link.call("task.submit", params, Some((None, events))).await;
        let task = str_field(&submitted.map_err(before)?, "task_id").to_string();
        // Stops the task when this future is dropped before the task ended,
        // as it is when nobody listens to the stream any more.
        let mut running = Running {
            link: link.clone(),
            task: task.clone(),
            live: true,
        };

        let (mut decoder, mut out, mut forwarded, mut attached) =
            (OaspDecoder::default(), Vec::new(), false, false);
        // The context the task left, from its last event.
        let mut left = None;
        loop {
            let next = tokio::time::timeout(RPC_TIMEOUT, incoming.recv()).await;
            let event = match next {
                Err(_) => {
                    let error = Error::Interrupted("OASP stream read timed out".into());
                    return Err((error, forwarded));
                }
                Ok(Some(event)) => event,
                // The connection went away. The task may still be running:
                // ask once, on a new connection, for the events after the last.
                Ok(None) if !attached && !task.is_empty() => {
                    attached = true;
                    let (events, again) = mpsc::unbounded_channel();
                    incoming = again;
                    let position = json!({"task_id": task, "after_seq": decoder.last_seq});
                    link = self.link().await.map_err(|error| (error, forwarded))?;
                    running.link = link.clone();
                    let known = Some((Some(task.clone()), events));
                    let reply = link.call("task.attach", position, known).await;
                    reply.map_err(|error| (error, forwarded))?;
                    continue;
                }
                Ok(None) => {
                    let message = "OASP stream closed before task.completed";
                    return Err((Error::Interrupted(message.into()), forwarded));
                }
            };
            if str_field(&event, "type") == "task.completed" {
                // The task is over, whoever is still listening.
                running.live = false;
                let context = event.get("output_ctx_id").and_then(Value::as_str);
                left = context.map(str::to_string);
                let telemetry = json!({
                    "task_id": task,
                    "output_ctx_id": context,
                    "continued_ctx_id": reuse.as_ref().map(|(server, _)| server),
                    "messages_sent": request.messages.len() - reuse.as_ref().map_or(0, |r| r.1),
                    "reattached": attached,
                    "request_bytes": sent,
                    "timing": event.get("timing"),
                });
                if tx.send(Ok(Event::Telemetry(telemetry))).await.is_err() {
                    return Ok(());
                }
            }
            let pushed = decoder.push(&event, &mut out);
            // An event the decoder ends on, well or badly, ended the task.
            running.live = !matches!(pushed, Ok(true) | Err(_));
            let done = pushed.map_err(|e| (e, forwarded))?;
            for item in out.drain(..) {
                // The context now holds the request and this reply.
                if let (Event::Done { blocks, .. }, Some(id)) = (&item, &request.context_id)
                    && let Some(server) = left.take()
                    && let Some(held) = self.held.lock().unwrap().get_mut(id)
                {
                    // A reply to a whole request starts a new line; the one
                    // it replaces, as after a rewritten history, is freed.
                    if reuse.is_none() {
                        self.free(link.clone(), std::mem::take(&mut held.line));
                    }
                    held.line.push(server.clone());
                    held.server = Some(server);
                    held.system.clone_from(&request.system);
                    held.sent.clone_from(&request.messages);
                    held.sent.push(Message {
                        role: Role::Assistant,
                        blocks: blocks.clone(),
                    });
                }
                forwarded = true;
                if tx.send(Ok(item)).await.is_err() {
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
    link: Arc<Link>,
    task: String,
    live: bool,
}

impl Drop for Running {
    fn drop(&mut self) {
        if !self.live || self.task.is_empty() {
            return;
        }
        let (link, task) = (self.link.clone(), std::mem::take(&mut self.task));
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ = link
                    .call("task.cancel", json!({"task_id": task}), None)
                    .await;
            });
        }
    }
}

impl OaspProvider {
    /// Drop a line of contexts on the server, without waiting for the
    /// answer; a request does not wait for it and does not fail with it.
    fn free(&self, link: Arc<Link>, line: Vec<String>) {
        if line.is_empty() {
            return;
        }
        tokio::spawn(async move {
            let _ = Self::drop_line(&link, line).await;
        });
    }

    /// Drop the contexts of a line. They are asked for together, so a
    /// caller about to end does not leave the older ones waiting on the
    /// reply for a newer one, and one the server will not drop does not
    /// keep the others. The newest is sent first as far as that can be
    /// arranged: nothing holds a server to taking them in that order. The
    /// first refusal is what the caller is told.
    async fn drop_line(link: &Link, line: Vec<String>) -> Result<(), Error> {
        let drops = line.into_iter().rev().map(|context| async move {
            let params = json!({"ctx_id": context, "cascade": false});
            link.call("ctx.drop", params, None).await.map(|_| ())
        });
        futures::future::join_all(drops).await.into_iter().collect()
    }

    /// The server context a caller's context stands for, once a reply has left one.
    fn server(&self, id: &str) -> Option<String> {
        self.held.lock().unwrap().get(id)?.server.clone()
    }
}

impl SessionControl for OaspProvider {
    fn create_context<'a>(
        &'a self,
        parent: Option<&'a str>,
    ) -> BoxFuture<'a, Result<String, Error>> {
        Box::pin(async move {
            // Unique across providers, so a context is never mistaken for
            // one of another route.
            static NEXT: AtomicU64 = AtomicU64::new(1);
            let id = format!("ctx-{}", NEXT.fetch_add(1, Ordering::Relaxed));
            let parent = parent.and_then(|parent| self.held.lock().unwrap().get(parent).cloned());
            let mut held = Held::default();
            // A fresh context needs no call: the first reply creates it.
            if let Some(Held {
                server: Some(server),
                system,
                sent,
                ..
            }) = parent
            {
                let link = self.link().await?;
                let forked = link
                    .call("ctx.fork", json!({"parent_ctx_id": server}), None)
                    .await?;
                let forked = str_field(&forked, "ctx_id").to_string();
                held = Held {
                    server: Some(forked.clone()),
                    line: vec![forked],
                    system,
                    sent,
                };
            }
            self.held.lock().unwrap().insert(id.clone(), held);
            Ok(id)
        })
    }

    fn drop_context<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            let held = self.held.lock().unwrap().remove(id);
            if let Some(held) = held.filter(|held| !held.line.is_empty()) {
                Self::drop_line(&*self.link().await?, held.line).await?;
            }
            Ok(())
        })
    }

    fn pin_context<'a>(&'a self, id: &'a str, ttl: Duration) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            if let Some(server) = self.server(id) {
                let params = json!({"ctx_id": server, "ttl_ms": ttl.as_millis() as u64});
                self.link().await?.call("ctx.pin", params, None).await?;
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
                let params = json!({
                    "ctx_id": server, "state": "tool_wait", "eta_ms": eta.as_millis() as u64,
                });
                self.link().await?.call("ctx.hint", params, None).await?;
            }
            Ok(())
        })
    }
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
        assert!(evs.iter().any(|e| matches!(e, Event::Usage(u) if u.input_tokens == 200 && u.output_tokens == 120 && u.cache_read_tokens == 700)));
        assert!(evs.iter().any(|e| matches!(e, Event::Done { reason: StopReason::ToolUse, blocks } if blocks.iter().any(|b| matches!(b, Block::ToolCall(tc) if tc.id == "call_9" && tc.arguments["path"] == "lib.rs")))));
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
            ("OASP_SEED", "x"),
            ("OASP_TEMPERATURE", "1e39"),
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
        let asked = json!({"modality": "llm", "generation": {"temperature": 1.0, "top_p": 0.9}});
        let mut params = asked.clone();
        unset.apply(&mut params);
        assert_eq!(params, asked);

        let (set, ignored) = Overrides::read(var(&[
            ("OASP_GROUP_ID", "grp"),
            ("OASP_SEED", "777"),
            ("OASP_TEMPERATURE", "0.5"),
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
        assert_eq!(params["generation"]["temperature"], 0.5);
        assert!(params["generation"].get("top_p").is_some());
        assert_eq!(
            params["schedule"],
            json!({"class": "interactive", "priority": 210})
        );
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
        assert_eq!(submits[1].1["ctx_id"], "srv1");
        let delta = submits[1].1["delta"].as_array().unwrap();
        assert_eq!(delta.len(), 1);
        assert_eq!(telemetry["request_bytes"], submits[1].1.to_string().len());
        assert!(delta[0].to_string().contains("two") && !delta[0].to_string().contains("one"));
        assert!(submits[2].1.get("ctx_id").is_none());
        assert_eq!(submits[2].1["delta"].as_array().unwrap().len(), 5);
        assert!(submits[3].1.get("ctx_id").is_none());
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
        assert_eq!(
            called(&calls, "task.cancel")[0].1,
            json!({"task_id": "late"})
        );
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
        assert!(submits[2].1.get("ctx_id").is_none());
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
}

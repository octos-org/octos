//! Persistent WebSocket transport for the OpenAI Responses API (`wss://.../v1/responses`).
//!
//! Keeps one multiplexed connection per provider instance, sends `response.create`
//! frames (without HTTP-only `stream` / `background` fields), and routes incoming
//! server events back to per-request channels using `stream_id` (falling back to
//! the sole active waiter when a single-stream endpoint omits `stream_id`).

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use eyre::{Result, WrapErr};
use futures::{SinkExt, StreamExt};
use secrecy::{ExposeSecret, SecretString};
use serde_json::Value;
use tokio::sync::{Mutex as TokioMutex, mpsc};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::{AUTHORIZATION, HeaderValue};

pub(super) type WsEventRx = mpsc::UnboundedReceiver<Result<Value, String>>;

struct WsCommand {
    stream_id: String,
    frame: String,
    event_tx: mpsc::UnboundedSender<Result<Value, String>>,
}

struct WsHandle {
    cmd_tx: mpsc::UnboundedSender<WsCommand>,
}

pub(super) struct ResponsesWsClient {
    url: String,
    api_key: SecretString,
    conn: TokioMutex<Option<WsHandle>>,
    next_stream_seq: AtomicU64,
}

/// Derive the WebSocket endpoint URL for the Responses API from a base URL.
///
/// - `https://api.openai.com/v1` -> `wss://api.openai.com/v1/responses`
/// - `http://127.0.0.1:8000/v1` -> `ws://127.0.0.1:8000/v1/responses`
/// - `ws://127.0.0.1:8000/v1/responses` -> unchanged
/// - `ws://127.0.0.1:8000/v1/ominix/ws` -> unchanged
pub(super) fn responses_ws_url(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    let ws_base = if let Some(rest) = trimmed.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        trimmed.to_string()
    };
    if ws_base.ends_with("/responses") || ws_base.ends_with("/ws") {
        ws_base
    } else {
        format!("{ws_base}/responses")
    }
}

pub(super) fn is_ws_base_url(base_url: &str) -> bool {
    let lower = base_url.trim().to_ascii_lowercase();
    lower.starts_with("ws://") || lower.starts_with("wss://")
}

fn is_terminal_ws_event(event: &Value) -> bool {
    matches!(
        event.get("type").and_then(Value::as_str),
        Some("response.completed" | "response.incomplete" | "response.failed" | "error")
    ) || event.get("error").is_some()
}

fn format_ws_error(event: &Value) -> (u16, String) {
    let status = event
        .get("status")
        .and_then(Value::as_u64)
        .or_else(|| event.pointer("/error/status").and_then(Value::as_u64))
        .unwrap_or(400) as u16;
    let message = event
        .pointer("/error/message")
        .or_else(|| event.pointer("/response/error/message"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| event.to_string());
    (status, message)
}

pub(super) fn extract_ws_error(event: &Value) -> Option<(u16, String)> {
    let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
    if matches!(kind, "response.failed" | "error") || event.get("error").is_some() {
        Some(format_ws_error(event))
    } else {
        None
    }
}

impl ResponsesWsClient {
    pub(super) fn new(base_url: &str, api_key: SecretString) -> Arc<Self> {
        Arc::new(Self {
            url: responses_ws_url(base_url),
            api_key,
            conn: TokioMutex::new(None),
            next_stream_seq: AtomicU64::new(1),
        })
    }

    pub(super) fn url(&self) -> &str {
        &self.url
    }

    async fn ensure_connected(&self) -> Result<mpsc::UnboundedSender<WsCommand>> {
        let mut guard = self.conn.lock().await;
        if let Some(handle) = guard.as_ref()
            && !handle.cmd_tx.is_closed()
        {
            return Ok(handle.cmd_tx.clone());
        }

        let mut request = self
            .url
            .as_str()
            .into_client_request()
            .wrap_err_with(|| format!("invalid Responses WebSocket URL: {}", self.url))?;

        let secret = self.api_key.expose_secret();
        if !secret.is_empty() && secret != "no-key" {
            let header = HeaderValue::from_str(&format!("Bearer {secret}"))
                .wrap_err("invalid Authorization header for Responses WebSocket")?;
            request.headers_mut().insert(AUTHORIZATION, header);
        }

        let (ws_stream, _) = tokio_tungstenite::connect_async(request)
            .await
            .wrap_err_with(|| format!("failed to connect Responses WebSocket at {}", self.url))?;

        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        tokio::spawn(run_ws_actor(ws_stream, cmd_rx));

        *guard = Some(WsHandle {
            cmd_tx: cmd_tx.clone(),
        });
        Ok(cmd_tx)
    }

    /// Send a `response.create` payload over the persistent WebSocket and
    /// return a receiver of server JSON events for this stream.
    pub(super) async fn send_create(
        &self,
        mut payload: Value,
        session_stream_id: Option<&str>,
    ) -> Result<WsEventRx> {
        let seq = self.next_stream_seq.fetch_add(1, Ordering::Relaxed);
        let stream_id = match session_stream_id.filter(|s| !s.is_empty()) {
            Some(session) => format!("{session}:{seq}"),
            None => format!("stream_{seq}"),
        };

        if let Some(obj) = payload.as_object_mut() {
            obj.insert("type".into(), Value::String("response.create".into()));
            // HTTP-only transport fields are disallowed in WebSocket mode.
            obj.remove("stream");
            obj.remove("background");
            if session_stream_id.is_some() {
                obj.insert("stream_id".into(), Value::String(stream_id.clone()));
            }
        }

        let frame = serde_json::to_string(&payload)
            .wrap_err("failed to serialize Responses WebSocket frame")?;

        // Reconnect once if a cached idle socket closed between turns.
        for attempt in 0..2 {
            let cmd_tx = self.ensure_connected().await?;
            let (event_tx, event_rx) = mpsc::unbounded_channel();
            if cmd_tx
                .send(WsCommand {
                    stream_id: stream_id.clone(),
                    frame: frame.clone(),
                    event_tx,
                })
                .is_ok()
            {
                return Ok(event_rx);
            }
            if attempt == 0 {
                let mut guard = self.conn.lock().await;
                *guard = None;
            }
        }
        Err(eyre::eyre!(
            "Responses WebSocket actor closed before accepting frame"
        ))
    }
}

async fn run_ws_actor<S>(ws_stream: S, mut cmd_rx: mpsc::UnboundedReceiver<WsCommand>)
where
    S: futures::Stream<
            Item = std::result::Result<WsMessage, tokio_tungstenite::tungstenite::Error>,
        > + futures::Sink<WsMessage, Error = tokio_tungstenite::tungstenite::Error>
        + Unpin,
{
    let (mut sink, mut stream) = ws_stream.split();
    let mut waiters: HashMap<String, mpsc::UnboundedSender<Result<Value, String>>> = HashMap::new();
    let mut order: VecDeque<String> = VecDeque::new();

    let fail_all = |waiters: &mut HashMap<String, mpsc::UnboundedSender<Result<Value, String>>>,
                    reason: &str| {
        for (_, tx) in waiters.drain() {
            let _ = tx.send(Err(reason.to_string()));
        }
    };

    loop {
        tokio::select! {
            cmd = cmd_rx.recv() => {
                let Some(cmd) = cmd else {
                    let _ = sink.send(WsMessage::Close(None)).await;
                    break;
                };
                if let Err(err) = sink.send(WsMessage::Text(cmd.frame.into())).await {
                    let reason = format!("Responses WebSocket write failed: {err}");
                    let _ = cmd.event_tx.send(Err(reason.clone()));
                    fail_all(&mut waiters, &reason);
                    break;
                }
                order.push_back(cmd.stream_id.clone());
                waiters.insert(cmd.stream_id, cmd.event_tx);
            }
            incoming = stream.next() => {
                match incoming {
                    Some(Ok(WsMessage::Text(text))) => {
                        let event: Value = match serde_json::from_str(&text) {
                            Ok(v) => v,
                            Err(err) => {
                                let reason = format!("invalid Responses WebSocket JSON: {err}");
                                fail_all(&mut waiters, &reason);
                                break;
                            }
                        };
                        let target_id = event
                            .get("stream_id")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                            .or_else(|| {
                                // Single-stream servers omit `stream_id`: route to the oldest open waiter.
                                while let Some(front) = order.front() {
                                    if waiters.contains_key(front) {
                                        return Some(front.clone());
                                    }
                                    order.pop_front();
                                }
                                None
                            });
                        let terminal = is_terminal_ws_event(&event);
                        if let Some(id) = target_id {
                            if terminal {
                                if let Some(tx) = waiters.remove(&id) {
                                    let _ = tx.send(Ok(event));
                                }
                            } else if let Some(tx) = waiters.get(&id)
                                && tx.send(Ok(event)).is_err()
                            {
                                waiters.remove(&id);
                            }
                        }
                    }
                    Some(Ok(WsMessage::Ping(payload))) => {
                        if let Err(err) = sink.send(WsMessage::Pong(payload)).await {
                            fail_all(&mut waiters, &format!("Responses WebSocket pong failed: {err}"));
                            break;
                        }
                    }
                    Some(Ok(WsMessage::Pong(_))) | Some(Ok(WsMessage::Frame(_))) => {}
                    Some(Ok(WsMessage::Binary(_))) => {}
                    Some(Ok(WsMessage::Close(_))) | None => {
                        fail_all(&mut waiters, "Responses WebSocket closed by remote peer");
                        break;
                    }
                    Some(Err(err)) => {
                        fail_all(&mut waiters, &format!("Responses WebSocket read failed: {err}"));
                        break;
                    }
                }
            }
        }
    }
}

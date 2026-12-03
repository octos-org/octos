//! Persistent WebSocket transport for the OpenAI Responses API (`wss://.../v1/responses`).
//!
//! Keeps one multiplexed connection per provider instance, sends `response.create`
//! frames (without HTTP-only `stream` / `background` fields), and routes incoming
//! server events back to per-request channels using `stream_id` (falling back to
//! the oldest open waiter when a single-stream endpoint omits `stream_id`).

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
type WsEventTx = mpsc::UnboundedSender<Result<Value, String>>;

struct WsCommand {
    stream_id: String,
    frame: String,
    event_tx: WsEventTx,
}

pub(super) struct ResponsesWsClient {
    url: String,
    api_key: SecretString,
    conn: TokioMutex<Option<mpsc::UnboundedSender<WsCommand>>>,
    next_stream_seq: AtomicU64,
}

/// Derive the WebSocket endpoint URL for the Responses API from a base URL.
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

pub(super) fn extract_ws_error(event: &Value) -> Option<(u16, String)> {
    let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
    if !matches!(kind, "response.failed" | "error") && event.get("error").is_none() {
        return None;
    }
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
    Some((status, message))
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
        if let Some(cmd_tx) = guard.as_ref().filter(|tx| !tx.is_closed()) {
            return Ok(cmd_tx.clone());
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
        *guard = Some(cmd_tx.clone());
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
            let cmd = WsCommand {
                stream_id: stream_id.clone(),
                frame: frame.clone(),
                event_tx,
            };
            if cmd_tx.send(cmd).is_ok() {
                return Ok(event_rx);
            }
            if attempt == 0 {
                *self.conn.lock().await = None;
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
    let mut waiters: Vec<(String, WsEventTx)> = Vec::new();
    let mut fail_reason: Option<String> = None;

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
                    fail_reason = Some(reason);
                    break;
                }
                waiters.push((cmd.stream_id, cmd.event_tx));
            }
            incoming = stream.next() => {
                match incoming {
                    Some(Ok(WsMessage::Text(text))) => match serde_json::from_str::<Value>(&text) {
                        Ok(event) => {
                            let idx = match event.get("stream_id").and_then(Value::as_str) {
                                Some(sid) => waiters.iter().position(|(id, _)| id == sid),
                                // Single-stream servers omit `stream_id`: route to the oldest open waiter.
                                None => (!waiters.is_empty()).then_some(0),
                            };
                            if let Some(i) = idx {
                                let terminal = matches!(
                                    event.get("type").and_then(Value::as_str),
                                    Some("response.completed" | "response.incomplete" | "response.failed" | "error")
                                ) || event.get("error").is_some();
                                if terminal {
                                    let (_, tx) = waiters.remove(i);
                                    let _ = tx.send(Ok(event));
                                } else if waiters[i].1.send(Ok(event)).is_err() {
                                    waiters.remove(i);
                                }
                            }
                        }
                        Err(err) => fail_reason = Some(format!("invalid Responses WebSocket JSON: {err}")),
                    },
                    Some(Ok(WsMessage::Ping(payload))) => {
                        if let Err(err) = sink.send(WsMessage::Pong(payload)).await {
                            fail_reason = Some(format!("Responses WebSocket pong failed: {err}"));
                        }
                    }
                    Some(Ok(WsMessage::Pong(_) | WsMessage::Frame(_) | WsMessage::Binary(_))) => {}
                    Some(Ok(WsMessage::Close(_))) | None => {
                        fail_reason = Some("Responses WebSocket closed by remote peer".into());
                    }
                    Some(Err(err)) => fail_reason = Some(format!("Responses WebSocket read failed: {err}")),
                }
                if fail_reason.is_some() {
                    break;
                }
            }
        }
    }
    if let Some(reason) = fail_reason {
        for (_, tx) in waiters.drain(..) {
            let _ = tx.send(Err(reason.clone()));
        }
    }
}

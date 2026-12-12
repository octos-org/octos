//! WebSocket JSON-RPC 2.0 transport (`GET /api/ui-protocol/ws`).

use std::collections::HashSet;
use std::sync::Arc;

use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::http::HeaderMap;
use axum::http::header::SEC_WEBSOCKET_PROTOCOL;
use axum::response::Response;
use futures::{SinkExt, StreamExt};
use octos_ui_protocol::{
    AppUiFrame, RpcErrorResponse, RpcNotification, RpcResponse, events, parse_text_frame,
    to_compact_json,
};
use serde_json::json;
use tokio::sync::{RwLock, broadcast, mpsc};

use crate::AppState;
use crate::auth::AuthIdentity;
use crate::hub::SessionHub;

/// `GET /api/ui-protocol/ws` — upgrade to bidirectional JSON-RPC 2.0 channel.
pub async fn ws_upgrade(
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    axum::Extension(identity): axum::Extension<AuthIdentity>,
) -> Response {
    let wants_bearer_proto = headers
        .get(SEC_WEBSOCKET_PROTOCOL)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|raw| raw.split(',').any(|p| p.trim() == "octos.bearer"));

    let ws = if wants_bearer_proto {
        ws.protocols(["octos.bearer"])
    } else {
        ws
    };

    ws.on_upgrade(move |socket| handle_socket(socket, state, identity))
}

async fn handle_socket(socket: WebSocket, state: Arc<AppState>, identity: AuthIdentity) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let (out_tx, mut out_rx) = mpsc::channel::<String>(256);
    let subscribed_sessions: Arc<RwLock<HashSet<String>>> = Arc::new(RwLock::new(HashSet::new()));

    // Writer task: serialize outgoing frames to the WebSocket sink.
    let writer = tokio::spawn(async move {
        while let Some(text) = out_rx.recv().await {
            if ws_tx.send(Message::Text(text.into())).await.is_err() {
                break;
            }
        }
    });

    // Event forwarder: forward subscribed session events & user grant revocations.
    let mut event_rx = state.hub.subscribe_events();
    let mut revoke_rx = state.hub.subscribe_revocations();
    let subs_for_events = subscribed_sessions.clone();
    let out_for_events = out_tx.clone();
    let user_id = identity.user.id.clone();

    let forwarder = tokio::spawn(async move {
        loop {
            tokio::select! {
                ev = event_rx.recv() => {
                    match ev {
                        Ok(be) => {
                            if subs_for_events.read().await.contains(&be.session_id)
                                && let Ok(text) = to_compact_json(&be.notification)
                                    && out_for_events.send(text).await.is_err() {
                                        break;
                                    }
                        }
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            let notif = RpcNotification::new(
                                events::PROTOCOL_REPLAY_LOSSY,
                                json!({ "skipped": skipped, "action": "session/hydrate" }),
                            );
                            if let Ok(text) = to_compact_json(&notif) {
                                let _ = out_for_events.send(text).await;
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
                rev = revoke_rx.recv() => {
                    match rev {
                        Ok(payload) if payload.user_id == user_id => {
                            let notif = SessionHub::format_revocation_notification(&payload);
                            if let Ok(text) = to_compact_json(&notif) {
                                let _ = out_for_events.send(text).await;
                            }
                        }
                        Ok(_) => {}
                        Err(broadcast::error::RecvError::Lagged(_)) => {}
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    });

    // Reader loop: handle incoming JSON-RPC 2.0 requests (exit cleanly on server shutdown).
    let mut shutdown_rx = state.shutdown_tx.as_ref().map(|tx| tx.subscribe());
    loop {
        let next_msg = if let Some(ref mut rx) = shutdown_rx {
            tokio::select! {
                msg = ws_rx.next() => msg,
                changed = rx.changed() => {
                    if changed.is_err() || *rx.borrow() {
                        break;
                    }
                    continue;
                }
            }
        } else {
            ws_rx.next().await
        };
        let Some(Ok(msg)) = next_msg else {
            break;
        };
        let text = match msg {
            Message::Text(t) => t.to_string(),
            Message::Close(_) => break,
            Message::Ping(_) | Message::Pong(_) | Message::Binary(_) => continue,
        };

        let frame = match parse_text_frame(&text) {
            Ok(f) => f,
            Err(err) => {
                let resp = RpcErrorResponse::new(None, err);
                if let Ok(raw) = to_compact_json(&resp) {
                    let _ = out_tx.send(raw).await;
                }
                continue;
            }
        };

        let AppUiFrame::Request(req) = frame else {
            continue;
        };

        // Track session subscriptions when the client opens, hydrates, or starts turns on a session.
        if let Some(sid) = req.params.get("session_id").and_then(|v| v.as_str())
            && !sid.is_empty()
        {
            subscribed_sessions.write().await.insert(sid.to_string());
        }

        let state_cl = state.clone();
        let id_cl = identity.clone();
        let out_cl = out_tx.clone();
        let subs_cl = subscribed_sessions.clone();

        tokio::spawn(async move {
            let reply_text =
                match crate::rpc::dispatch(&state_cl, &id_cl, &req.method, req.params).await {
                    Ok(result) => {
                        // Auto-subscribe if session/open or session/fork created a new session.
                        if let Some(sid) = result
                            .get("session")
                            .and_then(|s| s.get("session_id"))
                            .and_then(|v| v.as_str())
                        {
                            subs_cl.write().await.insert(sid.to_string());
                        }
                        to_compact_json(&RpcResponse::new(req.id, result)).ok()
                    }
                    Err(err) => to_compact_json(&RpcErrorResponse::new(Some(req.id), err)).ok(),
                };
            if let Some(raw) = reply_text {
                let _ = out_cl.send(raw).await;
            }
        });
    }

    forwarder.abort();
    drop(out_tx);
    let _ = writer.await;
}

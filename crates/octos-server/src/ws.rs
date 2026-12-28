//! WebSocket JSON-RPC 2.0 transport (`GET /api/ui-protocol/ws`).

use std::collections::HashSet;
use std::sync::Arc;

use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::http::HeaderMap;
use axum::http::header::SEC_WEBSOCKET_PROTOCOL;
use axum::response::{IntoResponse, Response};
use futures::{SinkExt, StreamExt};
use octos_ui_protocol::{
    AppUiFrame, MAX_TEXT_FRAME_BYTES, RpcError, RpcErrorResponse, RpcNotification, RpcResponse,
    events, methods, parse_text_frame, to_compact_json,
};
use serde_json::json;
use tokio::sync::{RwLock, Semaphore, broadcast, mpsc};

use crate::AppState;
use crate::auth::{AuthIdentity, require_allowed_origin_if_present};
use crate::hub::SessionHub;

const MAX_INFLIGHT_WS_RPCS: usize = 32;

/// `GET /api/ui-protocol/ws` — upgrade to bidirectional JSON-RPC 2.0 channel.
pub async fn ws_upgrade(
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    axum::Extension(identity): axum::Extension<AuthIdentity>,
) -> Response {
    if let Err(status) = require_allowed_origin_if_present(&headers) {
        return (status, "origin not allowed").into_response();
    }

    let wants_bearer_proto = headers
        .get(SEC_WEBSOCKET_PROTOCOL)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|raw| raw.split(',').any(|p| p.trim() == "octos.bearer"));

    let ws = ws
        .max_message_size(MAX_TEXT_FRAME_BYTES)
        .max_frame_size(MAX_TEXT_FRAME_BYTES);
    let ws = if wants_bearer_proto {
        ws.protocols(["octos.bearer"])
    } else {
        ws
    };

    ws.on_upgrade(move |socket| handle_socket(socket, state, identity))
}

fn revalidate_ws_identity(
    state: &AppState,
    initial: &AuthIdentity,
) -> Result<AuthIdentity, RpcError> {
    if let Some(raw_token) = initial.raw_token.as_deref() {
        match crate::auth::resolve_identity(state, raw_token) {
            Ok(Some(fresh)) => Ok(fresh),
            Ok(None) => Err(RpcError::permission_denied(
                "authentication session expired or revoked",
            )),
            Err(_) => Err(RpcError::internal(
                "failed to validate authentication session",
            )),
        }
    } else if state.config.solo_mode {
        match state.store.get_user(&initial.user.id) {
            Ok(Some(user)) => Ok(AuthIdentity {
                user,
                is_admin_token: false,
                raw_token: None,
            }),
            Ok(None) => Err(RpcError::permission_denied("solo user no longer exists")),
            Err(_) => Err(RpcError::internal("failed to load solo user")),
        }
    } else {
        Err(RpcError::permission_denied("missing authentication token"))
    }
}

async fn prune_revoked_subscriptions(
    state: &AppState,
    initial: &AuthIdentity,
    subscribed_sessions: &RwLock<HashSet<String>>,
    workspace_id: Option<&str>,
) {
    if let Some(ws_id) = workspace_id {
        let mut subs = subscribed_sessions.write().await;
        subs.retain(|sid| {
            matches!(
                state.store.get_session(sid),
                Ok(Some(sess)) if sess.team_workspace_id.as_deref() != Some(ws_id)
            )
        });
        return;
    }

    match revalidate_ws_identity(state, initial) {
        Ok(fresh) => {
            let mut subs = subscribed_sessions.write().await;
            subs.retain(|sid| {
                matches!(
                    state.store.get_session(sid),
                    Ok(Some(sess)) if crate::rpc::authorize_session_read(state, &fresh, &sess).is_ok()
                )
            });
        }
        Err(_) => {
            subscribed_sessions.write().await.clear();
        }
    }
}

pub(crate) fn update_subscriptions_from_rpc(
    subs: &mut HashSet<String>,
    method: &str,
    req_sid: Option<String>,
    result: &serde_json::Value,
) {
    if let Some(sid) = req_sid {
        if method == methods::SESSION_DELETE {
            subs.remove(&sid);
        } else {
            subs.insert(sid);
        }
    }
    if let Some(sid) = result
        .get("session")
        .and_then(|s| s.get("session_id"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        subs.insert(sid.to_string());
    }
    if let Some(sid) = result
        .get("goal")
        .and_then(|g| g.get("session_id"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        subs.insert(sid.to_string());
    }
    if let Some(goals) = result.get("goals").and_then(|v| v.as_array()) {
        for g in goals {
            if let Some(sid) = g
                .get("session_id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                subs.insert(sid.to_string());
            }
        }
    }
    if let Some(sid) = result
        .get("peer")
        .and_then(|p| p.get("peer_session_id"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        subs.insert(sid.to_string());
    }
    if let Some(sid) = result
        .get("context")
        .and_then(|c| c.get("session_id"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        subs.insert(sid.to_string());
    }
    if let Some(bid) = result
        .get("board_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        subs.insert(bid.to_string());
    }
}

async fn handle_socket(socket: WebSocket, state: Arc<AppState>, identity: AuthIdentity) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let (out_tx, mut out_rx) = mpsc::channel::<String>(256);
    let subscribed_sessions: Arc<RwLock<HashSet<String>>> = Arc::new(RwLock::new(HashSet::new()));
    let connection_id = format!("ws_{}", uuid::Uuid::now_v7().simple());
    let (direct_tx, mut direct_rx) =
        mpsc::unbounded_channel::<RpcNotification<serde_json::Value>>();
    state
        .peers
        .host_tools
        .attach_connection(&connection_id, direct_tx);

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
    let state_for_events = state.clone();
    let id_for_events = identity.clone();
    let user_id = identity.user.id.clone();

    let forwarder = tokio::spawn(async move {
        const WS_AUTH_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(5);
        let mut last_auth_ok: Option<std::time::Instant> = None;
        loop {
            tokio::select! {
                direct = direct_rx.recv() => {
                    match direct {
                        Some(notif) => {
                            if let Ok(text) = to_compact_json(&notif)
                                && out_for_events.send(text).await.is_err()
                            {
                                break;
                            }
                        }
                        None => break,
                    }
                }
                ev = event_rx.recv() => {
                    match ev {
                        Ok(be) => {
                            if subs_for_events.read().await.contains(&be.session_id) {
                                let cache_fresh = last_auth_ok
                                    .is_some_and(|t| t.elapsed() < WS_AUTH_CACHE_TTL);
                                if !cache_fresh {
                                    if revalidate_ws_identity(&state_for_events, &id_for_events)
                                        .is_err()
                                    {
                                        last_auth_ok = None;
                                        subs_for_events.write().await.clear();
                                        continue;
                                    }
                                    last_auth_ok = Some(std::time::Instant::now());
                                }
                                if let Ok(text) = to_compact_json(&be.notification)
                                    && out_for_events.send(text).await.is_err()
                                {
                                    break;
                                }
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
                            last_auth_ok = None;
                            prune_revoked_subscriptions(
                                &state_for_events,
                                &id_for_events,
                                &subs_for_events,
                                payload.workspace_id.as_deref(),
                            )
                            .await;
                            let notif = SessionHub::format_revocation_notification(&payload);
                            if let Ok(text) = to_compact_json(&notif) {
                                let _ = out_for_events.send(text).await;
                            }
                        }
                        Ok(_) => {}
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            last_auth_ok = None;
                            subs_for_events.write().await.clear();
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    });

    // Reader loop: handle incoming JSON-RPC 2.0 requests (exit cleanly on server shutdown).
    let inflight_sem = Arc::new(Semaphore::new(MAX_INFLIGHT_WS_RPCS));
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

        let req_sid = req
            .params
            .get("session_id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let method = req.method;
        let req_id = req.id;
        let params = req.params;

        let state_cl = state.clone();
        let id_cl = identity.clone();
        let out_cl = out_tx.clone();
        let subs_cl = subscribed_sessions.clone();
        let conn_cl = connection_id.clone();
        let Ok(permit) = inflight_sem.clone().try_acquire_owned() else {
            let err = RpcError::new(
                octos_ui_protocol::rpc_error_codes::UNAVAILABLE,
                "too many concurrent in-flight WebSocket RPC requests",
            );
            if let Ok(raw) = to_compact_json(&RpcErrorResponse::new(Some(req_id), err)) {
                let _ = out_tx.send(raw).await;
            }
            continue;
        };

        tokio::spawn(async move {
            let _permit = permit;
            let fresh_identity = match revalidate_ws_identity(&state_cl, &id_cl) {
                Ok(id) => id,
                Err(err) => {
                    subs_cl.write().await.clear();
                    if let Ok(raw) = to_compact_json(&RpcErrorResponse::new(Some(req_id), err)) {
                        let _ = out_cl.send(raw).await;
                    }
                    return;
                }
            };
            let reply_text = match crate::rpc::dispatch_with_connection(
                &state_cl,
                &fresh_identity,
                Some(&conn_cl),
                &method,
                params,
            )
            .await
            {
                Ok(result) => {
                    let mut subs = subs_cl.write().await;
                    update_subscriptions_from_rpc(&mut subs, &method, req_sid, &result);
                    drop(subs);
                    to_compact_json(&RpcResponse::new(req_id, result)).ok()
                }
                Err(err) => to_compact_json(&RpcErrorResponse::new(Some(req_id), err)).ok(),
            };
            if let Some(raw) = reply_text {
                let _ = out_cl.send(raw).await;
            }
        });
    }

    state.peers.host_tools.detach_connection(&connection_id);
    forwarder.abort();
    drop(out_tx);
    let _ = writer.await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_subscriptions_from_rpc_tracks_session_and_goal_session_ids() {
        let mut subs = HashSet::new();

        update_subscriptions_from_rpc(
            &mut subs,
            methods::SESSION_OPEN,
            None,
            &json!({ "session": { "session_id": "ses_open_1" } }),
        );
        assert!(subs.contains("ses_open_1"));

        update_subscriptions_from_rpc(
            &mut subs,
            methods::GOAL_CREATE,
            None,
            &json!({ "goal": { "id": "goal_1", "session_id": "ses_goal_1" } }),
        );
        assert!(subs.contains("ses_goal_1"));

        update_subscriptions_from_rpc(
            &mut subs,
            methods::GOAL_LIST,
            None,
            &json!({
                "goals": [
                    { "id": "goal_2", "session_id": "ses_goal_2" },
                    { "id": "goal_3", "session_id": "ses_goal_3" },
                    { "id": "goal_empty", "session_id": "" }
                ]
            }),
        );
        assert!(subs.contains("ses_goal_2"));
        assert!(subs.contains("ses_goal_3"));
        assert!(!subs.contains(""));

        update_subscriptions_from_rpc(
            &mut subs,
            methods::SESSION_DELETE,
            Some("ses_open_1".into()),
            &json!({ "ok": true }),
        );
        assert!(!subs.contains("ses_open_1"));
        assert!(subs.contains("ses_goal_1"));
    }
}

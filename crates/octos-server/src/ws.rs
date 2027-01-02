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
    let verified_origin = headers
        .get(axum::http::header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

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

    ws.on_upgrade(move |socket| handle_socket(socket, state, identity, verified_origin))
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

fn collect_subscription_updates(
    method: &str,
    req_sid: Option<String>,
    result: &serde_json::Value,
) -> (Option<String>, Vec<String>) {
    let mut remove_sid = None;
    let mut add = Vec::new();
    if let Some(sid) = req_sid {
        if method == methods::SESSION_DELETE {
            remove_sid = Some(sid);
        } else {
            add.push(sid);
        }
    }
    if let Some(sid) = result
        .get("session")
        .and_then(|s| s.get("session_id"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        add.push(sid.to_string());
    }
    if let Some(sid) = result
        .get("goal")
        .and_then(|g| g.get("session_id"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        add.push(sid.to_string());
    }
    if let Some(goals) = result.get("goals").and_then(|v| v.as_array()) {
        for g in goals {
            if let Some(sid) = g
                .get("session_id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                add.push(sid.to_string());
            }
        }
    }
    if let Some(sid) = result
        .get("peer")
        .and_then(|p| p.get("peer_session_id"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        add.push(sid.to_string());
    }
    if let Some(sid) = result
        .get("context")
        .and_then(|c| c.get("session_id"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        add.push(sid.to_string());
    }
    if let Some(bid) = result
        .get("board_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        add.push(bid.to_string());
    }
    (remove_sid, add)
}

#[cfg(test)]
pub(crate) fn update_subscriptions_from_rpc(
    subs: &mut HashSet<String>,
    method: &str,
    req_sid: Option<String>,
    result: &serde_json::Value,
) {
    let (remove_sid, add) = collect_subscription_updates(method, req_sid, result);
    if let Some(sid) = remove_sid {
        subs.remove(&sid);
    }
    for sid in add {
        subs.insert(sid);
    }
}

/// Update live event subscriptions from a completed RPC response, adding only
/// session/board IDs that exist in the store and pass `authorize_session_read`
/// for `identity`. Prevents cross-tenant subscription smuggling via extra
/// `params.session_id` fields on unrelated RPCs.
pub(crate) fn update_authorized_subscriptions_from_rpc(
    state: &AppState,
    identity: &AuthIdentity,
    subs: &mut HashSet<String>,
    method: &str,
    req_sid: Option<String>,
    result: &serde_json::Value,
) {
    let (remove_sid, add) = collect_subscription_updates(method, req_sid, result);
    if let Some(sid) = remove_sid {
        subs.remove(&sid);
    }
    for sid in add {
        if matches!(
            state.store.get_session(&sid),
            Ok(Some(sess)) if crate::rpc::authorize_session_read(state, identity, &sess).is_ok()
        ) {
            subs.insert(sid);
        }
    }
}

async fn handle_socket(
    socket: WebSocket,
    state: Arc<AppState>,
    identity: AuthIdentity,
    verified_origin: Option<String>,
) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let (out_tx, mut out_rx) = mpsc::channel::<String>(256);
    let subscribed_sessions: Arc<RwLock<HashSet<String>>> = {
        let mut initial = HashSet::new();
        // Auto-subscribe authenticated Web clients to their active goals' sessions so
        // proactive trigger notifications & approval prompts arrive even before opening GoalsPage.
        if let Ok(goals) = state.store.list_goals(Some(&identity.user.id), None) {
            for g in goals {
                if matches!(
                    state.store.get_session(&g.session_id),
                    Ok(Some(sess)) if crate::rpc::authorize_session_read(&state, &identity, &sess).is_ok()
                ) {
                    initial.insert(g.session_id);
                }
            }
        }
        Arc::new(RwLock::new(initial))
    };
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
                                    match revalidate_ws_identity(&state_for_events, &id_for_events)
                                    {
                                        Ok(fresh) => {
                                            last_auth_ok = Some(std::time::Instant::now());
                                            let mut subs = subs_for_events.write().await;
                                            subs.retain(|sid| {
                                                matches!(
                                                    state_for_events.store.get_session(sid),
                                                    Ok(Some(sess))
                                                        if crate::rpc::authorize_session_read(
                                                            &state_for_events,
                                                            &fresh,
                                                            &sess,
                                                        )
                                                        .is_ok()
                                                )
                                            });
                                            if !subs.contains(&be.session_id) {
                                                continue;
                                            }
                                        }
                                        Err(_) => {
                                            last_auth_ok = None;
                                            subs_for_events.write().await.clear();
                                            continue;
                                        }
                                    }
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
        let origin_cl = verified_origin.clone();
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
            let reply_text = match crate::rpc::dispatch_with_connection_and_origin(
                &state_cl,
                &fresh_identity,
                Some(&conn_cl),
                origin_cl.as_deref(),
                &method,
                params,
            )
            .await
            {
                Ok(result) => {
                    let mut subs = subs_cl.write().await;
                    update_authorized_subscriptions_from_rpc(
                        &state_cl,
                        &fresh_identity,
                        &mut subs,
                        &method,
                        req_sid,
                        &result,
                    );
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

    #[test]
    fn authorized_subscriptions_reject_smuggled_cross_tenant_and_unknown_session_ids() {
        use crate::backend::StubTurnBackend;
        use crate::{AppState, AuthIdentity, ServerConfig};
        use octos_store::Store;
        use octos_ui_protocol::UserRole;
        use std::net::SocketAddr;

        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let store = Arc::new(Store::open(dir.path().join("data")).unwrap());
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let state = AppState::new(
            ServerConfig::new(addr, false, ws.clone()),
            store.clone(),
            Arc::new(StubTurnBackend::new()),
        );

        let alice = store
            .create_user("alice@example.com", "Alice", UserRole::User)
            .unwrap();
        let bob = store
            .create_user("bob@example.com", "Bob", UserRole::User)
            .unwrap();
        let id_alice = AuthIdentity {
            user: alice.clone(),
            is_admin_token: false,
            raw_token: None,
        };
        let id_bob = AuthIdentity {
            user: bob.clone(),
            is_admin_token: false,
            raw_token: None,
        };

        let (alice_sess, _) = store
            .open_or_create_session(
                None,
                &alice.id,
                &alice.id,
                &ws.display().to_string(),
                None,
                Some("Alice Private"),
            )
            .unwrap();
        let (bob_sess, _) = store
            .open_or_create_session(
                None,
                &bob.id,
                &bob.id,
                &ws.display().to_string(),
                None,
                Some("Bob Private"),
            )
            .unwrap();

        let mut bob_subs = HashSet::new();
        // Smuggled victim session_id on an unrelated RPC (e.g. server/instance.get) must NOT subscribe.
        update_authorized_subscriptions_from_rpc(
            &state,
            &id_bob,
            &mut bob_subs,
            methods::SERVER_INSTANCE_GET,
            Some(alice_sess.session_id.clone()),
            &json!({ "ok": true }),
        );
        assert!(
            !bob_subs.contains(&alice_sess.session_id),
            "Bob must never subscribe to Alice's session via smuggled req_sid"
        );

        // Nonexistent session_id must NOT pre-subscribe.
        update_authorized_subscriptions_from_rpc(
            &state,
            &id_bob,
            &mut bob_subs,
            methods::SERVER_INSTANCE_GET,
            Some("ses_future_victim".into()),
            &json!({ "board_id": alice_sess.session_id }),
        );
        assert!(bob_subs.is_empty());

        // Authorized own session subscribes cleanly and unsubscribes on delete.
        update_authorized_subscriptions_from_rpc(
            &state,
            &id_bob,
            &mut bob_subs,
            methods::SESSION_OPEN,
            None,
            &json!({ "session": { "session_id": bob_sess.session_id } }),
        );
        assert!(bob_subs.contains(&bob_sess.session_id));

        // Alice subscribes to her own session.
        let mut alice_subs = HashSet::new();
        update_authorized_subscriptions_from_rpc(
            &state,
            &id_alice,
            &mut alice_subs,
            methods::SESSION_OPEN,
            Some(alice_sess.session_id.clone()),
            &json!({ "session": { "session_id": alice_sess.session_id } }),
        );
        assert!(alice_subs.contains(&alice_sess.session_id));
    }
}

//! Core native IM bridge: executes inbound IM messages as Octos sessions/turns,
//! dispatches replies back to Feishu / WeCom / Slack / Telegram, and manages
//! optional Telegram long-polling for intranet / NAT deployments.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use eyre::{Result, bail, eyre};
use octos_store::Store;
use octos_ui_protocol::{
    ApprovalDecision, McpTransport, PermissionProfile, UserRecord, UserRole, events,
};
use serde_json::{Value, json};
use tokio::sync::{Mutex, Semaphore, mpsc, watch};
use uuid::Uuid;

use crate::AppState;
use crate::auth::AuthIdentity;
use crate::backend::{TurnEvent, TurnHandle, TurnRequest};
use crate::peers::turn_origin::{TurnOrigin, TurnOriginKind, label_prompt};

use super::store::{ImChannelConfig, ImChannelStore, ImProvider};

const MAX_CONCURRENT_IM_TURNS: usize = 8;
const OUTBOUND_TIMEOUT: Duration = Duration::from_secs(20);
const TELEGRAM_POLL_TIMEOUT_SECS: u64 = 25;
const MAX_IM_HTTP_RESPONSE_BYTES: usize = 512 * 1024;

#[derive(Debug, Clone)]
pub struct InboundImMessage {
    pub event_id: String,
    pub chat_id: String,
    pub chat_title: Option<String>,
    pub sender_id: String,
    pub sender_name: Option<String>,
    pub text: String,
    pub is_group: bool,
    pub mentioned_bot: bool,
    pub reply_to_message_id: Option<String>,
    pub thread_ts: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ImTurnDispatchResult {
    pub session_id: String,
    pub turn_id: String,
    pub reply: String,
    pub delivered_outbound: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outbound_error: Option<String>,
}

pub struct ImBridge {
    pub store: Arc<ImChannelStore>,
    concurrency: Arc<Semaphore>,
    poller_handles: Mutex<HashMap<String, tokio::task::JoinHandle<()>>>,
}

impl ImBridge {
    pub fn new(store: Arc<Store>) -> Self {
        Self {
            store: Arc::new(ImChannelStore::new(store)),
            concurrency: Arc::new(Semaphore::new(MAX_CONCURRENT_IM_TURNS)),
            poller_handles: Mutex::new(HashMap::new()),
        }
    }

    /// Spawn background supervisor that keeps Telegram long-polling tasks synced
    /// with enabled channels configured with `polling_enabled = true`.
    pub fn spawn(state: Arc<AppState>, mut shutdown_rx: watch::Receiver<bool>) {
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(3));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                reconcile_telegram_pollers(&state, &shutdown_rx).await;
                tokio::select! {
                    _ = ticker.tick() => {}
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                }
            }
            let mut handles = state.im.poller_handles.lock().await;
            for (cid, handle) in handles.drain() {
                handle.abort();
                state.im.store.set_polling_active(&cid, false);
            }
        });
    }
}

async fn reconcile_telegram_pollers(state: &Arc<AppState>, shutdown_rx: &watch::Receiver<bool>) {
    let desired: HashMap<String, ImChannelConfig> = state
        .im
        .store
        .list_all()
        .into_iter()
        .filter(|c| {
            c.enabled
                && c.provider == ImProvider::Telegram
                && c.polling_enabled
                && c.credentials
                    .bot_token
                    .as_deref()
                    .is_some_and(|t| !t.trim().is_empty())
        })
        .map(|c| (c.id.clone(), c))
        .collect();

    let mut handles = state.im.poller_handles.lock().await;
    handles.retain(|cid, handle| {
        if !desired.contains_key(cid) || handle.is_finished() {
            handle.abort();
            state.im.store.set_polling_active(cid, false);
            false
        } else {
            true
        }
    });

    for (cid, _cfg) in desired {
        if handles.contains_key(&cid) {
            continue;
        }
        let st = state.clone();
        let sd = shutdown_rx.clone();
        let cid_clone = cid.clone();
        let handle = tokio::spawn(async move {
            run_telegram_poller(st, cid_clone, sd).await;
        });
        handles.insert(cid, handle);
    }
}

async fn run_telegram_poller(
    state: Arc<AppState>,
    channel_id: String,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    state.im.store.set_polling_active(&channel_id, true);
    let poll_timeout = Duration::from_secs(TELEGRAM_POLL_TIMEOUT_SECS + 10);

    let mut offset: i64 = 0;
    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        let Some(cfg) = state.im.store.get(&channel_id) else {
            break;
        };
        if !cfg.enabled || !cfg.polling_enabled {
            break;
        }
        let Some(bot_token) = cfg
            .credentials
            .bot_token
            .as_deref()
            .map(str::trim)
            .filter(|s| is_safe_telegram_token(s))
            .map(ToOwned::to_owned)
        else {
            break;
        };
        let raw_base = telegram_api_base(&cfg);
        let allow_private = crate::mcp::allow_private_urls(state.config.solo_mode);
        let (client, base) =
            match build_safe_im_client(&raw_base, allow_private, poll_timeout).await {
                Ok(pair) => pair,
                Err(err) => {
                    state
                        .im
                        .store
                        .record_error(&channel_id, format!("Telegram poll blocked: {err}"));
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    continue;
                }
            };
        let timeout_str = TELEGRAM_POLL_TIMEOUT_SECS.to_string();
        let offset_str = offset.to_string();
        let Ok(url) = url_with_query(
            &format!("{base}/bot{bot_token}/getUpdates"),
            &[
                ("timeout", timeout_str.as_str()),
                ("offset", offset_str.as_str()),
            ],
        ) else {
            break;
        };

        let resp = tokio::select! {
            r = client.get(&url).send() => r,
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
                continue;
            }
        };

        match resp {
            Ok(r) if r.status().is_success() => {
                if let Ok(body) = read_json_bounded(r).await
                    && let Some(updates) = body.get("result").and_then(Value::as_array)
                {
                    for upd in updates {
                        if let Some(uid) = upd.get("update_id").and_then(Value::as_i64)
                            && uid >= offset
                        {
                            offset = uid + 1;
                        }
                        if let Some(msg) = parse_telegram_update(upd) {
                            let st = state.clone();
                            let cid = channel_id.clone();
                            tokio::spawn(async move {
                                if let Err(err) =
                                    dispatch_inbound_message(&st, &cid, msg, true).await
                                {
                                    tracing::warn!(channel_id = %cid, error = %err, "telegram IM turn failed");
                                }
                            });
                        }
                    }
                }
            }
            Ok(r) => {
                let status = r.status();
                tracing::warn!(channel_id = %channel_id, status = %status, "Telegram getUpdates non-success HTTP status");
                state.im.store.record_error(
                    &channel_id,
                    format!("Telegram getUpdates failed (HTTP {status})"),
                );
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
            Err(err) => {
                state.im.store.record_error(
                    &channel_id,
                    format!("Telegram poll failed: {}", err.without_url()),
                );
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        }
    }
    state.im.store.set_polling_active(&channel_id, false);
}

/// Deterministic, valid Octos session ID for `(channel, external_chat_id)`.
pub fn im_session_id(cfg: &ImChannelConfig, external_chat_id: &str) -> String {
    let ch_slug: String = cfg
        .id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(16)
        .collect();
    let chat_slug: String = external_chat_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(28)
        .collect();
    let chat_part = if chat_slug.is_empty() {
        "default".to_string()
    } else {
        chat_slug
    };
    format!("im-{}-{}-{}", cfg.provider.as_str(), ch_slug, chat_part)
}

fn check_channel_owner_access(
    state: &AppState,
    cfg: &ImChannelConfig,
) -> Result<(Option<UserRecord>, bool, Option<&'static str>)> {
    let owner = state.store.get_user(&cfg.owner_user_id)?;
    if !state.config.solo_mode && owner.is_none() {
        return Ok((
            None,
            false,
            Some("IM channel owner account no longer exists"),
        ));
    }
    let owner_is_admin = owner.as_ref().is_some_and(|u| u.role == UserRole::Admin);
    if cfg.permission_profile == PermissionProfile::Full
        && !state.config.solo_mode
        && !owner_is_admin
    {
        return Ok((
            owner,
            false,
            Some("IM channel owner no longer holds admin authority for full permission profile"),
        ));
    }
    Ok((owner, owner_is_admin, None))
}

/// Process a verified inbound IM message through the bound Octos session and
/// optionally deliver the assistant's reply back to the IM platform.
pub async fn dispatch_inbound_message(
    state: &Arc<AppState>,
    channel_id: &str,
    msg: InboundImMessage,
    send_outbound: bool,
) -> Result<Option<ImTurnDispatchResult>> {
    let Some(cfg) = state.im.store.get(channel_id) else {
        bail!("IM channel not found: {channel_id}");
    };
    if !cfg.enabled {
        return Ok(None);
    }
    if msg.is_group && cfg.require_mention_in_groups && !msg.mentioned_bot {
        return Ok(None);
    }
    if !cfg.allowed_senders.is_empty()
        && !cfg
            .allowed_senders
            .iter()
            .any(|s| s == &msg.sender_id || s == &msg.chat_id)
    {
        return Ok(None);
    }
    let cleaned_text = msg.text.trim();
    if cleaned_text.is_empty() {
        return Ok(None);
    }
    if !state.im.store.claim_event(&cfg.id, &msg.event_id) {
        return Ok(None);
    }
    state.im.store.record_received(&cfg.id);

    let (owner_record, owner_is_admin, denied_reason) = check_channel_owner_access(state, &cfg)?;
    if let Some(reason) = denied_reason {
        state.im.store.record_error(&cfg.id, reason.to_string());
        bail!("{reason}");
    }

    let (workspace_root, team_ws_id) = if state.config.solo_mode || owner_is_admin {
        let ws = if cfg.workspace_root.trim().is_empty() {
            state.config.default_workspace.to_string_lossy().to_string()
        } else {
            cfg.workspace_root.clone()
        };
        (ws, None)
    } else {
        let Some(owner) = owner_record else {
            let reason = "IM channel owner account no longer exists";
            state.im.store.record_error(&cfg.id, reason.to_string());
            bail!("{reason}");
        };
        let owner_identity = AuthIdentity {
            user: owner,
            is_admin_token: false,
            raw_token: None,
        };
        let req_ws = (!cfg.workspace_root.trim().is_empty()).then_some(cfg.workspace_root.as_str());
        match super::resolve_im_workspace_root(state, &owner_identity, req_ws, req_ws.is_none()) {
            Ok(pair) => pair,
            Err(err) => {
                state.im.store.record_error(&cfg.id, err.message.clone());
                bail!("{}", err.message);
            }
        }
    };

    let _permit = state
        .im
        .concurrency
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| eyre!("IM bridge semaphore closed"))?;

    let base_session_id = im_session_id(&cfg, &msg.chat_id);
    let session_title = format!(
        "[{}] {}",
        cfg.provider.display_label(),
        msg.chat_title
            .as_deref()
            .or(msg.sender_name.as_deref())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&cfg.name)
    );

    let (mut sess, mut created) = state.store.open_or_create_session(
        Some(&base_session_id),
        &cfg.owner_user_id,
        &cfg.profile_id,
        &workspace_root,
        team_ws_id.as_deref(),
        Some(&session_title),
    )?;
    if !created
        && (sess.owner_user_id != cfg.owner_user_id
            || !same_workspace_path(&sess.workspace_root, &workspace_root)
            || sess.team_workspace_id != team_ws_id)
    {
        // Channel workspace or team-workspace scope changed since the original session was
        // created (e.g. legacy default workspace or revoked team workspace). Never reuse the
        // stale session or broadcast new turns under the old `team_workspace_id`.
        let scoped_session_id = workspace_scoped_im_session_id(
            &base_session_id,
            &workspace_root,
            team_ws_id.as_deref(),
        );
        let opened = state.store.open_or_create_session(
            Some(&scoped_session_id),
            &cfg.owner_user_id,
            &cfg.profile_id,
            &workspace_root,
            team_ws_id.as_deref(),
            Some(&session_title),
        )?;
        sess = opened.0;
        created = opened.1;
    }
    if sess.owner_user_id != cfg.owner_user_id
        || !same_workspace_path(&sess.workspace_root, &workspace_root)
        || sess.team_workspace_id != team_ws_id
    {
        let reason = "IM session ownership or workspace scope mismatch";
        state.im.store.record_error(&cfg.id, reason.to_string());
        bail!("{reason}");
    }
    if created && sess.permission_profile != cfg.permission_profile {
        let _ = state
            .store
            .update_session_permission(&sess.session_id, cfg.permission_profile);
    }

    let turn_id = format!("trn_{}", Uuid::now_v7().simple());
    let slot_handle = TurnHandle::new(turn_id.clone());
    if let Err(conflict) = state
        .hub
        .register_turn(
            &sess.session_id,
            &sess.owner_user_id,
            sess.team_workspace_id.clone(),
            slot_handle.clone(),
        )
        .await
    {
        state.im.store.record_error(&cfg.id, conflict.clone());
        bail!("{conflict}");
    }

    let run_res = execute_im_turn(
        state,
        &cfg,
        &sess.session_id,
        &workspace_root,
        owner_is_admin,
        &turn_id,
        &slot_handle,
        &msg,
    )
    .await;
    state.hub.finish_turn(&sess.session_id, &turn_id).await;

    let reply = match run_res {
        Ok(text) => text,
        Err(err) => {
            state.im.store.record_error(&cfg.id, err.to_string());
            return Err(err);
        }
    };

    let mut delivered_outbound = false;
    let mut outbound_error = None;
    if send_outbound && !reply.trim().is_empty() {
        let allow_private = crate::mcp::allow_private_urls(state.config.solo_mode);
        match send_platform_reply(&cfg, &msg, &reply, allow_private).await {
            Ok(()) => {
                delivered_outbound = true;
                state.im.store.record_replied(&cfg.id);
            }
            Err(err) => {
                let err_str = err.to_string();
                state.im.store.record_error(&cfg.id, err_str.clone());
                outbound_error = Some(err_str);
            }
        }
    } else if !send_outbound {
        state.im.store.record_replied(&cfg.id);
    }

    Ok(Some(ImTurnDispatchResult {
        session_id: sess.session_id,
        turn_id,
        reply,
        delivered_outbound,
        outbound_error,
    }))
}

#[allow(clippy::too_many_arguments)]
async fn execute_im_turn(
    state: &Arc<AppState>,
    cfg: &ImChannelConfig,
    session_id: &str,
    workspace_root: &str,
    owner_is_admin: bool,
    turn_id: &str,
    slot_handle: &TurnHandle,
    msg: &InboundImMessage,
) -> Result<String> {
    let origin = TurnOrigin {
        kind: TurnOriginKind::Person,
        label: Some(format!(
            "{} / {}",
            cfg.provider.display_label(),
            msg.sender_name
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(&msg.sender_id)
        )),
    };
    let prompt_input = label_prompt(&origin, msg.text.trim());

    let history = state.store.list_active_branch_messages(session_id)?;
    state.store.append_message(
        session_id,
        Some(turn_id),
        "user",
        &prompt_input,
        None,
        &[],
        &[],
        None,
    )?;

    let (profile, routes) = state.store.profile_llm_settings(&cfg.profile_id)?;
    let mut routes = routes.into_iter();
    let llm_route = routes.next();
    let can_use_privileged = state.config.solo_mode || owner_is_admin;
    let mcp_connectors = state
        .store
        .list_mcp_connectors(&cfg.profile_id)
        .unwrap_or_default()
        .into_iter()
        .filter(|c| can_use_privileged || !matches!(c.transport, McpTransport::Stdio { .. }))
        .collect();

    let (ev_tx, mut ev_rx) = mpsc::channel::<TurnEvent>(128);
    let req = TurnRequest {
        session_id: session_id.to_string(),
        turn_id: turn_id.to_string(),
        workspace_root: workspace_root.to_string(),
        input: prompt_input,
        media: Vec::new(),
        actor_user_id: Some(cfg.owner_user_id.clone()),
        actor_is_admin: owner_is_admin,
        history,
        permission_profile: cfg.permission_profile,
        approval_scopes: Vec::new(),
        allow_saved_approval_scopes: false,
        allow_user_questions: false,
        allow_web_tools: true,
        model: profile.as_ref().and_then(|p| p.default_model.clone()),
        effort: profile.as_ref().and_then(|p| p.default_effort.clone()),
        llm_route,
        fallback_routes: routes.collect(),
        mcp_connectors,
        notebook: None,
    };

    let backend_handle = state.backend.start_turn(req, ev_tx).await?;
    let mut forwarded_cancel = slot_handle.is_cancelled();
    if forwarded_cancel {
        backend_handle.cancel();
    }

    let mut acc = String::new();
    let mut final_text: Option<String> = None;
    let mut final_err: Option<String> = None;

    loop {
        let ev = tokio::select! {
            ev = ev_rx.recv() => ev,
            _ = slot_handle.cancelled(), if !forwarded_cancel => {
                forwarded_cancel = true;
                backend_handle.cancel();
                continue;
            }
        };
        let Some(ev) = ev else {
            break;
        };
        match ev {
            TurnEvent::Started => state.hub.emit_session_event(
                session_id,
                Some(turn_id),
                events::TURN_STARTED,
                json!({ "turn_id": turn_id, "im_channel_id": cfg.id }),
            ),
            TurnEvent::DraftReset { text_bytes, .. } => {
                crate::backend::discard_draft_tail(&mut acc, text_bytes);
            }
            TurnEvent::MessageDelta { delta } => {
                acc.push_str(&delta);
                state.hub.emit_session_event(
                    session_id,
                    Some(turn_id),
                    events::MESSAGE_DELTA,
                    json!({ "delta": delta }),
                );
            }
            TurnEvent::ReasoningDelta { delta } => state.hub.emit_session_event(
                session_id,
                Some(turn_id),
                events::MESSAGE_REASONING_DELTA,
                json!({ "delta": delta }),
            ),
            TurnEvent::ToolStarted {
                tool_call_id,
                name,
                arguments,
            } => state.hub.emit_session_event(
                session_id,
                Some(turn_id),
                events::TOOL_STARTED,
                json!({ "tool_call_id": tool_call_id, "name": name, "arguments": arguments }),
            ),
            TurnEvent::ToolCompleted {
                tool_call_id,
                name,
                output,
                is_error,
            } => state.hub.emit_session_event(
                session_id,
                Some(turn_id),
                events::TOOL_COMPLETED,
                json!({
                    "tool_call_id": tool_call_id,
                    "name": name,
                    "output": output,
                    "is_error": is_error,
                }),
            ),
            TurnEvent::ApprovalRequested(req) => {
                // Headless IM turns never auto-approve privileged tool calls.
                let _ = state
                    .backend
                    .respond_approval(session_id, &req.request_id, ApprovalDecision::Deny)
                    .await;
            }
            TurnEvent::Completed {
                content,
                reasoning,
                tool_calls,
                citations,
                usage,
            } => {
                let reply = if content.trim().is_empty() {
                    acc.clone()
                } else {
                    content
                };
                if state
                    .store
                    .append_message_with_citations(octos_store::NewMessage {
                        session_id,
                        turn_id: Some(turn_id),
                        role: "assistant",
                        content: &reply,
                        reasoning: reasoning.as_deref(),
                        tool_calls: &tool_calls,
                        media: &[],
                        usage: usage.as_ref(),
                        citations: &citations,
                    })
                    .is_err()
                {
                    let message = state.report_unsaved_reply(session_id, turn_id, usage.as_ref());
                    final_err = Some(message.to_string());
                    break;
                }
                state.hub.emit_session_event(
                    session_id,
                    Some(turn_id),
                    events::TURN_COMPLETED,
                    json!({ "turn_id": turn_id, "im_channel_id": cfg.id, "usage": usage }),
                );
                final_text = Some(reply);
                break;
            }
            TurnEvent::Error {
                message,
                tool_calls,
                usage,
            } => {
                let has_partial = !acc.trim().is_empty() || !tool_calls.is_empty();
                if has_partial {
                    let _ = state.store.append_message(
                        session_id,
                        Some(turn_id),
                        "assistant",
                        &acc,
                        None,
                        &tool_calls,
                        &[],
                        usage.as_ref(),
                    );
                }
                let error_text = if message.trim().is_empty() {
                    "turn failed"
                } else {
                    message.as_str()
                };
                let _ = state.store.append_message(
                    session_id,
                    Some(turn_id),
                    "error",
                    error_text,
                    None,
                    &[],
                    &[],
                    if has_partial { None } else { usage.as_ref() },
                );
                state.hub.emit_session_event(
                    session_id,
                    Some(turn_id),
                    events::TURN_ERROR,
                    json!({ "turn_id": turn_id, "message": message, "usage": usage }),
                );
                final_err = Some(message);
                break;
            }
            _ => {}
        }
    }

    if let Some(err) = final_err {
        bail!("{err}");
    }
    Ok(final_text.unwrap_or(acc))
}

fn same_workspace_path(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

fn workspace_scoped_im_session_id(
    base_session_id: &str,
    workspace_root: &str,
    team_workspace_id: Option<&str>,
) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(workspace_root.as_bytes());
    hasher.update([0u8]);
    if let Some(tws) = team_workspace_id {
        hasher.update(tws.as_bytes());
    }
    let hex = super::crypto::hex_lower(&hasher.finalize());
    format!("{base_session_id}-{}", &hex[..10])
}

fn is_safe_path_segment(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn is_safe_telegram_token(s: &str) -> bool {
    !s.is_empty()
        && !s
            .bytes()
            .any(|b| b.is_ascii_whitespace() || matches!(b, b'/' | b'\\' | b'?' | b'#'))
}

async fn build_safe_im_client(
    raw_base: &str,
    allow_private: bool,
    timeout: Duration,
) -> Result<(reqwest::Client, String)> {
    let validated = super::validate_im_api_base_url(raw_base, allow_private)
        .map_err(|e| eyre!("invalid IM api_base_url: {e}"))?;
    let (client, canonical) = octos_harness::net_guard::build_pinned_http_client(
        &validated,
        allow_private,
        timeout.min(Duration::from_secs(15)),
        None,
        Some(timeout),
    )
    .await
    .map_err(|e| eyre!("IM outbound request blocked: {e}"))?;
    Ok((client, canonical.trim_end_matches('/').to_string()))
}

async fn read_json_bounded(resp: reqwest::Response) -> Result<Value> {
    let bytes = crate::mcp::read_bounded_response_bytes(resp, MAX_IM_HTTP_RESPONSE_BYTES).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

fn url_with_query(base: &str, params: &[(&str, &str)]) -> Result<String> {
    let parsed = url::Url::parse_with_params(base, params)
        .map_err(|err| eyre!("invalid URL '{base}': {err}"))?;
    Ok(parsed.into())
}

fn telegram_api_base(cfg: &ImChannelConfig) -> String {
    cfg.credentials
        .api_base_url
        .as_deref()
        .map(|s| s.trim_end_matches('/'))
        .filter(|s| !s.is_empty())
        .unwrap_or("https://api.telegram.org")
        .to_string()
}

fn chunk_text(text: &str, max_chars: usize) -> Vec<String> {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max_chars {
        return vec![trimmed.to_string()];
    }
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut count = 0usize;
    for ch in trimmed.chars() {
        if count >= max_chars {
            chunks.push(std::mem::take(&mut current));
            count = 0;
        }
        current.push(ch);
        count += 1;
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// Parse an inbound Telegram Update JSON object into a normalized message.
pub fn parse_telegram_update(upd: &Value) -> Option<InboundImMessage> {
    let update_id = upd.get("update_id")?.as_i64()?;
    let msg = upd.get("message").or_else(|| upd.get("edited_message"))?;
    if msg
        .pointer("/from/is_bot")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return None;
    }
    let text = msg
        .get("text")
        .or_else(|| msg.get("caption"))
        .and_then(Value::as_str)?
        .trim()
        .to_string();
    if text.is_empty() {
        return None;
    }
    let chat_id = msg.pointer("/chat/id")?.to_string();
    let chat_type = msg
        .pointer("/chat/type")
        .and_then(Value::as_str)
        .unwrap_or("private");
    let is_group = chat_type != "private";
    let chat_title = msg
        .pointer("/chat/title")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let sender_id = msg
        .pointer("/from/id")
        .map(Value::to_string)
        .unwrap_or_else(|| chat_id.clone());
    let sender_name = msg
        .pointer("/from/username")
        .or_else(|| msg.pointer("/from/first_name"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let message_id = msg.get("message_id").map(Value::to_string);
    let mentioned_bot = !is_group
        || text.starts_with('/')
        || msg
            .get("entities")
            .and_then(Value::as_array)
            .is_some_and(|ents| {
                ents.iter().any(|e| {
                    matches!(
                        e.get("type").and_then(Value::as_str),
                        Some("mention" | "bot_command")
                    )
                })
            });

    Some(InboundImMessage {
        event_id: format!("tg_{update_id}"),
        chat_id,
        chat_title,
        sender_id,
        sender_name,
        text,
        is_group,
        mentioned_bot,
        reply_to_message_id: message_id,
        thread_ts: None,
    })
}

/// Deliver an assistant reply back to the originating IM platform.
pub async fn send_platform_reply(
    cfg: &ImChannelConfig,
    inbound: &InboundImMessage,
    reply: &str,
    allow_private: bool,
) -> Result<()> {
    match cfg.provider {
        ImProvider::Feishu => send_feishu_reply(cfg, inbound, reply, allow_private).await,
        ImProvider::Slack => send_slack_reply(cfg, inbound, reply, allow_private).await,
        ImProvider::Telegram => send_telegram_reply(cfg, inbound, reply, allow_private).await,
        ImProvider::Wecom => send_wecom_reply(cfg, inbound, reply, allow_private).await,
    }
}

async fn send_feishu_reply(
    cfg: &ImChannelConfig,
    inbound: &InboundImMessage,
    reply: &str,
    allow_private: bool,
) -> Result<()> {
    let app_id = cfg
        .credentials
        .app_id
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| eyre!("Feishu `app_id` is not configured"))?;
    let app_secret = cfg
        .credentials
        .app_secret
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| eyre!("Feishu `app_secret` is not configured"))?;
    let raw_base = cfg
        .credentials
        .api_base_url
        .as_deref()
        .map(|s| s.trim_end_matches('/'))
        .filter(|s| !s.is_empty())
        .unwrap_or("https://open.feishu.cn");
    let (client, base) = build_safe_im_client(raw_base, allow_private, OUTBOUND_TIMEOUT).await?;

    let token_http = client
        .post(format!(
            "{base}/open-apis/auth/v3/tenant_access_token/internal"
        ))
        .json(&json!({ "app_id": app_id, "app_secret": app_secret }))
        .send()
        .await
        .map_err(|e| eyre!("Feishu auth request failed: {}", e.without_url()))?;
    let token_status = token_http.status();
    if !token_status.is_success() {
        bail!("Feishu auth failed (HTTP {token_status})");
    }
    let token_resp = read_json_bounded(token_http).await?;
    let token = token_resp
        .get("tenant_access_token")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            let code = token_resp.get("code").and_then(Value::as_i64);
            eyre!("Feishu auth response missing tenant_access_token (code={code:?})")
        })?;

    for (idx, part) in chunk_text(reply, 3600).into_iter().enumerate() {
        let content_json = serde_json::to_string(&json!({ "text": part }))?;
        let resp = if idx == 0
            && let Some(mid) = inbound
                .reply_to_message_id
                .as_deref()
                .filter(|m| is_safe_path_segment(m))
        {
            client
                .post(format!("{base}/open-apis/im/v1/messages/{mid}/reply"))
                .bearer_auth(token)
                .json(&json!({ "msg_type": "text", "content": content_json }))
                .send()
                .await
                .map_err(|e| eyre!("Feishu reply request failed: {}", e.without_url()))?
        } else {
            let url = url_with_query(
                &format!("{base}/open-apis/im/v1/messages"),
                &[("receive_id_type", "chat_id")],
            )?;
            client
                .post(&url)
                .bearer_auth(token)
                .json(&json!({
                    "receive_id": inbound.chat_id,
                    "msg_type": "text",
                    "content": content_json,
                }))
                .send()
                .await
                .map_err(|e| eyre!("Feishu reply request failed: {}", e.without_url()))?
        };
        let status = resp.status();
        let val = read_json_bounded(resp)
            .await
            .map_err(|_| eyre!("Feishu reply failed with invalid response (HTTP {status})"))?;
        let code = val.get("code").and_then(Value::as_i64);
        if !status.is_success() || code != Some(0) {
            bail!("Feishu reply failed (HTTP {status}, code={code:?})");
        }
    }
    Ok(())
}

async fn send_slack_reply(
    cfg: &ImChannelConfig,
    inbound: &InboundImMessage,
    reply: &str,
    allow_private: bool,
) -> Result<()> {
    let bot_token = cfg
        .credentials
        .bot_token
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| eyre!("Slack `bot_token` is not configured"))?;
    let raw_base = cfg
        .credentials
        .api_base_url
        .as_deref()
        .map(|s| s.trim_end_matches('/'))
        .filter(|s| !s.is_empty())
        .unwrap_or("https://slack.com/api");
    let (client, base) = build_safe_im_client(raw_base, allow_private, OUTBOUND_TIMEOUT).await?;

    for part in chunk_text(reply, 3600) {
        let mut payload = json!({
            "channel": inbound.chat_id,
            "text": part,
        });
        if let Some(ts) = inbound
            .thread_ts
            .as_deref()
            .or(inbound.reply_to_message_id.as_deref())
        {
            payload["thread_ts"] = json!(ts);
        }
        let resp = client
            .post(format!("{base}/chat.postMessage"))
            .bearer_auth(bot_token)
            .json(&payload)
            .send()
            .await
            .map_err(|e| eyre!("Slack chat.postMessage request failed: {}", e.without_url()))?;
        let status = resp.status();
        let val = read_json_bounded(resp).await.unwrap_or_default();
        if !status.is_success() || val.get("ok").and_then(Value::as_bool) != Some(true) {
            bail!("Slack chat.postMessage failed (HTTP {status})");
        }
    }
    Ok(())
}

async fn send_telegram_reply(
    cfg: &ImChannelConfig,
    inbound: &InboundImMessage,
    reply: &str,
    allow_private: bool,
) -> Result<()> {
    let bot_token = cfg
        .credentials
        .bot_token
        .as_deref()
        .map(str::trim)
        .filter(|s| is_safe_telegram_token(s))
        .ok_or_else(|| eyre!("Telegram `bot_token` is not configured or invalid"))?;
    let raw_base = telegram_api_base(cfg);
    let (client, base) = build_safe_im_client(&raw_base, allow_private, OUTBOUND_TIMEOUT).await?;

    for (idx, part) in chunk_text(reply, 3900).into_iter().enumerate() {
        let mut payload = json!({
            "chat_id": inbound.chat_id,
            "text": part,
        });
        if idx == 0
            && let Some(mid) = inbound
                .reply_to_message_id
                .as_deref()
                .and_then(|s| s.parse::<i64>().ok())
        {
            payload["reply_to_message_id"] = json!(mid);
        }
        let resp = client
            .post(format!("{base}/bot{bot_token}/sendMessage"))
            .json(&payload)
            .send()
            .await
            .map_err(|e| eyre!("Telegram sendMessage request failed: {}", e.without_url()))?;
        let status = resp.status();
        let val = read_json_bounded(resp).await.unwrap_or_default();
        if !status.is_success() || val.get("ok").and_then(Value::as_bool) != Some(true) {
            let err_code = val.get("error_code").and_then(Value::as_i64);
            bail!("Telegram sendMessage failed (HTTP {status}, error_code={err_code:?})");
        }
    }
    Ok(())
}

async fn send_wecom_reply(
    cfg: &ImChannelConfig,
    inbound: &InboundImMessage,
    reply: &str,
    allow_private: bool,
) -> Result<()> {
    let corp_id = cfg
        .credentials
        .app_id
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| eyre!("WeCom `app_id` (CorpID) is not configured"))?;
    let corp_secret = cfg
        .credentials
        .app_secret
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| eyre!("WeCom `app_secret` (CorpSecret) is not configured"))?;
    let agent_id = cfg
        .credentials
        .agent_id
        .as_deref()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .ok_or_else(|| eyre!("WeCom numeric `agent_id` is not configured"))?;
    let raw_base = cfg
        .credentials
        .api_base_url
        .as_deref()
        .map(|s| s.trim_end_matches('/'))
        .filter(|s| !s.is_empty())
        .unwrap_or("https://qyapi.weixin.qq.com");
    let (client, base) = build_safe_im_client(raw_base, allow_private, OUTBOUND_TIMEOUT).await?;

    let token_url = url_with_query(
        &format!("{base}/cgi-bin/gettoken"),
        &[("corpid", corp_id), ("corpsecret", corp_secret)],
    )?;
    let token_http = client
        .get(&token_url)
        .send()
        .await
        .map_err(|e| eyre!("WeCom gettoken request failed: {}", e.without_url()))?;
    let token_status = token_http.status();
    if !token_status.is_success() {
        bail!("WeCom gettoken failed (HTTP {token_status})");
    }
    let token_resp = read_json_bounded(token_http).await?;
    let token = token_resp
        .get("access_token")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            let errcode = token_resp.get("errcode").and_then(Value::as_i64);
            eyre!("WeCom gettoken failed (errcode={errcode:?})")
        })?;

    let send_url = url_with_query(
        &format!("{base}/cgi-bin/message/send"),
        &[("access_token", token)],
    )?;
    for part in chunk_text(reply, 1800) {
        let resp = client
            .post(&send_url)
            .json(&json!({
                "touser": inbound.sender_id,
                "msgtype": "text",
                "agentid": agent_id,
                "text": { "content": part },
            }))
            .send()
            .await
            .map_err(|e| eyre!("WeCom message/send request failed: {}", e.without_url()))?;
        let status = resp.status();
        let val = read_json_bounded(resp).await.map_err(|_| {
            eyre!("WeCom message/send failed with invalid response (HTTP {status})")
        })?;
        let errcode = val.get("errcode").and_then(Value::as_i64);
        if !status.is_success() || errcode != Some(0) {
            bail!("WeCom message/send failed (HTTP {status}, errcode={errcode:?})");
        }
    }
    Ok(())
}

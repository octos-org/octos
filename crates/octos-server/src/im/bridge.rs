//! Core native IM bridge: manages long-lived outbound IM connections (Feishu WebSocket,
//! Telegram long-polling, WeChat iLink long-polling), executes inbound IM messages with
//! multimodal attachments/voice ASR as Octos sessions/turns, and delivers replies & Goal
//! outputs (with workspace deliverables) back to IM platforms.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use eyre::{Result, bail, eyre};
use octos_store::Store;
use octos_ui_protocol::{
    ApprovalDecision, McpTransport, MediaAttachment, PermissionProfile, UserRecord, UserRole,
    events,
};
use serde_json::{Value, json};
use tokio::sync::{Mutex, Notify, Semaphore, mpsc, watch};
use uuid::Uuid;

use crate::AppState;
use crate::auth::AuthIdentity;
use crate::backend::{TurnEvent, TurnHandle, TurnRequest, discard_draft_tail};
use crate::peers::turn_origin::{TurnOrigin, TurnOriginKind, label_prompt};

use super::feishu::{download_feishu_resource, run_feishu_ws, send_feishu_reply};
use super::media::{InboundMediaKind, OutboundFile, process_inbound_media, resolve_outbound_file};
use super::store::{ImChannelConfig, ImChannelStore, ImProvider};
use super::telegram::{download_telegram_file, run_telegram_poller, send_telegram_reply};
use super::wechat::{run_wechat_poller, send_wechat_reply};

const MAX_CONCURRENT_IM_TURNS: usize = 8;
pub(crate) const OUTBOUND_TIMEOUT: Duration = Duration::from_secs(25);
const MAX_OUTBOUND_FILES: usize = 5;
pub(crate) const MAX_IM_HTTP_RESPONSE_BYTES: usize = 512 * 1024;

#[derive(Debug, Clone)]
pub enum PendingInboundMedia {
    FeishuResource {
        message_id: String,
        file_key: String,
        resource_type: String,
        filename: String,
        kind: InboundMediaKind,
    },
    TelegramFile {
        file_id: String,
        filename: String,
        mime_type: Option<String>,
        kind: InboundMediaKind,
    },
}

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
    pub context_token: Option<String>,
    pub pending_media: Vec<PendingInboundMedia>,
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

struct ActiveWorker {
    generation: u64,
    shutdown_tx: watch::Sender<bool>,
    handle: tokio::task::JoinHandle<()>,
}

pub struct ImBridge {
    pub store: Arc<ImChannelStore>,
    concurrency: Arc<Semaphore>,
    workers: Mutex<HashMap<String, ActiveWorker>>,
    session_locks: std::sync::Mutex<HashMap<String, Arc<Mutex<()>>>>,
    session_origins: std::sync::Mutex<HashMap<String, (String, String)>>,
    wake: Notify,
}

impl ImBridge {
    pub fn new(store: Arc<Store>) -> Self {
        Self {
            store: Arc::new(ImChannelStore::new(store)),
            concurrency: Arc::new(Semaphore::new(MAX_CONCURRENT_IM_TURNS)),
            workers: Mutex::new(HashMap::new()),
            session_locks: std::sync::Mutex::new(HashMap::new()),
            session_origins: std::sync::Mutex::new(HashMap::new()),
            wake: Notify::new(),
        }
    }

    /// Per-session FIFO mutex so rapid consecutive messages in the same IM chat
    /// queue cleanly instead of colliding with `a turn is already running`.
    pub fn session_lock(&self, session_id: &str) -> Arc<Mutex<()>> {
        let mut guard = self.session_locks.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .entry(session_id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    /// Remember the exact `(channel_id, chat_id)` backing an IM session so in-chat
    /// tools (e.g. `goal_create`) can auto-target the originating conversation.
    pub fn record_session_origin(&self, session_id: &str, channel_id: &str, chat_id: &str) {
        self.session_origins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                session_id.to_string(),
                (channel_id.to_string(), chat_id.to_string()),
            );
    }

    /// Resolve the `(channel_id, chat_id)` for an IM session, falling back to persisted
    /// channel `recent_chats` after server restarts.
    pub fn resolve_session_origin(&self, session_id: &str) -> Option<(String, String)> {
        if let Some(pair) = self
            .session_origins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .cloned()
        {
            return Some(pair);
        }
        if !session_id.starts_with("im-") {
            return None;
        }
        for ch in self.store.list_all() {
            for rc in &ch.recent_chats {
                if im_session_id(&ch, &rc.chat_id) == session_id {
                    return Some((ch.id, rc.chat_id.clone()));
                }
            }
        }
        None
    }

    /// Wake the background transport supervisor immediately after channel changes.
    pub fn notify(&self) {
        self.wake.notify_one();
    }

    /// Spawn background supervisor that keeps Feishu WebSocket, Telegram long-polling,
    /// and WeChat iLink long-polling tasks synced with enabled channels.
    pub fn spawn(state: Arc<AppState>, mut shutdown_rx: watch::Receiver<bool>) {
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(3));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                reconcile_workers(&state).await;
                tokio::select! {
                    _ = ticker.tick() => {}
                    _ = state.im.wake.notified() => {}
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                }
            }
            let mut workers = state.im.workers.lock().await;
            for (cid, worker) in workers.drain() {
                let _ = worker.shutdown_tx.send(true);
                worker.handle.abort();
                state
                    .im
                    .store
                    .set_connection_state(&cid, "disconnected", false);
            }
        });
    }
}

fn channel_wants_worker(cfg: &ImChannelConfig) -> bool {
    if !cfg.enabled || !cfg.polling_enabled {
        return false;
    }
    match cfg.provider {
        ImProvider::Telegram | ImProvider::Wechat => cfg
            .credentials
            .bot_token
            .as_deref()
            .is_some_and(|t| !t.trim().is_empty()),
        ImProvider::Feishu => {
            cfg.credentials
                .app_id
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
                && cfg
                    .credentials
                    .app_secret
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty())
        }
        ImProvider::Wecom | ImProvider::Slack => false,
    }
}

async fn reconcile_workers(state: &Arc<AppState>) {
    let desired: HashMap<String, ImChannelConfig> = state
        .im
        .store
        .list_all()
        .into_iter()
        .filter(channel_wants_worker)
        .map(|c| (c.id.clone(), c))
        .collect();

    let mut workers = state.im.workers.lock().await;
    workers.retain(|cid, worker| {
        let keep = desired
            .get(cid)
            .is_some_and(|cfg| cfg.generation == worker.generation && !worker.handle.is_finished());
        if !keep {
            let _ = worker.shutdown_tx.send(true);
            worker.handle.abort();
            state
                .im
                .store
                .set_connection_state(cid, "disconnected", false);
        }
        keep
    });

    for (cid, cfg) in desired {
        if workers.contains_key(&cid) {
            continue;
        }
        let (sd_tx, sd_rx) = watch::channel(false);
        let st = state.clone();
        let cid_clone = cid.clone();
        let handle = match cfg.provider {
            ImProvider::Telegram => {
                tokio::spawn(async move { run_telegram_poller(st, cid_clone, sd_rx).await })
            }
            ImProvider::Feishu => {
                tokio::spawn(async move { run_feishu_ws(st, cid_clone, sd_rx).await })
            }
            ImProvider::Wechat => {
                tokio::spawn(async move { run_wechat_poller(st, cid_clone, sd_rx).await })
            }
            ImProvider::Wecom | ImProvider::Slack => continue,
        };
        workers.insert(
            cid,
            ActiveWorker {
                generation: cfg.generation,
                shutdown_tx: sd_tx,
                handle,
            },
        );
    }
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

pub(crate) fn check_channel_owner_access(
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

async fn resolve_inbound_media(
    state: &AppState,
    cfg: &ImChannelConfig,
    workspace_root: &str,
    session_id: &str,
    pending: &[PendingInboundMedia],
) -> (Vec<MediaAttachment>, Vec<String>) {
    let mut attachments = Vec::new();
    let mut notes = Vec::new();
    let allow_private = crate::mcp::allow_private_urls(state.config.solo_mode);
    for item in pending {
        let downloaded = match item {
            PendingInboundMedia::FeishuResource {
                message_id,
                file_key,
                resource_type,
                filename,
                kind,
            } => download_feishu_resource(cfg, message_id, file_key, resource_type, allow_private)
                .await
                .map(|(bytes, mime)| (kind.clone(), filename.as_str(), mime, bytes)),
            PendingInboundMedia::TelegramFile {
                file_id,
                filename,
                mime_type,
                kind,
            } => download_telegram_file(cfg, file_id, allow_private)
                .await
                .map(|(bytes, dl_mime)| {
                    (
                        kind.clone(),
                        filename.as_str(),
                        mime_type.clone().or(dl_mime),
                        bytes,
                    )
                }),
        };
        match downloaded {
            Ok((kind, filename, mime, bytes)) => {
                match process_inbound_media(
                    state,
                    cfg,
                    workspace_root,
                    session_id,
                    super::media::InboundMediaInput {
                        kind,
                        filename,
                        mime_type: mime.as_deref(),
                        bytes: &bytes,
                    },
                )
                .await
                {
                    Ok(processed) => {
                        if let Some(att) = processed.attachment {
                            attachments.push(att);
                        }
                        if !processed.prompt_note.is_empty() {
                            notes.push(processed.prompt_note);
                        }
                    }
                    Err(err) => {
                        notes.push(format!(
                            "[Failed to process attachment `{filename}`: {err}]"
                        ));
                    }
                }
            }
            Err(err) => {
                notes.push(format!("[Failed to download IM attachment: {err}]"));
            }
        }
    }
    (attachments, notes)
}

/// Process a verified inbound IM message through the bound Octos session and
/// optionally deliver the assistant's reply (plus generated deliverables) back to IM.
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
    if !cfg.allowed_senders.is_empty()
        && !cfg
            .allowed_senders
            .iter()
            .any(|s| s == &msg.sender_id || s == &msg.chat_id)
    {
        return Ok(None);
    }
    if msg.text.trim().is_empty() && msg.pending_media.is_empty() {
        return Ok(None);
    }
    if !state.im.store.claim_event(&cfg.id, &msg.event_id) {
        return Ok(None);
    }
    state.im.store.record_received(&cfg.id);
    state.im.store.record_recent_chat(
        &cfg.id,
        &msg.chat_id,
        msg.chat_title.as_deref(),
        Some(&msg.sender_id),
        msg.sender_name.as_deref(),
        msg.context_token.as_deref(),
    );

    // Fire any proactive `ImEvent` goal watchers (e.g. group keyword / `@` monitor)
    // before group-mention gating so passive watchers work without replying in-channel.
    crate::goal_trigger::dispatch_im_event_triggers(state, &cfg, &msg);

    // Deadlock-free text-reply approval fallback: intercept short approval words
    // ("批准"/"拒绝"/"本会话允许"/"approve"/"deny") BEFORE acquiring `session_lock`
    // so an in-flight turn parked on an approval card wakes immediately.
    if let Some(decision) = crate::approval::parse_approval_text_reply(&msg.text)
        && let Ok(Some(pending)) = state.store.find_pending_approval_for_chat(
            &cfg.id,
            &msg.chat_id,
            msg.reply_to_message_id.as_deref(),
        )
    {
        let outcome = crate::approval::resolve_approval(
            state,
            &pending.session_id,
            &pending.request_id,
            decision,
            None,
            &format!("{}:{}", cfg.provider.as_str(), msg.sender_id),
            true,
        )
        .await;
        if let crate::approval::ResolveApprovalOutcome::Resolved { .. } = outcome {
            if send_outbound && pending.im_message_id.is_none() {
                let ack = crate::approval::decision_badge_label(decision);
                let _ =
                    deliver_proactive_message(state, &cfg.id, Some(&msg.chat_id), ack, &[]).await;
            }
            return Ok(None);
        }
    }

    if msg.is_group && cfg.require_mention_in_groups && !msg.mentioned_bot {
        return Ok(None);
    }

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

    let base_session_id = im_session_id(&cfg, &msg.chat_id);

    // Queue rapid consecutive messages on the same IM chat in FIFO order before
    // claiming a global concurrency slot so queued chats never starve other chats.
    let session_lock = state.im.session_lock(&base_session_id);
    let _session_guard = session_lock.lock().await;

    let _permit = state
        .im
        .concurrency
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| eyre!("IM bridge semaphore closed"))?;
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
    state
        .im
        .record_session_origin(&sess.session_id, &cfg.id, &msg.chat_id);

    // Resolve any inbound voice / image / document attachments after authorization & session open.
    let (inbound_media, media_notes) = resolve_inbound_media(
        state,
        &cfg,
        &workspace_root,
        &sess.session_id,
        &msg.pending_media,
    )
    .await;
    let mut combined_text = msg.text.trim().to_string();
    for note in media_notes {
        if !combined_text.is_empty() {
            combined_text.push('\n');
        }
        combined_text.push_str(&note);
    }
    if combined_text.is_empty() {
        return Ok(None);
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
        &combined_text,
        inbound_media,
    )
    .await;
    state.hub.finish_turn(&sess.session_id, &turn_id).await;

    let (reply, attached_handles) = match run_res {
        Ok(res) => res,
        Err(err) => {
            state.im.store.record_error(&cfg.id, err.to_string());
            return Err(err);
        }
    };

    let outbound_files = collect_outbound_files(
        state,
        &workspace_root,
        &cfg.owner_user_id,
        owner_is_admin,
        &attached_handles,
    );

    let mut delivered_outbound = false;
    let mut outbound_error = None;
    if send_outbound && (!reply.trim().is_empty() || !outbound_files.is_empty()) {
        let allow_private = crate::mcp::allow_private_urls(state.config.solo_mode);
        match send_platform_reply(state, &cfg, &msg, &reply, &outbound_files, allow_private).await {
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

pub(crate) fn collect_outbound_files(
    state: &AppState,
    workspace_root: &str,
    owner_user_id: &str,
    owner_is_admin: bool,
    handles: &[(String, String, Option<String>)],
) -> Vec<OutboundFile> {
    let mut files = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (handle, filename, mime) in handles {
        if files.len() >= MAX_OUTBOUND_FILES {
            break;
        }
        if !seen.insert(handle.clone()) {
            continue;
        }
        match resolve_outbound_file(
            state,
            workspace_root,
            owner_user_id,
            owner_is_admin,
            handle,
            Some(filename.as_str()),
            mime.as_deref(),
        ) {
            Ok(file) => files.push(file),
            Err(err) => {
                tracing::debug!(handle = %handle, error = %err, "skipping outbound IM file");
            }
        }
    }
    files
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
    combined_text: &str,
    media: Vec<MediaAttachment>,
) -> Result<(String, Vec<(String, String, Option<String>)>)> {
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
    let prompt_input = label_prompt(&origin, combined_text);

    let history = state.store.list_active_branch_messages(session_id)?;
    state.store.append_message(
        session_id,
        Some(turn_id),
        "user",
        &prompt_input,
        None,
        &[],
        &media,
        None,
    )?;

    let (profile, routes) = state.store.profile_llm_settings(&cfg.profile_id)?;
    let mut routes = routes.into_iter();
    let llm_route = routes.next();
    let can_use_privileged = state.config.solo_mode || owner_is_admin;
    let allow_private = crate::mcp::allow_private_urls(state.config.solo_mode);
    let raw_mcp_connectors: Vec<_> = state
        .store
        .list_mcp_connectors(&cfg.profile_id)
        .unwrap_or_default()
        .into_iter()
        .filter(|c| {
            c.enabled
                && match &c.transport {
                    McpTransport::Stdio { .. } => can_use_privileged,
                    McpTransport::Http { url, .. } => {
                        octos_harness::net_guard::validate_http_url_static(url, allow_private)
                            .is_ok()
                    }
                }
        })
        .collect();
    let mcp_connectors = state
        .mcp_oauth
        .resolve_connectors_with_oauth(&state.store, raw_mcp_connectors, allow_private)
        .await;

    let approval_scopes = state
        .store
        .list_approval_scopes(session_id)
        .unwrap_or_default()
        .into_iter()
        .map(|s| s.scope)
        .collect();
    let (ev_tx, mut ev_rx) = mpsc::channel::<TurnEvent>(128);
    let req = TurnRequest {
        session_id: session_id.to_string(),
        turn_id: turn_id.to_string(),
        workspace_root: workspace_root.to_string(),
        input: prompt_input,
        media,
        actor_user_id: Some(cfg.owner_user_id.clone()),
        actor_is_admin: owner_is_admin,
        history,
        permission_profile: cfg.permission_profile,
        approval_scopes,
        allow_saved_approval_scopes: true,
        allow_user_questions: false,
        allow_web_tools: true,
        allow_goal_tools: true,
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
    let mut attached: Vec<(String, String, Option<String>)> = Vec::new();
    let mut final_text: Option<String> = None;
    let mut final_err: Option<String> = None;
    let mut waiting_approval: Option<(String, tokio::time::Instant)> = None;
    let im_approval_timeout_secs: u64 = std::env::var("OCTOS_IM_APPROVAL_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&v| v >= 15)
        .unwrap_or(crate::approval::DEFAULT_IM_APPROVAL_TTL_SECS as u64);

    loop {
        let ev = tokio::select! {
            ev = ev_rx.recv() => ev,
            _ = slot_handle.cancelled(), if !forwarded_cancel => {
                forwarded_cancel = true;
                backend_handle.cancel();
                continue;
            }
            _ = async {
                match waiting_approval {
                    Some((_, deadline)) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                if let Some((req_id, _)) = waiting_approval.take() {
                    let _ = crate::approval::resolve_approval(
                        state,
                        session_id,
                        &req_id,
                        ApprovalDecision::Deny,
                        None,
                        "timeout",
                        true,
                    )
                    .await;
                }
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
                discard_draft_tail(&mut acc, text_bytes);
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
            TurnEvent::FileAttached {
                handle,
                filename,
                mime_type,
            } => {
                attached.push((handle.clone(), filename.clone(), mime_type.clone()));
                state.hub.emit_session_event(
                    session_id,
                    Some(turn_id),
                    events::FILE_ATTACHED,
                    json!({ "handle": handle, "filename": filename, "mime_type": mime_type }),
                );
            }
            TurnEvent::ApprovalRequested(req) => {
                let req_id = req.request_id.clone();
                crate::approval::dispatch_im_approval(
                    state,
                    &req,
                    None,
                    None,
                    &cfg.owner_user_id,
                    Some((&cfg.id, &msg.chat_id)),
                    im_approval_timeout_secs as i64,
                )
                .await;
                waiting_approval = Some((
                    req_id,
                    tokio::time::Instant::now() + Duration::from_secs(im_approval_timeout_secs),
                ));
            }
            TurnEvent::ApprovalDecided { request_id, .. }
            | TurnEvent::ApprovalCancelled { request_id, .. } => {
                if waiting_approval
                    .as_ref()
                    .is_some_and(|(id, _)| id == &request_id)
                {
                    waiting_approval = None;
                }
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
    Ok((final_text.unwrap_or(acc), attached))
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

pub(crate) fn is_safe_path_segment(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

pub(crate) fn is_safe_telegram_token(s: &str) -> bool {
    !s.is_empty()
        && !s
            .bytes()
            .any(|b| b.is_ascii_whitespace() || matches!(b, b'/' | b'\\' | b'?' | b'#'))
}

pub(crate) async fn build_safe_im_client(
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

pub(crate) async fn read_json_bounded(resp: reqwest::Response) -> Result<Value> {
    let bytes = crate::mcp::read_bounded_response_bytes(resp, MAX_IM_HTTP_RESPONSE_BYTES).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

/// Proactively deliver a message (and optional files) to a configured IM channel and chat.
/// Used by Goals auto-delivery and the UI direct outbound test endpoint.
pub async fn deliver_proactive_message(
    state: &AppState,
    channel_id: &str,
    chat_id: Option<&str>,
    text: &str,
    files: &[OutboundFile],
) -> Result<String> {
    let Some(cfg) = state.im.store.get(channel_id) else {
        bail!("IM channel not found: {channel_id}");
    };
    if !cfg.enabled {
        bail!("IM channel `{}` is disabled", cfg.name);
    }
    let (_, _, denied_reason) = check_channel_owner_access(state, &cfg)?;
    if let Some(reason) = denied_reason {
        state.im.store.record_error(&cfg.id, reason.to_string());
        bail!("{reason}");
    }
    let resolved_chat = chat_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| cfg.recent_chats.first().map(|c| c.chat_id.clone()))
        .ok_or_else(|| {
            eyre!(
                "no target chat_id provided and channel `{}` has no recent chats yet (send one message to the bot first)",
                cfg.name
            )
        })?;
    let ctx_token = state.im.store.latest_context_token(&cfg.id, &resolved_chat);
    let synthetic = InboundImMessage {
        event_id: format!("proactive_{}", Uuid::now_v7().simple()),
        chat_id: resolved_chat.clone(),
        chat_title: None,
        sender_id: resolved_chat.clone(),
        sender_name: None,
        text: String::new(),
        is_group: false,
        mentioned_bot: true,
        reply_to_message_id: None,
        thread_ts: None,
        context_token: ctx_token,
        pending_media: Vec::new(),
    };
    let allow_private = crate::mcp::allow_private_urls(state.config.solo_mode);
    send_platform_reply(state, &cfg, &synthetic, text, files, allow_private).await?;
    state.im.store.record_replied(&cfg.id);
    Ok(resolved_chat)
}

pub(crate) fn url_with_query(base: &str, params: &[(&str, &str)]) -> Result<String> {
    let parsed = url::Url::parse_with_params(base, params)
        .map_err(|err| eyre!("invalid URL '{base}': {err}"))?;
    Ok(parsed.into())
}

pub(crate) fn chunk_text(text: &str, max_chars: usize) -> Vec<String> {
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

/// Deliver an assistant reply (and optional deliverable files) back to the IM platform.
pub async fn send_platform_reply(
    state: &AppState,
    cfg: &ImChannelConfig,
    inbound: &InboundImMessage,
    reply: &str,
    files: &[OutboundFile],
    allow_private: bool,
) -> Result<()> {
    match cfg.provider {
        ImProvider::Feishu => {
            send_feishu_reply(
                cfg,
                &inbound.chat_id,
                inbound.reply_to_message_id.as_deref(),
                reply,
                files,
                allow_private,
            )
            .await
        }
        ImProvider::Slack => send_slack_reply(cfg, inbound, reply, allow_private).await,
        ImProvider::Telegram => {
            send_telegram_reply(
                cfg,
                &inbound.chat_id,
                inbound.reply_to_message_id.as_deref(),
                reply,
                files,
                allow_private,
            )
            .await
        }
        ImProvider::Wecom => send_wecom_reply(cfg, inbound, reply, allow_private).await,
        ImProvider::Wechat => {
            let ctx = inbound.context_token.clone().or_else(|| {
                state
                    .im
                    .store
                    .latest_context_token(&cfg.id, &inbound.chat_id)
            });
            send_wechat_reply(
                cfg,
                &inbound.chat_id,
                ctx.as_deref(),
                reply,
                files,
                allow_private,
            )
            .await
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::im::store::ImCredentials;

    #[tokio::test]
    async fn session_lock_serializes_same_session_and_resolves_origin() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let bridge = ImBridge::new(store);

        let ch = bridge
            .store
            .insert(ImChannelConfig {
                id: "im_tg_test".into(),
                owner_user_id: "local".into(),
                profile_id: "local".into(),
                provider: ImProvider::Telegram,
                name: "TG".into(),
                enabled: true,
                workspace_root: dir.path().to_string_lossy().to_string(),
                permission_profile: PermissionProfile::Sandbox,
                require_mention_in_groups: true,
                polling_enabled: true,
                allowed_senders: vec![],
                credentials: ImCredentials::default(),
                recent_chats: vec![],
                generation: 1,
                webhook_secret_path: "sec".into(),
                created_at: 0,
                updated_at: 0,
            })
            .unwrap();
        bridge.store.record_recent_chat(
            &ch.id,
            "8516089817",
            None,
            Some("8516089817"),
            Some("Yue"),
            None,
        );

        let sid = im_session_id(&ch, "8516089817");
        // Resolves even before in-memory origin is recorded (restart recovery path).
        assert_eq!(
            bridge.resolve_session_origin(&sid),
            Some((ch.id.clone(), "8516089817".to_string()))
        );

        let lock_a = bridge.session_lock(&sid);
        let lock_b = bridge.session_lock(&sid);
        assert!(Arc::ptr_eq(&lock_a, &lock_b));
        let lock_other = bridge.session_lock("im-telegram-other-999");
        assert!(!Arc::ptr_eq(&lock_a, &lock_other));
    }
}

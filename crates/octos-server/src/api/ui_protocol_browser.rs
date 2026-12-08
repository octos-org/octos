//! Connection-owned watches and human handoff (`UPCR-2026-R7BCE8E32`, `UPCR-2026-R4F92D6A1`).
use super::*;
use octos_agent::tools::browser::{
    handoff::ControlMode,
    managed::{BrowserBinding, BrowserUpdate, SessionBrowser},
    view::{BrowserViewConfig, BrowserViewLimits},
};
use octos_ui_protocol::ui_protocol::rpc_error_codes;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

#[path = "ui_protocol_browser_effects.rs"]
pub(crate) mod effects;
#[path = "ui_protocol_browser_handoff.rs"]
pub(super) mod handoff;

static NEXT_CONN_ID: AtomicU64 = AtomicU64::new(1);

pub(super) const FEATURE: &str = "session.browser_view.v1";
pub(super) const HANDOFF_FEATURE: &str = handoff::FEATURE;
pub(super) const EFFECTS_FEATURE: &str = effects::FEATURE;
pub(super) const AGENT_INPUT_FEATURE: &str = "session.browser_agent_input.v1";
pub(super) const METHODS: &[&str] = &[
    "session/browser/read",
    "session/browser/watch",
    "session/browser/unwatch",
];
const EVENTS: &[&str] = &[
    "session/browser/updated",
    "session/browser/frame",
    "session/browser/watch_ended",
];

pub(super) fn is_method(method: &str) -> bool {
    METHODS.contains(&method)
        || handoff::METHODS.contains(&method)
        || effects::METHODS.contains(&method)
}

pub(super) fn advertise_feature_methods(
    caps: &mut UiProtocolCapabilities,
    feature: &str,
    methods: &[&str],
) {
    if !caps.supported_features.iter().any(|f| f == feature) {
        caps.supported_features.push(feature.into());
    }
    for m in methods {
        if !caps.supported_methods.iter().any(|x| x == m) {
            caps.supported_methods.push((*m).to_owned());
        }
    }
}

pub(super) fn conflict(kind: &str, msg: &str) -> RpcError {
    RpcError::new(rpc_error_codes::RESOURCE_CONFLICT, msg).with_data(json!({ "kind": kind }))
}

pub(super) fn require_browser(target: &Target) -> Result<Arc<SessionBrowser>, RpcError> {
    target.browser.clone().map_err(|reason| {
        if reason == "not_permitted" {
            denied()
        } else {
            conflict(reason, "Session browser unavailable")
        }
    })
}

pub(super) fn advertise(caps: &mut UiProtocolCapabilities) {
    caps.supported_features.push(FEATURE.into());
    caps.supported_methods
        .extend(METHODS.iter().map(|s| s.to_string()));
    caps.supported_notifications
        .extend(EVENTS.iter().map(|s| s.to_string()));
}

pub(super) fn advertise_handoff(caps: &mut UiProtocolCapabilities) {
    handoff::advertise(caps);
}

pub(super) fn advertise_effects(caps: &mut UiProtocolCapabilities) {
    effects::advertise(caps);
}

pub(super) fn advertise_agent_input(caps: &mut UiProtocolCapabilities) {
    caps.supported_features.push(AGENT_INPUT_FEATURE.into());
}

#[derive(Clone)]
pub(super) struct PendingFrame {
    valid: CancellationToken,
    deadline: std::time::Instant,
    browser: std::sync::Weak<SessionBrowser>,
    conn_id: u64,
    generation: (Option<u64>, Option<u64>),
    body: WsMessage,
}

fn frames_hidden_for(update: &BrowserUpdate, conn_id: u64) -> bool {
    (update.control.private && update.control.controller_conn != Some(conn_id))
        || (update.control.mode == ControlMode::Paused
            && update.control.resume_requires_origin_confirm)
}

impl PendingFrame {
    pub(super) fn into_message(self) -> Option<WsMessage> {
        let current = self.browser.upgrade()?.state();
        (!self.valid.is_cancelled()
            && self.deadline > std::time::Instant::now()
            && !frames_hidden_for(&current, self.conn_id)
            && self.generation == (current.browser_generation, current.page_generation)
            && current.frame.is_some())
        .then_some(self.body)
    }
}

struct Watch {
    id: String,
    reference: String,
    valid: CancellationToken,
    start: Option<tokio::sync::oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.valid.cancel();
        self.task.abort();
    }
}

pub(super) struct BrowserConnection {
    conn_id: u64,
    credential: Option<super::super::router::BrowserCredential>,
    profile: Option<String>,
    frames: watch::Sender<Option<PendingFrame>>,
    active: Option<Watch>,
    held_leases: Vec<std::sync::Weak<SessionBrowser>>,
}

impl Drop for BrowserConnection {
    fn drop(&mut self) {
        let conn_id = self.conn_id;
        let held = std::mem::take(&mut self.held_leases);
        for weak in held {
            if let Some(browser) = weak.upgrade() {
                tokio::spawn(async move {
                    browser.release_connection(conn_id).await;
                });
            }
        }
    }
}

pub(super) struct Target {
    binding: BrowserBinding,
    pub(super) identity: AuthIdentity,
    pub(super) team_can_write: bool,
    pub(super) browser: Result<Arc<SessionBrowser>, &'static str>,
    pub(super) config: Option<BrowserViewConfig>,
    pub(super) limits: BrowserViewLimits,
}

#[derive(Clone, Copy)]
pub(super) struct WireFlags {
    pub(super) handoff: bool,
    pub(super) can_control: bool,
    pub(super) effects: bool,
    pub(super) agent_input: bool,
}

pub(super) fn denied() -> RpcError {
    RpcError::permission_denied("Live browser access denied")
        .with_data(json!({"kind": "browser_view_denied"}))
}

fn unknown() -> RpcError {
    RpcError::new(
        rpc_error_codes::UNKNOWN_SESSION,
        "Unknown session reference",
    )
}

impl BrowserConnection {
    pub(super) fn new(
        credential: Option<super::super::router::BrowserCredential>,
        profile: Option<String>,
        frames: watch::Sender<Option<PendingFrame>>,
    ) -> Self {
        Self {
            conn_id: NEXT_CONN_ID.fetch_add(1, Ordering::Relaxed),
            credential,
            profile,
            frames,
            active: None,
            held_leases: Vec::new(),
        }
    }

    pub(super) fn credential(&self) -> Option<&super::super::router::BrowserCredential> {
        self.credential.as_ref()
    }

    pub(super) fn end(&mut self, ws: &WsConnection, reason: &str) {
        if let Some(old) = self.active.take()
            && !old.valid.is_cancelled()
        {
            old.valid.cancel();
            notify(
                ws,
                "session/browser/watch_ended",
                json!({"watch_id":old.id,"session_ref":old.reference,"reason":reason}),
            );
        }
        self.frames.send_replace(None);
    }

    pub(super) async fn request(
        &mut self,
        ws: &WsConnection,
        state: &Arc<AppState>,
        request: &RpcRequest<Value>,
        enabled: bool,
        handoff_enabled: bool,
        effects_enabled: bool,
        agent_input_enabled: bool,
    ) {
        let result = self
            .handle(
                ws,
                state,
                request,
                enabled,
                handoff_enabled,
                effects_enabled,
                agent_input_enabled,
            )
            .await;
        match result {
            Ok(result) => {
                if send_rpc_result(ws, request.id.clone(), result).is_ok() {
                    if let Some(start) = self.active.as_mut().and_then(|watch| watch.start.take()) {
                        let _ = start.send(());
                    }
                } else {
                    self.active.take();
                }
            }
            Err(err) => {
                let _ = send_rpc_error(ws, Some(request.id.clone()), err);
            }
        }
    }

    async fn handle(
        &mut self,
        ws: &WsConnection,
        state: &Arc<AppState>,
        request: &RpcRequest<Value>,
        enabled: bool,
        handoff_enabled: bool,
        effects_enabled: bool,
        agent_input_enabled: bool,
    ) -> Result<Value, RpcError> {
        let is_handoff_rpc = handoff::METHODS.contains(&request.method.as_str());
        let is_effects_rpc = effects::METHODS.contains(&request.method.as_str());
        let allowed = if is_effects_rpc {
            enabled && handoff_enabled && effects_enabled
        } else if is_handoff_rpc {
            enabled && handoff_enabled
        } else {
            enabled
        };
        let credential = self
            .credential
            .as_ref()
            .filter(|_| allowed)
            .ok_or_else(|| RpcError::method_not_supported(&request.method))?
            .clone();
        let string = |key: &str| {
            request
                .params
                .get(key)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| RpcError::invalid_params(format!("Missing {key}")))
        };
        if request.method == "session/browser/unwatch" {
            let id = string("watch_id")?;
            let ended = self
                .active
                .as_ref()
                .is_some_and(|watch| watch.id == id && !watch.valid.is_cancelled());
            if ended {
                self.active.take();
                self.frames.send_replace(None);
            }
            return Ok(json!({"watch_id":id,"ended":ended}));
        }
        let reference = string("session_ref")?;
        let action = crate::api::team_revocation::team_browser_action(request.method.as_str());
        let target = resolve(
            state,
            &credential,
            self.profile.as_deref(),
            reference,
            action,
        )
        .await?;
        if is_effects_rpc {
            return effects::dispatch_check(reference, target, self.conn_id, agent_input_enabled)
                .await;
        }
        if is_handoff_rpc {
            return handoff::dispatch(
                request.method.as_str(),
                &request.params,
                reference,
                target,
                self.conn_id,
                effects_enabled,
                agent_input_enabled,
                &mut self.held_leases,
            )
            .await;
        }
        let conn_id = self.conn_id;
        let status = target.status(
            reference,
            WireFlags {
                handoff: handoff_enabled,
                can_control: target.team_can_write,
                effects: effects_enabled,
                agent_input: agent_input_enabled,
            },
            conn_id,
        );
        if request.method == "session/browser/read" {
            return Ok(status);
        }
        // Release our slot on the previous session before reserving its replacement.
        self.end(ws, "replaced");
        let browser = target.browser.map_err(|reason| {
            RpcError::new(
                rpc_error_codes::RESOURCE_CONFLICT,
                "Session browser unavailable",
            )
            .with_data(json!({"kind":reason}))
        })?;
        let (slot, mut updates) = browser.watch().ok_or_else(|| {
            if browser.state().reason == Some("session_deleted") {
                return unknown();
            }
            RpcError::new(
                rpc_error_codes::RESOURCE_CONFLICT,
                "Session browser viewer limit",
            )
            .with_data(json!({"kind":"browser_viewer_limit"}))
        })?;
        let id = uuid::Uuid::now_v7().to_string();
        let reference = reference.to_owned();
        let valid = CancellationToken::new();
        let stream_id = id.clone();
        let stream_ref = reference.clone();
        let lifetime = valid.clone();
        let frames = self.frames.clone();
        let profile = self.profile.clone();
        let state = state.clone();
        let ws = ws.clone();
        // The result must be queued before the first notification.
        let result = json!({"watch_id":id, "state":status});
        let binding = target.binding;
        let forget_epoch = browser.forgotten_epoch();
        let mut sent = {
            let current = updates.borrow_and_update();
            current
                .frame
                .as_ref()
                .map(|frame| (current.browser_generation, frame.sequence))
        };
        let (start, ready) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            if ready.await.is_err() {
                return;
            }
            let _slot = slot;
            let mut last_status = status;
            let mut retry = tokio::time::interval(std::time::Duration::from_secs(2));
            retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let reason = loop {
                tokio::select! {
                    _ = lifetime.cancelled() => return,
                    _ = retry.tick() => {},
                    changed = updates.changed() => if changed.is_err() { break "session_deleted" },
                }
                if browser.forgotten_epoch() != forget_epoch {
                    break "forgotten";
                }
                if updates.borrow().reason == Some("session_deleted") {
                    break "session_deleted";
                }
                let authorized = match resolve(
                    &state,
                    &credential,
                    profile.as_deref(),
                    &stream_ref,
                    crate::api::team_auth::TeamAction::Read,
                )
                .await
                {
                    Ok(target) if target.binding == binding => target,
                    Ok(_) => {
                        browser.release_connection(conn_id).await;
                        break "access_revoked";
                    }
                    Err(err) if err.code == rpc_error_codes::UNKNOWN_SESSION => {
                        break "session_deleted";
                    }
                    Err(_) => {
                        browser.release_connection(conn_id).await;
                        break "access_revoked";
                    }
                };
                if lifetime.is_cancelled() {
                    return;
                }
                match &authorized.browser {
                    Ok(current) if Arc::ptr_eq(current, &browser) => {}
                    Err("disabled") => break "disabled",
                    _ => {
                        browser.release_connection(conn_id).await;
                        break "access_revoked";
                    }
                }
                if !authorized.team_can_write {
                    browser.release_connection(conn_id).await;
                }
                let update = updates.borrow_and_update().clone();
                let status = wire_state(
                    &stream_ref,
                    &update,
                    &authorized.limits,
                    Some(&browser),
                    authorized.config.as_ref(),
                    WireFlags {
                        handoff: handoff_enabled,
                        can_control: authorized.team_can_write,
                        effects: effects_enabled,
                        agent_input: agent_input_enabled,
                    },
                    conn_id,
                );
                if status != last_status {
                    frames.send_replace(None);
                    notify(
                        &ws,
                        "session/browser/updated",
                        json!({"watch_id":stream_id,"state":status}),
                    );
                    last_status = status;
                }
                if frames_hidden_for(&update, conn_id) {
                    frames.send_replace(None);
                    continue;
                }
                if let Some(frame) = update.frame
                    && sent != Some((update.browser_generation, frame.sequence))
                {
                    sent = Some((update.browser_generation, frame.sequence));
                    let body = notification(
                        "session/browser/frame",
                        json!({
                            "watch_id":stream_id,"session_ref":stream_ref,"browser_generation":update.browser_generation,
                            "page_generation":update.page_generation,"sequence":frame.sequence,"captured_at":frame.captured_at,
                            "viewport":frame.viewport,"origin":update.origin,"mime":"image/jpeg","data_base64":frame.data
                        }),
                    );
                    frames.send_replace(Some(PendingFrame {
                        valid: lifetime.clone(),
                        browser: Arc::downgrade(&browser),
                        conn_id,
                        generation: (update.browser_generation, update.page_generation),
                        deadline: std::time::Instant::now() + std::time::Duration::from_secs(2),
                        body,
                    }));
                }
            };
            lifetime.cancel();
            frames.send_replace(None);
            notify(
                &ws,
                "session/browser/watch_ended",
                json!({"watch_id":stream_id,"session_ref":stream_ref,"reason":reason}),
            );
        });
        self.active = Some(Watch {
            id,
            reference,
            valid,
            start: Some(start),
            task,
        });
        Ok(result)
    }
}

fn notification(method: &str, params: Value) -> WsMessage {
    WsMessage::Text(
        json!({"jsonrpc":"2.0","method":method,"params":params})
            .to_string()
            .into(),
    )
}

fn notify(ws: &WsConnection, method: &str, params: Value) {
    let _ = ws.send_lifecycle(notification(method, params));
}

fn wire_agent_action(update: &BrowserUpdate, cfg: Option<&BrowserViewConfig>) -> Value {
    let available = cfg.is_some_and(|c| c.agent_input_enabled);
    let max_steps = cfg.map_or(0, |c| c.max_agent_actions_per_turn);
    if !available || update.control.private {
        return json!({
            "available": available,
            "sequence": 0,
            "status": "idle",
            "steps_used": 0,
            "max_steps": max_steps,
        });
    }
    let a = &update.agent_action;
    json!({
        "available": true,
        "sequence": a.sequence,
        "kind": a.kind,
        "x": a.x,
        "y": a.y,
        "label": a.label,
        "status": if a.status.is_empty() { "idle" } else { a.status.as_str() },
        "detail": a.detail,
        "at": a.at,
        "steps_used": a.steps_used,
        "max_steps": if a.max_steps > 0 { a.max_steps } else { max_steps },
    })
}

pub(super) fn wire_state(
    reference: &str,
    update: &BrowserUpdate,
    limits: &BrowserViewLimits,
    browser: Option<&SessionBrowser>,
    cfg: Option<&BrowserViewConfig>,
    flags: WireFlags,
    conn_id: u64,
) -> Value {
    let state = if update.reason.is_some() {
        "unavailable"
    } else if update.browser_generation.is_some() {
        "running"
    } else {
        "idle"
    };
    let mut obj = json!({"session_ref":reference,"state":state,"reason":update.reason,"browser_generation":update.browser_generation,
        "page_generation":update.page_generation,"origin":update.origin,"viewport":update.viewport,"updated_at":update.updated_at,"limits":limits});
    if let Some(map) = obj.as_object_mut() {
        if flags.handoff {
            map.insert(
                "control".into(),
                handoff::wire_control(browser, update, cfg, conn_id, flags.can_control),
            );
        }
        if flags.effects {
            map.insert(
                "effect".into(),
                effects::wire_effect(browser, update, cfg, flags.can_control),
            );
        }
        if flags.agent_input {
            map.insert("agent_action".into(), wire_agent_action(update, cfg));
        }
    }
    obj
}

impl Target {
    fn status(&self, reference: &str, flags: WireFlags, conn_id: u64) -> Value {
        let update = self
            .browser
            .as_ref()
            .map(|browser| browser.state())
            .unwrap_or_else(|reason| BrowserUpdate {
                reason: Some(*reason),
                updated_at: chrono::Utc::now(),
                ..Default::default()
            });
        wire_state(
            reference,
            &update,
            &self.limits,
            self.browser.as_ref().ok().map(Arc::as_ref),
            self.config.as_ref(),
            flags,
            conn_id,
        )
    }
}

fn owner_scope_for<'a>(
    state: &AppState,
    identity: &'a AuthIdentity,
    profile_scope: Option<&'a str>,
) -> Option<Option<&'a str>> {
    match identity {
        AuthIdentity::Admin if state.solo_login_enabled => Some(profile_scope),
        AuthIdentity::Admin => Some(Some(profile_scope.unwrap_or(MAIN_PROFILE_ID))),
        AuthIdentity::User {
            id,
            account_created_at: Some(_),
            ..
        } if profile_scope.is_none_or(|p| p == id) => Some(Some(id.as_str())),
        _ => None,
    }
}

fn is_browser_eligible_session(
    profile: &crate::runtime::ProfileRuntime,
    profile_id: &str,
    key: &SessionKey,
) -> bool {
    !key.profile_id().is_some_and(|id| id != profile_id)
        && key.channel() == "api"
        && key.topic().is_none()
        && !crate::peers::app_binding::resolve_session_app_binding(
            &profile.data_dir.join("peers"),
            key,
        )
        .is_bound_or_refused()
}

fn is_allowed_canonical_workspace(state: &AppState, path: &std::path::Path) -> bool {
    dunce::canonicalize(path).ok().as_deref() == Some(path)
        && super::super::workspace_registry::workspace_allowed(state, path)
}

async fn resolve(
    state: &Arc<AppState>,
    credential: &super::super::router::BrowserCredential,
    profile_scope: Option<&str>,
    reference: &str,
    action: crate::api::team_auth::TeamAction,
) -> Result<Target, RpcError> {
    let identity = super::super::router::resolve_identity_public(state, &credential.0)
        .await
        .ok_or_else(denied)?;
    let owner = owner_scope_for(state, &identity, profile_scope).ok_or_else(denied)?;
    let record = super::super::workspace_registry::resolve_session_ref(state, owner, reference)
        .map_err(|_| unknown())?;
    if owner.is_some_and(|id| id != record.profile_id) {
        return Err(denied());
    }
    let key = SessionKey(record.session_id.clone());
    let profile =
        resolve_session_profile_runtime(state, Some(&record.profile_id)).ok_or_else(unknown)?;
    if !is_browser_eligible_session(&profile, &record.profile_id, &key) {
        return Err(denied());
    }
    let (workspace, hint) = match (record.storage_kind.as_str(), record.workspace) {
        ("cwd", Some(workspace))
            if !workspace.archived
                && workspace.available
                && workspace.profile_ids.contains(&record.profile_id) =>
        {
            let path = std::path::PathBuf::from(workspace.canonical_path);
            if !is_allowed_canonical_workspace(state, &path) {
                return Err(denied());
            }
            (path.clone(), Some(path))
        }
        ("profile_global", None) => {
            let chat = crate::runtime::chat_workspace::lookup(&profile.data_dir, &key)
                .map_err(|_| denied())?;
            let path = match chat {
                Some(chat) if chat.profile_id == record.profile_id => chat.root,
                None => profile
                    .data_dir
                    .join("users")
                    .join(octos_bus::session::encode_path_component(key.base_key()))
                    .join("workspace"),
                _ => return Err(denied()),
            };
            (path, None)
        }
        _ => return Err(denied()),
    };
    let binding = BrowserBinding {
        profile: record.profile_id,
        session: record.session_id,
        workspace,
        store: state
            .session_cache
            .sessions_root_for_hint(&profile, hint.as_deref()),
    };
    if octos_bus::SessionManager::session_was_deleted_in_data_dir(&binding.store, &key)
        .map_err(|_| denied())?
    {
        return Err(unknown());
    }
    let grant =
        crate::api::team_scope::authorize_path(state, Some(&identity), &binding.workspace, action)?;
    let team_can_write = grant.is_none_or(|g| g.seat.can_write());
    let pool = state.session_cache.browser_views.as_ref();
    let config = pool.map(|p| p.config().clone());
    let limits = pool.map(|p| p.config().limits.clone()).unwrap_or_default();
    let browser = if let Some(pool) = pool {
        let runtime = state
            .session_cache
            .get_cached_with_hint(&profile, key.clone(), hint)
            .await;
        let permitted = match &runtime {
            Some(runtime) => {
                runtime.workspace_root == binding.workspace
                    && runtime.sessions_root == binding.store
                    && runtime.tools.get_tool("browser").is_some()
            }
            None => profile.tool_specs.get_tool("browser").is_some(),
        };
        if !permitted {
            Err("not_permitted")
        } else if !SessionBrowser::executable_available() {
            Err("executable_missing")
        } else {
            let b = pool.for_store(binding.clone());
            if !b.bind_owner(&handoff::owner_subject(&identity)) {
                return Err(denied());
            }
            Ok(b)
        }
    } else {
        Err("disabled")
    };
    Ok(Target {
        binding,
        identity,
        team_can_write,
        browser,
        config,
        limits,
    })
}

pub(super) async fn bind_session_owner(
    state: &Arc<AppState>,
    credential: Option<&super::super::router::BrowserCredential>,
    profile_scope: Option<&str>,
    fallback_profile: &str,
    session_id: &str,
    session_ref: Option<&str>,
) {
    let Some(credential) = credential else {
        return;
    };
    if let Some(reference) = session_ref {
        let _ = resolve(
            state,
            credential,
            profile_scope,
            reference,
            crate::api::team_auth::TeamAction::Read,
        )
        .await;
        return;
    }
    let Some(identity) = super::super::router::resolve_identity_public(state, &credential.0).await
    else {
        return;
    };
    let Some(owner_scope) = owner_scope_for(state, &identity, profile_scope) else {
        return;
    };
    if session_id.is_empty() || owner_scope.is_some_and(|id| id != fallback_profile) {
        return;
    }
    let key = SessionKey(session_id.to_owned());
    let Some(profile) = resolve_session_profile_runtime(state, Some(fallback_profile)) else {
        return;
    };
    if !is_browser_eligible_session(&profile, fallback_profile, &key) {
        return;
    }
    let hint = state
        .server_runtime()
        .session_workspaces
        .runtime_hint(fallback_profile, &key);
    if let Some(ref path) = hint {
        if !is_allowed_canonical_workspace(state, path)
            || crate::api::team_scope::authorize_path(
                state,
                Some(&identity),
                path,
                crate::api::team_auth::TeamAction::Read,
            )
            .is_err()
        {
            return;
        }
    }
    let store = state
        .session_cache
        .sessions_root_for_hint(&profile, hint.as_deref());
    if octos_bus::SessionManager::session_was_deleted_in_data_dir(&store, &key).unwrap_or(true) {
        return;
    }
    if let Some(runtime) = state
        .session_cache
        .get_cached_with_hint(&profile, key, hint)
        .await
        && let Some(browser) = &runtime.browser
    {
        browser.bind_owner(&handoff::owner_subject(&identity));
    }
}

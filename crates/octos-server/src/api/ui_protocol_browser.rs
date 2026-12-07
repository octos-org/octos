//! Connection-owned, read-only watches (UPCR-2026-R7BCE8E32).
use super::*;
use octos_agent::tools::browser::{
    managed::{BrowserBinding, BrowserUpdate, SessionBrowser},
    view::BrowserViewLimits,
};
use octos_ui_protocol::ui_protocol::rpc_error_codes;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

pub(super) const FEATURE: &str = "session.browser_view.v1";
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

pub(super) fn advertise(caps: &mut UiProtocolCapabilities) {
    caps.supported_features.push(FEATURE.into());
    caps.supported_methods
        .extend(METHODS.iter().map(|s| s.to_string()));
    caps.supported_notifications
        .extend(EVENTS.iter().map(|s| s.to_string()));
}

#[derive(Clone)]
pub(super) struct PendingFrame {
    valid: CancellationToken,
    deadline: std::time::Instant,
    browser: std::sync::Weak<SessionBrowser>,
    generation: (Option<u64>, Option<u64>),
    body: WsMessage,
}

impl PendingFrame {
    pub(super) fn into_message(self) -> Option<WsMessage> {
        let current = self.browser.upgrade()?.state();
        (!self.valid.is_cancelled()
            && self.deadline > std::time::Instant::now()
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
    credential: Option<super::super::router::BrowserCredential>,
    profile: Option<String>,
    frames: watch::Sender<Option<PendingFrame>>,
    active: Option<Watch>,
}

struct Target {
    binding: BrowserBinding,
    browser: Result<Arc<SessionBrowser>, &'static str>,
    limits: BrowserViewLimits,
}

fn denied() -> RpcError {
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
            credential,
            profile,
            frames,
            active: None,
        }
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
    ) {
        let result = self.handle(ws, state, request, enabled).await;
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
    ) -> Result<Value, RpcError> {
        let credential = self
            .credential
            .as_ref()
            .filter(|_| enabled)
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
        let target = resolve(state, &credential, self.profile.as_deref(), reference).await?;
        let status = target.status(reference);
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
                if updates.borrow().reason == Some("session_deleted") {
                    break "session_deleted";
                }
                let authorized =
                    match resolve(&state, &credential, profile.as_deref(), &stream_ref).await {
                        Ok(target) if target.binding == binding => target,
                        Ok(_) => break "access_revoked",
                        Err(err) if err.code == rpc_error_codes::UNKNOWN_SESSION => {
                            break "session_deleted";
                        }
                        Err(_) => break "access_revoked",
                    };
                if lifetime.is_cancelled() {
                    return;
                }
                match authorized.browser {
                    Ok(current) if Arc::ptr_eq(&current, &browser) => {}
                    Err("disabled") => break "disabled",
                    _ => break "access_revoked",
                }
                let update = updates.borrow_and_update().clone();
                let status = wire_state(&stream_ref, &update, &authorized.limits);
                if status != last_status {
                    frames.send_replace(None);
                    notify(
                        &ws,
                        "session/browser/updated",
                        json!({"watch_id":stream_id,"state":status}),
                    );
                    last_status = status;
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

fn wire_state(reference: &str, update: &BrowserUpdate, limits: &BrowserViewLimits) -> Value {
    let state = if update.reason.is_some() {
        "unavailable"
    } else if update.browser_generation.is_some() {
        "running"
    } else {
        "idle"
    };
    json!({"session_ref":reference,"state":state,"reason":update.reason,"browser_generation":update.browser_generation,
        "page_generation":update.page_generation,"origin":update.origin,"viewport":update.viewport,"updated_at":update.updated_at,"limits":limits})
}

impl Target {
    fn status(&self, reference: &str) -> Value {
        let update = self
            .browser
            .as_ref()
            .map(|browser| browser.state())
            .unwrap_or_else(|reason| BrowserUpdate {
                reason: Some(*reason),
                updated_at: chrono::Utc::now(),
                ..Default::default()
            });
        wire_state(reference, &update, &self.limits)
    }
}

async fn resolve(
    state: &Arc<AppState>,
    credential: &super::super::router::BrowserCredential,
    profile_scope: Option<&str>,
    reference: &str,
) -> Result<Target, RpcError> {
    let identity = super::super::router::resolve_identity_public(state, &credential.0)
        .await
        .ok_or_else(denied)?;
    let owner = match &identity {
        AuthIdentity::Admin if state.solo_login_enabled => profile_scope,
        AuthIdentity::User {
            id,
            account_created_at: Some(_),
            ..
        } if profile_scope.is_none_or(|profile| profile == id) => Some(id.as_str()),
        _ => return Err(denied()),
    };
    let record = super::super::workspace_registry::resolve_session_ref(state, owner, reference)
        .map_err(|_| unknown())?;
    if owner.is_some_and(|id| id != record.profile_id) {
        return Err(denied());
    }
    if matches!(identity, AuthIdentity::User { .. }) {
        let workspace = record.workspace_id.as_deref().ok_or_else(denied)?;
        let auth = state.auth_manager.as_ref().ok_or_else(denied)?;
        if !auth
            .owns_browser_workspace(&credential.0, &record.profile_id, workspace)
            .await
        {
            return Err(denied());
        }
    }
    let key = SessionKey(record.session_id.clone());
    let profile =
        resolve_session_profile_runtime(state, Some(&record.profile_id)).ok_or_else(unknown)?;
    if key.profile_id().is_some_and(|id| id != record.profile_id)
        || key.channel() != "api"
        || key.topic().is_some()
        || crate::peers::app_binding::resolve_session_app_binding(
            &profile.data_dir.join("peers"),
            &key,
        )
        .is_bound_or_refused()
    {
        return Err(denied());
    }
    let (workspace, hint) = match (record.storage_kind.as_str(), record.workspace) {
        ("cwd", Some(workspace))
            if !workspace.archived
                && workspace.available
                && workspace.profile_ids.contains(&record.profile_id) =>
        {
            let path = std::path::PathBuf::from(workspace.canonical_path);
            if dunce::canonicalize(&path).ok().as_ref() != Some(&path)
                || !super::super::workspace_registry::workspace_allowed(state, &path)
            {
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
    let pool = state.session_cache.browser_views.as_ref();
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
            Ok(pool.for_store(binding.clone()))
        }
    } else {
        Err("disabled")
    };
    Ok(Target {
        binding,
        browser,
        limits,
    })
}

//! User-scoped cron viewer + enable toggle (web parity audit P3 item 7: the
//! book documents scheduled tasks, but the dashboard had no cron surface at
//! all — only the admin-token `GET /api/admin/profiles/{id}/cron` list).
//!
//! Reached over the UI Protocol via the `cron/list` / `cron/toggle` methods
//! (gated by `auxiliary.rest_to_ws.v1`), which wrap these handlers on the WS
//! transport. `cron/list` is byte-budget-bounded (row + serialized-size caps
//! with a `truncated` signal) so it fits one WS frame; the former
//! `/api/my/cron*` REST routes were retired (see `router.rs`).
//!
//! Runtime-ownership constraint that shapes this API: `cron.json` has
//! up to three writers, and a bare file edit races all of them (each
//! holds the store in memory and rewrites the whole file on its own
//! events):
//!
//! 1. **The serve-side `ProfileRuntime`'s own `CronService`** (started
//!    for enabled profiles with an LLM). Its in-memory store can be
//!    ARBITRARILY STALE w.r.t. the file (a gateway child may have run
//!    and written since it loaded), so the toggle routes through
//!    `CronService::toggle_job_reconciling`: reload-from-disk +
//!    toggle + persist under ONE store-lock hold — adopting other
//!    owners' writes instead of erasing them, and propagating
//!    persistence failures (codex #1612 r2).
//! 2. **A spawned gateway child process.** Its `CronService` lives in
//!    another process we cannot call into — the toggle REFUSES with
//!    `409 {reason: "gateway_running"}` (re-checked INSIDE the
//!    mutation lock) and the SPA routes the user through the existing
//!    stop/start controls.
//! 3. **Nobody** — the file is the source of truth and the toggle
//!    applies atomically (unique tmp + rename), mirroring
//!    `enable_job`'s next-run semantics so a later `CronService::start`
//!    (which only recomputes jobs whose next run is `None`) does not
//!    fire a stale deadline.
//!
//! Reads (`GET /api/my/cron`) always come from the FILE: every owner
//! persists synchronously after each mutation, so the file is the one
//! view that is never staler than its most recent writer — unlike the
//! parent service's memory (codex #1612 r2 P1).
//!
//! All serve-side mutations are serialized behind a process-wide lock
//! (concurrent PUTs would otherwise race the read-modify-write and drop
//! one another's changes). Residual race documented on the lock.
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::http::{HeaderMap, StatusCode};
use chrono::Utc;
use octos_bus::{
    CronJob, CronSchedule, CronService, cron_service::CronRunNowError, cron_types::CronWindow,
};
use octos_ui_protocol::ui_protocol::{
    CronCreateMode, CronCreateSchedule, CronDeleteParams, CronRunNowParams, CronRunsParams,
    CronUpdateParams,
};
use serde::{Deserialize, Deserializer};

use super::AppState;
use super::router::AuthIdentity;
use crate::api::auth_handlers::resolve_cron_profile_id;

/// Shared by scoped and admin cron lists, including inactive persisted stores.
pub(super) fn format_next_in(t: i64, now_ms: i64) -> String {
    if chrono::DateTime::from_timestamp_millis(t).is_none() {
        return "invalid timestamp".to_string();
    }
    let secs = t.saturating_sub(now_ms) / 1000;
    if secs < 0 {
        "overdue".to_string()
    } else if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else {
        format!("{}h {}m", secs / 3600, (secs % 3600) / 60)
    }
}

/// Render one job in the same shape the admin list uses, so the SPA
/// can share a row component between the two surfaces.
fn job_json(j: &octos_bus::CronJob, now_ms: i64) -> serde_json::Value {
    let next_in = j.state.next_run_at_ms.map(|t| format_next_in(t, now_ms));
    let last_run = j.state.last_run_at_ms.map(|t| {
        chrono::DateTime::from_timestamp_millis(t)
            .map(|dt| dt.to_rfc3339())
            .unwrap_or_default()
    });
    serde_json::json!({
        "id": j.id,
        "name": j.name,
        "enabled": j.enabled,
        "revision": j.revision.to_string(),
        "starts_at_ms": j.window.starts_at_ms,
        "ends_at_ms": j.window.ends_at_ms,
        "schedule": j.schedule.for_display(),
        "message": crate::api::admin::truncate_str(&j.payload.message, 100),
        "channel": j.payload.channel,
        "last_run": last_run,
        "last_status": j.state.last_status,
        "last_error": j.state.last_error,
        "next_run": j.state.next_run_at_ms,
        "next_in": next_in,
        "timezone": j.timezone,
        "origin": j.origin,
    })
}

fn cron_path_for(data_dir: &Path) -> PathBuf {
    data_dir.join("cron.json")
}

/// Whether the profile's gateway CHILD PROCESS is currently running.
/// That process's `CronService` owns `cron.json` from another address
/// space we cannot coordinate with — the toggle refuses while it runs.
/// `None` process manager (solo serve, tests) means no child exists.
async fn gateway_running(state: &AppState, profile_id: &str) -> bool {
    match state.process_manager.as_ref() {
        Some(pm) => pm.status(profile_id).await.running,
        None => false,
    }
}

/// The serve-process-local `CronService` for this profile, if one is
/// live (enabled top-level profile with an LLM gets one on its
/// `ProfileRuntime`). Mutations MUST route through it when present —
/// it holds the store in memory and its next save would silently
/// overwrite a bare file edit.
pub(super) fn live_cron_service(state: &AppState, profile_id: &str) -> Option<Arc<CronService>> {
    crate::api::ui_protocol_transport::resolve_session_profile_runtime(state, Some(profile_id))
        .and_then(|runtime| runtime.cron_service.clone())
}

/// Serializes every serve-side cron mutation (in-process, across all
/// profiles — toggles are rare enough that one lock is fine).
///
/// Residual race, accepted + documented: a `ProfileRuntime` can
/// bootstrap CONCURRENTLY with a file-path toggle (its `CronService`
/// loads `cron.json` in `new()`), in which case a load that
/// interleaves our read-modify-write can hold the pre-toggle store and
/// persist it later. We shrink the window by re-resolving the live
/// service inside the lock; closing it fully needs a cross-owner
/// lifecycle lock that does not exist today.
static CRON_MUTATION_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Transport-independent application boundary shared by the REST compatibility
/// handlers and the OUP auxiliary methods. It owns authorization and cron
/// business results; callers only map these typed values onto their wire.
pub(crate) struct CronApplicationService {
    state: Arc<AppState>,
}

#[derive(Debug)]
pub(crate) struct CronListApplicationResult {
    pub(crate) jobs: Vec<serde_json::Value>,
    pub(crate) count: usize,
    pub(crate) truncated: bool,
    pub(crate) gateway_running: bool,
    pub(crate) folder_trigger_supported: bool,
    pub(crate) webhook_trigger_supported: bool,
    pub(crate) email_trigger_supported: bool,
}

#[derive(Debug)]
pub(crate) struct CronJobApplicationResult {
    pub(crate) job: serde_json::Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CronApplicationError {
    ProfilesUnavailable,
    Auth(StatusCode),
    ProfileReadFailed,
    ProfileNotFound,
    AuthScopeViolation,
    InvalidFolder,
    FolderUnavailable,
    FolderTooLarge,
    FolderJobLimit,
    InvalidWebhook,
    InvalidMailbox,
    MessageRequired,
    EveryMsMustBePositive,
    InvalidAtMs,
    InvalidEveryMs,
    CronExprRequired,
    InvalidTimezone,
    InvalidCronExpr,
    NotifyUnsupported,
    InvalidPatch,
    InvalidWindow,
    RevisionConflict,
    RunConflict,
    Inactive,
    NotificationUnavailable,
    GatewayRunning,
    CronStoreIo,
    JobNotFound,
}

impl CronApplicationError {
    pub(crate) fn status(self) -> StatusCode {
        match self {
            Self::ProfilesUnavailable => StatusCode::SERVICE_UNAVAILABLE,
            Self::Auth(status) => status,
            Self::ProfileReadFailed | Self::CronStoreIo => StatusCode::INTERNAL_SERVER_ERROR,
            Self::ProfileNotFound | Self::JobNotFound => StatusCode::NOT_FOUND,
            Self::AuthScopeViolation => StatusCode::FORBIDDEN,
            Self::InvalidFolder
            | Self::FolderUnavailable
            | Self::FolderTooLarge
            | Self::FolderJobLimit
            | Self::InvalidWebhook
            | Self::InvalidMailbox
            | Self::MessageRequired
            | Self::EveryMsMustBePositive
            | Self::InvalidAtMs
            | Self::InvalidEveryMs
            | Self::CronExprRequired
            | Self::InvalidTimezone
            | Self::InvalidCronExpr
            | Self::NotifyUnsupported
            | Self::InvalidPatch
            | Self::InvalidWindow => StatusCode::BAD_REQUEST,
            Self::GatewayRunning
            | Self::RevisionConflict
            | Self::RunConflict
            | Self::Inactive
            | Self::NotificationUnavailable => StatusCode::CONFLICT,
        }
    }

    pub(crate) fn reason(self) -> &'static str {
        match self {
            Self::ProfilesUnavailable => "profiles_unavailable",
            Self::Auth(_) => "auth",
            Self::ProfileReadFailed => "profile_read_failed",
            Self::ProfileNotFound => "profile_not_found",
            Self::AuthScopeViolation => "auth_scope_violation",
            Self::InvalidFolder => {
                "folder_invalid: select a relative workspace subdirectory in agent mode"
            }
            Self::FolderUnavailable => {
                "folder_unavailable: open the original session and select an accessible folder"
            }
            Self::FolderTooLarge => "folder_too_large: select a folder with at most 512 entries",
            Self::FolderJobLimit => {
                "folder_job_limit: delete an existing folder task (16 per profile)"
            }
            Self::InvalidWebhook => {
                "webhook_invalid: choose a key alias of up to 48 uppercase letters and digits"
            }
            Self::InvalidMailbox => "mailbox_invalid: choose a server account alias and a folder",
            Self::MessageRequired => "message_required",
            Self::EveryMsMustBePositive => "every_ms_must_be_positive",
            Self::InvalidAtMs => {
                "invalid_at_ms: expected a representable UTC timestamp on or before 2099-12-31"
            }
            Self::InvalidEveryMs => {
                "invalid_every_ms: expected a positive interval with an upcoming run on or before 2099-12-31 and no timestamp overflow"
            }
            Self::CronExprRequired => "cron_expr_required",
            Self::InvalidTimezone => {
                "invalid_timezone: expected an IANA timezone such as Asia/Shanghai"
            }
            Self::InvalidCronExpr => {
                "invalid_cron_expr: expected six fields including seconds, no explicit year, and an upcoming run on or before 2099-12-31; for example 0 0 9 * * *"
            }
            Self::NotifyUnsupported => {
                "notify_unsupported: mode=notify requires an outbound delivery channel; use mode=agent in serve mode"
            }
            Self::InvalidPatch => "invalid_cron_patch",
            Self::InvalidWindow => {
                "invalid_cron_window: use UTC bounds with an eligible occurrence"
            }
            Self::RevisionConflict => "cron_revision_conflict",
            Self::RunConflict => "cron_run_conflict",
            Self::Inactive => "cron_job_inactive",
            Self::NotificationUnavailable => "cron_notification_unavailable",
            Self::GatewayRunning => "gateway_running",
            Self::CronStoreIo => "cron_store_io",
            Self::JobNotFound => "job_not_found",
        }
    }
}

/// Row cap for a single `cron/list` response, and the serialized-byte budget
/// that stops the list well under the 1 MiB WS frame. Per-field cap bounds any
/// one tenant-controlled string (name / channel / timezone / schedule) so no
/// single row can blow the frame on its own.
const MAX_CRON_PANEL_JOBS: usize = 1000;
const CRON_LIST_BYTE_BUDGET: usize = 900 * 1024;
const MAX_CRON_FIELD_CHARS: usize = 256;

/// Cap every string field of a rendered cron row to [`MAX_CRON_FIELD_CHARS`],
/// so an oversized tenant-controlled field can't push the frame over budget.
fn cap_cron_row(mut row: serde_json::Value) -> serde_json::Value {
    if let serde_json::Value::Object(map) = &mut row {
        for value in map.values_mut() {
            if let serde_json::Value::String(s) = value {
                if s.chars().count() > MAX_CRON_FIELD_CHARS {
                    *s = crate::api::admin::truncate_str(s, MAX_CRON_FIELD_CHARS);
                }
            }
        }
    }
    row
}

fn folder_workspace(
    state: &AppState,
    profile: &str,
    session: &octos_core::SessionKey,
) -> Option<PathBuf> {
    if !live_cron_service(state, profile)?.is_running()
        || !crate::autonomy::agent_orchestrator::default_agent_orchestrator().has_supervisor_store()
    {
        return None;
    }
    super::ui_protocol_transport::session_workspace_root_for_profile(
        state.server_runtime(),
        Some(profile),
        session,
    )
}

fn mutation_service(state: &AppState, profile_id: &str, cron_path: PathBuf) -> Arc<CronService> {
    live_cron_service(state, profile_id).unwrap_or_else(|| {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        Arc::new(CronService::new(cron_path, tx))
    })
}

/// Outcome of the pure file-level toggle (kept handler-free so the
/// mutation semantics are unit-testable without a ProcessManager).
#[derive(Debug, PartialEq)]
pub(crate) enum ToggleError {
    NotFound,
    Io,
}

/// Flip `enabled` for one job in `cron.json`, atomically (unique tmp +
/// rename). Mirrors `CronService::enable_job`'s state semantics:
/// disabling clears `next_run_at_ms` (a stale deadline would fire
/// immediately on re-enable + restart, because `CronService::start`
/// only recomputes jobs whose next run is `None`), enabling recomputes
/// it from now. Caller is responsible for owner coordination
/// (gateway-not-running guard + `CRON_MUTATION_LOCK`).
pub(crate) async fn apply_cron_toggle(
    cron_path: &Path,
    job_id: &str,
    enabled: bool,
) -> Result<octos_bus::CronJob, ToggleError> {
    let content = match tokio::fs::read_to_string(cron_path).await {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(ToggleError::NotFound),
        Err(_) => return Err(ToggleError::Io),
    };
    let mut store: octos_bus::CronStore =
        serde_json::from_str(&content).map_err(|_| ToggleError::Io)?;
    let job = store
        .jobs
        .iter_mut()
        .find(|j| j.id == job_id)
        .ok_or(ToggleError::NotFound)?;
    job.set_enabled(enabled, Utc::now().timestamp_millis());
    let updated = job.clone();
    let json = serde_json::to_string_pretty(&store).map_err(|_| ToggleError::Io)?;
    // Route through the SAME atomic writer CronService uses — one
    // shared process-global temp-name sequence, so this file path and
    // a live service can never pick the same cron.tmp-<pid>-<seq> and
    // consume each other's temp file (codex #1612 r4 P2). Runs on the
    // blocking pool (it is synchronous fs I/O).
    let cron_path = cron_path.to_path_buf();
    tokio::task::spawn_blocking(move || octos_bus::write_cron_json_atomic(&cron_path, &json))
        .await
        .map_err(|_| ToggleError::Io)?
        .map_err(|_| ToggleError::Io)?;
    Ok(updated)
}

/// Route the toggle through a live `CronService` with reconciliation:
/// reload-from-disk + toggle + persist under one store-lock hold, so a
/// stale parent service ADOPTS other owners' writes instead of erasing
/// them, and save failures surface as errors instead of `ok: true`
/// (codex #1612 r2). Split from the handler so the service path is
/// unit-testable without a `ProfileRuntime`.
pub(crate) fn toggle_via_service(
    svc: &Arc<CronService>,
    job_id: &str,
    enabled: bool,
) -> Result<octos_bus::CronJob, ToggleError> {
    match svc.toggle_job_reconciling(job_id, enabled) {
        Ok(Some(job)) => Ok(job),
        Ok(None) => Err(ToggleError::NotFound),
        Err(_) => Err(ToggleError::Io),
    }
}

/// Read + parse `cron.json`; `Ok(None)` when the file does not exist.
async fn read_cron_store(cron_path: &Path) -> Result<Option<octos_bus::CronStore>, StatusCode> {
    let content = match tokio::fs::read_to_string(cron_path).await {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(StatusCode::INTERNAL_SERVER_ERROR),
    };
    serde_json::from_str(&content)
        .map(Some)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

pub(super) async fn notification_job_exists(data_dir: &Path, id: &str) -> eyre::Result<bool> {
    if super::folder_jobs::is_event_job(id) {
        let key = id.to_owned();
        return super::folder_jobs::event_job(data_dir.to_path_buf(), id, move |store| {
            Ok(store.contains(&key, None))
        })
        .await
        .map_err(|error| eyre::eyre!(error.reason()));
    }
    Ok(read_cron_store(&cron_path_for(data_dir))
        .await
        .map_err(|status| eyre::eyre!("cannot read profile cron store ({status})"))?
        .is_some_and(|store| store.jobs.iter().any(|job| job.id == id)))
}

impl CronApplicationService {
    pub(crate) fn new(state: Arc<AppState>) -> Self {
        Self { state }
    }

    fn resolve_profile_id(
        &self,
        identity: &AuthIdentity,
        headers: &HeaderMap,
        session_id: Option<&octos_core::SessionKey>,
    ) -> Result<String, CronApplicationError> {
        let ps = self
            .state
            .profile_store
            .as_ref()
            .ok_or(CronApplicationError::ProfilesUnavailable)?;
        resolve_cron_profile_id(identity, ps, &self.state, headers, session_id).map_err(|status| {
            match status {
                StatusCode::FORBIDDEN => CronApplicationError::AuthScopeViolation,
                StatusCode::NOT_FOUND => CronApplicationError::ProfileNotFound,
                other => CronApplicationError::Auth(other),
            }
        })
    }

    fn profile_data_dir(&self, profile_id: &str) -> Result<PathBuf, CronApplicationError> {
        let ps = self
            .state
            .profile_store
            .as_ref()
            .ok_or(CronApplicationError::ProfilesUnavailable)?;
        let profile = ps
            .get(profile_id)
            .map_err(|_| CronApplicationError::ProfileReadFailed)?
            .ok_or(CronApplicationError::ProfileNotFound)?;
        Ok(ps.resolve_data_dir(&profile))
    }

    pub(crate) async fn list(
        &self,
        identity: &AuthIdentity,
        headers: &HeaderMap,
        session_id: Option<&octos_core::SessionKey>,
    ) -> Result<CronListApplicationResult, CronApplicationError> {
        let profile_id = self.resolve_profile_id(identity, headers, session_id)?;
        let data_dir = self.profile_data_dir(&profile_id)?;
        let cron_path = cron_path_for(&data_dir);
        let running = gateway_running(&self.state, &profile_id).await;
        // The FILE is the freshest honest view: every owner persists
        // synchronously after each mutation, while the parent service's
        // memory can predate a gateway child's whole lifetime.
        let store = read_cron_store(&cron_path)
            .await
            .map_err(|_| CronApplicationError::CronStoreIo)?
            .unwrap_or_default();
        let jobs = &store.jobs;

        let now_ms = Utc::now().timestamp_millis();
        // Bound the serialized list so `cron/list` always fits one WS frame:
        // cap each row's string fields, stop before the byte budget, and signal
        // via `truncated` with `count` = true total.
        let mut folders = Vec::new();
        let mut folder_trigger_supported = false;
        if let Some(session) = session_id {
            folder_trigger_supported =
                !running && folder_workspace(&self.state, &profile_id, session).is_some();
            if super::folder_jobs::exists(&data_dir).await? {
                let (session, profile) = (session.clone(), profile_id.clone());
                folders = super::folder_jobs::access(data_dir.clone(), move |s| {
                    Ok(s.list(&session, &profile))
                })
                .await?;
            }
            if self.state.host_managed.is_none() {
                let (webhook_session, profile) = (session.clone(), profile_id.clone());
                folders.extend(
                    super::folder_jobs::webhooks(data_dir.clone(), move |s| {
                        Ok(s.list(&webhook_session, &profile))
                    })
                    .await?,
                );
                let (session, profile) = (session.clone(), profile_id.clone());
                folders.extend(
                    super::folder_jobs::mailboxes(data_dir, move |store| {
                        Ok(store.list(&session, &profile))
                    })
                    .await?,
                );
            }
        }
        for row in &mut folders {
            if matches!(
                row["last_status"].as_str(),
                Some("error" | "disabled" | "reserved")
            ) {
                continue;
            }
            let Some(run) = store
                .events
                .iter()
                .filter(|run| {
                    run.event_id.is_some() && row["id"].as_str() == Some(run.job_id.as_str())
                })
                .max_by_key(|run| (run.at_ms, &run.run_id))
            else {
                continue;
            };
            row["last_run"] =
                serde_json::json!(chrono::DateTime::<Utc>::from_timestamp_millis(run.at_ms));
            row["last_status"] = serde_json::json!(run.status);
            row["last_error"] = serde_json::json!(
                run.error
                    .as_deref()
                    .map(|error| error.chars().take(256).collect::<String>())
            );
        }
        let total = jobs.len() + folders.len();
        let mut rendered: Vec<serde_json::Value> = Vec::new();
        let mut bytes = 0usize;
        for row in jobs.iter().map(|job| job_json(job, now_ms)).chain(folders) {
            if rendered.len() >= MAX_CRON_PANEL_JOBS {
                break;
            }
            let row = cap_cron_row(row);
            let size = serde_json::to_string(&row).map(|s| s.len()).unwrap_or(0);
            // Always include at least one capped row so an empty list never
            // masks a present job.
            if !rendered.is_empty() && bytes + size > CRON_LIST_BYTE_BUDGET {
                break;
            }
            bytes += size;
            rendered.push(row);
        }
        Ok(CronListApplicationResult {
            truncated: rendered.len() < total,
            count: total,
            jobs: rendered,
            gateway_running: running,
            folder_trigger_supported,
            webhook_trigger_supported: folder_trigger_supported
                && self.state.host_managed.is_none(),
            email_trigger_supported: folder_trigger_supported && self.state.host_managed.is_none(),
        })
    }

    pub(crate) async fn create(
        &self,
        identity: &AuthIdentity,
        headers: &HeaderMap,
        params: octos_ui_protocol::ui_protocol::CronCreateParams,
    ) -> Result<serde_json::Value, CronApplicationError> {
        let profile_id = self.resolve_profile_id(identity, headers, Some(&params.session_id))?;
        if params
            .session_id
            .profile_id()
            .is_some_and(|scope| scope != profile_id)
        {
            return Err(CronApplicationError::AuthScopeViolation);
        }
        let data_dir = self.profile_data_dir(&profile_id)?;
        let message = params.message.trim();
        if message.is_empty() {
            return Err(CronApplicationError::MessageRequired);
        }
        let window = CronWindow {
            starts_at_ms: params.starts_at_ms,
            ends_at_ms: params.ends_at_ms,
        };
        let now_ms = Utc::now().timestamp_millis();
        let schedule = match params.schedule {
            source @ (CronCreateSchedule::Folder { .. }
            | CronCreateSchedule::Webhook { .. }
            | CronCreateSchedule::Email { .. }) => {
                let invalid = match &source {
                    CronCreateSchedule::Webhook { .. } => CronApplicationError::InvalidWebhook,
                    CronCreateSchedule::Email { .. } => CronApplicationError::InvalidMailbox,
                    _ => CronApplicationError::InvalidFolder,
                };
                if params.mode != CronCreateMode::Agent
                    || params.timezone.is_some()
                    || params.deliver
                    || params.channel.is_some()
                    || params.chat_id.is_some()
                    || window.starts_at_ms.is_some()
                    || window.ends_at_ms.is_some()
                {
                    return Err(invalid);
                }
                let _mutation = CRON_MUTATION_LOCK.lock().await;
                if gateway_running(&self.state, &profile_id).await {
                    return Err(CronApplicationError::GatewayRunning);
                }
                let root = folder_workspace(&self.state, &profile_id, &params.session_id)
                    .ok_or(CronApplicationError::FolderUnavailable)?;
                let prompt = message.to_owned();
                let job = match source {
                    CronCreateSchedule::Folder { path } => {
                        super::folder_jobs::access(data_dir, move |s| {
                            s.add(params.session_id, root, path, prompt)
                        })
                        .await?
                    }
                    CronCreateSchedule::Webhook { key_env }
                        if self.state.host_managed.is_none()
                            && super::automation_webhook_auth::valid_key_env(&key_env) =>
                    {
                        super::folder_jobs::webhooks(data_dir, move |s| {
                            s.add_webhook(&profile_id, params.session_id, root, key_env, prompt)
                        })
                        .await?
                    }
                    CronCreateSchedule::Email {
                        account_env,
                        folder,
                    } if self.state.host_managed.is_none()
                        && super::automation_webhook_auth::valid_key_env(&account_env)
                        && super::automation_mailbox::valid_folder(&folder) =>
                    {
                        super::folder_jobs::mailboxes(data_dir, move |s| {
                            s.add_mailbox(
                                &profile_id,
                                params.session_id,
                                root,
                                account_env,
                                folder,
                                prompt,
                            )
                        })
                        .await?
                    }
                    _ => return Err(invalid),
                };
                return Ok(serde_json::json!({ "job": job }));
            }
            schedule => timer_schedule(schedule, params.timezone.as_deref(), now_ms)?,
        };
        let mode = match params.mode {
            CronCreateMode::Agent => octos_bus::CronMode::Agent,
            CronCreateMode::Notify => octos_bus::CronMode::Notify,
        };
        let _mutation = CRON_MUTATION_LOCK.lock().await;
        if gateway_running(&self.state, &profile_id).await {
            return Err(CronApplicationError::GatewayRunning);
        }
        let service = mutation_service(&self.state, &profile_id, cron_path_for(&data_dir));
        validate_cron_create_mode(
            &service,
            mode,
            params.channel.as_deref(),
            params.chat_id.as_deref(),
        )?;
        let origin = octos_bus::CronOrigin {
            session_id: Some(params.session_id.0),
            profile_id: Some(profile_id.clone()),
            loop_id: None,
        };
        let name = message.chars().take(48).collect::<String>();
        let payload = octos_bus::CronPayload {
            message: message.to_owned(),
            deliver: params.deliver,
            channel: params.channel,
            chat_id: params.chat_id,
            mode,
        };
        let job = service
            .add_job_with_window(name, schedule, payload, params.timezone, origin, window)
            .map_err(cron_write_error)?;
        let now_ms = Utc::now().timestamp_millis();
        Ok(serde_json::json!({ "job": cap_cron_row(job_json(&job, now_ms)) }))
    }

    pub(crate) async fn update(
        &self,
        identity: &AuthIdentity,
        headers: &HeaderMap,
        params: CronUpdateParams,
    ) -> Result<serde_json::Value, CronApplicationError> {
        use CronApplicationError as Error;
        let profile_id = self.resolve_profile_id(identity, headers, Some(&params.session_id))?;
        if params
            .session_id
            .profile_id()
            .is_some_and(|scope| scope != profile_id)
        {
            return Err(Error::AuthScopeViolation);
        }
        let path = cron_path_for(&self.profile_data_dir(&profile_id)?);
        let patch: CronPatch =
            serde_json::from_value(params.patch).map_err(|_| Error::InvalidPatch)?;
        let _mutation = CRON_MUTATION_LOCK.lock().await;
        if gateway_running(&self.state, &profile_id).await {
            return Err(Error::GatewayRunning);
        }
        let service = mutation_service(&self.state, &profile_id, path);
        let now_ms = Utc::now().timestamp_millis();
        let job = tokio::task::spawn_blocking(move || {
            service.edit_job(&params.job_id, |job| {
                if job.revision.to_string() != params.expected_revision {
                    return Err(Error::RevisionConflict);
                }
                patch.apply(job, now_ms)
            })
        })
        .await
        .map_err(|error| cron_write_error(error.into()))?
        .map_err(cron_write_error)?
        .ok_or(Error::JobNotFound)??;
        Ok(serde_json::json!({ "job": cap_cron_row(job_json(&job, now_ms)) }))
    }

    pub(crate) async fn run_now(
        &self,
        identity: &AuthIdentity,
        headers: &HeaderMap,
        params: CronRunNowParams,
    ) -> Result<serde_json::Value, CronApplicationError> {
        use CronApplicationError as Error;
        let profile = self.resolve_profile_id(identity, headers, Some(&params.session_id))?;
        if params.request_id.is_empty()
            || params.request_id.len() > 128
            || !params
                .request_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
        {
            return Err(Error::InvalidPatch);
        }
        let _mutation = CRON_MUTATION_LOCK.lock().await;
        if gateway_running(&self.state, &profile).await {
            return Err(Error::GatewayRunning);
        }
        let path = cron_path_for(&self.profile_data_dir(&profile)?);
        let service = mutation_service(&self.state, &profile, path);
        let caller = match identity {
            AuthIdentity::Admin => String::new(),
            AuthIdentity::User { id, .. } => id.clone(),
        };
        let job_id = params.job_id;
        let id = job_id.clone();
        let run_id =
            tokio::task::spawn_blocking(move || service.run_now(&id, caller, params.request_id))
                .await
                .map_err(|error| cron_write_error(error.into()))?
                .map_err(|error| match error {
                    CronRunNowError::MissingJob => Error::JobNotFound,
                    CronRunNowError::Conflict => Error::RunConflict,
                    CronRunNowError::Inactive => Error::Inactive,
                    CronRunNowError::NotificationUnavailable => Error::NotificationUnavailable,
                    CronRunNowError::Store => Error::CronStoreIo,
                })?;
        Ok(serde_json::json!({ "job_id": job_id, "run_id": run_id }))
    }

    pub(crate) async fn runs(
        &self,
        identity: &AuthIdentity,
        headers: &HeaderMap,
        params: CronRunsParams,
    ) -> Result<serde_json::Value, CronApplicationError> {
        use CronApplicationError as Error;
        let profile = self.resolve_profile_id(identity, headers, Some(&params.session_id))?;
        let data_dir = self.profile_data_dir(&profile)?;
        let path = cron_path_for(&data_dir);
        let event = super::folder_jobs::is_event_job(&params.job_id);
        if event {
            let (id, session) = (params.job_id.clone(), params.session_id);
            if !super::folder_jobs::event_job(data_dir, &params.job_id, move |store| {
                Ok(store.contains(&id, Some(&session)))
            })
            .await?
            {
                return Err(Error::JobNotFound);
            }
        }
        let mut store = read_cron_store(&path)
            .await
            .map_err(|_| Error::CronStoreIo)?
            .unwrap_or_default();
        if !event && !store.jobs.iter().any(|job| job.id == params.job_id) {
            return Err(Error::JobNotFound);
        }
        let history = if event {
            &mut store.events
        } else {
            &mut store.runs
        };
        history.retain(|run| run.job_id == params.job_id);
        history.sort_unstable_by(|a, b| (b.at_ms, &b.run_id).cmp(&(a.at_ms, &a.run_id)));
        let start = match params.cursor {
            Some(cursor) => {
                history
                    .iter()
                    .position(|run| run.run_id == cursor)
                    .ok_or(Error::InvalidPatch)?
                    + 1
            }
            None => 0,
        };
        let limit = params.limit.unwrap_or(20).clamp(1, 100);
        let mut bytes = 0;
        let runs = history.iter().skip(start).take(limit).map(|run| {
            let mut row = serde_json::json!({
                "run_id": run.run_id, "trigger": if run.event_id.is_some() { "event" } else if run.request.is_some() { "manual" } else { "scheduled" },
                "at_ms": run.at_ms, "status": run.status,
            });
            if let Some(ended) = run.ended_at_ms { row["ended_at_ms"] = ended.into(); }
            if let Some(reason) = &run.error {
                row["error"] = reason.chars().take(256).collect::<String>().into();
            }
            if let Some(turn) = &run.turn_id { row["turn_id"] = turn.clone().into(); }
            if !run.artifacts.is_empty() { row["artifacts"] = serde_json::json!(run.artifacts); }
            if let Some(cost) = run.cost_usd { row["cost_usd"] = cost.into(); }
            row
        }).take_while(|row| {
            bytes += row.to_string().len() + 1;
            bytes <= CRON_LIST_BYTE_BUDGET
        }).collect::<Vec<_>>();
        let stop = start + runs.len();
        let next = (stop < history.len()).then(|| &history[stop - 1].run_id);
        Ok(serde_json::json!({ "job_id": params.job_id, "runs": runs, "next_cursor": next }))
    }

    pub(crate) async fn resolve_job_session_id(
        &self,
        identity: &AuthIdentity,
        headers: &HeaderMap,
        job_id: &str,
        session_id: Option<&octos_core::SessionKey>,
    ) -> Result<Option<octos_core::SessionKey>, CronApplicationError> {
        let profile_id = self.resolve_profile_id(identity, headers, session_id)?;
        let data_dir = self.profile_data_dir(&profile_id)?;
        if super::folder_jobs::is_event_job(job_id) {
            let id = job_id.to_owned();
            return super::folder_jobs::event_job(data_dir, job_id, move |s| Ok(s.session_id(&id)))
                .await;
        }
        if let Some(service) = live_cron_service(&self.state, &profile_id)
            && let Some(job) = service.list_all_jobs().into_iter().find(|j| j.id == job_id)
        {
            return Ok(job.origin.session_id.map(octos_core::SessionKey));
        }
        let store = read_cron_store(&cron_path_for(&data_dir))
            .await
            .map_err(|_| CronApplicationError::CronStoreIo)?
            .unwrap_or_default();
        Ok(store
            .jobs
            .into_iter()
            .find(|j| j.id == job_id)
            .and_then(|j| j.origin.session_id)
            .map(octos_core::SessionKey))
    }

    pub(crate) async fn delete(
        &self,
        identity: &AuthIdentity,
        headers: &HeaderMap,
        job_id: &str,
        params: CronDeleteParams,
    ) -> Result<(), CronApplicationError> {
        let profile_id = self.resolve_profile_id(identity, headers, Some(&params.session_id))?;
        if params
            .session_id
            .profile_id()
            .is_some_and(|scope| scope != profile_id)
        {
            return Err(CronApplicationError::AuthScopeViolation);
        }
        let data_dir = self.profile_data_dir(&profile_id)?;
        let _mutation = CRON_MUTATION_LOCK.lock().await;
        if gateway_running(&self.state, &profile_id).await {
            return Err(CronApplicationError::GatewayRunning);
        }
        if super::folder_jobs::is_event_job(job_id) {
            let id = job_id.to_owned();
            let service = mutation_service(&self.state, &profile_id, cron_path_for(&data_dir));
            return super::folder_jobs::event_job(data_dir, job_id, move |s| {
                if s.contains(&id, Some(&params.session_id)) {
                    service.remove_event_runs(&id).map_err(cron_write_error)?;
                }
                s.delete(&params.session_id, &id)
            })
            .await;
        }
        let service = mutation_service(&self.state, &profile_id, cron_path_for(&data_dir));
        let existed = service.list_all_jobs().iter().any(|job| job.id == job_id);
        if existed && !service.remove_job(job_id) {
            return Err(CronApplicationError::CronStoreIo);
        }
        Ok(())
    }

    pub(crate) async fn toggle(
        &self,
        identity: &AuthIdentity,
        headers: &HeaderMap,
        job_id: &str,
        enabled: bool,
        session_id: Option<&octos_core::SessionKey>,
    ) -> Result<CronJobApplicationResult, CronApplicationError> {
        let profile_id = self.resolve_profile_id(identity, headers, session_id)?;
        let data_dir = self.profile_data_dir(&profile_id)?;
        let _mutation = CRON_MUTATION_LOCK.lock().await;
        // Ownership checked INSIDE the lock: a gateway child (or a
        // ProfileRuntime) that came up while queued behind another toggle must
        // be respected, not written under.
        if gateway_running(&self.state, &profile_id).await {
            return Err(CronApplicationError::GatewayRunning);
        }
        if super::folder_jobs::is_event_job(job_id) {
            let session = session_id
                .cloned()
                .ok_or(CronApplicationError::JobNotFound)?;
            if enabled && folder_workspace(&self.state, &profile_id, &session).is_none() {
                return Err(CronApplicationError::FolderUnavailable);
            }
            let id = job_id.to_owned();
            let server_runtime = self.state.server_runtime().clone();
            let job = super::folder_jobs::event_job(data_dir, job_id, move |s| {
                s.toggle(&server_runtime, &session, &profile_id, &id, enabled)
            })
            .await?;
            return Ok(CronJobApplicationResult { job });
        }
        let outcome = if let Some(service) = live_cron_service(&self.state, &profile_id) {
            toggle_via_service(&service, job_id, enabled)
        } else {
            apply_cron_toggle(&cron_path_for(&data_dir), job_id, enabled).await
        };
        match outcome {
            Ok(job) => {
                let now_ms = Utc::now().timestamp_millis();
                Ok(CronJobApplicationResult {
                    // Field-cap the single row too, so `cron/toggle` cannot blow
                    // the frame on an oversized tenant-controlled field.
                    job: cap_cron_row(job_json(&job, now_ms)),
                })
            }
            Err(ToggleError::NotFound) => Err(CronApplicationError::JobNotFound),
            Err(ToggleError::Io) => Err(CronApplicationError::CronStoreIo),
        }
    }
}

fn validate_cron_create_mode(
    service: &CronService,
    mode: octos_bus::CronMode,
    channel: Option<&str>,
    chat_id: Option<&str>,
) -> Result<(), CronApplicationError> {
    if mode == octos_bus::CronMode::Notify {
        if !service.supports_notify_delivery() {
            return Err(CronApplicationError::NotifyUnsupported);
        }
        let has_channel = channel.is_some_and(|c| !c.trim().is_empty());
        let has_chat_id = chat_id.is_some_and(|c| !c.trim().is_empty());
        if !has_channel || !has_chat_id {
            return Err(CronApplicationError::NotifyUnsupported);
        }
    }
    Ok(())
}

fn cron_write_error(error: eyre::Report) -> CronApplicationError {
    if error.is::<octos_bus::cron_types::CronWindowError>() {
        return CronApplicationError::InvalidWindow;
    }
    tracing::warn!(%error, "cron store update failed");
    CronApplicationError::CronStoreIo
}

fn timer_schedule(
    schedule: CronCreateSchedule,
    timezone: Option<&str>,
    now_ms: i64,
) -> Result<CronSchedule, CronApplicationError> {
    use CronApplicationError as Error;
    if timezone.is_some_and(|tz| !octos_bus::cron_types::is_valid_cron_timezone(tz)) {
        return Err(Error::InvalidTimezone);
    }
    match schedule {
        CronCreateSchedule::Folder { .. }
        | CronCreateSchedule::Webhook { .. }
        | CronCreateSchedule::Email { .. } => Err(Error::InvalidPatch),
        CronCreateSchedule::At { at_ms }
            if octos_bus::cron_types::is_supported_cron_run_at_ms(at_ms) =>
        {
            Ok(CronSchedule::At { at_ms })
        }
        CronCreateSchedule::At { .. } => Err(Error::InvalidAtMs),
        CronCreateSchedule::Every { every_ms } if every_ms <= 0 => {
            Err(Error::EveryMsMustBePositive)
        }
        CronCreateSchedule::Every { every_ms }
            if octos_bus::cron_types::next_every_run_at_ms(now_ms, every_ms).is_some() =>
        {
            Ok(CronSchedule::Every { every_ms })
        }
        CronCreateSchedule::Every { .. } => Err(Error::InvalidEveryMs),
        CronCreateSchedule::Cron { expr } => {
            if expr.trim().is_empty() {
                return Err(Error::CronExprRequired);
            }
            if expr.split_whitespace().count() != 6 {
                return Err(Error::InvalidCronExpr);
            }
            let expr = octos_bus::cron_expression::standard_cron_expression(&expr)
                .map_err(|_| Error::InvalidCronExpr)?;
            if !octos_bus::cron_types::is_valid_cron_expression(&expr, timezone) {
                return Err(Error::InvalidCronExpr);
            }
            Ok(CronSchedule::Cron { expr })
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CronPatch {
    #[serde(default, deserialize_with = "present")]
    schedule: Option<CronCreateSchedule>,
    #[serde(default, deserialize_with = "present")]
    message: Option<String>,
    #[serde(default, deserialize_with = "present")]
    timezone: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    starts_at_ms: Option<Option<i64>>,
    #[serde(default, deserialize_with = "present")]
    ends_at_ms: Option<Option<i64>>,
}

fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

impl CronPatch {
    fn apply(self, job: &mut CronJob, now_ms: i64) -> Result<(), CronApplicationError> {
        use CronApplicationError as Error;
        let previous = (
            job.schedule.clone(),
            job.timezone.clone(),
            job.window.clone(),
        );
        if let Some(tz) = self.timezone {
            if tz
                .as_deref()
                .is_some_and(|tz| !octos_bus::cron_types::is_valid_cron_timezone(tz))
            {
                return Err(Error::InvalidTimezone);
            }
            job.timezone = tz;
        }
        if let Some(schedule) = self.schedule {
            job.schedule = timer_schedule(schedule, job.timezone.as_deref(), now_ms)?;
            if job.schedule != previous.0 {
                job.delete_after_run = matches!(job.schedule, CronSchedule::At { .. });
            }
        }
        if let Some(message) = self.message {
            if message.trim().is_empty() {
                return Err(Error::MessageRequired);
            }
            job.payload.message = message;
        }
        if let Some(start) = self.starts_at_ms {
            job.window.starts_at_ms = start;
        }
        if let Some(end) = self.ends_at_ms {
            job.window.ends_at_ms = end;
        }
        if job.schedule == previous.0 && job.timezone == previous.1 && job.window == previous.2 {
            return Ok(());
        }
        job.window.validate().map_err(|_| Error::InvalidWindow)?;
        job.state.delivery_attempts = 0;
        job.state.delivery_fire_at_ms = None;
        if job.enabled {
            if matches!(job.schedule, CronSchedule::At { at_ms } if at_ms <= now_ms) {
                return Err(Error::InvalidAtMs);
            }
            job.compute_first_run(now_ms)
                .map_err(|_| Error::InvalidWindow)?;
        } else {
            job.state.next_run_at_ms = None;
        }
        Ok(())
    }
}

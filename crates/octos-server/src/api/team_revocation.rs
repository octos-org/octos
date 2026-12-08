//! Team workspace revocation enforcement, UiCommand authorization, and queued-work guards (N183).

use std::path::{Path, PathBuf};

use octos_core::SessionKey;
use octos_ui_protocol::ui_protocol::{RpcError, SessionDeleteParams, UiCommand};

use super::AppState;
use super::cron_panel::{apply_cron_toggle, live_cron_service, toggle_via_service};
use super::router::AuthIdentity;
use super::team_auth::{TeamAction, TeamRevocationEvent};
use super::team_scope::{authorize_path, authorize_session_workspace, session_matches_revocation};
use super::ui_protocol_transport::session_workspace_root_for_profile;

fn session_key(raw: &str) -> SessionKey {
    SessionKey(raw.to_owned())
}

/// Centralized team-workspace authorization for every session- or path-scoped
/// `UiCommand` dispatched on an authenticated connection.
///
/// Read commands enforce `TeamAction::Read` so a removed member loses access on
/// their very next request even on an already-open WebSocket. Write, run,
/// approve, and schedule commands enforce `requires_write()` so read-only
/// reviewer seats are denied with `team_seat_read_only`.
pub fn authorize_ui_command(
    state: &AppState,
    identity: Option<&AuthIdentity>,
    profile_hint: Option<&str>,
    command: &UiCommand,
) -> Result<(), RpcError> {
    let check_key = |sid: &SessionKey, action: TeamAction| {
        authorize_session_workspace(state, identity, profile_hint, sid, action).map(|_| ())
    };
    let check_str = |raw: &str, action: TeamAction| {
        let sid = session_key(raw);
        authorize_session_workspace(state, identity, profile_hint, &sid, action).map(|_| ())
    };
    match command {
        UiCommand::SessionRollback(p) => check_key(&p.session_id, TeamAction::Write),
        UiCommand::SessionAppendMessage(p) => check_key(&p.session_id, TeamAction::Write),
        UiCommand::SessionFork(p) => check_key(&p.session_id, TeamAction::Write),
        UiCommand::SessionBtw(p) => check_key(&p.session_id, TeamAction::Run),
        UiCommand::PermissionProfileSet(p) => check_key(&p.session_id, TeamAction::Write),
        UiCommand::TurnCommitPrepare(p) => check_key(&p.session_id, TeamAction::Write),
        UiCommand::TurnCommitApply(p) => check_key(&p.session_id, TeamAction::Write),
        UiCommand::SessionTitleSet(p) => check_str(&p.session_id, TeamAction::Write),
        UiCommand::SessionDelete(SessionDeleteParams::SessionId(s)) => {
            check_str(s, TeamAction::Write)
        }
        UiCommand::SessionDelete(SessionDeleteParams::SessionRef(r)) => {
            let scope = profile_hint.or_else(|| match identity {
                Some(AuthIdentity::User { id, .. }) => Some(id.as_str()),
                _ => None,
            });
            match super::workspace_registry::resolve_session_ref(state, scope, r) {
                Ok(row) => check_str(&row.session_id, TeamAction::Write),
                Err(_) => Ok(()),
            }
        }
        UiCommand::UserQuestionRespond(p) => check_key(&p.session_id, TeamAction::Approve),
        UiCommand::ApprovalScopesRevoke(p) => check_key(&p.session_id, TeamAction::Approve),
        UiCommand::SessionHydrate(p) => check_key(&p.session_id, TeamAction::Read),
        UiCommand::SessionSnapshot(p) => check_str(&p.session_id, TeamAction::Read),
        UiCommand::SessionMessagesPage(p) => check_str(&p.session_id, TeamAction::Read),
        UiCommand::SessionStatusGet(p) => check_str(&p.session_id, TeamAction::Read),
        UiCommand::SessionFilesList(p) => check_str(&p.session_id, TeamAction::Read),
        UiCommand::SessionFilesRead(p) => check_str(&p.session_id, TeamAction::Read),
        UiCommand::SessionWorkspaceGet(p) => check_str(&p.session_id, TeamAction::Read),
        UiCommand::SessionTasksList(p) => check_str(&p.session_id, TeamAction::Read),
        UiCommand::SessionExecutionEnvironmentRead(p) => check_str(&p.session_id, TeamAction::Read),
        UiCommand::DiffPreviewGet(p) => check_key(&p.session_id, TeamAction::Read),
        UiCommand::ThreadGraphGet(p) => check_key(&p.session_id, TeamAction::Read),
        UiCommand::TurnStateGet(p) => check_key(&p.session_id, TeamAction::Read),
        UiCommand::WorkspaceRegister(p) => {
            authorize_path(state, identity, Path::new(&p.path), TeamAction::Read).map(|_| ())
        }
        _ => Ok(()),
    }
}

/// Centralized team-workspace guard for raw AppUI JSON-RPC methods that bypass
/// `UiCommand` dispatch (e.g. `turn/steer`, `session/compact`, `edit/save`,
/// `instructions/*`, `snapshot/*`, `goal/*`, `loop/*`, `monitor/*`).
pub fn authorize_raw_rpc(
    state: &AppState,
    identity: Option<&AuthIdentity>,
    profile_hint: Option<&str>,
    method: &str,
    params: &serde_json::Value,
) -> Result<(), RpcError> {
    if method.starts_with("team/") {
        return Ok(());
    }
    let read_only = matches!(
        method,
        "session/status/read"
            | "session/history/list"
            | "session/history/search"
            | "edit/open"
            | "instructions/read"
            | "workspace/diff"
            | "snapshot/list"
            | "snapshot/get"
            | "goal/status"
            | "goal/list"
            | "loop/list"
            | "monitor/list"
    );
    let action = if read_only {
        TeamAction::Read
    } else {
        TeamAction::Write
    };
    if let Some(sid) = params.get("session_id").and_then(|v| v.as_str()) {
        authorize_session_workspace(state, identity, profile_hint, &session_key(sid), action)?;
    }
    for key in ["path", "cwd", "workspace", "workspace_root"] {
        if let Some(raw) = params.get(key).and_then(|v| v.as_str()) {
            authorize_path(state, identity, Path::new(raw), action)?;
        }
    }
    Ok(())
}

/// Authorize a queued continuation or scheduled job execution for `(profile_id, session_id)`
/// against the current live team workspace grant.
///
/// Returns `Err("team_access_revoked" | "team_seat_read_only" | "team_disabled")`
/// when the session's workspace is a team workspace and `profile_id` no longer
/// holds a writable grant.
pub fn authorize_profile_workspace_run(
    state: &AppState,
    profile_id: &str,
    session_id: &SessionKey,
) -> Result<(), &'static str> {
    let Some(root) =
        session_workspace_root_for_profile(state.server_runtime(), Some(profile_id), session_id)
    else {
        return Ok(());
    };
    let Some(team) = state.team_workspaces.as_ref() else {
        if let Some(data_dir) = state.config_path.as_deref().and_then(Path::parent)
            && super::team_auth::is_team_storage_path(data_dir, &root)
        {
            return Err("team_disabled");
        }
        return Ok(());
    };
    let Some(ws_id) = team.store().workspace_for_path(&root) else {
        return Ok(());
    };
    let Some(user) = state
        .user_store
        .as_ref()
        .and_then(|us| us.get(profile_id).ok().flatten())
    else {
        return Err("team_access_revoked");
    };
    let Ok(Some(grant)) =
        team.store()
            .resolve_grant(&user.id, user.created_at.timestamp_millis(), &ws_id)
    else {
        return Err("team_access_revoked");
    };
    if !grant.seat.can_write() {
        return Err("team_seat_read_only");
    }
    Ok(())
}

fn user_data_dir(state: &AppState, user_id: &str) -> Option<PathBuf> {
    if let Some(runtime) = state.profiles.get(user_id) {
        return Some(runtime.data_dir.clone());
    }
    let ps = state.profile_store.as_ref()?;
    let profile = ps.get(user_id).ok().flatten()?;
    Some(ps.resolve_data_dir(&profile))
}

fn job_matches_revocation(
    state: &AppState,
    user_id: &str,
    data_dir: Option<&Path>,
    job: &octos_bus::CronJob,
    event: &TeamRevocationEvent,
) -> bool {
    let Some(team) = state.team_workspaces.as_ref() else {
        return false;
    };
    let root = job
        .state
        .delivery_workspace
        .clone()
        .or_else(|| {
            job.origin.session_id.as_deref().and_then(|sid| {
                session_workspace_root_for_profile(
                    state.server_runtime(),
                    Some(user_id),
                    &session_key(sid),
                )
            })
        })
        .or_else(|| {
            let dir = data_dir?;
            let sid = job.origin.session_id.as_deref()?;
            crate::runtime::session_worktree::lookup_parent_by_session(dir, &session_key(sid))
        });
    let Some(root) = root else {
        return false;
    };
    let Some(ws_id) = team.store().workspace_for_path(&root) else {
        return false;
    };
    event
        .workspace_id
        .as_deref()
        .is_none_or(|target| target == ws_id)
}

/// Disable any enabled scheduled cron jobs owned by `event.user_id` that target
/// the revoked/downgraded team workspace. Persists through `CronService` (when
/// hot-loaded) or atomic `cron.json` update (when cold) so jobs stay paused
/// across server restarts.
pub async fn pause_revoked_cron_jobs(state: &AppState, event: &TeamRevocationEvent) -> usize {
    let data_dir = user_data_dir(state, &event.user_id);
    if let Some(cron) = live_cron_service(state, &event.user_id) {
        let mut paused = 0usize;
        for job in cron.list_all_jobs() {
            if !job.enabled {
                continue;
            }
            if job_matches_revocation(state, &event.user_id, data_dir.as_deref(), &job, event)
                && toggle_via_service(&cron, &job.id, false).is_ok()
            {
                paused += 1;
            }
        }
        return paused;
    }
    let Some(dir) = data_dir else {
        return 0;
    };
    let cron_path = dir.join("cron.json");
    let Ok(content) = tokio::fs::read_to_string(&cron_path).await else {
        return 0;
    };
    let Ok(store) = serde_json::from_str::<octos_bus::CronStore>(&content) else {
        return 0;
    };
    let mut paused = 0usize;
    for job in store.jobs {
        if !job.enabled {
            continue;
        }
        if job_matches_revocation(state, &event.user_id, Some(&dir), &job, event)
            && apply_cron_toggle(&cron_path, &job.id, false).await.is_ok()
        {
            paused += 1;
        }
    }
    paused
}

/// Server-wide side effects executed immediately upon downgrade, grant removal,
/// member removal, or account deletion:
/// 1. Evict all session signed-preview tokens for the affected user.
/// 2. Pause enabled cron jobs targeting the affected team workspace.
/// 3. Cancel active server-wide turns (including headless/disconnected turns)
///    and pending approvals/user questions in the affected workspace.
pub async fn enforce_revocation(state: &AppState, event: &TeamRevocationEvent) {
    let evicted_previews = state.preview_tokens.revoke_for_user(&event.user_id).await;
    let paused_jobs = pause_revoked_cron_jobs(state, event).await;

    let runtime = state.server_runtime();
    let matching_turns: Vec<_> = {
        let active = runtime.active_turns.lock().await;
        active
            .iter()
            .filter(|(sid, turn)| {
                turn.profile_id == event.user_id
                    && session_matches_revocation(state, None, Some(&event.user_id), sid, event)
            })
            .map(|(sid, turn)| {
                (
                    sid.clone(),
                    turn.turn_id.clone(),
                    turn.turn_cancel.clone(),
                    turn.interrupt_tx.clone(),
                )
            })
            .collect()
    };

    for (sid, turn_id, cancel, interrupt_tx) in &matching_turns {
        cancel.cancel();
        if let Some(tx) = interrupt_tx.lock().await.take() {
            let _ = tx.send(());
        }
        let _ = runtime.contracts.approvals.cancel_pending_for_turn(
            sid,
            turn_id,
            "team_access_revoked",
        );
        let _ = runtime.contracts.user_questions.cancel_pending_for_turn(
            sid,
            turn_id,
            "team_access_revoked",
        );
        runtime.contracts.scopes.evict_session(sid);
    }

    if evicted_previews > 0 || paused_jobs > 0 || !matching_turns.is_empty() {
        tracing::info!(
            user_id = %event.user_id,
            workspace_id = ?event.workspace_id,
            reason = %event.reason,
            evicted_previews,
            paused_jobs,
            cancelled_turns = matching_turns.len(),
            "enforced server-wide team revocation"
        );
    }
}

pub fn team_browser_action(method: &str) -> TeamAction {
    if matches!(
        method,
        "session/browser/read" | "session/browser/watch" | "session/browser/unwatch"
    ) {
        TeamAction::Read
    } else {
        TeamAction::Write
    }
}

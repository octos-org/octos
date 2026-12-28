//! Minimal unified Goal + Cron runner and JSON-RPC 2.0 handlers.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::Utc;
use octos_store::{GoalPatch, TeamActor};
use octos_ui_protocol::{
    ApprovalDecision, GoalCreateParams, GoalIdParams, GoalListParams, GoalListResult, GoalRecord,
    GoalStatus, GoalUpdateParams, McpTransport, PermissionProfile, RpcError, SessionSummary,
    UserRole, events,
};
use serde_json::{Value, json};
use tokio::sync::{Notify, Semaphore, mpsc, watch};
use uuid::Uuid;

use crate::AppState;
use crate::auth::AuthIdentity;
use crate::backend::{TurnEvent, TurnHandle, TurnRequest};
use crate::rpc::{authorize_session_read, authorize_session_write, map_team_err};

const POLL_INTERVAL: Duration = Duration::from_secs(2);
const MAX_GOALS_PER_PROFILE: usize = 64;
const MAX_CONCURRENT_GOALS: usize = 8;

/// Single lightweight background scheduler shared by both interval goals and cron expressions.
pub struct GoalRunner {
    wake: Notify,
    in_flight: Mutex<HashSet<String>>,
    concurrency: Arc<Semaphore>,
}

impl Default for GoalRunner {
    fn default() -> Self {
        Self::new()
    }
}

impl GoalRunner {
    pub fn new() -> Self {
        Self {
            wake: Notify::new(),
            in_flight: Mutex::new(HashSet::new()),
            concurrency: Arc::new(Semaphore::new(MAX_CONCURRENT_GOALS)),
        }
    }

    pub fn notify(&self) {
        self.wake.notify_one();
    }

    fn claim(&self, id: &str) -> bool {
        self.in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.to_string())
    }

    fn release(&self, id: &str) {
        self.in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
    }

    /// Spawn the single background polling task; exits cleanly on `shutdown_rx`.
    pub fn spawn(state: Arc<AppState>, mut shutdown_rx: watch::Receiver<bool>) {
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(POLL_INTERVAL);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = ticker.tick() => {}
                    _ = state.goals.wake.notified() => {}
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() { break; }
                        continue;
                    }
                }
                if *shutdown_rx.borrow() {
                    break;
                }
                let Ok(due) = state
                    .store
                    .list_due_active_goals(Utc::now().timestamp_millis())
                else {
                    continue;
                };
                for goal in due {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                    let Ok(permit) = state.goals.concurrency.clone().try_acquire_owned() else {
                        break;
                    };
                    let (st, gid, mut sd) = (state.clone(), goal.id.clone(), shutdown_rx.clone());
                    tokio::spawn(async move {
                        let _permit = permit;
                        let _ = run_goal_once(&st, &gid, Some(&mut sd)).await;
                    });
                }
            }
        });
    }
}

pub fn response_marks_goal_complete(text: &str) -> bool {
    text.lines().any(|line| {
        let trimmed = line.trim();
        trimmed.eq_ignore_ascii_case("GOAL_COMPLETE")
            || trimmed.eq_ignore_ascii_case("<GOAL_COMPLETE/>")
            || trimmed
                .get(.."GOAL_COMPLETE:".len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("GOAL_COMPLETE:"))
    })
}

fn summarize_reply(text: &str) -> String {
    let t = text.trim();
    if t.len() <= 400 {
        return t.into();
    }
    let mut end = 400;
    while !t.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &t[..end])
}

fn emit_goal_updated(state: &AppState, goal: &GoalRecord) {
    state.hub.emit_session_event(
        &goal.session_id,
        None,
        events::GOAL_UPDATED,
        serde_json::to_value(goal).unwrap_or(json!({})),
    );
}

fn store_err(e: eyre::Report) -> RpcError {
    RpcError::internal(e.to_string())
}

struct InFlightClear<'a> {
    runner: &'a GoalRunner,
    goal_id: String,
}

impl Drop for InFlightClear<'_> {
    fn drop(&mut self) {
        self.runner.release(&self.goal_id);
    }
}

struct HubTurnClear {
    state: Arc<AppState>,
    session_id: String,
    turn_id: String,
    active: bool,
}

impl Drop for HubTurnClear {
    fn drop(&mut self) {
        if self.active
            && let Ok(rt) = tokio::runtime::Handle::try_current()
        {
            let state = self.state.clone();
            let session_id = std::mem::take(&mut self.session_id);
            let turn_id = std::mem::take(&mut self.turn_id);
            rt.spawn(async move {
                state.hub.finish_turn(&session_id, &turn_id).await;
            });
        }
    }
}

fn check_goal_owner_access(
    state: &AppState,
    sess: &SessionSummary,
) -> Result<Option<&'static str>, RpcError> {
    let owner = state
        .store
        .get_user(&sess.owner_user_id)
        .map_err(store_err)?;
    if !state.config.solo_mode && owner.is_none() {
        return Ok(Some("goal owner account no longer exists"));
    }
    let owner_is_admin = owner.as_ref().is_some_and(|u| u.role == UserRole::Admin);
    if sess.permission_profile == PermissionProfile::Full
        && !state.config.solo_mode
        && !owner_is_admin
    {
        return Ok(Some(
            "goal owner no longer holds admin authority for full permission profile",
        ));
    }
    if let Some(tws_id) = sess.team_workspace_id.as_deref() {
        let Some(user) = owner else {
            return Ok(Some("goal owner account no longer exists"));
        };
        let actor = TeamActor {
            user_id: &user.id,
            created_ms: user.created_at.timestamp_millis(),
        };
        match state
            .store
            .effective_grant_for_user(actor, tws_id)
            .map_err(map_team_err)?
        {
            Some(grant) if grant.seat.can_write() => {}
            Some(_) => {
                return Ok(Some(
                    "goal owner no longer has write access to team workspace",
                ));
            }
            None => {
                return Ok(Some("goal owner access to team workspace was revoked"));
            }
        }
    }
    Ok(None)
}

/// Advance `goal_id` by one turn on its bound session using `state.backend`.
pub async fn run_goal_once(
    state: &Arc<AppState>,
    goal_id: &str,
    shutdown_rx: Option<&mut watch::Receiver<bool>>,
) -> Result<GoalRecord, RpcError> {
    if !state.goals.claim(goal_id) {
        return Err(RpcError::conflict("goal turn is already running"));
    }
    let _clear = InFlightClear {
        runner: &state.goals,
        goal_id: goal_id.to_string(),
    };
    execute_goal_turn(state, goal_id, shutdown_rx).await
}

async fn execute_goal_turn(
    state: &Arc<AppState>,
    goal_id: &str,
    shutdown_rx: Option<&mut watch::Receiver<bool>>,
) -> Result<GoalRecord, RpcError> {
    let goal = state
        .store
        .get_goal(goal_id)
        .map_err(store_err)?
        .ok_or_else(|| RpcError::not_found(format!("goal not found: {goal_id}")))?;
    if goal.status != GoalStatus::Active {
        return Err(RpcError::conflict(format!(
            "goal `{}` is `{}`; resume it before running",
            goal.id,
            goal.status.as_str()
        )));
    }
    if goal.turns_run >= goal.max_turns {
        let done = state
            .store
            .record_goal_turn_success(
                &goal.id,
                goal.last_summary.as_deref().unwrap_or("max_turns reached"),
                true,
            )
            .map_err(store_err)?
            .unwrap_or(goal);
        emit_goal_updated(state, &done);
        return Ok(done);
    }

    let sess = state
        .store
        .get_session(&goal.session_id)
        .map_err(store_err)?
        .ok_or_else(|| RpcError::not_found(format!("session not found: {}", goal.session_id)))?;

    if let Some(reason) = check_goal_owner_access(state, &sess)? {
        let failed = state
            .store
            .record_goal_turn_error(&goal.id, reason)
            .map_err(store_err)?
            .unwrap_or(goal);
        emit_goal_updated(state, &failed);
        return Err(RpcError::permission_denied(reason));
    }

    let turn_id = format!("trn_{}", Uuid::now_v7().simple());
    let slot_handle = TurnHandle::new(turn_id.clone());
    if let Err(msg) = state
        .hub
        .register_turn(
            &sess.session_id,
            &sess.owner_user_id,
            sess.team_workspace_id.clone(),
            slot_handle.clone(),
        )
        .await
    {
        return Err(RpcError::conflict(msg));
    }

    let mut hub_clear = HubTurnClear {
        state: state.clone(),
        session_id: sess.session_id.clone(),
        turn_id: turn_id.clone(),
        active: true,
    };

    let run_res =
        run_registered_goal_turn(state, &goal, &sess, &turn_id, &slot_handle, shutdown_rx).await;
    hub_clear.active = false;
    state.hub.finish_turn(&sess.session_id, &turn_id).await;
    let outcome = run_res?;

    let updated = match outcome {
        Some(Ok(text)) => state
            .store
            .record_goal_turn_success(
                &goal.id,
                &summarize_reply(&text),
                response_marks_goal_complete(&text),
            )
            .map_err(store_err)?
            .unwrap_or(goal),
        Some(Err(err)) => {
            let Some(current) = state.store.get_goal(&goal.id).map_err(store_err)? else {
                return Ok(goal);
            };
            if matches!(current.status, GoalStatus::Paused | GoalStatus::Cancelled) {
                return Ok(current);
            }
            state
                .store
                .record_goal_turn_error(&goal.id, &err)
                .map_err(store_err)?
                .unwrap_or(current)
        }
        None => {
            let Some(current) = state.store.get_goal(&goal.id).map_err(store_err)? else {
                return Ok(goal);
            };
            if matches!(current.status, GoalStatus::Paused | GoalStatus::Cancelled) {
                return Ok(current);
            }
            state
                .store
                .record_goal_turn_error(&goal.id, "goal turn ended without terminal event")
                .map_err(store_err)?
                .unwrap_or(current)
        }
    };
    emit_goal_updated(state, &updated);
    Ok(updated)
}

async fn run_registered_goal_turn(
    state: &Arc<AppState>,
    goal: &GoalRecord,
    sess: &SessionSummary,
    turn_id: &str,
    slot_handle: &TurnHandle,
    mut shutdown_rx: Option<&mut watch::Receiver<bool>>,
) -> Result<Option<Result<String, String>>, RpcError> {
    if slot_handle.is_cancelled() {
        return Ok(Some(Err("turn interrupted".into())));
    }
    let prompt_input = format!(
        "[Goal: {} (turn {}/{})]\n{}\n\nInclude GOAL_COMPLETE on its own line in your final response when finished.",
        goal.title,
        goal.turns_run + 1,
        goal.max_turns,
        goal.prompt
    );
    let history = state
        .store
        .list_messages_after(&sess.session_id, 0)
        .map_err(store_err)?;
    state
        .store
        .append_message(
            &sess.session_id,
            Some(turn_id),
            "user",
            &prompt_input,
            None,
            &[],
            &[],
            None,
        )
        .map_err(store_err)?;

    let profile = state
        .store
        .get_profile(&sess.profile_id)
        .map_err(store_err)?;
    let mut routes = state
        .store
        .list_llm_routes(&sess.profile_id)
        .unwrap_or_default();
    let llm_route = if routes.is_empty() {
        None
    } else {
        Some(routes.remove(0))
    };
    // Re-check the owner's LIVE role on every scheduled goal turn so a demoted admin
    // cannot retain Stdio MCP connectors (Full permission is already blocked & marked
    // Failed before append_message in `check_goal_owner_access`).
    let owner_is_admin = state
        .store
        .get_user(&sess.owner_user_id)
        .map_err(store_err)?
        .is_some_and(|u| u.role == UserRole::Admin);
    let can_use_privileged = state.config.solo_mode || owner_is_admin;
    let mcp_connectors = state
        .store
        .list_mcp_connectors(&sess.profile_id)
        .unwrap_or_default()
        .into_iter()
        .filter(|c| can_use_privileged || !matches!(c.transport, McpTransport::Stdio { .. }))
        .collect();

    let (ev_tx, mut ev_rx) = mpsc::channel::<TurnEvent>(128);
    let req = TurnRequest {
        session_id: sess.session_id.clone(),
        turn_id: turn_id.to_string(),
        workspace_root: goal.workspace_root.clone(),
        input: prompt_input,
        media: Vec::new(),
        actor_user_id: Some(sess.owner_user_id.clone()),
        actor_is_admin: owner_is_admin,
        history,
        permission_profile: sess.permission_profile,
        approval_scopes: Vec::new(),
        allow_saved_approval_scopes: false,
        allow_user_questions: false,
        model: sess
            .model
            .clone()
            .or_else(|| profile.as_ref().and_then(|p| p.default_model.clone())),
        effort: sess
            .effort
            .clone()
            .or_else(|| profile.as_ref().and_then(|p| p.default_effort.clone())),
        llm_route,
        fallback_routes: routes,
        mcp_connectors,
    };

    let backend_handle = state
        .backend
        .start_turn(req, ev_tx)
        .await
        .map_err(store_err)?;
    let mut forwarded_cancel = slot_handle.is_cancelled();
    if forwarded_cancel {
        backend_handle.cancel();
    }

    let (mut acc, mut outcome) = (String::new(), None::<Result<String, String>>);
    loop {
        if shutdown_rx.as_ref().is_some_and(|rx| *rx.borrow()) {
            slot_handle.cancel();
            backend_handle.cancel();
            outcome = Some(Err("server shutting down".into()));
            break;
        }
        let ev = tokio::select! {
            ev = ev_rx.recv() => ev,
            _ = slot_handle.cancelled(), if !forwarded_cancel => {
                forwarded_cancel = true;
                backend_handle.cancel();
                continue;
            }
            should_stop = async {
                match shutdown_rx.as_mut() {
                    Some(rx) => rx.changed().await.is_err() || *rx.borrow(),
                    None => std::future::pending().await,
                }
            } => {
                if should_stop {
                    slot_handle.cancel();
                    backend_handle.cancel();
                    outcome = Some(Err("server shutting down".into()));
                    break;
                }
                continue;
            }
        };
        let Some(ev) = ev else {
            break;
        };
        match ev {
            TurnEvent::Started => state.hub.emit_session_event(
                &sess.session_id,
                Some(turn_id),
                events::TURN_STARTED,
                json!({ "turn_id": turn_id, "goal_id": goal.id }),
            ),
            TurnEvent::MessageDelta { delta } => {
                acc.push_str(&delta);
                state.hub.emit_session_event(
                    &sess.session_id,
                    Some(turn_id),
                    events::MESSAGE_DELTA,
                    json!({ "delta": delta }),
                );
            }
            TurnEvent::ReasoningDelta { delta } => state.hub.emit_session_event(
                &sess.session_id,
                Some(turn_id),
                events::MESSAGE_REASONING_DELTA,
                json!({ "delta": delta }),
            ),
            TurnEvent::ToolStarted {
                tool_call_id,
                name,
                arguments,
            } => state.hub.emit_session_event(
                &sess.session_id,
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
                &sess.session_id,
                Some(turn_id),
                events::TOOL_COMPLETED,
                json!({ "tool_call_id": tool_call_id, "name": name, "output": output, "is_error": is_error }),
            ),
            TurnEvent::ApprovalRequested(approval) => {
                let request_id = approval.request_id.clone();
                let tool_name = approval.tool_name.clone();
                let _ = state
                    .backend
                    .respond_approval(&sess.session_id, &request_id, ApprovalDecision::Deny)
                    .await;
                state.hub.emit_session_event(
                    &sess.session_id,
                    Some(turn_id),
                    events::APPROVAL_DECIDED,
                    json!({
                        "request_id": request_id,
                        "decision": ApprovalDecision::Deny,
                        "reason": format!("autonomous goal denied approval for `{tool_name}`"),
                    }),
                );
            }
            TurnEvent::UserQuestionRequested(question) => {
                let request_id = question.request_id.clone();
                let _ = state
                    .backend
                    .respond_user_question(
                        &sess.session_id,
                        &request_id,
                        json!({ "error": "autonomous goal cannot answer interactive user questions" }),
                    )
                    .await;
                state.hub.emit_session_event(
                    &sess.session_id,
                    Some(turn_id),
                    events::USER_QUESTION_CANCELLED,
                    json!({
                        "request_id": request_id,
                        "reason": "autonomous goal cannot answer interactive user questions",
                    }),
                );
            }
            TurnEvent::ModelResponse {
                iteration,
                stop_reason,
                tool_calls,
                usage,
            } => state.hub.emit_session_event(
                &sess.session_id,
                Some(turn_id),
                events::MODEL_RESPONSE,
                json!({
                    "iteration": iteration,
                    "stop_reason": stop_reason,
                    "tool_calls": tool_calls,
                    "usage": usage,
                }),
            ),
            TurnEvent::Completed {
                content,
                reasoning,
                tool_calls,
                usage,
            } => {
                let text = if content.is_empty() { acc.clone() } else { content };
                if state.store.append_message(
                    &sess.session_id,
                    Some(turn_id),
                    "assistant",
                    &text,
                    reasoning.as_deref(),
                    &tool_calls,
                    &[],
                    usage.as_ref(),
                ).is_err() {
                    let message = state.report_unsaved_reply(&sess.session_id, turn_id, usage.as_ref());
                    outcome = Some(Err(message.into()));
                    break;
                }
                state.hub.emit_session_event(
                    &sess.session_id,
                    Some(turn_id),
                    events::TURN_COMPLETED,
                    json!({ "turn_id": turn_id, "usage": usage }),
                );
                outcome = Some(Ok(text));
                break;
            }
            TurnEvent::Error {
                message,
                tool_calls,
                usage,
            } => {
                if !tool_calls.is_empty() || !acc.trim().is_empty() {
                    let _ = state.store.append_message(
                        &sess.session_id,
                        Some(turn_id),
                        "assistant",
                        &acc,
                        None,
                        &tool_calls,
                        &[],
                        usage.as_ref(),
                    );
                } else if let Some(usage) = &usage {
                    let _ = state.store.set_turn_usage(&sess.session_id, turn_id, usage);
                }
                state.hub.emit_session_event(
                    &sess.session_id,
                    Some(turn_id),
                    events::TURN_ERROR,
                    json!({ "turn_id": turn_id, "message": message, "usage": usage }),
                );
                outcome = Some(Err(message));
                break;
            }
            _ => {}
        }
    }
    Ok(outcome)
}

fn authorize_goal(
    state: &AppState,
    identity: &AuthIdentity,
    goal: &GoalRecord,
    write: bool,
) -> Result<(), RpcError> {
    if let Some(sess) = state
        .store
        .get_session(&goal.session_id)
        .map_err(store_err)?
    {
        return if write {
            authorize_session_write(state, identity, &sess)
        } else {
            authorize_session_read(state, identity, &sess)
        };
    }
    if identity.is_admin() || goal.profile_id == identity.user.id {
        Ok(())
    } else {
        Err(RpcError::permission_denied("access to goal denied"))
    }
}

fn load_goal(
    state: &AppState,
    identity: &AuthIdentity,
    goal_id: &str,
    write: bool,
) -> Result<GoalRecord, RpcError> {
    let goal = state
        .store
        .get_goal(goal_id)
        .map_err(store_err)?
        .ok_or_else(|| RpcError::not_found(format!("goal not found: {goal_id}")))?;
    authorize_goal(state, identity, &goal, write)?;
    Ok(goal)
}

pub async fn handle_goal_list(
    state: &Arc<AppState>,
    identity: &AuthIdentity,
    p: GoalListParams,
) -> Result<Value, RpcError> {
    let visible: Vec<GoalRecord> = state
        .store
        .list_goals(p.profile_id.as_deref(), p.status)
        .map_err(store_err)?
        .into_iter()
        .filter(|g| authorize_goal(state, identity, g, false).is_ok())
        .collect();
    Ok(serde_json::to_value(GoalListResult { goals: visible }).unwrap_or(json!({})))
}

pub async fn handle_goal_create(
    state: &Arc<AppState>,
    identity: &AuthIdentity,
    p: GoalCreateParams,
) -> Result<Value, RpcError> {
    let profile_id = p.profile_id.unwrap_or_else(|| identity.user.id.clone());
    if !identity.is_admin() && profile_id != identity.user.id {
        return Err(RpcError::permission_denied(
            "cannot create goal for another user",
        ));
    }
    let (workspace_root, session_id) = if let Some(sid) =
        p.session_id.as_deref().filter(|s| !s.trim().is_empty())
    {
        let sess = state
            .store
            .get_session(sid)
            .map_err(store_err)?
            .ok_or_else(|| RpcError::not_found(format!("session not found: {sid}")))?;
        authorize_session_write(state, identity, &sess)?;
        (sess.workspace_root, sess.session_id)
    } else {
        let (ws, team_ws_id) = if let Some(tws) = p
            .team_workspace_id
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            match state
                .store
                .effective_grant_for_user(identity.team_actor(), tws)
                .map_err(map_team_err)?
            {
                Some(g) if g.seat.can_write() => (
                    g.workspace_root.to_string_lossy().to_string(),
                    Some(tws.to_string()),
                ),
                Some(_) => {
                    return Err(RpcError::permission_denied(
                        "reviewer seat is read-only; editor or owner seat required",
                    ));
                }
                None => return Err(RpcError::permission_denied("no access to team workspace")),
            }
        } else if state.config.solo_mode || identity.is_admin() {
            let ws = p
                .workspace_root
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| state.config.default_workspace.to_string_lossy().to_string());
            (ws, None)
        } else {
            let (ws, resolved_tws) = crate::rpc::resolve_non_admin_workspace_root(
                state,
                identity,
                p.workspace_root.as_deref(),
                true,
            )?;
            if let Some(ref tws) = resolved_tws {
                match state
                    .store
                    .effective_grant_for_user(identity.team_actor(), tws)
                    .map_err(map_team_err)?
                {
                    Some(g) if g.seat.can_write() => {}
                    Some(_) => {
                        return Err(RpcError::permission_denied(
                            "reviewer seat is read-only; editor or owner seat required",
                        ));
                    }
                    None => return Err(RpcError::permission_denied("no access to team workspace")),
                }
            }
            (ws, resolved_tws)
        };
        let (sess, _) = state
            .store
            .open_or_create_session(
                None,
                &identity.user.id,
                &profile_id,
                &ws,
                team_ws_id.as_deref(),
                Some(&format!("Goal: {}", p.title.trim())),
            )
            .map_err(store_err)?;
        (ws, sess.session_id)
    };
    let existing_goals = state
        .store
        .list_goals(Some(&profile_id), None)
        .map_err(store_err)?;
    if existing_goals.len() >= MAX_GOALS_PER_PROFILE {
        return Err(RpcError::invalid_params(format!(
            "profile goal limit reached ({MAX_GOALS_PER_PROFILE}); delete old goals before creating more"
        )));
    }
    let goal = state
        .store
        .create_goal(
            &profile_id,
            &workspace_root,
            &p.title,
            &p.prompt,
            &session_id,
            p.max_turns,
            p.interval_secs,
            p.cron_expr.as_deref(),
        )
        .map_err(|e| RpcError::invalid_params(e.to_string()))?;
    emit_goal_updated(state, &goal);
    state.goals.notify();
    Ok(json!({ "goal": goal }))
}

pub async fn handle_goal_get(
    state: &Arc<AppState>,
    identity: &AuthIdentity,
    p: GoalIdParams,
) -> Result<Value, RpcError> {
    let goal = load_goal(state, identity, &p.goal_id, false)?;
    Ok(json!({ "goal": goal }))
}

pub async fn handle_goal_update(
    state: &Arc<AppState>,
    identity: &AuthIdentity,
    p: GoalUpdateParams,
) -> Result<Value, RpcError> {
    let _ = load_goal(state, identity, &p.goal_id, true)?;
    let updated = state
        .store
        .update_goal(
            &p.goal_id,
            GoalPatch {
                title: p.title.as_deref(),
                prompt: p.prompt.as_deref(),
                status: p.status,
                max_turns: p.max_turns,
                interval_secs: p.interval_secs,
                cron_expr: p.cron_expr.as_ref().map(|o| o.as_deref()),
            },
        )
        .map_err(|e| RpcError::invalid_params(e.to_string()))?
        .ok_or_else(|| RpcError::not_found(format!("goal not found: {}", p.goal_id)))?;
    if matches!(updated.status, GoalStatus::Paused | GoalStatus::Cancelled) {
        let _ = state.hub.interrupt_turn(&updated.session_id, None).await;
    } else if updated.status == GoalStatus::Active {
        state.goals.notify();
    }
    emit_goal_updated(state, &updated);
    Ok(json!({ "goal": updated }))
}

pub async fn handle_goal_run_now(
    state: &Arc<AppState>,
    identity: &AuthIdentity,
    p: GoalIdParams,
) -> Result<Value, RpcError> {
    let _ = load_goal(state, identity, &p.goal_id, true)?;
    let updated = run_goal_once(state, &p.goal_id, None).await?;
    Ok(json!({ "goal": updated }))
}

pub async fn handle_goal_delete(
    state: &Arc<AppState>,
    identity: &AuthIdentity,
    p: GoalIdParams,
) -> Result<Value, RpcError> {
    let existing = load_goal(state, identity, &p.goal_id, true)?;
    let _ = state.hub.interrupt_turn(&existing.session_id, None).await;
    let deleted = state.store.delete_goal(&p.goal_id).map_err(store_err)?;
    Ok(json!({ "deleted": deleted, "goal_id": p.goal_id }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ServerConfig;
    use crate::backend::{TurnBackend, TurnHandle};
    use crate::rpc::dispatch;
    use async_trait::async_trait;
    use octos_store::Store;
    use octos_ui_protocol::{ApprovalDecision, TeamSeat, ToolStatusItem, UserRole, methods};
    use std::sync::atomic::{AtomicU32, Ordering};

    struct MockGoalBackend(AtomicU32);

    #[async_trait]
    impl TurnBackend for MockGoalBackend {
        async fn start_turn(
            &self,
            req: TurnRequest,
            events: mpsc::Sender<TurnEvent>,
        ) -> eyre::Result<TurnHandle> {
            let n = self.0.fetch_add(1, Ordering::SeqCst) + 1;
            let handle = TurnHandle::new(req.turn_id);
            tokio::spawn(async move {
                let _ = events.send(TurnEvent::Started).await;
                let reply = format!("Progress step #{n}");
                let _ = events
                    .send(TurnEvent::MessageDelta {
                        delta: reply.clone(),
                    })
                    .await;
                let _ = events
                    .send(TurnEvent::Completed {
                        content: reply,
                        reasoning: None,
                        tool_calls: Vec::new(),
                        usage: None,
                    })
                    .await;
            });
            Ok(handle)
        }
        async fn respond_approval(
            &self,
            _: &str,
            _: &str,
            _: ApprovalDecision,
        ) -> eyre::Result<()> {
            Ok(())
        }
        async fn respond_user_question(&self, _: &str, _: &str, _: Value) -> eyre::Result<()> {
            Ok(())
        }
        async fn list_builtin_tools(&self) -> Vec<ToolStatusItem> {
            Vec::new()
        }
    }

    fn mk_state() -> (tempfile::TempDir, Arc<AppState>) {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("workspace");
        std::fs::create_dir_all(&ws).unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let cfg = ServerConfig::new("127.0.0.1:0".parse().unwrap(), false, ws);
        (
            dir,
            AppState::new(cfg, store, Arc::new(MockGoalBackend(AtomicU32::new(0)))),
        )
    }

    fn mk_id(user: octos_ui_protocol::UserRecord) -> AuthIdentity {
        AuthIdentity {
            user,
            is_admin_token: false,
            raw_token: None,
        }
    }

    #[tokio::test]
    async fn assistant_write_failure_does_not_advance_goal() {
        let (dir, st) = mk_state();
        let id = mk_id(
            st.store
                .create_user("owner@example.com", "Owner", UserRole::Admin)
                .unwrap(),
        );
        let created = dispatch(
            &st,
            &id,
            methods::GOAL_CREATE,
            json!({"title":"Plan", "prompt":"Write a plan", "max_turns":1}),
        )
        .await
        .unwrap();
        let goal: GoalRecord = serde_json::from_value(created["goal"].clone()).unwrap();
        crate::reject_assistant_inserts(dir.path());
        let mut events = st.hub.subscribe_events();
        let failed = run_goal_once(&st, &goal.id, None).await.unwrap();
        assert_eq!(failed.status, GoalStatus::Failed);
        assert_eq!(failed.turns_run, 0);
        assert!(failed.last_error.unwrap().contains("save"));
        let mut errors = 0;
        while let Ok(event) = events.try_recv() {
            match event.notification.method.as_str() {
                events::TURN_COMPLETED => panic!("unsaved turn reported success"),
                events::TURN_ERROR => errors += 1,
                _ => {}
            }
        }
        assert_eq!(errors, 1);
        assert!(!st.hub.turn_state(&goal.session_id).await.running);
    }

    #[tokio::test]
    async fn goal_rpc_lifecycle_pause_resume_and_reaches_max_turns() {
        let (_dir, st) = mk_state();
        let id = mk_id(
            st.store
                .create_user("owner@example.com", "Owner", UserRole::Admin)
                .unwrap(),
        );
        let created = dispatch(&st, &id, methods::GOAL_CREATE,
            json!({ "title": "Ship tests", "prompt": "Write tests", "max_turns": 2, "cron_expr": "0 9 * * *" }))
            .await.unwrap();
        let goal: GoalRecord = serde_json::from_value(created["goal"].clone()).unwrap();
        assert_eq!(
            (goal.status, goal.turns_run, goal.cron_expr.as_deref()),
            (GoalStatus::Active, 0, Some("0 9 * * *"))
        );

        let listed: GoalListResult = serde_json::from_value(
            dispatch(&st, &id, methods::GOAL_LIST, json!({}))
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(listed.goals.len(), 1);

        // Pause blocks run_now
        dispatch(
            &st,
            &id,
            methods::GOAL_UPDATE,
            json!({ "goal_id": goal.id, "status": "paused" }),
        )
        .await
        .unwrap();
        assert_eq!(
            dispatch(
                &st,
                &id,
                methods::GOAL_RUN_NOW,
                json!({ "goal_id": goal.id })
            )
            .await
            .unwrap_err()
            .code,
            -32004
        );

        // Resume + run 2 turns -> auto-completed at max_turns
        dispatch(
            &st,
            &id,
            methods::GOAL_UPDATE,
            json!({ "goal_id": goal.id, "status": "active" }),
        )
        .await
        .unwrap();
        let r1 = dispatch(
            &st,
            &id,
            methods::GOAL_RUN_NOW,
            json!({ "goal_id": goal.id }),
        )
        .await
        .unwrap();
        assert_eq!(
            (
                r1["goal"]["turns_run"].as_u64(),
                r1["goal"]["status"].as_str()
            ),
            (Some(1), Some("active"))
        );
        let r2 = dispatch(
            &st,
            &id,
            methods::GOAL_RUN_NOW,
            json!({ "goal_id": goal.id }),
        )
        .await
        .unwrap();
        assert_eq!(
            (
                r2["goal"]["turns_run"].as_u64(),
                r2["goal"]["status"].as_str(),
                r2["goal"]["last_summary"].as_str()
            ),
            (Some(2), Some("completed"), Some("Progress step #2"))
        );
        assert_eq!(
            dispatch(
                &st,
                &id,
                methods::GOAL_DELETE,
                json!({ "goal_id": goal.id })
            )
            .await
            .unwrap()["deleted"],
            true
        );
    }

    #[tokio::test]
    async fn goal_rpc_blocks_reviewer_writes_and_allows_reads() {
        let (_dir, st) = mk_state();
        let owner = st
            .store
            .create_user("owner@example.com", "Owner", UserRole::Admin)
            .unwrap();
        let rev = st
            .store
            .create_user("rev@example.com", "Rev", UserRole::User)
            .unwrap();
        st.store.set_team_owner(&owner.id).unwrap();
        let tws = st
            .store
            .create_team_workspace(&owner.id, "Team", None)
            .unwrap();
        let (_, tok) = st
            .store
            .create_invitation(&owner.id, &rev.email, &tws.workspace_id, TeamSeat::Reviewer)
            .unwrap();
        let (owner_id, rev_id) = (mk_id(owner), mk_id(rev.clone()));
        st.store
            .accept_invitation(&tok, rev_id.team_actor(), &rev.email)
            .unwrap();

        assert_eq!(
            dispatch(
                &st,
                &rev_id,
                methods::GOAL_CREATE,
                json!({ "title": "No", "prompt": "No", "team_workspace_id": tws.workspace_id })
            )
            .await
            .unwrap_err()
            .code,
            -32003
        );

        let gid = dispatch(
            &st,
            &owner_id,
            methods::GOAL_CREATE,
            json!({ "title": "Audit", "prompt": "Check", "team_workspace_id": tws.workspace_id }),
        )
        .await
        .unwrap()["goal"]["id"]
            .as_str()
            .unwrap()
            .to_string();

        assert_eq!(
            dispatch(&st, &rev_id, methods::GOAL_LIST, json!({}))
                .await
                .unwrap()["goals"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            dispatch(&st, &rev_id, methods::GOAL_GET, json!({ "goal_id": gid }))
                .await
                .unwrap()["goal"]["id"],
            gid
        );
        for (m, p) in [
            (
                methods::GOAL_UPDATE,
                json!({ "goal_id": gid, "status": "paused" }),
            ),
            (methods::GOAL_RUN_NOW, json!({ "goal_id": gid })),
            (methods::GOAL_DELETE, json!({ "goal_id": gid })),
        ] {
            assert_eq!(
                dispatch(&st, &rev_id, m, p).await.unwrap_err().code,
                -32003,
                "expected deny for {m}"
            );
        }
    }

    #[test]
    fn response_marks_goal_complete_requires_standalone_marker_line() {
        assert!(!response_marks_goal_complete("Do not say GOAL_COMPLETE"));
        assert!(!response_marks_goal_complete(
            "Do not emit GOAL_COMPLETE yet"
        ));
        assert!(!response_marks_goal_complete(
            "We will print GOAL_COMPLETE: later once ready."
        ));
        assert!(!response_marks_goal_complete("GOAL_COMPLETE_NOT_YET"));
        assert!(!response_marks_goal_complete(
            "Do not output <GOAL_COMPLETE/> yet"
        ));

        assert!(response_marks_goal_complete("GOAL_COMPLETE"));
        assert!(response_marks_goal_complete(
            "All checks passed.\n  goal_complete  \n"
        ));
        assert!(response_marks_goal_complete(
            "Summary above.\nGOAL_COMPLETE: shipped PR"
        ));
        assert!(response_marks_goal_complete("goal_complete: done"));
        assert!(response_marks_goal_complete("Done.\n<GOAL_COMPLETE/>"));
    }

    #[tokio::test]
    async fn autonomous_goal_auto_denies_approval_without_deadlock() {
        use octos_ui_protocol::PendingApproval;
        use std::collections::HashMap;
        use tokio::sync::oneshot;

        struct ApprovalBackend {
            pending: Mutex<HashMap<String, oneshot::Sender<ApprovalDecision>>>,
            decisions: Mutex<Vec<ApprovalDecision>>,
        }

        #[async_trait]
        impl TurnBackend for ApprovalBackend {
            async fn start_turn(
                &self,
                req: TurnRequest,
                events: mpsc::Sender<TurnEvent>,
            ) -> eyre::Result<TurnHandle> {
                let handle = TurnHandle::new(req.turn_id.clone());
                let (tx, rx) = oneshot::channel();
                let request_id = "apr_test_1".to_string();
                self.pending.lock().unwrap().insert(request_id.clone(), tx);
                let sid = req.session_id.clone();
                let tid = req.turn_id.clone();
                tokio::spawn(async move {
                    let _ = events.send(TurnEvent::Started).await;
                    let _ = events
                        .send(TurnEvent::ApprovalRequested(PendingApproval {
                            request_id: request_id.clone(),
                            session_id: sid,
                            turn_id: tid,
                            tool_name: "exec_command".into(),
                            summary: "Run shell".into(),
                            input: json!({ "cmd": "rm -rf /" }),
                            created_at: Utc::now(),
                        }))
                        .await;
                    let decision = rx.await.expect("approval sender must not be dropped");
                    let content = if decision == ApprovalDecision::Deny {
                        "Tool denied; wrapping up.\nGOAL_COMPLETE"
                    } else {
                        "Unexpected allow"
                    };
                    let _ = events
                        .send(TurnEvent::Completed {
                            content: content.into(),
                            reasoning: None,
                            tool_calls: Vec::new(),
                            usage: None,
                        })
                        .await;
                });
                Ok(handle)
            }

            async fn respond_approval(
                &self,
                _session_id: &str,
                request_id: &str,
                decision: ApprovalDecision,
            ) -> eyre::Result<()> {
                self.decisions.lock().unwrap().push(decision);
                if let Some(tx) = self.pending.lock().unwrap().remove(request_id) {
                    let _ = tx.send(decision);
                }
                Ok(())
            }

            async fn respond_user_question(&self, _: &str, _: &str, _: Value) -> eyre::Result<()> {
                Ok(())
            }

            async fn list_builtin_tools(&self) -> Vec<ToolStatusItem> {
                Vec::new()
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("workspace");
        std::fs::create_dir_all(&ws).unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let cfg = ServerConfig::new("127.0.0.1:0".parse().unwrap(), false, ws);
        let backend = Arc::new(ApprovalBackend {
            pending: Mutex::new(HashMap::new()),
            decisions: Mutex::new(Vec::new()),
        });
        let st = AppState::new(cfg, store, backend.clone());

        let id = mk_id(
            st.store
                .create_user("owner@example.com", "Owner", UserRole::Admin)
                .unwrap(),
        );
        let created = dispatch(
            &st,
            &id,
            methods::GOAL_CREATE,
            json!({ "title": "Check repo", "prompt": "Run checks", "max_turns": 3 }),
        )
        .await
        .unwrap();
        let goal: GoalRecord = serde_json::from_value(created["goal"].clone()).unwrap();

        let updated =
            tokio::time::timeout(Duration::from_secs(2), run_goal_once(&st, &goal.id, None))
                .await
                .expect("autonomous goal turn must not deadlock on ApprovalRequested")
                .unwrap();

        assert_eq!(updated.status, GoalStatus::Completed);
        assert_eq!(updated.turns_run, 1);
        assert_eq!(
            *backend.decisions.lock().unwrap(),
            vec![ApprovalDecision::Deny]
        );
    }

    #[tokio::test]
    async fn busy_session_skips_without_duplicating_messages_or_starting_backend() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("workspace");
        std::fs::create_dir_all(&ws).unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let cfg = ServerConfig::new("127.0.0.1:0".parse().unwrap(), false, ws);
        let backend = Arc::new(MockGoalBackend(AtomicU32::new(0)));
        let st = AppState::new(cfg, store, backend.clone());

        let user = st
            .store
            .create_user("owner@example.com", "Owner", UserRole::Admin)
            .unwrap();
        let id = mk_id(user.clone());
        let created = dispatch(
            &st,
            &id,
            methods::GOAL_CREATE,
            json!({ "title": "Busy test", "prompt": "Ping", "max_turns": 5 }),
        )
        .await
        .unwrap();
        let goal: GoalRecord = serde_json::from_value(created["goal"].clone()).unwrap();

        // Simulate an active interactive turn already occupying the session.
        let existing = TurnHandle::new("trn_active_user");
        st.hub
            .register_turn(&goal.session_id, &user.id, None, existing)
            .await
            .unwrap();

        for _ in 0..3 {
            let err = run_goal_once(&st, &goal.id, None).await.unwrap_err();
            assert_eq!(err.code, -32004);
        }

        assert_eq!(backend.0.load(Ordering::SeqCst), 0);
        assert!(
            st.store
                .list_messages_after(&goal.session_id, 0)
                .unwrap()
                .is_empty(),
            "busy skip must not persist duplicate goal user messages"
        );
    }

    #[tokio::test]
    async fn paused_and_cancelled_goals_keep_status_on_interrupt() {
        struct BlockingBackend {
            started: Arc<Notify>,
        }

        #[async_trait]
        impl TurnBackend for BlockingBackend {
            async fn start_turn(
                &self,
                req: TurnRequest,
                events: mpsc::Sender<TurnEvent>,
            ) -> eyre::Result<TurnHandle> {
                let handle = TurnHandle::new(req.turn_id);
                let task_handle = handle.clone();
                let started = self.started.clone();
                tokio::spawn(async move {
                    let _ = events.send(TurnEvent::Started).await;
                    started.notify_one();
                    task_handle.cancelled().await;
                    let _ = events
                        .send(TurnEvent::Error {
                            message: "turn interrupted".into(),
                            tool_calls: Vec::new(),
                            usage: None,
                        })
                        .await;
                });
                Ok(handle)
            }
            async fn respond_approval(
                &self,
                _: &str,
                _: &str,
                _: ApprovalDecision,
            ) -> eyre::Result<()> {
                Ok(())
            }
            async fn respond_user_question(&self, _: &str, _: &str, _: Value) -> eyre::Result<()> {
                Ok(())
            }
            async fn list_builtin_tools(&self) -> Vec<ToolStatusItem> {
                Vec::new()
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("workspace");
        std::fs::create_dir_all(&ws).unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let cfg = ServerConfig::new("127.0.0.1:0".parse().unwrap(), false, ws);
        let started = Arc::new(Notify::new());
        let st = AppState::new(
            cfg,
            store,
            Arc::new(BlockingBackend {
                started: started.clone(),
            }),
        );
        let id = mk_id(
            st.store
                .create_user("owner@example.com", "Owner", UserRole::Admin)
                .unwrap(),
        );
        let created = dispatch(
            &st,
            &id,
            methods::GOAL_CREATE,
            json!({ "title": "Long run", "prompt": "Work", "max_turns": 5 }),
        )
        .await
        .unwrap();
        let goal: GoalRecord = serde_json::from_value(created["goal"].clone()).unwrap();

        for target_status in [GoalStatus::Paused, GoalStatus::Cancelled] {
            // Ensure active before running
            dispatch(
                &st,
                &id,
                methods::GOAL_UPDATE,
                json!({ "goal_id": goal.id, "status": "active" }),
            )
            .await
            .unwrap();

            let st_cl = st.clone();
            let gid = goal.id.clone();
            let task = tokio::spawn(async move { run_goal_once(&st_cl, &gid, None).await });

            started.notified().await;
            dispatch(
                &st,
                &id,
                methods::GOAL_UPDATE,
                json!({ "goal_id": goal.id, "status": target_status.as_str() }),
            )
            .await
            .unwrap();

            let result = tokio::time::timeout(Duration::from_secs(2), task)
                .await
                .expect("goal turn must exit promptly on interrupt")
                .unwrap()
                .unwrap();
            assert_eq!(result.status, target_status);
            assert!(result.last_error.is_none());

            let stored = st.store.get_goal(&goal.id).unwrap().unwrap();
            assert_eq!(stored.status, target_status);
            assert!(stored.last_error.is_none());
        }
    }

    #[tokio::test]
    async fn revoked_owner_or_team_seat_fails_scheduled_goal_without_running() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("workspace");
        std::fs::create_dir_all(&ws).unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let cfg = ServerConfig::new("127.0.0.1:0".parse().unwrap(), false, ws);
        let backend = Arc::new(MockGoalBackend(AtomicU32::new(0)));
        let st = AppState::new(cfg, store, backend.clone());

        let owner = st
            .store
            .create_user("owner@example.com", "Owner", UserRole::Admin)
            .unwrap();
        let editor = st
            .store
            .create_user("editor@example.com", "Editor", UserRole::User)
            .unwrap();
        st.store.set_team_owner(&owner.id).unwrap();
        let tws = st
            .store
            .create_team_workspace(&owner.id, "Team", None)
            .unwrap();
        let (_, tok) = st
            .store
            .create_invitation(
                &owner.id,
                &editor.email,
                &tws.workspace_id,
                TeamSeat::Editor,
            )
            .unwrap();
        let editor_id = mk_id(editor.clone());
        let grant = st
            .store
            .accept_invitation(&tok, editor_id.team_actor(), &editor.email)
            .unwrap();

        // Editor creates a goal in the team workspace.
        let team_goal: GoalRecord = serde_json::from_value(
            dispatch(
                &st,
                &editor_id,
                methods::GOAL_CREATE,
                json!({
                    "title": "Team sync",
                    "prompt": "Check status",
                    "team_workspace_id": tws.workspace_id
                }),
            )
            .await
            .unwrap()["goal"]
                .clone(),
        )
        .unwrap();

        // Downgrade editor to reviewer -> scheduled goal must fail cleanly without running backend.
        st.store
            .set_member_seat(
                &owner.id,
                &editor.id,
                &tws.workspace_id,
                TeamSeat::Reviewer,
                Some(grant.grant_revision),
            )
            .unwrap();
        let err = run_goal_once(&st, &team_goal.id, None).await.unwrap_err();
        assert_eq!(err.code, -32003);
        assert_eq!(backend.0.load(Ordering::SeqCst), 0);
        let stored_team_goal = st.store.get_goal(&team_goal.id).unwrap().unwrap();
        assert_eq!(stored_team_goal.status, GoalStatus::Failed);
        assert!(stored_team_goal.last_error.is_some());

        // Personal goal whose owner user is deleted in non-solo mode must also fail cleanly.
        let solo_user = st
            .store
            .create_user("gone@example.com", "Gone", UserRole::User)
            .unwrap();
        let gone_id = mk_id(solo_user.clone());
        let personal_goal: GoalRecord = serde_json::from_value(
            dispatch(
                &st,
                &gone_id,
                methods::GOAL_CREATE,
                json!({ "title": "Personal", "prompt": "Do work" }),
            )
            .await
            .unwrap()["goal"]
                .clone(),
        )
        .unwrap();
        st.store.delete_user(&solo_user.id).unwrap();

        let err = run_goal_once(&st, &personal_goal.id, None)
            .await
            .unwrap_err();
        assert_eq!(err.code, -32003);
        assert_eq!(backend.0.load(Ordering::SeqCst), 0);
        let stored_personal = st.store.get_goal(&personal_goal.id).unwrap().unwrap();
        assert_eq!(stored_personal.status, GoalStatus::Failed);
        assert!(stored_personal.last_error.is_some());
    }

    #[tokio::test]
    async fn in_flight_is_released_when_goal_turn_panics() {
        struct PanicOnceBackend(AtomicU32);

        #[async_trait]
        impl TurnBackend for PanicOnceBackend {
            async fn start_turn(
                &self,
                req: TurnRequest,
                events: mpsc::Sender<TurnEvent>,
            ) -> eyre::Result<TurnHandle> {
                if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                    panic!("simulated backend panic");
                }
                let handle = TurnHandle::new(req.turn_id);
                tokio::spawn(async move {
                    let _ = events.send(TurnEvent::Started).await;
                    let _ = events
                        .send(TurnEvent::Completed {
                            content: "Recovered\nGOAL_COMPLETE".into(),
                            reasoning: None,
                            tool_calls: Vec::new(),
                            usage: None,
                        })
                        .await;
                });
                Ok(handle)
            }
            async fn respond_approval(
                &self,
                _: &str,
                _: &str,
                _: ApprovalDecision,
            ) -> eyre::Result<()> {
                Ok(())
            }
            async fn respond_user_question(&self, _: &str, _: &str, _: Value) -> eyre::Result<()> {
                Ok(())
            }
            async fn list_builtin_tools(&self) -> Vec<ToolStatusItem> {
                Vec::new()
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("workspace");
        std::fs::create_dir_all(&ws).unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let cfg = ServerConfig::new("127.0.0.1:0".parse().unwrap(), false, ws);
        let st = AppState::new(cfg, store, Arc::new(PanicOnceBackend(AtomicU32::new(0))));
        let id = mk_id(
            st.store
                .create_user("owner@example.com", "Owner", UserRole::Admin)
                .unwrap(),
        );
        let goal: GoalRecord = serde_json::from_value(
            dispatch(
                &st,
                &id,
                methods::GOAL_CREATE,
                json!({ "title": "Panic recovery", "prompt": "Run" }),
            )
            .await
            .unwrap()["goal"]
                .clone(),
        )
        .unwrap();

        let st_cl = st.clone();
        let gid = goal.id.clone();
        let join_err = tokio::spawn(async move { run_goal_once(&st_cl, &gid, None).await })
            .await
            .unwrap_err();
        assert!(join_err.is_panic());

        // Yield briefly so the spawned HubTurnClear finishes releasing the hub slot.
        tokio::task::yield_now().await;
        let recovered = run_goal_once(&st, &goal.id, None).await.unwrap();
        assert_eq!(recovered.status, GoalStatus::Completed);
    }

    #[tokio::test]
    async fn non_admin_goal_create_confines_workspace_and_rejects_arbitrary_host_paths() {
        let (dir, st) = mk_state();
        let admin = st
            .store
            .create_user("admin@example.com", "Admin", UserRole::Admin)
            .unwrap();
        let alice = st
            .store
            .create_user("alice@example.com", "Alice", UserRole::User)
            .unwrap();
        let alice_id = mk_id(alice.clone());

        // 1. Arbitrary host path rejected.
        let err = dispatch(
            &st,
            &alice_id,
            methods::GOAL_CREATE,
            json!({
                "title": "Escape",
                "prompt": "Read secrets",
                "workspace_root": dir.path().to_string_lossy()
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, -32003);

        // 2. Omitting workspace_root binds to Alice's personal workspace, NOT default_workspace.
        let created = dispatch(
            &st,
            &alice_id,
            methods::GOAL_CREATE,
            json!({ "title": "Personal", "prompt": "Work" }),
        )
        .await
        .unwrap();
        let goal: GoalRecord = serde_json::from_value(created["goal"].clone()).unwrap();
        let expected_personal = dir
            .path()
            .join("workspaces")
            .join(&alice.id)
            .canonicalize()
            .unwrap();
        assert_eq!(
            std::path::Path::new(&goal.workspace_root)
                .canonicalize()
                .unwrap(),
            expected_personal
        );
        assert_ne!(
            std::path::Path::new(&goal.workspace_root)
                .canonicalize()
                .unwrap(),
            st.config.default_workspace.canonicalize().unwrap()
        );

        // 3. Team reviewer cannot create a goal targeting a team workspace via raw workspace_root.
        st.store.set_team_owner(&admin.id).unwrap();
        let tws = st
            .store
            .create_team_workspace(&admin.id, "shared", None)
            .unwrap();
        let (_, tok) = st
            .store
            .create_invitation(
                &admin.id,
                &alice.email,
                &tws.workspace_id,
                TeamSeat::Reviewer,
            )
            .unwrap();
        st.store
            .accept_invitation(&tok, alice_id.team_actor(), &alice.email)
            .unwrap();
        let err = dispatch(
            &st,
            &alice_id,
            methods::GOAL_CREATE,
            json!({
                "title": "Reviewer Goal",
                "prompt": "Mutate team files",
                "workspace_root": tws.root
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, -32003);
    }

    #[tokio::test]
    async fn demoted_admin_goal_strips_stdio_mcp_and_blocks_full_permission() {
        struct RecordingBackend {
            seen_mcp_names: Mutex<Vec<Vec<String>>>,
        }

        #[async_trait]
        impl TurnBackend for RecordingBackend {
            async fn start_turn(
                &self,
                req: TurnRequest,
                events: mpsc::Sender<TurnEvent>,
            ) -> eyre::Result<TurnHandle> {
                self.seen_mcp_names
                    .lock()
                    .unwrap()
                    .push(req.mcp_connectors.iter().map(|c| c.name.clone()).collect());
                let handle = TurnHandle::new(req.turn_id);
                tokio::spawn(async move {
                    let _ = events.send(TurnEvent::Started).await;
                    let _ = events
                        .send(TurnEvent::Completed {
                            content: "Done\nGOAL_COMPLETE".into(),
                            reasoning: None,
                            tool_calls: Vec::new(),
                            usage: None,
                        })
                        .await;
                });
                Ok(handle)
            }
            async fn respond_approval(
                &self,
                _: &str,
                _: &str,
                _: ApprovalDecision,
            ) -> eyre::Result<()> {
                Ok(())
            }
            async fn respond_user_question(&self, _: &str, _: &str, _: Value) -> eyre::Result<()> {
                Ok(())
            }
            async fn list_builtin_tools(&self) -> Vec<ToolStatusItem> {
                Vec::new()
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("workspace");
        std::fs::create_dir_all(&ws).unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let backend = Arc::new(RecordingBackend {
            seen_mcp_names: Mutex::new(Vec::new()),
        });
        let cfg = ServerConfig::new("127.0.0.1:0".parse().unwrap(), false, ws);
        let st = AppState::new(cfg, store, backend.clone());

        let admin = st
            .store
            .create_user("boss@example.com", "Boss", UserRole::Admin)
            .unwrap();
        let admin_id = mk_id(admin.clone());
        st.store
            .create_mcp_connector(
                &admin.id,
                "host-stdio",
                &McpTransport::Stdio {
                    command: "echo".into(),
                    args: vec![],
                    env: Default::default(),
                },
                true,
            )
            .unwrap();
        st.store
            .create_mcp_connector(
                &admin.id,
                "remote-http",
                &McpTransport::Http {
                    url: "https://mcp.example.com/rpc".into(),
                    headers: Default::default(),
                },
                true,
            )
            .unwrap();

        let goal: GoalRecord = serde_json::from_value(
            dispatch(
                &st,
                &admin_id,
                methods::GOAL_CREATE,
                json!({ "title": "Scheduled", "prompt": "Run" }),
            )
            .await
            .unwrap()["goal"]
                .clone(),
        )
        .unwrap();

        // Demote admin to regular User BEFORE scheduled goal fires.
        st.store
            .update_user_role(&admin.id, UserRole::User)
            .unwrap();

        // 1. Sandbox goal still runs, but Stdio MCP connector is stripped.
        let ran = run_goal_once(&st, &goal.id, None).await.unwrap();
        assert_eq!(ran.status, GoalStatus::Completed);
        assert_eq!(
            *backend.seen_mcp_names.lock().unwrap(),
            vec![vec!["remote-http".to_string()]]
        );

        // 2. Full-permission goal owned by demoted admin is refused with permission_denied.
        let full_goal: GoalRecord = serde_json::from_value(
            dispatch(
                &st,
                &admin_id,
                methods::GOAL_CREATE,
                json!({ "title": "Full", "prompt": "Run full" }),
            )
            .await
            .unwrap()["goal"]
                .clone(),
        )
        .unwrap();
        st.store
            .update_session_permission(&full_goal.session_id, PermissionProfile::Full)
            .unwrap();
        let err = run_goal_once(&st, &full_goal.id, None).await.unwrap_err();
        assert_eq!(err.code, -32003);
        // Goal MUST be marked Failed with zero messages appended (no 2s retry loop!).
        let failed_goal = st.store.get_goal(&full_goal.id).unwrap().unwrap();
        assert_eq!(failed_goal.status, GoalStatus::Failed);
        assert!(failed_goal.last_error.is_some());
        assert!(
            st.store
                .list_messages_after(&full_goal.session_id, 0)
                .unwrap()
                .is_empty(),
            "rejected full-permission goal must not append messages before failing"
        );
    }
}

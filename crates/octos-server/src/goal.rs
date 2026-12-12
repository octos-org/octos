//! Minimal unified Goal + Cron runner and JSON-RPC 2.0 handlers.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::Utc;
use octos_store::GoalPatch;
use octos_ui_protocol::{
    GoalCreateParams, GoalIdParams, GoalListParams, GoalListResult, GoalRecord, GoalStatus,
    GoalUpdateParams, RpcError, events,
};
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc, watch};
use uuid::Uuid;

use crate::AppState;
use crate::auth::AuthIdentity;
use crate::backend::{TurnEvent, TurnRequest};
use crate::rpc::{authorize_session_read, authorize_session_write, map_team_err};

const POLL_INTERVAL: Duration = Duration::from_secs(2);

/// Single lightweight background scheduler shared by both interval goals and cron expressions.
pub struct GoalRunner {
    wake: Notify,
    in_flight: Mutex<HashSet<String>>,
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
                    let (st, gid, mut sd) = (state.clone(), goal.id.clone(), shutdown_rx.clone());
                    tokio::spawn(async move {
                        let _ = run_goal_once(&st, &gid, Some(&mut sd)).await;
                    });
                }
            }
        });
    }
}

pub fn response_marks_goal_complete(text: &str) -> bool {
    let u = text.to_ascii_uppercase();
    u.contains("GOAL_COMPLETE") || u.contains("<GOAL_COMPLETE/>")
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

/// Advance `goal_id` by one turn on its bound session using `state.backend`.
pub async fn run_goal_once(
    state: &Arc<AppState>,
    goal_id: &str,
    shutdown_rx: Option<&mut watch::Receiver<bool>>,
) -> Result<GoalRecord, RpcError> {
    if !state.goals.claim(goal_id) {
        return Err(RpcError::conflict("goal turn is already running"));
    }
    let res = execute_goal_turn(state, goal_id, shutdown_rx).await;
    state.goals.release(goal_id);
    res
}

async fn execute_goal_turn(
    state: &Arc<AppState>,
    goal_id: &str,
    mut shutdown_rx: Option<&mut watch::Receiver<bool>>,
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
    let turn_id = format!("trn_{}", Uuid::now_v7().simple());
    let prompt_input = format!(
        "[Goal: {} (turn {}/{})]\n{}\n\nInclude GOAL_COMPLETE in your final response when finished.",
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
            Some(&turn_id),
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
    let (ev_tx, mut ev_rx) = mpsc::channel::<TurnEvent>(128);
    let req = TurnRequest {
        session_id: sess.session_id.clone(),
        turn_id: turn_id.clone(),
        workspace_root: goal.workspace_root.clone(),
        input: prompt_input,
        media: Vec::new(),
        history,
        permission_profile: sess.permission_profile,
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
        mcp_connectors: state
            .store
            .list_mcp_connectors(&sess.profile_id)
            .unwrap_or_default(),
    };

    let handle = state
        .backend
        .start_turn(req, ev_tx)
        .await
        .map_err(store_err)?;
    if let Err(msg) = state
        .hub
        .register_turn(
            &sess.session_id,
            &sess.owner_user_id,
            sess.team_workspace_id.clone(),
            handle.clone(),
        )
        .await
    {
        handle.cancel();
        return Err(RpcError::conflict(msg));
    }

    let (mut acc, mut outcome) = (String::new(), None::<Result<String, String>>);
    loop {
        let ev = if let Some(ref mut rx) = shutdown_rx {
            tokio::select! {
                ev = ev_rx.recv() => ev,
                changed = rx.changed() => {
                    if changed.is_err() || *rx.borrow() {
                        handle.cancel();
                        outcome = Some(Err("server shutting down".into()));
                        break;
                    }
                    continue;
                }
            }
        } else {
            ev_rx.recv().await
        };
        let Some(ev) = ev else {
            break;
        };
        match ev {
            TurnEvent::Started => state.hub.emit_session_event(
                &sess.session_id,
                Some(&turn_id),
                events::TURN_STARTED,
                json!({ "turn_id": turn_id, "goal_id": goal.id }),
            ),
            TurnEvent::MessageDelta { delta } => {
                acc.push_str(&delta);
                state.hub.emit_session_event(
                    &sess.session_id,
                    Some(&turn_id),
                    events::MESSAGE_DELTA,
                    json!({ "delta": delta }),
                );
            }
            TurnEvent::ReasoningDelta { delta } => state.hub.emit_session_event(
                &sess.session_id,
                Some(&turn_id),
                events::MESSAGE_REASONING_DELTA,
                json!({ "delta": delta }),
            ),
            TurnEvent::ToolStarted {
                tool_call_id,
                name,
                arguments,
            } => state.hub.emit_session_event(
                &sess.session_id,
                Some(&turn_id),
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
                Some(&turn_id),
                events::TOOL_COMPLETED,
                json!({ "tool_call_id": tool_call_id, "name": name, "output": output, "is_error": is_error }),
            ),
            TurnEvent::ModelResponse {
                iteration,
                stop_reason,
                tool_calls,
                usage,
            } => state.hub.emit_session_event(
                &sess.session_id,
                Some(&turn_id),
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
                let _ = state.store.append_message(
                    &sess.session_id,
                    Some(&turn_id),
                    "assistant",
                    &text,
                    reasoning.as_deref(),
                    &tool_calls,
                    &[],
                    usage.as_ref(),
                );
                state.hub.emit_session_event(
                    &sess.session_id,
                    Some(&turn_id),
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
                        Some(&turn_id),
                        "assistant",
                        &acc,
                        None,
                        &tool_calls,
                        &[],
                        usage.as_ref(),
                    );
                } else if let Some(usage) = &usage {
                    let _ = state.store.set_turn_usage(&sess.session_id, &turn_id, usage);
                }
                state.hub.emit_session_event(
                    &sess.session_id,
                    Some(&turn_id),
                    events::TURN_ERROR,
                    json!({ "turn_id": turn_id, "message": message, "usage": usage }),
                );
                outcome = Some(Err(message));
                break;
            }
            _ => {}
        }
    }
    state.hub.finish_turn(&sess.session_id, &turn_id).await;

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
        Some(Err(err)) => state
            .store
            .record_goal_turn_error(&goal.id, &err)
            .map_err(store_err)?
            .unwrap_or(goal),
        None => state
            .store
            .record_goal_turn_error(&goal.id, "goal turn ended without terminal event")
            .map_err(store_err)?
            .unwrap_or(goal),
    };
    emit_goal_updated(state, &updated);
    Ok(updated)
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
        } else {
            let ws = p
                .workspace_root
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| state.config.default_workspace.to_string_lossy().to_string());
            (ws, None)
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
        let _ = state.hub.interrupt_turn(&updated.session_id).await;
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
    let _ = state.hub.interrupt_turn(&existing.session_id).await;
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
}

//! Minimal unified Goal + Cron runner and JSON-RPC 2.0 handlers.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::Utc;
use octos_store::{GoalPatch, TeamActor};
use octos_ui_protocol::{
    ApprovalDecision, GoalCreateParams, GoalDeliverableRecord, GoalIdParams, GoalListParams,
    GoalListResult, GoalRecord, GoalRedeliverParams, GoalRunsListParams, GoalRunsListResult,
    GoalStatus, GoalTrigger, GoalUpdateParams, McpTransport, PermissionProfile, RpcError,
    SessionSummary, UserRole, events,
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

    /// Spawn a background `run_goal_once` bounded by `MAX_CONCURRENT_GOALS` and server shutdown.
    pub(crate) fn spawn_run_now(&self, state: Arc<AppState>, goal_id: String) -> bool {
        let Ok(permit) = self.concurrency.clone().try_acquire_owned() else {
            return false;
        };
        let mut shutdown_rx = state.shutdown_tx.as_ref().map(|tx| tx.subscribe());
        tokio::spawn(async move {
            let _permit = permit;
            let _ = run_goal_once(&state, &goal_id, shutdown_rx.as_mut()).await;
        });
        true
    }

    /// Spawn a background event-triggered goal run with injected trigger context.
    pub(crate) fn spawn_run_now_with_event(
        &self,
        state: Arc<AppState>,
        goal_id: String,
        event_context: String,
    ) -> bool {
        let Ok(permit) = self.concurrency.clone().try_acquire_owned() else {
            return false;
        };
        let mut shutdown_rx = state.shutdown_tx.as_ref().map(|tx| tx.subscribe());
        tokio::spawn(async move {
            let _permit = permit;
            let _ = run_goal_once_with_event(
                &state,
                &goal_id,
                Some(&event_context),
                shutdown_rx.as_mut(),
            )
            .await;
        });
        true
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
                // Sweep overdue durable pending approvals and restore waiting goals cleanly.
                let now_ms = Utc::now().timestamp_millis();
                if let Ok(expired_rows) = state.store.expire_overdue_pending_approvals(now_ms) {
                    for row in expired_rows {
                        state
                            .hub
                            .resolve_pending_approval(&row.session_id, &row.request_id)
                            .await;
                        if let Some(gid) = row.goal_id.as_deref()
                            && let Ok(Some(g)) = state.store.get_goal(gid)
                            && g.status == GoalStatus::WaitingApproval
                        {
                            let next = if is_recurring_goal(&g) {
                                GoalStatus::Active
                            } else {
                                GoalStatus::Paused
                            };
                            if let Ok(Some(updated)) = state.store.set_goal_status(gid, next) {
                                emit_goal_updated(&state, &updated);
                            }
                        }
                        let st_card = state.clone();
                        tokio::spawn(async move {
                            crate::approval::update_dispatched_im_card(
                                &st_card,
                                &row,
                                ApprovalDecision::Deny,
                            )
                            .await;
                        });
                    }
                }
                let Ok(due) = state.store.list_due_active_goals(now_ms) else {
                    continue;
                };
                for goal in due {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                    let Ok(permit) = state.goals.concurrency.clone().try_acquire_owned() else {
                        break;
                    };
                    let is_poll = goal.trigger.as_ref().is_some_and(GoalTrigger::is_poll);
                    let (st, gid, mut sd) = (state.clone(), goal.id.clone(), shutdown_rx.clone());
                    tokio::spawn(async move {
                        let _permit = permit;
                        if is_poll {
                            let _ = run_poll_trigger_goal(&st, &gid, Some(&mut sd)).await;
                        } else {
                            let _ = run_goal_once(&st, &gid, Some(&mut sd)).await;
                        }
                    });
                }
            }
        });
    }
}

fn is_recurring_goal(goal: &GoalRecord) -> bool {
    goal.cron_expr.is_some()
        || goal.interval_secs.is_some()
        || goal.trigger.as_ref().is_some_and(GoalTrigger::is_recurring)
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

fn strip_goal_complete_lines(text: &str) -> String {
    text.lines()
        .filter(|line| !response_marks_goal_complete(line))
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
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

pub(crate) fn emit_goal_updated(state: &AppState, goal: &GoalRecord) {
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

fn permission_rank(p: PermissionProfile) -> u8 {
    match p {
        PermissionProfile::ReadOnly => 0,
        PermissionProfile::Sandbox => 1,
        PermissionProfile::Full => 2,
    }
}

fn min_permission(a: PermissionProfile, b: PermissionProfile) -> PermissionProfile {
    if permission_rank(a) <= permission_rank(b) {
        a
    } else {
        b
    }
}

fn check_single_goal_principal(
    state: &AppState,
    user_id: &str,
    sess: &SessionSummary,
) -> Result<Option<&'static str>, RpcError> {
    let user = state.store.get_user(user_id).map_err(store_err)?;
    if !state.config.solo_mode && user.is_none() {
        return Ok(Some("goal owner account no longer exists"));
    }
    let is_admin = user.as_ref().is_some_and(|u| u.role == UserRole::Admin);
    if sess.permission_profile == PermissionProfile::Full && !state.config.solo_mode && !is_admin {
        return Ok(Some(
            "goal owner no longer holds admin authority for full permission profile",
        ));
    }
    if let Some(tws_id) = sess.team_workspace_id.as_deref() {
        let Some(u) = user else {
            return Ok(Some("goal owner account no longer exists"));
        };
        let actor = TeamActor {
            user_id: &u.id,
            created_ms: u.created_at.timestamp_millis(),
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

fn check_goal_owner_access(
    state: &AppState,
    goal: &GoalRecord,
    sess: &SessionSummary,
) -> Result<Option<&'static str>, RpcError> {
    if let Some(reason) = check_single_goal_principal(state, &sess.owner_user_id, sess)? {
        return Ok(Some(reason));
    }
    if goal.profile_id != sess.owner_user_id
        && let Some(reason) = check_single_goal_principal(state, &goal.profile_id, sess)?
    {
        return Ok(Some(reason));
    }
    Ok(None)
}

/// Zero-LLM preflight poll check for `McpPoll` / `CalendarUpcoming` goals.
/// Only invokes an LLM turn when new external items match.
async fn run_poll_trigger_goal(
    state: &Arc<AppState>,
    goal_id: &str,
    shutdown_rx: Option<&mut watch::Receiver<bool>>,
) -> Result<Option<GoalRecord>, RpcError> {
    if !state.goals.claim(goal_id) {
        return Ok(None);
    }
    let _clear = InFlightClear {
        runner: &state.goals,
        goal_id: goal_id.to_string(),
    };
    let Some(goal) = state.store.get_goal(goal_id).map_err(store_err)? else {
        return Ok(None);
    };
    if goal.status != GoalStatus::Active || goal.turns_run >= goal.max_turns {
        return Ok(None);
    }
    let now_ms = Utc::now().timestamp_millis();
    match crate::goal_trigger::evaluate_poll_trigger(state, &goal).await {
        Ok(crate::goal_trigger::TriggerEval::Idle { next_cursor }) => {
            let _ = state
                .store
                .record_goal_trigger_check(&goal.id, now_ms, next_cursor.as_deref());
            Ok(None)
        }
        Ok(crate::goal_trigger::TriggerEval::Fired {
            event_context,
            next_cursor,
        }) => {
            let _ = state
                .store
                .record_goal_trigger_check(&goal.id, now_ms, next_cursor.as_deref());
            execute_goal_turn(state, goal_id, Some(&event_context), shutdown_rx)
                .await
                .map(Some)
        }
        Err(err) => {
            tracing::warn!(goal_id = %goal.id, error = %err, "proactive trigger poll failed");
            let _ = state
                .store
                .record_goal_trigger_check(&goal.id, now_ms, None);
            Ok(None)
        }
    }
}

/// Advance `goal_id` by one turn on its bound session using `state.backend`.
pub async fn run_goal_once(
    state: &Arc<AppState>,
    goal_id: &str,
    shutdown_rx: Option<&mut watch::Receiver<bool>>,
) -> Result<GoalRecord, RpcError> {
    run_goal_once_with_event(state, goal_id, None, shutdown_rx).await
}

pub async fn run_goal_once_with_event(
    state: &Arc<AppState>,
    goal_id: &str,
    event_context: Option<&str>,
    shutdown_rx: Option<&mut watch::Receiver<bool>>,
) -> Result<GoalRecord, RpcError> {
    if !state.goals.claim(goal_id) {
        return Err(RpcError::conflict("goal turn is already running"));
    }
    let _clear = InFlightClear {
        runner: &state.goals,
        goal_id: goal_id.to_string(),
    };
    execute_goal_turn(state, goal_id, event_context, shutdown_rx).await
}

async fn execute_goal_turn(
    state: &Arc<AppState>,
    goal_id: &str,
    event_context: Option<&str>,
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

    if let Some(reason) = check_goal_owner_access(state, &goal, &sess)? {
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

    let run_record = state
        .store
        .start_goal_run(&goal.id, &turn_id, goal.turns_run.saturating_add(1))
        .ok();

    let run_res = run_registered_goal_turn(
        state,
        &goal,
        &sess,
        &turn_id,
        &slot_handle,
        event_context,
        shutdown_rx,
    )
    .await;
    hub_clear.active = false;
    state.hub.finish_turn(&sess.session_id, &turn_id).await;
    let outcome = match run_res {
        Ok(o) => o,
        Err(err) => {
            if let Some(ref run) = run_record {
                let _ = state.store.finish_goal_run(
                    &run.id,
                    "failed",
                    None,
                    None,
                    Some(&err.message),
                    &[],
                );
            }
            return Err(err);
        }
    };

    let mut delivery_payload: Option<GoalTurnOutput> = None;
    let mut updated = match outcome {
        Some(GoalTurnOutcome::Completed(output)) => {
            let clean_text = strip_goal_complete_lines(&output.text);
            let display_text = if clean_text.is_empty() {
                output.text.trim().to_string()
            } else {
                clean_text
            };
            let summary = summarize_reply(&display_text);
            let done = !is_recurring_goal(&goal) && response_marks_goal_complete(&output.text);
            let deliverables: Vec<GoalDeliverableRecord> = output
                .attached
                .iter()
                .map(|(handle, filename, mime_type)| GoalDeliverableRecord {
                    handle: handle.clone(),
                    filename: filename.clone(),
                    mime_type: mime_type.clone(),
                    size_bytes: None,
                })
                .collect();
            if let Some(ref run) = run_record {
                let _ = state.store.finish_goal_run(
                    &run.id,
                    "succeeded",
                    Some(&summary),
                    Some(&display_text),
                    None,
                    &deliverables,
                );
            }
            delivery_payload = Some(output);
            state
                .store
                .record_goal_turn_success(&goal.id, &summary, done)
                .map_err(store_err)?
                .unwrap_or(goal)
        }
        Some(GoalTurnOutcome::WaitingApproval) => {
            if let Some(ref run) = run_record {
                let _ = state.store.finish_goal_run(
                    &run.id,
                    "waiting_approval",
                    Some("Waiting for user approval via IM or Web"),
                    None,
                    None,
                    &[],
                );
            }
            let current = state
                .store
                .get_goal(&goal.id)
                .map_err(store_err)?
                .unwrap_or(goal);
            emit_goal_updated(state, &current);
            return Ok(current);
        }
        Some(GoalTurnOutcome::Failed(err)) => {
            let Some(current) = state.store.get_goal(&goal.id).map_err(store_err)? else {
                return Ok(goal);
            };
            let goal_halted = matches!(current.status, GoalStatus::Paused | GoalStatus::Cancelled);
            let run_cancelled = goal_halted || slot_handle.is_cancelled();
            if let Some(ref run) = run_record {
                let _ = state.store.finish_goal_run(
                    &run.id,
                    if run_cancelled { "cancelled" } else { "failed" },
                    None,
                    None,
                    Some(&err),
                    &[],
                );
            }
            if goal_halted {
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
            let goal_halted = matches!(current.status, GoalStatus::Paused | GoalStatus::Cancelled);
            let run_cancelled = goal_halted || slot_handle.is_cancelled();
            if let Some(ref run) = run_record {
                let _ = state.store.finish_goal_run(
                    &run.id,
                    if run_cancelled { "cancelled" } else { "failed" },
                    None,
                    None,
                    Some("goal turn ended without terminal event"),
                    &[],
                );
            }
            if goal_halted {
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

    if let Some(output) = delivery_payload {
        if crate::goal_trigger::response_skips_delivery(&output.text) {
            if let Some(ref run) = run_record {
                let _ = state
                    .store
                    .update_goal_run_delivery(&run.id, "skipped", None);
            }
            let _ = state
                .store
                .record_goal_delivery_status(&updated.id, "skipped", None);
            if let Ok(Some(refreshed)) = state.store.get_goal(&updated.id) {
                emit_goal_updated(state, &refreshed);
                return Ok(refreshed);
            }
        } else if let Some(channel_id) = updated.delivery_channel_id.clone() {
            let deliv_res = deliver_goal_result_to_im(
                state,
                &updated,
                &sess,
                &channel_id,
                updated.delivery_chat_id.as_deref(),
                &output.text,
                &output.attached,
            )
            .await;
            let (d_status, d_err) = match deliv_res {
                Ok(()) => ("delivered", None),
                Err(msg) => ("failed", Some(msg)),
            };
            if let Some(ref run) = run_record {
                let _ = state
                    .store
                    .update_goal_run_delivery(&run.id, d_status, d_err.as_deref());
            }
            if let Ok(Some(reloaded)) =
                state
                    .store
                    .record_goal_delivery_status(&updated.id, d_status, d_err.as_deref())
            {
                updated = reloaded;
                emit_goal_updated(state, &updated);
            }
        } else if let Some(ref run) = run_record {
            let _ = state.store.update_goal_run_delivery(&run.id, "none", None);
        }
    }

    Ok(updated)
}

enum GoalTurnOutcome {
    Completed(GoalTurnOutput),
    WaitingApproval,
    Failed(String),
}

struct GoalTurnOutput {
    text: String,
    attached: Vec<(String, String, Option<String>)>,
}

async fn deliver_goal_result_to_im(
    state: &Arc<AppState>,
    goal: &GoalRecord,
    sess: &SessionSummary,
    channel_id: &str,
    chat_id: Option<&str>,
    reply_text: &str,
    attached: &[(String, String, Option<String>)],
) -> Result<(), String> {
    let Some(ch) = state.im.store.get(channel_id) else {
        tracing::warn!(goal_id = %goal.id, channel_id, "goal delivery channel not found");
        return Err(format!("IM channel not found: {channel_id}"));
    };
    let sess_owner_is_admin = state
        .store
        .get_user(&sess.owner_user_id)
        .ok()
        .flatten()
        .is_some_and(|u| u.role == UserRole::Admin);
    let profile_is_admin = if goal.profile_id == sess.owner_user_id {
        sess_owner_is_admin
    } else {
        state
            .store
            .get_user(&goal.profile_id)
            .ok()
            .flatten()
            .is_some_and(|u| u.role == UserRole::Admin)
    };
    // Never elevate a non-admin goal's IM delivery or file attachment access via an admin session owner.
    let effective_is_admin = sess_owner_is_admin && profile_is_admin;
    if !state.config.solo_mode && !effective_is_admin && ch.owner_user_id != goal.profile_id {
        tracing::warn!(
            goal_id = %goal.id,
            channel_id,
            "skipping goal IM delivery: channel owner mismatch"
        );
        return Err("IM channel owner mismatch".into());
    }
    let files = crate::im::bridge::collect_outbound_files(
        state,
        &sess.workspace_root,
        &goal.profile_id,
        effective_is_admin,
        attached,
    );
    let clean_reply =
        crate::goal_trigger::strip_goal_no_notify_lines(&strip_goal_complete_lines(reply_text));
    let body_text = if clean_reply.is_empty() {
        reply_text.trim()
    } else {
        clean_reply.as_str()
    };
    let body = format!("[Goal: {}]\n\n{}", goal.title, body_text);
    if let Err(err) =
        crate::im::bridge::deliver_proactive_message(state, channel_id, chat_id, &body, &files)
            .await
    {
        tracing::warn!(
            goal_id = %goal.id,
            channel_id,
            error = %err,
            "goal IM delivery failed"
        );
        state.im.store.record_error(
            channel_id,
            format!("Goal `{}` delivery failed: {err}", goal.title),
        );
        return Err(err.to_string());
    }
    Ok(())
}

async fn run_registered_goal_turn(
    state: &Arc<AppState>,
    goal: &GoalRecord,
    sess: &SessionSummary,
    turn_id: &str,
    slot_handle: &TurnHandle,
    event_context: Option<&str>,
    mut shutdown_rx: Option<&mut watch::Receiver<bool>>,
) -> Result<Option<GoalTurnOutcome>, RpcError> {
    if slot_handle.is_cancelled() {
        return Ok(Some(GoalTurnOutcome::Failed("turn interrupted".into())));
    }
    let prompt_input = if let Some(ev) = event_context {
        format!(
            "[Triggered Goal: {} (event run {}/{})]\n[Triggered Event]\n{}\n\n[Instructions]\n{}\n\nIf this event does not actually need user attention, include GOAL_NO_NOTIFY on its own line.",
            goal.title,
            goal.turns_run + 1,
            goal.max_turns,
            ev,
            goal.prompt
        )
    } else if is_recurring_goal(goal) {
        format!(
            "[Scheduled Goal: {} (run {}/{})]\n{}",
            goal.title,
            goal.turns_run + 1,
            goal.max_turns,
            goal.prompt
        )
    } else {
        format!(
            "[Goal: {} (turn {}/{})]\n{}\n\nInclude GOAL_COMPLETE on its own line in your final response when finished.",
            goal.title,
            goal.turns_run + 1,
            goal.max_turns,
            goal.prompt
        )
    };
    let history = state
        .store
        .list_active_branch_messages(&sess.session_id)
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

    let (profile, routes) = state
        .store
        .profile_llm_settings(&sess.profile_id)
        .map_err(store_err)?;
    let mut routes = routes.into_iter();
    let llm_route = routes.next();
    // Re-check BOTH session owner and goal profile LIVE roles on every scheduled goal turn so
    // a demoted admin or non-admin team editor on an admin-owned session cannot escalate to
    // admin privileges or Stdio MCP connectors.
    let sess_owner_is_admin = state
        .store
        .get_user(&sess.owner_user_id)
        .map_err(store_err)?
        .is_some_and(|u| u.role == UserRole::Admin);
    let profile_is_admin = if goal.profile_id == sess.owner_user_id {
        sess_owner_is_admin
    } else {
        state
            .store
            .get_user(&goal.profile_id)
            .map_err(store_err)?
            .is_some_and(|u| u.role == UserRole::Admin)
    };
    let owner_is_admin = sess_owner_is_admin && profile_is_admin;
    let can_use_privileged = state.config.solo_mode || owner_is_admin;
    let allow_private = crate::mcp::allow_private_urls(state.config.solo_mode);
    let raw_mcp_connectors: Vec<_> = state
        .store
        .list_mcp_connectors(&sess.profile_id)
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

    let interactive_approval_target: Option<(String, String)> =
        goal.delivery_channel_id.as_deref().and_then(|cid| {
            let chat = goal
                .delivery_chat_id
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    state
                        .im
                        .store
                        .get(cid)
                        .and_then(|ch| ch.recent_chats.first().map(|rc| rc.chat_id.clone()))
                })?;
            Some((cid.to_string(), chat))
        });
    let approval_scopes: Vec<String> = if interactive_approval_target.is_some() {
        state
            .store
            .list_approval_scopes(&sess.session_id)
            .unwrap_or_default()
            .into_iter()
            .map(|s| s.scope)
            .collect()
    } else {
        Vec::new()
    };

    let (ev_tx, mut ev_rx) = mpsc::channel::<TurnEvent>(128);
    let req = TurnRequest {
        session_id: sess.session_id.clone(),
        turn_id: turn_id.to_string(),
        workspace_root: goal.workspace_root.clone(),
        input: prompt_input,
        media: Vec::new(),
        actor_user_id: Some(goal.profile_id.clone()),
        actor_is_admin: owner_is_admin,
        history,
        permission_profile: sess.permission_profile,
        approval_scopes,
        allow_saved_approval_scopes: interactive_approval_target.is_some(),
        allow_user_questions: false,
        allow_web_tools: true,
        allow_goal_tools: false,
        model: sess
            .model
            .clone()
            .or_else(|| profile.as_ref().and_then(|p| p.default_model.clone())),
        effort: sess
            .effort
            .clone()
            .or_else(|| profile.as_ref().and_then(|p| p.default_effort.clone())),
        llm_route,
        fallback_routes: routes.collect(),
        mcp_connectors,
        notebook: None,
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

    let mut acc = String::new();
    let mut attached: Vec<(String, String, Option<String>)> = Vec::new();
    let mut outcome: Option<GoalTurnOutcome> = None;
    let mut waiting_approval_deadline: Option<tokio::time::Instant> = None;
    let live_approval_wait_secs: u64 = std::env::var("OCTOS_GOAL_LIVE_APPROVAL_WAIT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&v| v >= 5)
        .unwrap_or(5 * 60);
    loop {
        if shutdown_rx.as_ref().is_some_and(|rx| *rx.borrow()) {
            slot_handle.cancel();
            backend_handle.cancel();
            outcome = Some(GoalTurnOutcome::Failed("server shutting down".into()));
            break;
        }
        let ev = tokio::select! {
            ev = ev_rx.recv() => ev,
            _ = slot_handle.cancelled(), if !forwarded_cancel => {
                forwarded_cancel = true;
                backend_handle.cancel();
                continue;
            }
            _ = async {
                match waiting_approval_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                backend_handle.cancel();
                outcome = Some(GoalTurnOutcome::WaitingApproval);
                break;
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
                    outcome = Some(GoalTurnOutcome::Failed("server shutting down".into()));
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
            TurnEvent::DraftReset { text_bytes, .. } => crate::backend::discard_draft_tail(&mut acc, text_bytes),
            TurnEvent::Warning { message } => state.hub.emit_session_event(
                &sess.session_id,
                Some(turn_id),
                events::WARNING,
                json!({ "message": message }),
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
            TurnEvent::FileAttached {
                handle,
                filename,
                mime_type,
            } => {
                attached.push((handle.clone(), filename.clone(), mime_type.clone()));
                state.hub.emit_session_event(
                    &sess.session_id,
                    Some(turn_id),
                    events::FILE_ATTACHED,
                    json!({ "handle": handle, "filename": filename, "mime_type": mime_type }),
                );
            }
            TurnEvent::ApprovalRequested(approval) => {
                if let Some((ref cid, ref chat_id)) = interactive_approval_target {
                    crate::approval::dispatch_im_approval(
                        state,
                        &approval,
                        Some(&goal.id),
                        Some(&goal.title),
                        &goal.profile_id,
                        Some((cid.as_str(), chat_id.as_str())),
                        crate::approval::DEFAULT_GOAL_APPROVAL_TTL_SECS,
                    )
                    .await;
                    if let Ok(Some(waiting_goal)) =
                        state.store.set_goal_status(&goal.id, GoalStatus::WaitingApproval)
                    {
                        emit_goal_updated(state, &waiting_goal);
                    }
                    waiting_approval_deadline = Some(
                        tokio::time::Instant::now() + Duration::from_secs(live_approval_wait_secs),
                    );
                } else {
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
            }
            TurnEvent::ApprovalDecided { .. } | TurnEvent::ApprovalCancelled { .. } => {
                waiting_approval_deadline = None;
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
                ..
            } => {
                let text = if content.is_empty() { acc.clone() } else { content };
                if state
                    .store
                    .append_message(
                        &sess.session_id,
                        Some(turn_id),
                        "assistant",
                        &text,
                        reasoning.as_deref(),
                        &tool_calls,
                        &[],
                        usage.as_ref(),
                    )
                    .is_err()
                {
                    let message =
                        state.report_unsaved_reply(&sess.session_id, turn_id, usage.as_ref());
                    outcome = Some(GoalTurnOutcome::Failed(message.into()));
                    break;
                }
                state.hub.emit_session_event(
                    &sess.session_id,
                    Some(turn_id),
                    events::TURN_COMPLETED,
                    json!({ "turn_id": turn_id, "usage": usage }),
                );
                outcome = Some(GoalTurnOutcome::Completed(GoalTurnOutput { text, attached }));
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
                outcome = Some(GoalTurnOutcome::Failed(message));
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
            authorize_session_write(state, identity, &sess)?;
            if !identity.is_admin()
                && (goal.profile_id != identity.user.id || sess.owner_user_id != identity.user.id)
            {
                return Err(RpcError::permission_denied(
                    "only the goal owner or an admin can modify, run, or delete this goal",
                ));
            }
            Ok(())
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

fn authorize_delivery_channel(
    state: &AppState,
    identity: &AuthIdentity,
    channel_id: Option<&str>,
) -> Result<Option<crate::im::ImChannelConfig>, RpcError> {
    let Some(cid) = channel_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let Some(cfg) = state.im.store.get(cid) else {
        return Err(RpcError::not_found(format!("IM channel not found: {cid}")));
    };
    if !crate::im::can_manage_channel(identity, &cfg) {
        return Err(RpcError::permission_denied(
            "cannot bind another user's IM channel to a goal",
        ));
    }
    Ok(Some(cfg))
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
    handle_goal_create_with_permission_cap(state, identity, p, None).await
}

pub(crate) async fn handle_goal_create_with_permission_cap(
    state: &Arc<AppState>,
    identity: &AuthIdentity,
    p: GoalCreateParams,
    max_permission: Option<PermissionProfile>,
) -> Result<Value, RpcError> {
    let profile_id = p.profile_id.unwrap_or_else(|| identity.user.id.clone());
    if !identity.is_admin() && profile_id != identity.user.id {
        return Err(RpcError::permission_denied(
            "cannot create goal for another user",
        ));
    }
    let delivery_channel =
        authorize_delivery_channel(state, identity, p.delivery_channel_id.as_deref())?;
    let (workspace_root, session_id) = if let Some(sid) =
        p.session_id.as_deref().filter(|s| !s.trim().is_empty())
    {
        let sess = state
            .store
            .get_session(sid)
            .map_err(store_err)?
            .ok_or_else(|| RpcError::not_found(format!("session not found: {sid}")))?;
        authorize_session_write(state, identity, &sess)?;
        if !identity.is_admin() && sess.owner_user_id != identity.user.id {
            return Err(RpcError::permission_denied(
                "cannot bind a goal to a session owned by another user",
            ));
        }
        if let Some(cap) = max_permission
            && permission_rank(sess.permission_profile) > permission_rank(cap)
        {
            return Err(RpcError::permission_denied(
                "cannot bind a goal to a session with higher permissions than the current turn",
            ));
        }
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
                &profile_id,
                &profile_id,
                &ws,
                team_ws_id.as_deref(),
                Some(&format!("Goal: {}", p.title.trim())),
            )
            .map_err(store_err)?;
        let mut desired_perm = if let Some(ch) = delivery_channel.as_ref() {
            let target_is_admin = if profile_id == identity.user.id {
                identity.is_admin()
            } else {
                state
                    .store
                    .get_user(&profile_id)
                    .map_err(store_err)?
                    .is_some_and(|u| u.role == UserRole::Admin)
            };
            match ch.permission_profile {
                PermissionProfile::Full
                    if !state.config.solo_mode && !(identity.is_admin() && target_is_admin) =>
                {
                    PermissionProfile::Sandbox
                }
                other => other,
            }
        } else {
            sess.permission_profile
        };
        if let Some(cap) = max_permission {
            desired_perm = min_permission(desired_perm, cap);
        }
        if desired_perm != sess.permission_profile {
            state
                .store
                .update_session_permission(&sess.session_id, desired_perm)
                .map_err(store_err)?;
        }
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
    let (prepared_trigger, webhook_secret) =
        crate::goal_trigger::prepare_webhook_trigger(p.trigger);
    let goal = state
        .store
        .create_goal_with_trigger(
            &profile_id,
            &workspace_root,
            &p.title,
            &p.prompt,
            &session_id,
            p.max_turns,
            p.interval_secs,
            p.cron_expr.as_deref(),
            p.timezone.as_deref(),
            prepared_trigger.as_ref(),
            p.delivery_channel_id.as_deref(),
            p.delivery_chat_id.as_deref(),
        )
        .map_err(|e| RpcError::invalid_params(e.to_string()))?;
    emit_goal_updated(state, &goal);
    state.goals.notify();
    let mut res = json!({ "goal": goal });
    if let Some(secret) = webhook_secret
        && let Some(obj) = res.as_object_mut()
    {
        obj.insert("webhook_secret".into(), json!(secret));
        obj.insert(
            "webhook_path".into(),
            json!(format!("/api/goals/webhook/{}/{}", goal.id, secret)),
        );
    }
    Ok(res)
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
    let existing = load_goal(state, identity, &p.goal_id, true)?;
    if let Some(existing_cid) = existing.delivery_channel_id.as_deref()
        && let Some(existing_ch) = state.im.store.get(existing_cid)
        && !crate::im::can_manage_channel(identity, &existing_ch)
    {
        return Err(RpcError::permission_denied(
            "cannot modify goal bound to another user's IM channel",
        ));
    }
    let effective_delivery_channel = match &p.delivery_channel_id {
        Some(next_opt) => next_opt.as_deref(),
        None => existing.delivery_channel_id.as_deref(),
    };
    authorize_delivery_channel(state, identity, effective_delivery_channel)?;
    let (prepared_trigger_patch, webhook_secret) = match p.trigger {
        Some(Some(tr)) => {
            let (prep, sec) = crate::goal_trigger::prepare_webhook_trigger(Some(tr));
            (Some(prep), sec)
        }
        Some(None) => (Some(None), None),
        None => (None, None),
    };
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
                timezone: p.timezone.as_ref().map(|o| o.as_deref()),
                trigger: prepared_trigger_patch.as_ref().map(|o| o.as_ref()),
                delivery_channel_id: p.delivery_channel_id.as_ref().map(|o| o.as_deref()),
                delivery_chat_id: p.delivery_chat_id.as_ref().map(|o| o.as_deref()),
            },
        )
        .map_err(|e| RpcError::invalid_params(e.to_string()))?
        .ok_or_else(|| RpcError::not_found(format!("goal not found: {}", p.goal_id)))?;
    if matches!(updated.status, GoalStatus::Paused | GoalStatus::Cancelled) {
        let _ = state.store.cancel_pending_approvals_for_goal(&updated.id);
        let _ = state.hub.interrupt_turn(&updated.session_id, None).await;
    } else if updated.status == GoalStatus::Active {
        state.goals.notify();
    }
    emit_goal_updated(state, &updated);
    let mut res = json!({ "goal": updated });
    if let Some(secret) = webhook_secret
        && let Some(obj) = res.as_object_mut()
    {
        obj.insert("webhook_secret".into(), json!(secret));
        obj.insert(
            "webhook_path".into(),
            json!(format!("/api/goals/webhook/{}/{}", updated.id, secret)),
        );
    }
    Ok(res)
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
    let _ = state.store.cancel_pending_approvals_for_goal(&existing.id);
    let _ = state.hub.interrupt_turn(&existing.session_id, None).await;
    let deleted = state.store.delete_goal(&p.goal_id).map_err(store_err)?;
    Ok(json!({ "deleted": deleted, "goal_id": p.goal_id }))
}

pub async fn handle_goal_runs_list(
    state: &Arc<AppState>,
    identity: &AuthIdentity,
    p: GoalRunsListParams,
) -> Result<Value, RpcError> {
    let _ = load_goal(state, identity, &p.goal_id, false)?;
    let limit = p.limit.unwrap_or(30) as usize;
    let runs = state
        .store
        .list_goal_runs(&p.goal_id, limit)
        .map_err(store_err)?;
    Ok(serde_json::to_value(GoalRunsListResult { runs }).unwrap_or(json!({})))
}

pub async fn handle_goal_redeliver(
    state: &Arc<AppState>,
    identity: &AuthIdentity,
    p: GoalRedeliverParams,
) -> Result<Value, RpcError> {
    let goal = load_goal(state, identity, &p.goal_id, true)?;
    let channel_id = goal
        .delivery_channel_id
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| RpcError::invalid_params("goal has no IM delivery channel configured"))?
        .to_string();
    let _ = authorize_delivery_channel(state, identity, Some(&channel_id))?;

    let run = if let Some(ref rid) = p.run_id {
        state
            .store
            .get_goal_run(rid)
            .map_err(store_err)?
            .filter(|r| r.goal_id == goal.id)
            .ok_or_else(|| RpcError::not_found(format!("goal run not found: {rid}")))?
    } else {
        state
            .store
            .list_goal_runs(&goal.id, 1)
            .map_err(store_err)?
            .into_iter()
            .next()
            .ok_or_else(|| RpcError::not_found("no recorded runs available to redeliver"))?
    };

    let reply_text = run
        .output_text
        .as_deref()
        .or(run.summary.as_deref())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| RpcError::invalid_params("selected run has no output content to deliver"))?;

    let sess = state
        .store
        .get_session(&goal.session_id)
        .map_err(store_err)?
        .ok_or_else(|| RpcError::not_found(format!("session not found: {}", goal.session_id)))?;

    if let Some(reason) = check_goal_owner_access(state, &goal, &sess)? {
        return Err(RpcError::permission_denied(reason));
    }

    let attached: Vec<(String, String, Option<String>)> = run
        .deliverables
        .iter()
        .map(|d| (d.handle.clone(), d.filename.clone(), d.mime_type.clone()))
        .collect();

    match deliver_goal_result_to_im(
        state,
        &goal,
        &sess,
        &channel_id,
        goal.delivery_chat_id.as_deref(),
        reply_text,
        &attached,
    )
    .await
    {
        Ok(()) => {
            let updated_run = state
                .store
                .update_goal_run_delivery(&run.id, "delivered", None)
                .map_err(store_err)?;
            let updated_goal = state
                .store
                .record_goal_delivery_status(&goal.id, "delivered", None)
                .map_err(store_err)?
                .unwrap_or(goal);
            emit_goal_updated(state, &updated_goal);
            Ok(json!({ "ok": true, "goal": updated_goal, "run": updated_run }))
        }
        Err(msg) => {
            let _ = state
                .store
                .update_goal_run_delivery(&run.id, "failed", Some(&msg));
            if let Ok(Some(updated_goal)) =
                state
                    .store
                    .record_goal_delivery_status(&goal.id, "failed", Some(&msg))
            {
                emit_goal_updated(state, &updated_goal);
            }
            Err(RpcError::internal(format!("IM redelivery failed: {msg}")))
        }
    }
}

#[cfg(test)]
#[path = "goal_tests.rs"]
mod tests;

//! In-memory session runtime hub: active turns, pending approvals/questions, and event fan-out.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use chrono::{DateTime, Utc};
use octos_ui_protocol::{
    ActiveToolSnapshot, EventEnvelope, PendingApproval, PendingUserQuestion, RpcError,
    RpcNotification, TeamGrantRevokedPayload, TurnStateSnapshot, events,
};
use serde_json::{Value, json};
use tokio::sync::{RwLock, broadcast};

use crate::backend::TurnHandle;

#[derive(Debug, Clone)]
pub struct BroadcastEvent {
    pub session_id: String,
    pub notification: RpcNotification<Value>,
}

const MAX_ACTIVE_TOOLS_SNAPSHOT: usize = 64;
const MAX_TOOL_PREVIEW_BYTES: usize = 512;

fn truncate_preview(text: &str, max_bytes: usize) -> String {
    let trimmed = text.trim();
    if trimmed.len() <= max_bytes {
        return trimmed.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &trimmed[..end])
}

struct LiveSessionState {
    owner_user_id: String,
    team_workspace_id: Option<String>,
    active_turn: Option<TurnHandle>,
    started_at: Option<DateTime<Utc>>,
    pending_approvals: Vec<PendingApproval>,
    pending_questions: Vec<PendingUserQuestion>,
    active_tools: Vec<ActiveToolSnapshot>,
    has_model_activity: bool,
}

/// Manages active turn handles, pending interactive cards, and real-time WS event broadcasting.
pub struct SessionHub {
    seq: AtomicU64,
    sessions: RwLock<HashMap<String, LiveSessionState>>,
    writes: Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>,
    event_tx: broadcast::Sender<BroadcastEvent>,
    revoke_tx: broadcast::Sender<TeamGrantRevokedPayload>,
}

impl Default for SessionHub {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionHub {
    pub fn new() -> Self {
        let (event_tx, _) = broadcast::channel(1024);
        let (revoke_tx, _) = broadcast::channel(128);
        Self {
            seq: AtomicU64::new(1),
            sessions: RwLock::new(HashMap::new()),
            writes: Mutex::new(HashMap::new()),
            event_tx,
            revoke_tx,
        }
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<BroadcastEvent> {
        self.event_tx.subscribe()
    }

    pub fn subscribe_revocations(&self) -> broadcast::Receiver<TeamGrantRevokedPayload> {
        self.revoke_tx.subscribe()
    }

    pub fn emit_session_event(
        &self,
        session_id: &str,
        turn_id: Option<&str>,
        event_type: &str,
        payload: Value,
    ) {
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        let env = EventEnvelope {
            session_id: session_id.to_string(),
            turn_id: turn_id.map(ToOwned::to_owned),
            event_seq: seq,
            event_type: event_type.to_string(),
            payload,
        };
        let notif =
            RpcNotification::new(event_type, serde_json::to_value(env).unwrap_or(json!({})));
        let _ = self.event_tx.send(BroadcastEvent {
            session_id: session_id.to_string(),
            notification: notif,
        });
    }

    // Hold this only during admission or a session mutation. Disk I/O and
    // branch summarization must not block admission in unrelated sessions.
    pub(crate) fn session_writer(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut writes = self.writes.lock().unwrap_or_else(|e| e.into_inner());
        writes.retain(|_, lock| lock.strong_count() > 0);
        writes.get(id).and_then(Weak::upgrade).unwrap_or_else(|| {
            let lock = Arc::new(tokio::sync::Mutex::new(()));
            writes.insert(id.to_owned(), Arc::downgrade(&lock));
            lock
        })
    }

    pub(crate) fn try_write_session(
        &self,
        id: &str,
    ) -> Result<tokio::sync::OwnedMutexGuard<()>, String> {
        self.session_writer(id)
            .try_lock_owned()
            .map_err(|_| "session is being updated".into())
    }

    pub(crate) async fn lock_idle_session(
        &self,
        id: &str,
    ) -> Result<tokio::sync::OwnedMutexGuard<()>, RpcError> {
        let lock = self.try_write_session(id).map_err(RpcError::conflict)?;
        if self.sessions.read().await.contains_key(id) {
            return Err(RpcError::conflict(
                "cannot modify a session while a turn is running",
            ));
        }
        Ok(lock)
    }

    pub async fn register_turn(
        &self,
        session_id: &str,
        owner_user_id: &str,
        team_workspace_id: Option<String>,
        handle: TurnHandle,
    ) -> Result<(), String> {
        let _lock = self.try_write_session(session_id)?;
        let mut map = self.sessions.write().await;
        if let Some(existing) = map.get(session_id)
            && existing.active_turn.is_some()
        {
            return Err("a turn is already running in this session".into());
        }
        map.insert(
            session_id.to_string(),
            LiveSessionState {
                owner_user_id: owner_user_id.to_string(),
                team_workspace_id,
                active_turn: Some(handle),
                started_at: Some(Utc::now()),
                pending_approvals: Vec::new(),
                pending_questions: Vec::new(),
                active_tools: Vec::new(),
                has_model_activity: false,
            },
        );
        Ok(())
    }

    pub async fn finish_turn(&self, session_id: &str, turn_id: &str) {
        let mut map = self.sessions.write().await;
        if map.get(session_id).is_some_and(|st| {
            st.active_turn
                .as_ref()
                .is_some_and(|h| h.turn_id == turn_id)
        }) {
            map.remove(session_id);
        }
    }

    pub async fn steer_turn(
        &self,
        session_id: &str,
        actor: &str,
        expected: Option<&str>,
        text: &str,
    ) -> Result<Option<String>, RpcError> {
        let map = self.sessions.read().await;
        let Some(st) = map.get(session_id) else {
            return Ok(None);
        };
        let Some(handle) = &st.active_turn else {
            return Ok(None);
        };
        if st.owner_user_id != actor {
            return Err(RpcError::permission_denied(
                "only the user who started this turn can steer it",
            ));
        }
        if expected.is_some_and(|id| id != handle.turn_id) {
            return Err(RpcError::invalid_params(
                "expected_turn_id does not match the active turn",
            ));
        }
        let input = handle
            .input
            .get()
            .ok_or_else(|| RpcError::invalid_request("this turn cannot receive input"))?;
        if handle.is_cancelled() || !input.push(text.to_owned()) {
            return Err(RpcError::invalid_request("this turn is already ending"));
        }
        Ok(Some(handle.turn_id.clone()))
    }

    pub async fn follow_up_turn(
        &self,
        session_id: &str,
        actor: &str,
        expected: Option<&str>,
        text: &str,
    ) -> Result<Option<String>, RpcError> {
        let map = self.sessions.read().await;
        let Some(st) = map.get(session_id) else {
            return Ok(None);
        };
        let Some(handle) = &st.active_turn else {
            return Ok(None);
        };
        if st.owner_user_id != actor {
            return Err(RpcError::permission_denied(
                "only the user who started this turn can queue a follow-up on it",
            ));
        }
        if expected.is_some_and(|id| id != handle.turn_id) {
            return Err(RpcError::invalid_params(
                "expected_turn_id does not match the active turn",
            ));
        }
        let input = handle
            .input
            .get()
            .ok_or_else(|| RpcError::invalid_request("this turn cannot receive input"))?;
        if handle.is_cancelled() || !input.push_follow_up(text.to_owned()) {
            return Err(RpcError::invalid_request("this turn is already ending"));
        }
        Ok(Some(handle.turn_id.clone()))
    }

    pub async fn interrupt_turn(&self, session_id: &str, turn_id: Option<&str>) -> bool {
        let map = self.sessions.read().await;
        if let Some(st) = map.get(session_id)
            && let Some(handle) = &st.active_turn
            && turn_id.is_none_or(|id| id == handle.turn_id)
        {
            handle.cancel();
            return true;
        }
        false
    }

    pub async fn interrupt_all_turns(&self) {
        let map = self.sessions.read().await;
        for st in map.values() {
            if let Some(handle) = &st.active_turn {
                handle.cancel();
            }
        }
    }

    pub async fn push_pending_approval(&self, approval: PendingApproval) {
        let mut map = self.sessions.write().await;
        if let Some(st) = map.get_mut(&approval.session_id) {
            st.pending_approvals.push(approval);
        }
    }

    pub async fn pending_approval_tool(
        &self,
        session_id: &str,
        request_id: &str,
    ) -> Option<String> {
        let map = self.sessions.read().await;
        map.get(session_id)?
            .pending_approvals
            .iter()
            .find(|a| a.request_id == request_id)
            .map(|a| a.tool_name.clone())
    }

    pub async fn resolve_pending_approval(&self, session_id: &str, request_id: &str) -> bool {
        let mut map = self.sessions.write().await;
        if let Some(st) = map.get_mut(session_id) {
            let before = st.pending_approvals.len();
            st.pending_approvals.retain(|a| a.request_id != request_id);
            return st.pending_approvals.len() != before;
        }
        false
    }

    pub async fn push_pending_question(&self, q: PendingUserQuestion) {
        let mut map = self.sessions.write().await;
        if let Some(st) = map.get_mut(&q.session_id) {
            st.pending_questions.push(q);
        }
    }

    pub async fn resolve_pending_question(&self, session_id: &str, request_id: &str) -> bool {
        let mut map = self.sessions.write().await;
        if let Some(st) = map.get_mut(session_id) {
            let before = st.pending_questions.len();
            st.pending_questions.retain(|q| q.request_id != request_id);
            return st.pending_questions.len() != before;
        }
        false
    }

    pub async fn record_model_activity(&self, session_id: &str) {
        let mut map = self.sessions.write().await;
        if let Some(st) = map.get_mut(session_id) {
            st.has_model_activity = true;
        }
    }

    pub async fn record_tool_started(
        &self,
        session_id: &str,
        tool_call_id: &str,
        name: &str,
        arguments: &Value,
    ) {
        let mut map = self.sessions.write().await;
        let Some(st) = map.get_mut(session_id) else {
            return;
        };
        st.has_model_activity = true;
        let args_preview = serde_json::to_string(arguments)
            .ok()
            .filter(|s| !s.is_empty() && s != "{}")
            .map(|s| truncate_preview(&s, MAX_TOOL_PREVIEW_BYTES));
        if let Some(existing) = st
            .active_tools
            .iter_mut()
            .find(|t| t.tool_call_id == tool_call_id)
        {
            existing.name = name.to_string();
            existing.arguments_preview = args_preview;
            existing.status = "running".to_string();
            return;
        }
        if st.active_tools.len() >= MAX_ACTIVE_TOOLS_SNAPSHOT {
            st.active_tools.remove(0);
        }
        st.active_tools.push(ActiveToolSnapshot {
            tool_call_id: tool_call_id.to_string(),
            name: name.to_string(),
            arguments_preview: args_preview,
            latest_progress: None,
            output_preview: None,
            status: "running".to_string(),
            started_at: Utc::now(),
        });
    }

    pub async fn record_tool_progress(&self, session_id: &str, tool_call_id: &str, output: &str) {
        let mut map = self.sessions.write().await;
        let Some(st) = map.get_mut(session_id) else {
            return;
        };
        st.has_model_activity = true;
        let preview = truncate_preview(output, MAX_TOOL_PREVIEW_BYTES);
        if let Some(existing) = st
            .active_tools
            .iter_mut()
            .find(|t| t.tool_call_id == tool_call_id)
        {
            existing.latest_progress = Some(preview);
        } else {
            if st.active_tools.len() >= MAX_ACTIVE_TOOLS_SNAPSHOT {
                st.active_tools.remove(0);
            }
            st.active_tools.push(ActiveToolSnapshot {
                tool_call_id: tool_call_id.to_string(),
                name: "tool".to_string(),
                arguments_preview: None,
                latest_progress: Some(preview),
                output_preview: None,
                status: "running".to_string(),
                started_at: Utc::now(),
            });
        }
    }

    pub async fn record_tool_completed(
        &self,
        session_id: &str,
        tool_call_id: &str,
        name: &str,
        output: &str,
        is_error: bool,
    ) {
        let mut map = self.sessions.write().await;
        let Some(st) = map.get_mut(session_id) else {
            return;
        };
        st.has_model_activity = true;
        let status = if is_error { "error" } else { "complete" }.to_string();
        let preview =
            (!output.trim().is_empty()).then(|| truncate_preview(output, MAX_TOOL_PREVIEW_BYTES));
        if let Some(existing) = st
            .active_tools
            .iter_mut()
            .find(|t| t.tool_call_id == tool_call_id)
        {
            existing.name = name.to_string();
            existing.status = status;
            existing.output_preview = preview;
        } else {
            if st.active_tools.len() >= MAX_ACTIVE_TOOLS_SNAPSHOT {
                st.active_tools.remove(0);
            }
            st.active_tools.push(ActiveToolSnapshot {
                tool_call_id: tool_call_id.to_string(),
                name: name.to_string(),
                arguments_preview: None,
                latest_progress: None,
                output_preview: preview,
                status,
                started_at: Utc::now(),
            });
        }
    }

    pub async fn turn_state(&self, session_id: &str) -> TurnStateSnapshot {
        let map = self.sessions.read().await;
        match map.get(session_id) {
            Some(st) => TurnStateSnapshot {
                session_id: session_id.to_string(),
                running: st.active_turn.is_some(),
                active_turn_id: st.active_turn.as_ref().map(|h| h.turn_id.clone()),
                started_at: st.started_at,
                pending_approvals: st.pending_approvals.clone(),
                pending_questions: st.pending_questions.clone(),
                active_tools: st.active_tools.clone(),
                has_model_activity: st.has_model_activity,
            },
            None => TurnStateSnapshot {
                session_id: session_id.to_string(),
                running: false,
                active_turn_id: None,
                started_at: None,
                pending_approvals: Vec::new(),
                pending_questions: Vec::new(),
                active_tools: Vec::new(),
                has_model_activity: false,
            },
        }
    }

    /// Immediately interrupt any active turn owned by `user_id` (optionally scoped to a team workspace)
    /// and broadcast a `team/grant/revoked` event to connected WebSockets.
    pub async fn revoke_user(&self, user_id: &str, workspace_id: Option<&str>, reason: &str) {
        {
            let map = self.sessions.read().await;
            for st in map.values() {
                if st.owner_user_id != user_id {
                    continue;
                }
                let matches_ws = match workspace_id {
                    Some(ws) => st.team_workspace_id.as_deref() == Some(ws),
                    None => true,
                };
                if matches_ws && let Some(handle) = &st.active_turn {
                    handle.cancel();
                }
            }
        }
        let _ = self.revoke_tx.send(TeamGrantRevokedPayload {
            user_id: user_id.to_string(),
            workspace_id: workspace_id.map(ToOwned::to_owned),
            reason: reason.to_string(),
        });
    }

    pub fn format_revocation_notification(
        payload: &TeamGrantRevokedPayload,
    ) -> RpcNotification<Value> {
        RpcNotification::new(
            events::TEAM_GRANT_REVOKED,
            serde_json::to_value(payload).unwrap_or(json!({})),
        )
    }
}

pub fn new_shared_hub() -> Arc<SessionHub> {
    Arc::new(SessionHub::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use octos_ui_protocol::rpc_error_codes::{INVALID_PARAMS, INVALID_REQUEST, PERMISSION_DENIED};

    #[tokio::test]
    async fn steering_requires_the_live_actors_admitted_turn() {
        let hub = SessionHub::new();
        let active = TurnHandle::new("current");
        hub.register_turn("s", "owner", None, active.clone())
            .await
            .unwrap();
        let send = |actor, expected| hub.steer_turn("s", actor, Some(expected), "clarification");
        assert_eq!(
            send("owner", "current").await.unwrap_err().code,
            INVALID_REQUEST
        );
        let input = active.input.get_or_init(Default::default);
        assert_eq!(
            send("other", "current").await.unwrap_err().code,
            PERMISSION_DENIED
        );
        assert_eq!(
            send("owner", "previous").await.unwrap_err().code,
            INVALID_PARAMS
        );
        assert_eq!(
            send("owner", "current").await.unwrap().as_deref(),
            Some("current")
        );
        assert!(!active.is_cancelled());
        active.cancel();
        assert_eq!(
            send("owner", "current").await.unwrap_err().code,
            INVALID_REQUEST
        );
        assert_eq!(input.close(), ["clarification"]);
        hub.finish_turn("s", "current").await;
        assert!(send("owner", "current").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn late_interrupt_does_not_cancel_the_next_turn() {
        let hub = SessionHub::new();
        let active = TurnHandle::new("new");
        hub.register_turn("session", "owner", None, active.clone())
            .await
            .unwrap();

        assert!(!hub.interrupt_turn("session", Some("old")).await);
        assert!(!hub.interrupt_turn("other", Some("new")).await);
        assert!(!active.is_cancelled());
        assert!(hub.interrupt_turn("session", Some("new")).await);
        assert!(active.is_cancelled());
    }

    #[tokio::test]
    async fn finish_turn_prunes_idle_session_state_from_hub() {
        let hub = SessionHub::new();
        hub.register_turn("ses_1", "u1", None, TurnHandle::new("trn_1"))
            .await
            .unwrap();
        assert_eq!(hub.sessions.read().await.len(), 1);
        assert!(hub.turn_state("ses_1").await.running);

        // Wrong turn_id leaves active turn untouched.
        hub.finish_turn("ses_1", "trn_other").await;
        assert_eq!(hub.sessions.read().await.len(), 1);

        // Matching turn_id removes the idle entry completely.
        hub.finish_turn("ses_1", "trn_1").await;
        assert!(hub.sessions.read().await.is_empty());
        let snap = hub.turn_state("ses_1").await;
        assert!(!snap.running);
        assert!(snap.active_turn_id.is_none());
    }

    #[tokio::test]
    async fn turn_state_tracks_active_tools_and_clears_on_finish() {
        let hub = SessionHub::new();
        hub.register_turn("ses_live", "u1", None, TurnHandle::new("trn_live"))
            .await
            .unwrap();
        assert!(!hub.turn_state("ses_live").await.has_model_activity);

        hub.record_tool_started(
            "ses_live",
            "call_1",
            "workflow_run",
            &json!({"workflow": "deep_research"}),
        )
        .await;
        hub.record_tool_progress("ses_live", "call_1", "[prepare] Preparing workflow…")
            .await;
        let snap = hub.turn_state("ses_live").await;
        assert!(snap.has_model_activity);
        assert_eq!(snap.active_tools.len(), 1);
        assert_eq!(snap.active_tools[0].name, "workflow_run");
        assert_eq!(snap.active_tools[0].status, "running");
        assert_eq!(
            snap.active_tools[0].latest_progress.as_deref(),
            Some("[prepare] Preparing workflow…")
        );

        hub.record_tool_completed("ses_live", "call_1", "workflow_run", "done", false)
            .await;
        let done_snap = hub.turn_state("ses_live").await;
        assert_eq!(done_snap.active_tools[0].status, "complete");

        hub.finish_turn("ses_live", "trn_live").await;
        let cleared = hub.turn_state("ses_live").await;
        assert!(cleared.active_tools.is_empty());
        assert!(!cleared.has_model_activity);
    }
}

//! In-memory session runtime hub: active turns, pending approvals/questions, and event fan-out.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{DateTime, Utc};
use octos_ui_protocol::{
    EventEnvelope, PendingApproval, PendingUserQuestion, RpcNotification, TeamGrantRevokedPayload,
    TurnStateSnapshot, events,
};
use serde_json::{Value, json};
use tokio::sync::{RwLock, broadcast};

use crate::backend::TurnHandle;

#[derive(Debug, Clone)]
pub struct BroadcastEvent {
    pub session_id: String,
    pub notification: RpcNotification<Value>,
}

struct LiveSessionState {
    owner_user_id: String,
    team_workspace_id: Option<String>,
    active_turn: Option<TurnHandle>,
    started_at: Option<DateTime<Utc>>,
    pending_approvals: Vec<PendingApproval>,
    pending_questions: Vec<PendingUserQuestion>,
}

/// Manages active turn handles, pending interactive cards, and real-time WS event broadcasting.
pub struct SessionHub {
    seq: AtomicU64,
    sessions: RwLock<HashMap<String, LiveSessionState>>,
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

    pub async fn register_turn(
        &self,
        session_id: &str,
        owner_user_id: &str,
        team_workspace_id: Option<String>,
        handle: TurnHandle,
    ) -> Result<(), String> {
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
            },
        );
        Ok(())
    }

    pub async fn finish_turn(&self, session_id: &str, turn_id: &str) {
        let mut map = self.sessions.write().await;
        if let Some(st) = map.get_mut(session_id)
            && st
                .active_turn
                .as_ref()
                .is_some_and(|h| h.turn_id == turn_id)
        {
            st.active_turn = None;
            st.started_at = None;
            st.pending_approvals.clear();
            st.pending_questions.clear();
        }
    }

    pub async fn interrupt_turn(&self, session_id: &str) -> bool {
        let map = self.sessions.read().await;
        if let Some(st) = map.get(session_id)
            && let Some(handle) = &st.active_turn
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
            },
            None => TurnStateSnapshot {
                session_id: session_id.to_string(),
                running: false,
                active_turn_id: None,
                started_at: None,
                pending_approvals: Vec::new(),
                pending_questions: Vec::new(),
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

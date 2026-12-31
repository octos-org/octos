//! Minimal `TurnBackend` trait decoupling `octos-server` / `octos-cli` from `octos-harness`.
//!
//! `octos-harness` plugs in via [`crate::HarnessTurnBackend`], implementing [`TurnBackend`] and
//! passing an `Arc<dyn TurnBackend>` into `AppState::new`.

use std::sync::Arc;

use async_trait::async_trait;
use eyre::Result;
use octos_store::LlmRouteSecret;
use octos_ui_protocol::{
    ApprovalDecision, CitationRef, McpConnectorConfig, MediaAttachment, MessageRecord,
    PendingApproval, PendingUserQuestion, PermissionProfile, PlanStep, ToolCallRecord,
    ToolStatusItem, TurnUsage,
};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Cancellation handle returned when a turn starts.
#[derive(Debug, Clone)]
pub struct TurnHandle {
    pub turn_id: String,
    cancel: CancellationToken,
    pub(crate) input: Arc<std::sync::OnceLock<octos_harness::PendingInput>>,
    /// Per-turn restrictions can narrow, never expand, the profile's tools.
    pub(crate) tool_allowlist: Option<Arc<[String]>>,
}

impl TurnHandle {
    pub fn new(turn_id: impl Into<String>) -> Self {
        Self {
            turn_id: turn_id.into(),
            cancel: CancellationToken::new(),
            input: Arc::default(),
            tool_allowlist: None,
        }
    }

    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    pub async fn cancelled(&self) {
        self.cancel.cancelled().await;
    }
}

/// Complete context passed to [`TurnBackend::start_turn`].
#[derive(Debug, Clone)]
pub struct TurnRequest {
    pub session_id: String,
    pub turn_id: String,
    pub workspace_root: String,
    pub input: String,
    pub media: Vec<MediaAttachment>,
    pub actor_user_id: Option<String>,
    pub actor_is_admin: bool,
    pub history: Vec<MessageRecord>,
    pub permission_profile: PermissionProfile,
    pub approval_scopes: Vec<String>,
    pub allow_saved_approval_scopes: bool,
    pub allow_user_questions: bool,
    pub allow_web_tools: bool,
    pub allow_goal_tools: bool,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub llm_route: Option<LlmRouteSecret>,
    pub fallback_routes: Vec<LlmRouteSecret>,
    pub mcp_connectors: Vec<McpConnectorConfig>,
    pub notebook: Option<crate::notebook::NotebookTurnConfig>,
}

/// A reset may exceed locally buffered bytes or split a UTF-8 character.
pub(crate) fn discard_draft_tail(text: &mut String, bytes: usize) {
    text.truncate(text.floor_char_boundary(text.len().saturating_sub(bytes)));
}

/// Streaming events produced by a [`TurnBackend`] during a turn.
#[derive(Debug, Clone)]
pub enum TurnEvent {
    Started,
    SteerApplied {
        text: String,
    },
    FollowUpApplied {
        text: String,
    },
    MessageDelta {
        delta: String,
    },
    ReasoningDelta {
        delta: String,
    },
    /// Discard only the pending model request. Completed tool steps stay intact.
    DraftReset {
        text_bytes: usize,
        reasoning_bytes: usize,
    },
    ToolStarted {
        tool_call_id: String,
        name: String,
        arguments: Value,
    },
    ToolProgress {
        tool_call_id: String,
        output: String,
    },
    ToolCompleted {
        tool_call_id: String,
        name: String,
        output: String,
        is_error: bool,
    },
    ApprovalRequested(PendingApproval),
    ApprovalAutoResolved {
        request_id: String,
        scope: String,
    },
    ApprovalDecided {
        request_id: String,
        decision: ApprovalDecision,
    },
    ApprovalCancelled {
        request_id: String,
    },
    UserQuestionRequested(PendingUserQuestion),
    UserQuestionAnswered {
        request_id: String,
        answers: Value,
    },
    UserQuestionCancelled {
        request_id: String,
    },
    FileAttached {
        handle: String,
        filename: String,
        mime_type: Option<String>,
    },
    PlanUpdated {
        steps: Vec<PlanStep>,
    },
    ProgressUpdated {
        message: String,
        percent: Option<u8>,
    },
    Warning {
        message: String,
    },
    ModelResponse {
        iteration: usize,
        stop_reason: String,
        tool_calls: usize,
        usage: TurnUsage,
    },
    Completed {
        content: String,
        reasoning: Option<String>,
        tool_calls: Vec<ToolCallRecord>,
        citations: Vec<CitationRef>,
        usage: Option<TurnUsage>,
    },
    Error {
        message: String,
        tool_calls: Vec<ToolCallRecord>,
        /// Tokens the turn used before it failed, when the backend counted them.
        usage: Option<TurnUsage>,
    },
}

/// Live OASP v0.3.0 semantic KV & anchor state observed for a session.
#[derive(Clone)]
pub struct SessionOaspState {
    pub provider: Arc<octos_llm::oasp::OaspProvider>,
    pub route_label: Option<String>,
    /// Generation cap sent to this model on the last completed request.
    pub last_max_output_tokens: Option<u32>,
    pub server_ctx_id: Option<String>,
    pub restored_boundary_id: Option<String>,
    pub restored_prefix_tokens: Option<u64>,
    pub re_prefill_tokens: Option<u64>,
    pub anchor_count: Option<usize>,
    pub tok_per_s: Option<f64>,
    pub cache_read_tokens: u64,
    pub input_tokens: u64,
}

impl SessionOaspState {
    pub(crate) fn new(
        provider: Arc<octos_llm::oasp::OaspProvider>,
        route_label: Option<String>,
    ) -> Self {
        Self {
            provider,
            route_label,
            last_max_output_tokens: None,
            server_ctx_id: None,
            restored_boundary_id: None,
            restored_prefix_tokens: None,
            re_prefill_tokens: None,
            anchor_count: None,
            tok_per_s: None,
            cache_read_tokens: 0,
            input_tokens: 0,
        }
    }
}

/// Minimal execution boundary between the thin server/CLI and an agent harness (`octos-harness`).
#[async_trait]
pub trait TurnBackend: Send + Sync + 'static {
    fn supports_steering(&self) -> bool {
        false
    }

    /// Start executing a turn asynchronously, streaming [`TurnEvent`]s into `events`.
    async fn start_turn(
        &self,
        req: TurnRequest,
        events: mpsc::Sender<TurnEvent>,
    ) -> Result<TurnHandle>;

    /// Start executing a turn reusing a caller-reserved [`TurnHandle`] (so the
    /// session hub and backend share the exact same cancellation token without
    /// spawning an extra watcher task). Backends that do not override this fall
    /// back to [`Self::start_turn`].
    async fn start_turn_with_handle(
        &self,
        req: TurnRequest,
        events: mpsc::Sender<TurnEvent>,
        handle: TurnHandle,
    ) -> Result<TurnHandle> {
        let _ = handle;
        self.start_turn(req, events).await
    }

    /// Deliver an approval decision for a pending tool request.
    async fn respond_approval(
        &self,
        session_id: &str,
        request_id: &str,
        decision: ApprovalDecision,
    ) -> Result<()>;

    /// Deliver an approval decision with an optional granular scope (e.g. `exec_command:cargo test`).
    async fn respond_approval_with_scope(
        &self,
        session_id: &str,
        request_id: &str,
        decision: ApprovalDecision,
        _scope: Option<&str>,
    ) -> Result<()> {
        self.respond_approval(session_id, request_id, decision)
            .await
    }

    /// Deliver structured user answers to a pending `user_question/requested` prompt.
    async fn respond_user_question(
        &self,
        session_id: &str,
        request_id: &str,
        answers: Value,
    ) -> Result<()>;

    /// Advertise built-in tools supported by this backend for `tool/status/list`.
    async fn list_builtin_tools(&self) -> Vec<ToolStatusItem>;

    /// Attach server-managed blackboard & peer runtime handles (called once from `AppState::with_memory`).
    fn attach_peer_runtime(
        &self,
        _store: Arc<octos_store::Store>,
        _hub: Arc<crate::hub::SessionHub>,
        _peers: std::sync::Weak<crate::peers::PeerManager>,
    ) {
    }

    /// Attach a weak reference to [`crate::AppState`] so server-owned tools (e.g.
    /// scheduled goal management) reuse canonical server RBAC and runtime state.
    fn attach_app_state(&self, _state: std::sync::Weak<crate::AppState>) {}

    /// Return live OASP provider and semantic KV telemetry for `session_id`, if active.
    fn session_oasp_state(&self, _session_id: &str) -> Option<SessionOaspState> {
        None
    }

    /// Tear down a deleted session and reap any background commands it owns.
    async fn close_session(&self, _session_id: &str) {}

    /// Invalidate cached session instructions and provider KV contexts for a profile
    /// after long-term memory changes (`memory/delete`, `memory/edit`, `memory/consolidate`).
    async fn invalidate_profile_sessions(&self, _profile_id: &str) {}

    /// Gracefully tear down all sessions and reap every background command process group.
    async fn shutdown(&self) {}
}

/// Test-only offline echo backend for unit tests that exercise HTTP/WS/stdio plumbing without a
/// live LLM provider. Production callers must wire [`crate::HarnessTurnBackend`].
#[cfg(test)]
pub(crate) struct StubTurnBackend;

#[cfg(test)]
impl StubTurnBackend {
    pub(crate) fn new() -> Self {
        Self
    }
}

#[cfg(test)]
#[async_trait]
impl TurnBackend for StubTurnBackend {
    async fn start_turn(
        &self,
        req: TurnRequest,
        events: mpsc::Sender<TurnEvent>,
    ) -> Result<TurnHandle> {
        let handle = TurnHandle::new(req.turn_id.clone());
        let task_handle = handle.clone();
        tokio::spawn(async move {
            let _ = events.send(TurnEvent::Started).await;
            if task_handle.is_cancelled() {
                let _ = events
                    .send(TurnEvent::Error {
                        message: "turn interrupted".into(),
                        tool_calls: Vec::new(),
                        usage: None,
                    })
                    .await;
                return;
            }
            let reply = format!("Echo: {}", req.input);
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
                    citations: Vec::new(),
                    usage: Some(TurnUsage {
                        input_tokens: req.input.len() as u64,
                        output_tokens: 16,
                        cache_read_tokens: 0,
                        cache_write_tokens: 0,
                        ..Default::default()
                    }),
                })
                .await;
        });
        Ok(handle)
    }

    async fn respond_approval(
        &self,
        _session_id: &str,
        _request_id: &str,
        _decision: ApprovalDecision,
    ) -> Result<()> {
        Ok(())
    }

    async fn respond_user_question(
        &self,
        _session_id: &str,
        _request_id: &str,
        _answers: Value,
    ) -> Result<()> {
        Ok(())
    }

    async fn list_builtin_tools(&self) -> Vec<ToolStatusItem> {
        vec![
            ToolStatusItem {
                name: "exec_command".into(),
                source: "builtin".into(),
                description: Some("Execute shell commands in workspace".into()),
                enabled: true,
            },
            ToolStatusItem {
                name: "read_file".into(),
                source: "builtin".into(),
                description: Some("Read workspace files".into()),
                enabled: true,
            },
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn turn_handle_cancel_before_cancelled_resolves_immediately() {
        let handle = TurnHandle::new("trn_pre_cancel");
        assert!(!handle.is_cancelled());
        handle.cancel();
        assert!(handle.is_cancelled());

        tokio::time::timeout(Duration::from_millis(200), handle.cancelled())
            .await
            .expect("cancelled() must resolve immediately when cancel() was called first");
    }

    #[tokio::test]
    async fn turn_handle_cancel_wakes_concurrent_waiters() {
        let handle = TurnHandle::new("trn_concurrent");
        let w1 = handle.clone();
        let w2 = handle.clone();
        let t1 = tokio::spawn(async move { w1.cancelled().await });
        let t2 = tokio::spawn(async move { w2.cancelled().await });

        tokio::task::yield_now().await;
        handle.cancel();

        tokio::time::timeout(Duration::from_millis(200), async {
            t1.await.unwrap();
            t2.await.unwrap();
        })
        .await
        .expect("all waiters must observe cancellation without lost wakeups");
    }
}

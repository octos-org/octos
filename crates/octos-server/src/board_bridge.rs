//! Bridge connecting `octos-store` SQLite blackboard persistence with `octos-harness`
//! (`BoardBackend` + `BoardNotifier`), `SessionHub` OUP event fan-out, `@mention` peer wake,
//! and OASP `prefetch_anchor`.

use std::sync::{Arc, Weak};

use octos_harness::{
    BoardBackend, BoardClaimOutcome, BoardError, BoardHandle, BoardNotifier, BoardPost, BoardTask,
    BoardTaskStatus, ScopeOverlap,
};
use octos_store::Store;
use octos_store::board::{
    BoardOpError, BoardPostRecord, BoardTaskClaimResult, BoardTaskRecord,
    BoardTaskStatus as StoreStatus, ScopeOverlapWarning,
};
use serde_json::json;

use crate::backend::TurnBackend;
use crate::hub::SessionHub;
use crate::peers::PeerManager;

fn to_store_status(s: BoardTaskStatus) -> StoreStatus {
    match s {
        BoardTaskStatus::Open => StoreStatus::Open,
        BoardTaskStatus::InProgress => StoreStatus::InProgress,
        BoardTaskStatus::Blocked => StoreStatus::Blocked,
        BoardTaskStatus::Completed => StoreStatus::Completed,
        BoardTaskStatus::Failed => StoreStatus::Failed,
    }
}

fn from_store_status(s: StoreStatus) -> BoardTaskStatus {
    match s {
        StoreStatus::Open => BoardTaskStatus::Open,
        StoreStatus::InProgress => BoardTaskStatus::InProgress,
        StoreStatus::Blocked => BoardTaskStatus::Blocked,
        StoreStatus::Completed => BoardTaskStatus::Completed,
        StoreStatus::Failed => BoardTaskStatus::Failed,
    }
}

fn from_store_post(p: BoardPostRecord) -> BoardPost {
    BoardPost {
        id: p.id,
        board_id: p.board_id,
        seq: p.seq,
        author: p.author,
        topic: p.topic,
        body: p.body,
        mentions: p.mentions,
        oasp_anchor_id: p.oasp_anchor_id,
        created_at_ms: p.created_at_ms,
    }
}

fn from_store_task(t: BoardTaskRecord) -> BoardTask {
    BoardTask {
        id: t.id,
        board_id: t.board_id,
        title: t.title,
        description: t.description,
        status: from_store_status(t.status),
        owner: t.owner,
        created_by: t.created_by,
        blocked_by: t.blocked_by,
        write_scopes: t.write_scopes,
        result_summary: t.result_summary,
        revision: t.revision,
        created_at_ms: t.created_at_ms,
        updated_at_ms: t.updated_at_ms,
    }
}

fn from_store_overlap(w: ScopeOverlapWarning) -> ScopeOverlap {
    ScopeOverlap {
        other_task_id: w.other_task_id,
        other_owner: w.other_owner,
        overlapping_scope: w.overlapping_scope,
        other_scope: w.other_scope,
    }
}

fn from_store_err(e: BoardOpError) -> BoardError {
    match e {
        BoardOpError::NotFound(m) => BoardError::NotFound(m),
        BoardOpError::LimitReached(m) => BoardError::LimitReached(m),
        BoardOpError::InvalidInput(m) => BoardError::InvalidInput(m),
        BoardOpError::RevisionConflict {
            expected,
            actual,
            current_status,
            current_owner,
        } => BoardError::RevisionConflict {
            expected,
            actual,
            current_status: from_store_status(current_status),
            current_owner,
        },
        BoardOpError::BlockedByDependencies { pending } => {
            BoardError::BlockedByDependencies { pending }
        }
        BoardOpError::InvalidTransition { from, to } => BoardError::InvalidTransition {
            from: from_store_status(from),
            to: from_store_status(to),
        },
        BoardOpError::Storage(m) => BoardError::Storage(m),
    }
}

/// SQLite-backed [`BoardBackend`] delegating directly to `octos_store::Store`.
pub struct StoreBoardBackend {
    store: Arc<Store>,
}

impl StoreBoardBackend {
    pub fn new(store: Arc<Store>) -> Self {
        Self { store }
    }
}

impl BoardBackend for StoreBoardBackend {
    fn post(
        &self,
        board_id: &str,
        author: &str,
        topic: &str,
        body: &str,
        mentions: &[String],
        oasp_anchor_id: Option<&str>,
    ) -> Result<BoardPost, BoardError> {
        self.store
            .board_post(board_id, author, topic, body, mentions, oasp_anchor_id)
            .map(from_store_post)
            .map_err(from_store_err)
    }

    fn read(
        &self,
        board_id: &str,
        since_seq: u64,
        topic: Option<&str>,
        limit: usize,
    ) -> Result<Vec<BoardPost>, BoardError> {
        self.store
            .board_read(board_id, since_seq, topic, limit)
            .map(|posts| posts.into_iter().map(from_store_post).collect())
            .map_err(from_store_err)
    }

    fn has_anchor(&self, board_id: &str, anchor_id: &str) -> Result<bool, BoardError> {
        self.store
            .board_has_anchor(board_id, anchor_id)
            .map_err(from_store_err)
    }

    fn task_create(
        &self,
        board_id: &str,
        created_by: &str,
        title: &str,
        description: &str,
        blocked_by: &[String],
        write_scopes: &[String],
    ) -> Result<BoardTask, BoardError> {
        self.store
            .board_task_create(
                board_id,
                created_by,
                title,
                description,
                blocked_by,
                write_scopes,
            )
            .map(from_store_task)
            .map_err(from_store_err)
    }

    fn task_list(
        &self,
        board_id: &str,
        status: Option<BoardTaskStatus>,
        owner: Option<&str>,
    ) -> Result<Vec<BoardTask>, BoardError> {
        self.store
            .board_task_list(board_id, status.map(to_store_status), owner)
            .map(|tasks| tasks.into_iter().map(from_store_task).collect())
            .map_err(from_store_err)
    }

    fn task_claim(
        &self,
        board_id: &str,
        task_id: &str,
        owner: &str,
        expected_revision: u64,
    ) -> Result<BoardClaimOutcome, BoardError> {
        self.store
            .board_task_claim(board_id, task_id, owner, expected_revision)
            .map(
                |BoardTaskClaimResult {
                     task,
                     scope_warnings,
                 }| BoardClaimOutcome {
                    task: from_store_task(task),
                    scope_warnings: scope_warnings.into_iter().map(from_store_overlap).collect(),
                },
            )
            .map_err(from_store_err)
    }

    fn task_update(
        &self,
        board_id: &str,
        task_id: &str,
        expected_revision: u64,
        status: BoardTaskStatus,
        result_summary: Option<&str>,
    ) -> Result<BoardTask, BoardError> {
        self.store
            .board_task_update(
                board_id,
                task_id,
                expected_revision,
                to_store_status(status),
                result_summary,
            )
            .map(from_store_task)
            .map_err(from_store_err)
    }
}

/// Host notifier emitting OUP blackboard events, waking `@mentioned` peers, and
/// proactively warming relayed OASP semantic anchors (`prefetch_anchor`).
pub struct ServerBoardNotifier {
    hub: Arc<SessionHub>,
    backend: Arc<dyn TurnBackend>,
    peers: Weak<PeerManager>,
}

impl ServerBoardNotifier {
    pub fn new(
        hub: Arc<SessionHub>,
        backend: Arc<dyn TurnBackend>,
        peers: Weak<PeerManager>,
    ) -> Self {
        Self {
            hub,
            backend,
            peers,
        }
    }
}

impl BoardNotifier for ServerBoardNotifier {
    fn on_post(&self, post: &BoardPost) {
        self.hub.emit_session_event(
            &post.board_id,
            None,
            "board/post/created",
            json!({ "post": post }),
        );

        // Warm relayed OASP semantic anchor into L1 HBM proactively (only if owned by the
        // board session's active OASP context).
        if let Some(anchor_id) = post.oasp_anchor_id.clone()
            && let Some(oasp_state) = self.backend.session_oasp_state(&post.board_id)
            && let Ok(rt) = tokio::runtime::Handle::try_current()
        {
            rt.spawn(async move {
                if crate::oasp_api::is_anchor_owned_by_session(&oasp_state, &anchor_id)
                    .await
                    .unwrap_or(false)
                {
                    let _ = octos_llm::SessionControl::prefetch_anchor(
                        oasp_state.provider.as_ref(),
                        &anchor_id,
                    )
                    .await;
                }
            });
        }

        // Wake any `@mentioned` idle task peers attached to the same board.
        if !post.mentions.is_empty()
            && let Some(peers) = self.peers.upgrade()
            && let Ok(rt) = tokio::runtime::Handle::try_current()
        {
            let post_clone = post.clone();
            rt.spawn(async move {
                peers.wake_mentioned_peers(&post_clone).await;
            });
        }
    }

    fn on_task_updated(&self, task: &BoardTask) {
        self.hub.emit_session_event(
            &task.board_id,
            None,
            "board/task/updated",
            json!({ "task": task }),
        );
    }
}

/// Construct a wired [`BoardHandle`] for a session or peer turn.
pub fn board_handle_for_session(
    store: Arc<Store>,
    hub: Arc<SessionHub>,
    backend: Arc<dyn TurnBackend>,
    peers: Weak<PeerManager>,
    board_id: impl Into<String>,
    actor: impl Into<String>,
) -> BoardHandle {
    let backend_impl = Arc::new(StoreBoardBackend::new(store));
    let notifier = Arc::new(ServerBoardNotifier::new(hub, backend, peers));
    BoardHandle::new(backend_impl, board_id, actor).with_notifier(notifier)
}

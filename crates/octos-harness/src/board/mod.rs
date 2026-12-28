//! Agent blackboard domain model, backend trait, in-memory store, and notification hook.
//!
//! Supports two complementary coordination primitives across subagents and peer agents:
//! 1. **Knowledge posts**: ordered, topic-tagged notes with `@mention` fan-out and
//!    tenant-verified OASP semantic anchor relay (`oasp_anchor_id`).
//! 2. **CAS Shared Task DAG**: optimistic-concurrency (`expected_revision`) task claiming
//!    with `blocked_by` dependency enforcement and advisory `write_scopes` overlap warnings.

pub mod tools;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use chrono::Utc;
use serde::{Deserialize, Serialize};

pub const MAX_BOARD_TASKS: usize = 256;
pub const MAX_BOARD_READ_LIMIT: usize = 50;
pub const MAX_POST_BODY_BYTES: usize = 32 * 1024;
pub const MAX_TASK_DESC_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoardTaskStatus {
    Open,
    InProgress,
    Blocked,
    Completed,
    Failed,
}

impl BoardTaskStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::InProgress => "in_progress",
            Self::Blocked => "blocked",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, BoardError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "open" => Ok(Self::Open),
            "in_progress" => Ok(Self::InProgress),
            "blocked" => Ok(Self::Blocked),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            other => Err(BoardError::InvalidInput(format!(
                "invalid board task status `{other}`"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardPost {
    pub id: String,
    pub board_id: String,
    pub seq: u64,
    pub author: String,
    pub topic: String,
    pub body: String,
    pub mentions: Vec<String>,
    pub oasp_anchor_id: Option<String>,
    pub created_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardTask {
    pub id: String,
    pub board_id: String,
    pub title: String,
    pub description: String,
    pub status: BoardTaskStatus,
    pub owner: Option<String>,
    pub created_by: String,
    pub blocked_by: Vec<String>,
    pub write_scopes: Vec<String>,
    pub result_summary: Option<String>,
    pub revision: u64,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeOverlap {
    pub other_task_id: String,
    pub other_owner: Option<String>,
    pub overlapping_scope: String,
    pub other_scope: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardClaimOutcome {
    pub task: BoardTask,
    pub scope_warnings: Vec<ScopeOverlap>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoardError {
    NotFound(String),
    LimitReached(String),
    InvalidInput(String),
    RevisionConflict {
        expected: u64,
        actual: u64,
        current_status: BoardTaskStatus,
        current_owner: Option<String>,
    },
    BlockedByDependencies {
        pending: Vec<String>,
    },
    InvalidTransition {
        from: BoardTaskStatus,
        to: BoardTaskStatus,
    },
    Storage(String),
}

impl std::fmt::Display for BoardError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(msg) => write!(f, "not found: {msg}"),
            Self::LimitReached(msg) => write!(f, "limit reached: {msg}"),
            Self::InvalidInput(msg) => write!(f, "invalid input: {msg}"),
            Self::RevisionConflict {
                expected,
                actual,
                current_status,
                current_owner,
            } => write!(
                f,
                "revision conflict: expected revision {expected}, actual revision {actual} (status={}, owner={})",
                current_status.as_str(),
                current_owner.as_deref().unwrap_or("none")
            ),
            Self::BlockedByDependencies { pending } => write!(
                f,
                "task is blocked by incomplete dependencies: {}",
                pending.join(", ")
            ),
            Self::InvalidTransition { from, to } => write!(
                f,
                "invalid task transition from `{}` to `{}`",
                from.as_str(),
                to.as_str()
            ),
            Self::Storage(msg) => write!(f, "storage error: {msg}"),
        }
    }
}

impl std::error::Error for BoardError {}

/// Storage abstraction for agent blackboards (`InMemoryBoard` for standalone/CLI,
/// SQLite `Store` adapter for `octos-server`).
pub trait BoardBackend: Send + Sync {
    fn post(
        &self,
        board_id: &str,
        author: &str,
        topic: &str,
        body: &str,
        mentions: &[String],
        oasp_anchor_id: Option<&str>,
    ) -> Result<BoardPost, BoardError>;

    fn read(
        &self,
        board_id: &str,
        since_seq: u64,
        topic: Option<&str>,
        limit: usize,
    ) -> Result<Vec<BoardPost>, BoardError>;

    fn has_anchor(&self, board_id: &str, anchor_id: &str) -> Result<bool, BoardError>;

    fn task_create(
        &self,
        board_id: &str,
        created_by: &str,
        title: &str,
        description: &str,
        blocked_by: &[String],
        write_scopes: &[String],
    ) -> Result<BoardTask, BoardError>;

    fn task_list(
        &self,
        board_id: &str,
        status: Option<BoardTaskStatus>,
        owner: Option<&str>,
    ) -> Result<Vec<BoardTask>, BoardError>;

    fn task_claim(
        &self,
        board_id: &str,
        task_id: &str,
        owner: &str,
        expected_revision: u64,
    ) -> Result<BoardClaimOutcome, BoardError>;

    fn task_update(
        &self,
        board_id: &str,
        task_id: &str,
        expected_revision: u64,
        status: BoardTaskStatus,
        result_summary: Option<&str>,
    ) -> Result<BoardTask, BoardError>;
}

/// Optional host callback invoked after successful board mutations (used by
/// `octos-server` to broadcast OUP events, wake `@mentioned` peers, and trigger
/// OASP `prefetch_anchor` for relayed semantic anchors).
pub trait BoardNotifier: Send + Sync {
    fn on_post(&self, _post: &BoardPost) {}
    fn on_task_updated(&self, _task: &BoardTask) {}
}

/// Scoped handle attached to an `Agent` (and narrowed with per-role `actor`
/// attribution for subagents and peer agents).
#[derive(Clone)]
pub struct BoardHandle {
    backend: Arc<dyn BoardBackend>,
    board_id: String,
    actor: String,
    notifier: Option<Arc<dyn BoardNotifier>>,
}

impl BoardHandle {
    pub fn new(
        backend: Arc<dyn BoardBackend>,
        board_id: impl Into<String>,
        actor: impl Into<String>,
    ) -> Self {
        Self {
            backend,
            board_id: board_id.into(),
            actor: actor.into(),
            notifier: None,
        }
    }

    pub fn in_memory(board_id: impl Into<String>, actor: impl Into<String>) -> Self {
        Self::new(Arc::new(InMemoryBoard::default()), board_id, actor)
    }

    pub fn with_notifier(mut self, notifier: Arc<dyn BoardNotifier>) -> Self {
        self.notifier = Some(notifier);
        self
    }

    /// Return a handle bound to the same board and backend under a different actor identity.
    pub fn for_actor(&self, actor: impl Into<String>) -> Self {
        Self {
            backend: self.backend.clone(),
            board_id: self.board_id.clone(),
            actor: actor.into(),
            notifier: self.notifier.clone(),
        }
    }

    pub fn board_id(&self) -> &str {
        &self.board_id
    }

    pub fn actor(&self) -> &str {
        &self.actor
    }

    pub fn post(
        &self,
        topic: &str,
        body: &str,
        mentions: &[String],
        oasp_anchor_id: Option<&str>,
    ) -> Result<BoardPost, BoardError> {
        let post = self.backend.post(
            &self.board_id,
            &self.actor,
            topic,
            body,
            mentions,
            oasp_anchor_id,
        )?;
        if let Some(notifier) = &self.notifier {
            notifier.on_post(&post);
        }
        Ok(post)
    }

    pub fn read(
        &self,
        since_seq: u64,
        topic: Option<&str>,
        limit: usize,
    ) -> Result<Vec<BoardPost>, BoardError> {
        self.backend.read(&self.board_id, since_seq, topic, limit)
    }

    pub fn has_anchor(&self, anchor_id: &str) -> bool {
        self.backend
            .has_anchor(&self.board_id, anchor_id)
            .unwrap_or(false)
    }

    pub fn task_create(
        &self,
        title: &str,
        description: &str,
        blocked_by: &[String],
        write_scopes: &[String],
    ) -> Result<BoardTask, BoardError> {
        let task = self.backend.task_create(
            &self.board_id,
            &self.actor,
            title,
            description,
            blocked_by,
            write_scopes,
        )?;
        if let Some(notifier) = &self.notifier {
            notifier.on_task_updated(&task);
        }
        Ok(task)
    }

    pub fn task_list(
        &self,
        status: Option<BoardTaskStatus>,
        owner: Option<&str>,
    ) -> Result<Vec<BoardTask>, BoardError> {
        self.backend.task_list(&self.board_id, status, owner)
    }

    pub fn task_claim(
        &self,
        task_id: &str,
        expected_revision: u64,
    ) -> Result<BoardClaimOutcome, BoardError> {
        let outcome =
            self.backend
                .task_claim(&self.board_id, task_id, &self.actor, expected_revision)?;
        if let Some(notifier) = &self.notifier {
            notifier.on_task_updated(&outcome.task);
        }
        Ok(outcome)
    }

    pub fn task_update(
        &self,
        task_id: &str,
        expected_revision: u64,
        status: BoardTaskStatus,
        result_summary: Option<&str>,
    ) -> Result<BoardTask, BoardError> {
        let task = self.backend.task_update(
            &self.board_id,
            task_id,
            expected_revision,
            status,
            result_summary,
        )?;
        if let Some(notifier) = &self.notifier {
            notifier.on_task_updated(&task);
        }
        Ok(task)
    }
}

#[derive(Default)]
struct BoardBucket {
    next_seq: u64,
    next_id: u64,
    posts: Vec<BoardPost>,
    tasks: Vec<BoardTask>,
}

/// Process-local in-memory blackboard implementation for standalone CLI runs and unit tests.
#[derive(Default)]
pub struct InMemoryBoard {
    buckets: Mutex<HashMap<String, BoardBucket>>,
}

fn normalize_mentions(raw: &[String], body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut push_unique = |s: &str| {
        let trimmed = s.trim().trim_start_matches('@').to_ascii_lowercase();
        if !trimmed.is_empty()
            && trimmed.len() <= 64
            && trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
            && !out.contains(&trimmed)
        {
            out.push(trimmed);
        }
    };
    for item in raw {
        push_unique(item);
    }
    let bytes = body.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'@' && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric()) {
            let start = i + 1;
            let mut end = start;
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric()
                    || matches!(bytes[end], b'-' | b'_' | b'.' | b':'))
            {
                end += 1;
            }
            if end > start {
                push_unique(body[start..end].trim_end_matches(['.', ':']));
            }
            i = end;
        } else {
            i += 1;
        }
    }
    out
}

fn normalize_scope(raw: &str) -> String {
    raw.trim()
        .trim_start_matches("./")
        .trim_matches('/')
        .to_string()
}

fn scopes_overlap(a: &str, b: &str) -> bool {
    let a = normalize_scope(a);
    let b = normalize_scope(b);
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a == b || a == "*" || b == "*" {
        return true;
    }
    a.strip_prefix(&b).is_some_and(|rest| rest.starts_with('/'))
        || b.strip_prefix(&a).is_some_and(|rest| rest.starts_with('/'))
}

impl BoardBackend for InMemoryBoard {
    fn post(
        &self,
        board_id: &str,
        author: &str,
        topic: &str,
        body: &str,
        mentions: &[String],
        oasp_anchor_id: Option<&str>,
    ) -> Result<BoardPost, BoardError> {
        let board_id = board_id.trim();
        let author = author.trim();
        let topic = topic.trim();
        let body = body.trim();
        if board_id.is_empty() || author.is_empty() || topic.is_empty() || body.is_empty() {
            return Err(BoardError::InvalidInput(
                "board_id, author, topic, and body must be non-empty".into(),
            ));
        }
        if body.len() > MAX_POST_BODY_BYTES {
            return Err(BoardError::InvalidInput(format!(
                "body exceeds {MAX_POST_BODY_BYTES} bytes"
            )));
        }
        let mentions = normalize_mentions(mentions, body);
        let anchor = oasp_anchor_id
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 256)
            .map(str::to_owned);
        let mut map = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        let bucket = map.entry(board_id.to_string()).or_default();
        bucket.next_seq += 1;
        bucket.next_id += 1;
        let post = BoardPost {
            id: format!("post_{}", bucket.next_id),
            board_id: board_id.to_string(),
            seq: bucket.next_seq,
            author: author.to_string(),
            topic: topic.to_string(),
            body: body.to_string(),
            mentions,
            oasp_anchor_id: anchor,
            created_at_ms: Utc::now().timestamp_millis(),
        };
        bucket.posts.push(post.clone());
        Ok(post)
    }

    fn read(
        &self,
        board_id: &str,
        since_seq: u64,
        topic: Option<&str>,
        limit: usize,
    ) -> Result<Vec<BoardPost>, BoardError> {
        let topic_filter = topic.map(str::trim).filter(|s| !s.is_empty());
        let limit = limit.clamp(1, MAX_BOARD_READ_LIMIT);
        let map = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        let Some(bucket) = map.get(board_id.trim()) else {
            return Ok(Vec::new());
        };
        Ok(bucket
            .posts
            .iter()
            .filter(|p| p.seq > since_seq && topic_filter.is_none_or(|t| p.topic == t))
            .take(limit)
            .cloned()
            .collect())
    }

    fn has_anchor(&self, board_id: &str, anchor_id: &str) -> Result<bool, BoardError> {
        let anchor_id = anchor_id.trim();
        if anchor_id.is_empty() {
            return Ok(false);
        }
        let map = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        Ok(map.get(board_id.trim()).is_some_and(|bucket| {
            bucket
                .posts
                .iter()
                .any(|p| p.oasp_anchor_id.as_deref() == Some(anchor_id))
        }))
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
        let board_id = board_id.trim();
        let created_by = created_by.trim();
        let title = title.trim();
        let description = description.trim();
        if board_id.is_empty() || created_by.is_empty() || title.is_empty() {
            return Err(BoardError::InvalidInput(
                "board_id, created_by, and title must be non-empty".into(),
            ));
        }
        if description.len() > MAX_TASK_DESC_BYTES {
            return Err(BoardError::InvalidInput(format!(
                "description exceeds {MAX_TASK_DESC_BYTES} bytes"
            )));
        }
        let mut deps = Vec::new();
        for dep in blocked_by {
            let d = dep.trim();
            if !d.is_empty() && !deps.iter().any(|x| x == d) {
                deps.push(d.to_string());
            }
        }
        let mut scopes = Vec::new();
        for s in write_scopes {
            let norm = normalize_scope(s);
            if !norm.is_empty() && !scopes.contains(&norm) {
                scopes.push(norm);
            }
        }
        let mut map = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        let bucket = map.entry(board_id.to_string()).or_default();
        if bucket.tasks.len() >= MAX_BOARD_TASKS {
            return Err(BoardError::LimitReached(format!(
                "board `{board_id}` already has the maximum of {MAX_BOARD_TASKS} tasks"
            )));
        }
        for dep in &deps {
            if !bucket.tasks.iter().any(|t| &t.id == dep) {
                return Err(BoardError::InvalidInput(format!(
                    "blocked_by task `{dep}` does not exist on board `{board_id}`"
                )));
            }
        }
        bucket.next_id += 1;
        let now = Utc::now().timestamp_millis();
        let task = BoardTask {
            id: format!("task_{}", bucket.next_id),
            board_id: board_id.to_string(),
            title: title.to_string(),
            description: description.to_string(),
            status: BoardTaskStatus::Open,
            owner: None,
            created_by: created_by.to_string(),
            blocked_by: deps,
            write_scopes: scopes,
            result_summary: None,
            revision: 1,
            created_at_ms: now,
            updated_at_ms: now,
        };
        bucket.tasks.push(task.clone());
        Ok(task)
    }

    fn task_list(
        &self,
        board_id: &str,
        status: Option<BoardTaskStatus>,
        owner: Option<&str>,
    ) -> Result<Vec<BoardTask>, BoardError> {
        let owner_filter = owner.map(str::trim).filter(|s| !s.is_empty());
        let map = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        let Some(bucket) = map.get(board_id.trim()) else {
            return Ok(Vec::new());
        };
        Ok(bucket
            .tasks
            .iter()
            .filter(|t| {
                status.is_none_or(|want| t.status == want)
                    && owner_filter.is_none_or(|want| t.owner.as_deref() == Some(want))
            })
            .cloned()
            .collect())
    }

    fn task_claim(
        &self,
        board_id: &str,
        task_id: &str,
        owner: &str,
        expected_revision: u64,
    ) -> Result<BoardClaimOutcome, BoardError> {
        let mut map = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        let bucket = map
            .get_mut(board_id.trim())
            .ok_or_else(|| BoardError::NotFound(format!("task `{task_id}`")))?;
        let idx = bucket
            .tasks
            .iter()
            .position(|t| t.id == task_id.trim())
            .ok_or_else(|| BoardError::NotFound(format!("task `{task_id}`")))?;

        let current = &bucket.tasks[idx];
        if current.revision != expected_revision {
            return Err(BoardError::RevisionConflict {
                expected: expected_revision,
                actual: current.revision,
                current_status: current.status,
                current_owner: current.owner.clone(),
            });
        }
        if !matches!(
            current.status,
            BoardTaskStatus::Open | BoardTaskStatus::Blocked
        ) {
            return Err(BoardError::InvalidTransition {
                from: current.status,
                to: BoardTaskStatus::InProgress,
            });
        }
        let pending: Vec<String> = current
            .blocked_by
            .iter()
            .filter(|dep| {
                bucket
                    .tasks
                    .iter()
                    .find(|t| &t.id == *dep)
                    .is_none_or(|t| t.status != BoardTaskStatus::Completed)
            })
            .cloned()
            .collect();
        if !pending.is_empty() {
            return Err(BoardError::BlockedByDependencies { pending });
        }

        let mut scope_warnings = Vec::new();
        for (other_idx, other) in bucket.tasks.iter().enumerate() {
            if other_idx == idx || other.status != BoardTaskStatus::InProgress {
                continue;
            }
            for ours in &current.write_scopes {
                for theirs in &other.write_scopes {
                    if scopes_overlap(ours, theirs) {
                        scope_warnings.push(ScopeOverlap {
                            other_task_id: other.id.clone(),
                            other_owner: other.owner.clone(),
                            overlapping_scope: ours.clone(),
                            other_scope: theirs.clone(),
                        });
                    }
                }
            }
        }

        let task = &mut bucket.tasks[idx];
        task.status = BoardTaskStatus::InProgress;
        task.owner = Some(owner.trim().to_string());
        task.revision += 1;
        task.updated_at_ms = Utc::now().timestamp_millis();
        Ok(BoardClaimOutcome {
            task: task.clone(),
            scope_warnings,
        })
    }

    fn task_update(
        &self,
        board_id: &str,
        task_id: &str,
        expected_revision: u64,
        status: BoardTaskStatus,
        result_summary: Option<&str>,
    ) -> Result<BoardTask, BoardError> {
        if let Some(summary) = result_summary
            && summary.len() > MAX_TASK_DESC_BYTES
        {
            return Err(BoardError::InvalidInput(format!(
                "result_summary exceeds {MAX_TASK_DESC_BYTES} bytes"
            )));
        }
        let mut map = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        let bucket = map
            .get_mut(board_id.trim())
            .ok_or_else(|| BoardError::NotFound(format!("task `{task_id}`")))?;
        let task = bucket
            .tasks
            .iter_mut()
            .find(|t| t.id == task_id.trim())
            .ok_or_else(|| BoardError::NotFound(format!("task `{task_id}`")))?;
        if task.revision != expected_revision {
            return Err(BoardError::RevisionConflict {
                expected: expected_revision,
                actual: task.revision,
                current_status: task.status,
                current_owner: task.owner.clone(),
            });
        }
        if task.status == BoardTaskStatus::Completed && status != BoardTaskStatus::Completed {
            return Err(BoardError::InvalidTransition {
                from: task.status,
                to: status,
            });
        }
        if status == BoardTaskStatus::InProgress && task.status != BoardTaskStatus::InProgress {
            return Err(BoardError::InvalidTransition {
                from: task.status,
                to: status,
            });
        }
        task.status = status;
        if status == BoardTaskStatus::Open {
            task.owner = None;
        }
        if let Some(summary) = result_summary.map(str::trim).filter(|s| !s.is_empty()) {
            task.result_summary = Some(summary.to_string());
        }
        task.revision += 1;
        task.updated_at_ms = Utc::now().timestamp_millis();
        Ok(task.clone())
    }
}

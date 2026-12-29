//! SQLite-backed agent blackboard persistence (knowledge posts + CAS shared task DAG).

use eyre::{Result, bail};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{Store, now_ms};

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

    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "open" => Ok(Self::Open),
            "in_progress" => Ok(Self::InProgress),
            "blocked" => Ok(Self::Blocked),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            other => bail!("invalid board task status `{other}`"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardPostRecord {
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
pub struct BoardTaskRecord {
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
pub struct ScopeOverlapWarning {
    pub other_task_id: String,
    pub other_owner: Option<String>,
    pub overlapping_scope: String,
    pub other_scope: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardTaskClaimResult {
    pub task: BoardTaskRecord,
    pub scope_warnings: Vec<ScopeOverlapWarning>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoardOpError {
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

impl std::fmt::Display for BoardOpError {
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

impl std::error::Error for BoardOpError {}

pub fn normalize_mentions(raw: &[String], body: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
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
    // Also extract inline `@slug` mentions from the post body.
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

pub fn normalize_scope(raw: &str) -> String {
    let trimmed = raw.trim().trim_start_matches("./").trim_matches('/');
    trimmed.to_string()
}

pub fn scopes_overlap(a: &str, b: &str) -> bool {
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

pub fn validate_board_id(board_id: &str) -> std::result::Result<String, BoardOpError> {
    let trimmed = board_id.trim();
    if trimmed.is_empty() || trimmed.len() > 128 {
        return Err(BoardOpError::InvalidInput(
            "board_id must be 1..=128 characters".into(),
        ));
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':' | b'#'))
    {
        return Err(BoardOpError::InvalidInput(
            "board_id contains unsupported characters".into(),
        ));
    }
    Ok(trimmed.to_string())
}

impl Store {
    pub fn board_post(
        &self,
        board_id: &str,
        author: &str,
        topic: &str,
        body: &str,
        mentions: &[String],
        oasp_anchor_id: Option<&str>,
    ) -> std::result::Result<BoardPostRecord, BoardOpError> {
        let board_id = validate_board_id(board_id)?;
        let author = author.trim();
        let topic = topic.trim();
        let body = body.trim();
        if author.is_empty() || author.len() > 128 {
            return Err(BoardOpError::InvalidInput(
                "author must be 1..=128 characters".into(),
            ));
        }
        if topic.is_empty() || topic.len() > 128 {
            return Err(BoardOpError::InvalidInput(
                "topic must be 1..=128 characters".into(),
            ));
        }
        if body.is_empty() || body.len() > MAX_POST_BODY_BYTES {
            return Err(BoardOpError::InvalidInput(format!(
                "body must be 1..={MAX_POST_BODY_BYTES} bytes"
            )));
        }
        let mentions = normalize_mentions(mentions, body);
        let mentions_json =
            serde_json::to_string(&mentions).map_err(|e| BoardOpError::Storage(e.to_string()))?;
        let anchor = oasp_anchor_id
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 256)
            .map(str::to_owned);
        let id = format!("post_{}", Uuid::new_v4().simple());
        let now = now_ms();

        let mut conn = self.lock_conn();
        let tx = conn
            .transaction()
            .map_err(|e| BoardOpError::Storage(e.to_string()))?;
        let next_seq: i64 = tx
            .query_row(
                "SELECT COALESCE(MAX(seq), 0) + 1 FROM board_posts WHERE board_id = ?1",
                params![board_id],
                |r| r.get(0),
            )
            .map_err(|e| BoardOpError::Storage(e.to_string()))?;
        tx.execute(
            "INSERT INTO board_posts
             (id, board_id, seq, author, topic, body, mentions_json, oasp_anchor_id, created_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                id,
                board_id,
                next_seq,
                author,
                topic,
                body,
                mentions_json,
                anchor,
                now
            ],
        )
        .map_err(|e| BoardOpError::Storage(e.to_string()))?;
        tx.commit()
            .map_err(|e| BoardOpError::Storage(e.to_string()))?;

        Ok(BoardPostRecord {
            id,
            board_id,
            seq: u64::try_from(next_seq).unwrap_or(1),
            author: author.to_string(),
            topic: topic.to_string(),
            body: body.to_string(),
            mentions,
            oasp_anchor_id: anchor,
            created_at_ms: now,
        })
    }

    pub fn board_read(
        &self,
        board_id: &str,
        since_seq: u64,
        topic: Option<&str>,
        limit: usize,
    ) -> std::result::Result<Vec<BoardPostRecord>, BoardOpError> {
        let board_id = validate_board_id(board_id)?;
        let limit = limit.clamp(1, MAX_BOARD_READ_LIMIT) as i64;
        let since_seq = i64::try_from(since_seq).unwrap_or(i64::MAX);
        let topic_filter = topic.map(str::trim).filter(|s| !s.is_empty());

        let conn = self.read_conn();
        let mut out = Vec::new();
        if let Some(topic_val) = topic_filter {
            let mut stmt = conn
                .prepare(
                    "SELECT id, board_id, seq, author, topic, body, mentions_json, oasp_anchor_id, created_at_ms
                     FROM board_posts
                     WHERE board_id = ?1 AND seq > ?2 AND topic = ?3
                     ORDER BY seq ASC
                     LIMIT ?4",
                )
                .map_err(|e| BoardOpError::Storage(e.to_string()))?;
            let rows = stmt
                .query_map(
                    params![board_id, since_seq, topic_val, limit],
                    parse_post_row,
                )
                .map_err(|e| BoardOpError::Storage(e.to_string()))?;
            for row in rows {
                out.push(row.map_err(|e| BoardOpError::Storage(e.to_string()))?);
            }
        } else {
            let mut stmt = conn
                .prepare(
                    "SELECT id, board_id, seq, author, topic, body, mentions_json, oasp_anchor_id, created_at_ms
                     FROM board_posts
                     WHERE board_id = ?1 AND seq > ?2
                     ORDER BY seq ASC
                     LIMIT ?3",
                )
                .map_err(|e| BoardOpError::Storage(e.to_string()))?;
            let rows = stmt
                .query_map(params![board_id, since_seq, limit], parse_post_row)
                .map_err(|e| BoardOpError::Storage(e.to_string()))?;
            for row in rows {
                out.push(row.map_err(|e| BoardOpError::Storage(e.to_string()))?);
            }
        }
        Ok(out)
    }

    pub fn board_has_anchor(
        &self,
        board_id: &str,
        anchor_id: &str,
    ) -> std::result::Result<bool, BoardOpError> {
        let board_id = validate_board_id(board_id)?;
        let anchor_id = anchor_id.trim();
        if anchor_id.is_empty() {
            return Ok(false);
        }
        let conn = self.read_conn();
        let found: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM board_posts WHERE board_id = ?1 AND oasp_anchor_id = ?2 LIMIT 1",
                params![board_id, anchor_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| BoardOpError::Storage(e.to_string()))?;
        Ok(found.is_some())
    }

    pub fn board_task_create(
        &self,
        board_id: &str,
        created_by: &str,
        title: &str,
        description: &str,
        blocked_by: &[String],
        write_scopes: &[String],
    ) -> std::result::Result<BoardTaskRecord, BoardOpError> {
        let board_id = validate_board_id(board_id)?;
        let created_by = created_by.trim();
        let title = title.trim();
        let description = description.trim();
        if created_by.is_empty() || created_by.len() > 128 {
            return Err(BoardOpError::InvalidInput(
                "created_by must be 1..=128 characters".into(),
            ));
        }
        if title.is_empty() || title.len() > 256 {
            return Err(BoardOpError::InvalidInput(
                "title must be 1..=256 characters".into(),
            ));
        }
        if description.len() > MAX_TASK_DESC_BYTES {
            return Err(BoardOpError::InvalidInput(format!(
                "description exceeds {MAX_TASK_DESC_BYTES} bytes"
            )));
        }
        let mut deps: Vec<String> = Vec::new();
        for dep in blocked_by {
            let d = dep.trim();
            if !d.is_empty() && !deps.iter().any(|x| x == d) {
                deps.push(d.to_string());
            }
        }
        let mut scopes: Vec<String> = Vec::new();
        for s in write_scopes {
            let norm = normalize_scope(s);
            if !norm.is_empty() && !scopes.contains(&norm) {
                scopes.push(norm);
            }
        }

        let id = format!("task_{}", Uuid::new_v4().simple());
        let now = now_ms();
        let deps_json =
            serde_json::to_string(&deps).map_err(|e| BoardOpError::Storage(e.to_string()))?;
        let scopes_json =
            serde_json::to_string(&scopes).map_err(|e| BoardOpError::Storage(e.to_string()))?;

        let mut conn = self.lock_conn();
        let tx = conn
            .transaction()
            .map_err(|e| BoardOpError::Storage(e.to_string()))?;
        let existing_count: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM board_tasks WHERE board_id = ?1",
                params![board_id],
                |r| r.get(0),
            )
            .map_err(|e| BoardOpError::Storage(e.to_string()))?;
        if existing_count as usize >= MAX_BOARD_TASKS {
            return Err(BoardOpError::LimitReached(format!(
                "board `{board_id}` already has the maximum of {MAX_BOARD_TASKS} tasks"
            )));
        }
        for dep in &deps {
            let exists: Option<i64> = tx
                .query_row(
                    "SELECT 1 FROM board_tasks WHERE board_id = ?1 AND id = ?2",
                    params![board_id, dep],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| BoardOpError::Storage(e.to_string()))?;
            if exists.is_none() {
                return Err(BoardOpError::InvalidInput(format!(
                    "blocked_by task `{dep}` does not exist on board `{board_id}`"
                )));
            }
        }
        tx.execute(
            "INSERT INTO board_tasks
             (id, board_id, title, description, status, owner, created_by, blocked_by_json, write_scopes_json, result_summary, revision, created_at_ms, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, 'open', NULL, ?5, ?6, ?7, NULL, 1, ?8, ?8)",
            params![
                id,
                board_id,
                title,
                description,
                created_by,
                deps_json,
                scopes_json,
                now
            ],
        )
        .map_err(|e| BoardOpError::Storage(e.to_string()))?;
        tx.commit()
            .map_err(|e| BoardOpError::Storage(e.to_string()))?;

        Ok(BoardTaskRecord {
            id,
            board_id,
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
        })
    }

    pub fn board_task_list(
        &self,
        board_id: &str,
        status: Option<BoardTaskStatus>,
        owner: Option<&str>,
    ) -> std::result::Result<Vec<BoardTaskRecord>, BoardOpError> {
        let board_id = validate_board_id(board_id)?;
        let owner_filter = owner.map(str::trim).filter(|s| !s.is_empty());
        let conn = self.read_conn();
        let mut stmt = conn
            .prepare(
                "SELECT id, board_id, title, description, status, owner, created_by,
                        blocked_by_json, write_scopes_json, result_summary, revision,
                        created_at_ms, updated_at_ms
                 FROM board_tasks
                 WHERE board_id = ?1
                 ORDER BY created_at_ms ASC, id ASC",
            )
            .map_err(|e| BoardOpError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map(params![board_id], parse_task_row)
            .map_err(|e| BoardOpError::Storage(e.to_string()))?;
        let mut out = Vec::new();
        for row in rows {
            let task = row.map_err(|e| BoardOpError::Storage(e.to_string()))?;
            if status.is_some_and(|want| task.status != want) {
                continue;
            }
            if owner_filter.is_some_and(|want| task.owner.as_deref() != Some(want)) {
                continue;
            }
            out.push(task);
        }
        Ok(out)
    }

    pub fn board_task_claim(
        &self,
        board_id: &str,
        task_id: &str,
        owner: &str,
        expected_revision: u64,
    ) -> std::result::Result<BoardTaskClaimResult, BoardOpError> {
        let board_id = validate_board_id(board_id)?;
        let task_id = task_id.trim();
        let owner = owner.trim();
        if task_id.is_empty() || owner.is_empty() {
            return Err(BoardOpError::InvalidInput(
                "task_id and owner are required".into(),
            ));
        }

        let mut conn = self.lock_conn();
        let tx = conn
            .transaction()
            .map_err(|e| BoardOpError::Storage(e.to_string()))?;
        let mut task: BoardTaskRecord = tx
            .query_row(
                "SELECT id, board_id, title, description, status, owner, created_by,
                        blocked_by_json, write_scopes_json, result_summary, revision,
                        created_at_ms, updated_at_ms
                 FROM board_tasks
                 WHERE board_id = ?1 AND id = ?2",
                params![board_id, task_id],
                parse_task_row,
            )
            .optional()
            .map_err(|e| BoardOpError::Storage(e.to_string()))?
            .ok_or_else(|| BoardOpError::NotFound(format!("task `{task_id}`")))?;

        if task.revision != expected_revision {
            return Err(BoardOpError::RevisionConflict {
                expected: expected_revision,
                actual: task.revision,
                current_status: task.status,
                current_owner: task.owner,
            });
        }
        if !matches!(
            task.status,
            BoardTaskStatus::Open | BoardTaskStatus::Blocked
        ) {
            return Err(BoardOpError::InvalidTransition {
                from: task.status,
                to: BoardTaskStatus::InProgress,
            });
        }

        // Verify every `blocked_by` dependency is already completed.
        let mut pending_deps = Vec::new();
        for dep_id in &task.blocked_by {
            let dep_status: Option<String> = tx
                .query_row(
                    "SELECT status FROM board_tasks WHERE board_id = ?1 AND id = ?2",
                    params![board_id, dep_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| BoardOpError::Storage(e.to_string()))?;
            if dep_status.as_deref() != Some("completed") {
                pending_deps.push(dep_id.clone());
            }
        }
        if !pending_deps.is_empty() {
            return Err(BoardOpError::BlockedByDependencies {
                pending: pending_deps,
            });
        }

        // Advisory write-scope overlap check against other active in-progress tasks.
        let mut scope_warnings = Vec::new();
        if !task.write_scopes.is_empty() {
            let mut stmt = tx
                .prepare(
                    "SELECT id, owner, write_scopes_json FROM board_tasks
                     WHERE board_id = ?1 AND status = 'in_progress' AND id != ?2",
                )
                .map_err(|e| BoardOpError::Storage(e.to_string()))?;
            let active_rows = stmt
                .query_map(params![board_id, task_id], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                })
                .map_err(|e| BoardOpError::Storage(e.to_string()))?;
            for row in active_rows {
                let (other_id, other_owner, scopes_json) =
                    row.map_err(|e| BoardOpError::Storage(e.to_string()))?;
                let other_scopes: Vec<String> =
                    serde_json::from_str(&scopes_json).unwrap_or_default();
                for ours in &task.write_scopes {
                    for theirs in &other_scopes {
                        if scopes_overlap(ours, theirs) {
                            scope_warnings.push(ScopeOverlapWarning {
                                other_task_id: other_id.clone(),
                                other_owner: other_owner.clone(),
                                overlapping_scope: ours.clone(),
                                other_scope: theirs.clone(),
                            });
                        }
                    }
                }
            }
        }

        let now = now_ms();
        let next_rev = task.revision + 1;
        let updated = tx
            .execute(
                "UPDATE board_tasks
                 SET status = 'in_progress', owner = ?1, revision = ?2, updated_at_ms = ?3
                 WHERE board_id = ?4 AND id = ?5 AND revision = ?6",
                params![
                    owner,
                    i64::try_from(next_rev).unwrap_or(i64::MAX),
                    now,
                    board_id,
                    task_id,
                    i64::try_from(expected_revision).unwrap_or(i64::MAX),
                ],
            )
            .map_err(|e| BoardOpError::Storage(e.to_string()))?;
        if updated != 1 {
            return Err(BoardOpError::RevisionConflict {
                expected: expected_revision,
                actual: task.revision,
                current_status: task.status,
                current_owner: task.owner,
            });
        }
        tx.commit()
            .map_err(|e| BoardOpError::Storage(e.to_string()))?;

        task.status = BoardTaskStatus::InProgress;
        task.owner = Some(owner.to_string());
        task.revision = next_rev;
        task.updated_at_ms = now;
        Ok(BoardTaskClaimResult {
            task,
            scope_warnings,
        })
    }

    pub fn board_task_update(
        &self,
        board_id: &str,
        task_id: &str,
        expected_revision: u64,
        status: BoardTaskStatus,
        result_summary: Option<&str>,
    ) -> std::result::Result<BoardTaskRecord, BoardOpError> {
        let board_id = validate_board_id(board_id)?;
        let task_id = task_id.trim();
        if task_id.is_empty() {
            return Err(BoardOpError::InvalidInput("task_id is required".into()));
        }
        if let Some(summary) = result_summary
            && summary.len() > MAX_TASK_DESC_BYTES
        {
            return Err(BoardOpError::InvalidInput(format!(
                "result_summary exceeds {MAX_TASK_DESC_BYTES} bytes"
            )));
        }

        let mut conn = self.lock_conn();
        let tx = conn
            .transaction()
            .map_err(|e| BoardOpError::Storage(e.to_string()))?;
        let mut task: BoardTaskRecord = tx
            .query_row(
                "SELECT id, board_id, title, description, status, owner, created_by,
                        blocked_by_json, write_scopes_json, result_summary, revision,
                        created_at_ms, updated_at_ms
                 FROM board_tasks
                 WHERE board_id = ?1 AND id = ?2",
                params![board_id, task_id],
                parse_task_row,
            )
            .optional()
            .map_err(|e| BoardOpError::Storage(e.to_string()))?
            .ok_or_else(|| BoardOpError::NotFound(format!("task `{task_id}`")))?;

        if task.revision != expected_revision {
            return Err(BoardOpError::RevisionConflict {
                expected: expected_revision,
                actual: task.revision,
                current_status: task.status,
                current_owner: task.owner,
            });
        }
        if task.status == BoardTaskStatus::Completed && status != BoardTaskStatus::Completed {
            return Err(BoardOpError::InvalidTransition {
                from: task.status,
                to: status,
            });
        }
        if status == BoardTaskStatus::InProgress && task.status != BoardTaskStatus::InProgress {
            return Err(BoardOpError::InvalidTransition {
                from: task.status,
                to: status,
            });
        }

        let next_owner = if status == BoardTaskStatus::Open {
            None
        } else {
            task.owner.clone()
        };
        let next_summary = result_summary
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| task.result_summary.clone());
        let now = now_ms();
        let next_rev = task.revision + 1;
        let updated = tx
            .execute(
                "UPDATE board_tasks
                 SET status = ?1, owner = ?2, result_summary = ?3, revision = ?4, updated_at_ms = ?5
                 WHERE board_id = ?6 AND id = ?7 AND revision = ?8",
                params![
                    status.as_str(),
                    next_owner,
                    next_summary,
                    i64::try_from(next_rev).unwrap_or(i64::MAX),
                    now,
                    board_id,
                    task_id,
                    i64::try_from(expected_revision).unwrap_or(i64::MAX),
                ],
            )
            .map_err(|e| BoardOpError::Storage(e.to_string()))?;
        if updated != 1 {
            return Err(BoardOpError::RevisionConflict {
                expected: expected_revision,
                actual: task.revision,
                current_status: task.status,
                current_owner: task.owner,
            });
        }
        tx.commit()
            .map_err(|e| BoardOpError::Storage(e.to_string()))?;

        task.status = status;
        task.owner = next_owner;
        task.result_summary = next_summary;
        task.revision = next_rev;
        task.updated_at_ms = now;
        Ok(task)
    }
}

fn parse_post_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<BoardPostRecord> {
    let mentions_json: String = row.get(6)?;
    let mentions: Vec<String> = serde_json::from_str(&mentions_json).unwrap_or_default();
    let seq: i64 = row.get(2)?;
    Ok(BoardPostRecord {
        id: row.get(0)?,
        board_id: row.get(1)?,
        seq: u64::try_from(seq).unwrap_or(0),
        author: row.get(3)?,
        topic: row.get(4)?,
        body: row.get(5)?,
        mentions,
        oasp_anchor_id: row.get(7)?,
        created_at_ms: row.get(8)?,
    })
}

fn parse_task_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<BoardTaskRecord> {
    let status_raw: String = row.get(4)?;
    let status = BoardTaskStatus::parse(&status_raw).unwrap_or(BoardTaskStatus::Open);
    let blocked_json: String = row.get(7)?;
    let scopes_json: String = row.get(8)?;
    let rev: i64 = row.get(10)?;
    Ok(BoardTaskRecord {
        id: row.get(0)?,
        board_id: row.get(1)?,
        title: row.get(2)?,
        description: row.get(3)?,
        status,
        owner: row.get(5)?,
        created_by: row.get(6)?,
        blocked_by: serde_json::from_str(&blocked_json).unwrap_or_default(),
        write_scopes: serde_json::from_str(&scopes_json).unwrap_or_default(),
        result_summary: row.get(9)?,
        revision: u64::try_from(rev).unwrap_or(1),
        created_at_ms: row.get(11)?,
        updated_at_ms: row.get(12)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn posts_increment_seq_extract_mentions_and_track_anchors() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();

        let p1 = store
            .board_post(
                "board-1",
                "main",
                "findings",
                "Found race in auth; cc @reviewer and @Peer_2.",
                &["backend".into()],
                Some("anc-123"),
            )
            .unwrap();
        assert_eq!(p1.seq, 1);
        assert_eq!(p1.mentions, vec!["backend", "reviewer", "peer_2"]);
        assert_eq!(p1.oasp_anchor_id.as_deref(), Some("anc-123"));
        assert!(store.board_has_anchor("board-1", "anc-123").unwrap());
        assert!(!store.board_has_anchor("board-2", "anc-123").unwrap());

        let p2 = store
            .board_post("board-1", "reviewer", "plan", "Verified fix", &[], None)
            .unwrap();
        assert_eq!(p2.seq, 2);

        let all = store.board_read("board-1", 0, None, 50).unwrap();
        assert_eq!(all.len(), 2);
        let since = store.board_read("board-1", 1, None, 50).unwrap();
        assert_eq!(since.len(), 1);
        assert_eq!(since[0].id, p2.id);
        let filtered = store
            .board_read("board-1", 0, Some("findings"), 50)
            .unwrap();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].id, p1.id);
    }

    #[test]
    fn tasks_enforce_cas_dag_dependencies_and_advisory_scope_overlaps() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();

        let t1 = store
            .board_task_create(
                "board-dag",
                "lead",
                "Refactor oasp wire",
                "Wire schema",
                &[],
                &["crates/octos-llm/src/oasp".into()],
            )
            .unwrap();
        let t2 = store
            .board_task_create(
                "board-dag",
                "lead",
                "Add oasp tests",
                "Test after wire",
                std::slice::from_ref(&t1.id),
                &["crates/octos-llm/src/oasp/tests.rs".into()],
            )
            .unwrap();
        let t3 = store
            .board_task_create(
                "board-dag",
                "lead",
                "Parallel oasp doc",
                "Touches same dir",
                &[],
                &["crates/octos-llm/src/oasp/mod.rs".into()],
            )
            .unwrap();

        // t2 cannot be claimed before t1 completes.
        let err = store
            .board_task_claim("board-dag", &t2.id, "worker-2", 1)
            .unwrap_err();
        assert!(matches!(err, BoardOpError::BlockedByDependencies { .. }));

        // Claim t1 succeeds.
        let c1 = store
            .board_task_claim("board-dag", &t1.id, "worker-1", 1)
            .unwrap();
        assert_eq!(c1.task.revision, 2);
        assert_eq!(c1.task.status, BoardTaskStatus::InProgress);
        assert!(c1.scope_warnings.is_empty());

        // Stale CAS claim on t1 fails cleanly.
        let conflict = store
            .board_task_claim("board-dag", &t1.id, "worker-x", 1)
            .unwrap_err();
        assert!(matches!(
            conflict,
            BoardOpError::RevisionConflict {
                expected: 1,
                actual: 2,
                ..
            }
        ));

        // Claiming t3 succeeds with advisory write-scope overlap warning against t1.
        let c3 = store
            .board_task_claim("board-dag", &t3.id, "worker-3", 1)
            .unwrap();
        assert_eq!(c3.scope_warnings.len(), 1);
        assert_eq!(c3.scope_warnings[0].other_task_id, t1.id);

        // Complete t1 -> now t2 is unblocked and claimable.
        let done1 = store
            .board_task_update(
                "board-dag",
                &t1.id,
                2,
                BoardTaskStatus::Completed,
                Some("Refactored wire.rs"),
            )
            .unwrap();
        assert_eq!(done1.revision, 3);
        assert_eq!(done1.status, BoardTaskStatus::Completed);

        let c2 = store
            .board_task_claim("board-dag", &t2.id, "worker-2", 1)
            .unwrap();
        assert_eq!(c2.task.status, BoardTaskStatus::InProgress);
        assert_eq!(c2.task.owner.as_deref(), Some("worker-2"));
    }
}

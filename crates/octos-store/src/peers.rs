//! Durable SQLite storage for peer agents, host-owned request contexts, and versioned host tool sets.

use eyre::{Result, bail};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::{Store, now_ms};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerKind {
    Task,
    HostApp,
}

impl PeerKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Task => "task",
            Self::HostApp => "host_app",
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "task" => Ok(Self::Task),
            "host_app" => Ok(Self::HostApp),
            other => bail!("invalid peer kind `{other}`"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerStatus {
    Idle,
    Running,
    Closed,
    Purged,
}

impl PeerStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Running => "running",
            Self::Closed => "closed",
            Self::Purged => "purged",
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "idle" => Ok(Self::Idle),
            "running" => Ok(Self::Running),
            "closed" => Ok(Self::Closed),
            "purged" => Ok(Self::Purged),
            other => bail!("invalid peer status `{other}`"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerRecord {
    pub slug: String,
    pub originator_session_id: String,
    pub owner_user_id: String,
    pub profile_id: String,
    pub peer_session_id: String,
    pub kind: PeerKind,
    pub status: PeerStatus,
    pub cwd: String,
    pub worktree_branch: Option<String>,
    pub parent_repo_root: Option<String>,
    pub memory_namespace: Option<String>,
    pub host_token_sha256: Option<String>,
    pub board_id: String,
    pub group_id: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub last_summary: Option<String>,
    pub last_error: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone)]
pub struct NewPeer<'a> {
    pub slug: &'a str,
    pub originator_session_id: &'a str,
    pub owner_user_id: &'a str,
    pub profile_id: &'a str,
    pub peer_session_id: &'a str,
    pub kind: PeerKind,
    pub cwd: &'a str,
    pub worktree_branch: Option<&'a str>,
    pub parent_repo_root: Option<&'a str>,
    pub memory_namespace: Option<&'a str>,
    pub host_token_sha256: Option<&'a str>,
    pub board_id: &'a str,
    pub group_id: Option<&'a str>,
    pub model: Option<&'a str>,
    pub effort: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerContextRecord {
    pub peer_slug: String,
    pub context_id: String,
    pub session_id: String,
    pub cwd: String,
    pub memory_namespace: String,
    pub closed: bool,
    pub share_history_json: Option<String>,
    pub read_parent: bool,
    pub initial_permission: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone)]
pub struct NewPeerContext<'a> {
    pub peer_slug: &'a str,
    pub context_id: &'a str,
    pub session_id: &'a str,
    pub cwd: &'a str,
    pub memory_namespace: &'a str,
    pub share_history_json: Option<&'a str>,
    pub read_parent: bool,
    pub initial_permission: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerHostToolSetRecord {
    pub scope_key: String,
    pub version: u64,
    pub tools_json: String,
    pub generic_tools_json: Option<String>,
    pub call_timeout_ms: u64,
    pub approval_ttl_secs: u64,
    pub max_result_bytes: usize,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostToolStoreError {
    VersionConflict { expected: u64, actual: u64 },
    Storage(String),
}

impl std::fmt::Display for HostToolStoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::VersionConflict { expected, actual } => write!(
                f,
                "host tool version conflict: expected version {expected}, actual version {actual}"
            ),
            Self::Storage(msg) => write!(f, "storage error: {msg}"),
        }
    }
}

impl std::error::Error for HostToolStoreError {}

impl Store {
    pub fn create_peer(&self, peer: &NewPeer<'_>) -> Result<PeerRecord> {
        let now = now_ms();
        let conn = self.lock_conn();
        conn.execute(
            "INSERT INTO peers (
                slug, originator_session_id, owner_user_id, profile_id, peer_session_id,
                kind, status, cwd, worktree_branch, parent_repo_root, memory_namespace,
                host_token_sha256, board_id, group_id, model, effort,
                last_summary, last_error, created_at_ms, updated_at_ms
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5,
                ?6, 'idle', ?7, ?8, ?9, ?10,
                ?11, ?12, ?13, ?14, ?15,
                NULL, NULL, ?16, ?16
             )",
            params![
                peer.slug,
                peer.originator_session_id,
                peer.owner_user_id,
                peer.profile_id,
                peer.peer_session_id,
                peer.kind.as_str(),
                peer.cwd,
                peer.worktree_branch,
                peer.parent_repo_root,
                peer.memory_namespace,
                peer.host_token_sha256,
                peer.board_id,
                peer.group_id,
                peer.model,
                peer.effort,
                now,
            ],
        )?;
        Ok(PeerRecord {
            slug: peer.slug.to_string(),
            originator_session_id: peer.originator_session_id.to_string(),
            owner_user_id: peer.owner_user_id.to_string(),
            profile_id: peer.profile_id.to_string(),
            peer_session_id: peer.peer_session_id.to_string(),
            kind: peer.kind,
            status: PeerStatus::Idle,
            cwd: peer.cwd.to_string(),
            worktree_branch: peer.worktree_branch.map(str::to_owned),
            parent_repo_root: peer.parent_repo_root.map(str::to_owned),
            memory_namespace: peer.memory_namespace.map(str::to_owned),
            host_token_sha256: peer.host_token_sha256.map(str::to_owned),
            board_id: peer.board_id.to_string(),
            group_id: peer.group_id.map(str::to_owned),
            model: peer.model.map(str::to_owned),
            effort: peer.effort.map(str::to_owned),
            last_summary: None,
            last_error: None,
            created_at_ms: now,
            updated_at_ms: now,
        })
    }

    pub fn get_peer(&self, slug: &str) -> Result<Option<PeerRecord>> {
        let conn = self.read_conn();
        let rec = conn
            .query_row(
                "SELECT slug, originator_session_id, owner_user_id, profile_id, peer_session_id,
                        kind, status, cwd, worktree_branch, parent_repo_root, memory_namespace,
                        host_token_sha256, board_id, group_id, model, effort,
                        last_summary, last_error, created_at_ms, updated_at_ms
                 FROM peers WHERE slug = ?1",
                params![slug],
                parse_peer_row,
            )
            .optional()?;
        Ok(rec)
    }

    pub fn get_peer_by_session(&self, peer_session_id: &str) -> Result<Option<PeerRecord>> {
        let conn = self.read_conn();
        let rec = conn
            .query_row(
                "SELECT slug, originator_session_id, owner_user_id, profile_id, peer_session_id,
                        kind, status, cwd, worktree_branch, parent_repo_root, memory_namespace,
                        host_token_sha256, board_id, group_id, model, effort,
                        last_summary, last_error, created_at_ms, updated_at_ms
                 FROM peers WHERE peer_session_id = ?1",
                params![peer_session_id],
                parse_peer_row,
            )
            .optional()?;
        Ok(rec)
    }

    pub fn list_peers(
        &self,
        owner_user_id: Option<&str>,
        originator_session_id: Option<&str>,
        include_purged: bool,
    ) -> Result<Vec<PeerRecord>> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT slug, originator_session_id, owner_user_id, profile_id, peer_session_id,
                    kind, status, cwd, worktree_branch, parent_repo_root, memory_namespace,
                    host_token_sha256, board_id, group_id, model, effort,
                    last_summary, last_error, created_at_ms, updated_at_ms
             FROM peers
             ORDER BY updated_at_ms DESC, slug ASC",
        )?;
        let rows = stmt.query_map([], parse_peer_row)?;
        let mut out = Vec::new();
        for row in rows {
            let rec = row?;
            if !include_purged && rec.status == PeerStatus::Purged {
                continue;
            }
            if owner_user_id.is_some_and(|want| rec.owner_user_id != want) {
                continue;
            }
            if originator_session_id.is_some_and(|want| rec.originator_session_id != want) {
                continue;
            }
            out.push(rec);
        }
        Ok(out)
    }

    /// Return all non-purged host-owned peers (including closed ones, since their stores
    /// still hold workspace/memory data that must never collide with a new app peer).
    pub fn list_host_bound_peers(&self) -> Result<Vec<PeerRecord>> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT slug, originator_session_id, owner_user_id, profile_id, peer_session_id,
                    kind, status, cwd, worktree_branch, parent_repo_root, memory_namespace,
                    host_token_sha256, board_id, group_id, model, effort,
                    last_summary, last_error, created_at_ms, updated_at_ms
             FROM peers
             WHERE kind = 'host_app' AND status != 'purged'",
        )?;
        let rows = stmt.query_map([], parse_peer_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn list_peers_by_board(&self, board_id: &str) -> Result<Vec<PeerRecord>> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT slug, originator_session_id, owner_user_id, profile_id, peer_session_id,
                    kind, status, cwd, worktree_branch, parent_repo_root, memory_namespace,
                    host_token_sha256, board_id, group_id, model, effort,
                    last_summary, last_error, created_at_ms, updated_at_ms
             FROM peers
             WHERE board_id = ?1 AND status != 'purged'",
        )?;
        let rows = stmt.query_map(params![board_id], parse_peer_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn update_peer_status(
        &self,
        slug: &str,
        status: PeerStatus,
        last_summary: Option<Option<&str>>,
        last_error: Option<Option<&str>>,
    ) -> Result<Option<PeerRecord>> {
        let now = now_ms();
        {
            let conn = self.lock_conn();
            let existing: Option<PeerRecord> = conn
                .query_row(
                    "SELECT slug, originator_session_id, owner_user_id, profile_id, peer_session_id,
                            kind, status, cwd, worktree_branch, parent_repo_root, memory_namespace,
                            host_token_sha256, board_id, group_id, model, effort,
                            last_summary, last_error, created_at_ms, updated_at_ms
                     FROM peers WHERE slug = ?1",
                    params![slug],
                    parse_peer_row,
                )
                .optional()?;
            let Some(cur) = existing else {
                return Ok(None);
            };
            let summary = match last_summary {
                Some(v) => v.map(str::to_owned),
                None => cur.last_summary,
            };
            let error = match last_error {
                Some(v) => v.map(str::to_owned),
                None => cur.last_error,
            };
            conn.execute(
                "UPDATE peers
                 SET status = ?1, last_summary = ?2, last_error = ?3, updated_at_ms = ?4
                 WHERE slug = ?5",
                params![status.as_str(), summary, error, now, slug],
            )?;
        }
        self.get_peer(slug)
    }

    /// Atomically transition a peer's status ONLY when its current stored status
    /// matches `expected`. Returns `Ok(None)` if the peer is missing or its status
    /// changed concurrently (for example, `close_peer` marked a running peer `Closed`
    /// before its cancelled turn finished).
    pub fn update_peer_status_if(
        &self,
        slug: &str,
        expected: PeerStatus,
        status: PeerStatus,
        last_summary: Option<Option<&str>>,
        last_error: Option<Option<&str>>,
    ) -> Result<Option<PeerRecord>> {
        let now = now_ms();
        {
            let conn = self.lock_conn();
            let existing: Option<PeerRecord> = conn
                .query_row(
                    "SELECT slug, originator_session_id, owner_user_id, profile_id, peer_session_id,
                            kind, status, cwd, worktree_branch, parent_repo_root, memory_namespace,
                            host_token_sha256, board_id, group_id, model, effort,
                            last_summary, last_error, created_at_ms, updated_at_ms
                     FROM peers WHERE slug = ?1",
                    params![slug],
                    parse_peer_row,
                )
                .optional()?;
            let Some(cur) = existing else {
                return Ok(None);
            };
            if cur.status != expected {
                return Ok(None);
            }
            let summary = match last_summary {
                Some(v) => v.map(str::to_owned),
                None => cur.last_summary,
            };
            let error = match last_error {
                Some(v) => v.map(str::to_owned),
                None => cur.last_error,
            };
            let changed = conn.execute(
                "UPDATE peers
                 SET status = ?1, last_summary = ?2, last_error = ?3, updated_at_ms = ?4
                 WHERE slug = ?5 AND status = ?6",
                params![
                    status.as_str(),
                    summary,
                    error,
                    now,
                    slug,
                    expected.as_str()
                ],
            )?;
            if changed == 0 {
                return Ok(None);
            }
        }
        self.get_peer(slug)
    }

    pub fn update_peer_model(
        &self,
        slug: &str,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Result<Option<PeerRecord>> {
        let now = now_ms();
        {
            let conn = self.lock_conn();
            conn.execute(
                "UPDATE peers SET model = ?1, effort = ?2, updated_at_ms = ?3 WHERE slug = ?4",
                params![model, effort, now, slug],
            )?;
        }
        self.get_peer(slug)
    }

    pub fn update_peer_group(&self, slug: &str, group_id: Option<&str>) -> Result<()> {
        let conn = self.lock_conn();
        conn.execute(
            "UPDATE peers SET group_id = ?1, updated_at_ms = ?2 WHERE slug = ?3",
            params![group_id, now_ms(), slug],
        )?;
        Ok(())
    }

    pub fn purge_peer(&self, slug: &str) -> Result<bool> {
        let now = now_ms();
        let conn = self.lock_conn();
        // Close all contexts and mark peer purged; host tools for this peer are dropped too.
        conn.execute(
            "UPDATE peer_contexts SET closed = 1, updated_at_ms = ?1 WHERE peer_slug = ?2",
            params![now, slug],
        )?;
        conn.execute(
            "DELETE FROM peer_host_tools WHERE scope_key = ?1",
            params![format!("peer:{slug}")],
        )?;
        let changed = conn.execute(
            "UPDATE peers
             SET status = 'purged', host_token_sha256 = NULL, updated_at_ms = ?1
             WHERE slug = ?2",
            params![now, slug],
        )?;
        Ok(changed > 0)
    }

    pub fn create_peer_context(&self, ctx: &NewPeerContext<'_>) -> Result<PeerContextRecord> {
        let now = now_ms();
        let conn = self.lock_conn();
        conn.execute(
            "INSERT INTO peer_contexts (
                peer_slug, context_id, session_id, cwd, memory_namespace,
                closed, share_history_json, read_parent, initial_permission,
                created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6, ?7, ?8, ?9, ?9)",
            params![
                ctx.peer_slug,
                ctx.context_id,
                ctx.session_id,
                ctx.cwd,
                ctx.memory_namespace,
                ctx.share_history_json,
                i64::from(ctx.read_parent),
                ctx.initial_permission,
                now,
            ],
        )?;
        Ok(PeerContextRecord {
            peer_slug: ctx.peer_slug.to_string(),
            context_id: ctx.context_id.to_string(),
            session_id: ctx.session_id.to_string(),
            cwd: ctx.cwd.to_string(),
            memory_namespace: ctx.memory_namespace.to_string(),
            closed: false,
            share_history_json: ctx.share_history_json.map(str::to_owned),
            read_parent: ctx.read_parent,
            initial_permission: ctx.initial_permission.map(str::to_owned),
            created_at_ms: now,
            updated_at_ms: now,
        })
    }

    pub fn get_peer_context(
        &self,
        peer_slug: &str,
        context_id: &str,
    ) -> Result<Option<PeerContextRecord>> {
        let conn = self.read_conn();
        let rec = conn
            .query_row(
                "SELECT peer_slug, context_id, session_id, cwd, memory_namespace,
                        closed, share_history_json, read_parent, initial_permission,
                        created_at_ms, updated_at_ms
                 FROM peer_contexts
                 WHERE peer_slug = ?1 AND context_id = ?2",
                params![peer_slug, context_id],
                parse_context_row,
            )
            .optional()?;
        Ok(rec)
    }

    pub fn get_peer_context_by_session(
        &self,
        session_id: &str,
    ) -> Result<Option<PeerContextRecord>> {
        let conn = self.read_conn();
        let rec = conn
            .query_row(
                "SELECT peer_slug, context_id, session_id, cwd, memory_namespace,
                        closed, share_history_json, read_parent, initial_permission,
                        created_at_ms, updated_at_ms
                 FROM peer_contexts
                 WHERE session_id = ?1",
                params![session_id],
                parse_context_row,
            )
            .optional()?;
        Ok(rec)
    }

    pub fn list_peer_contexts(&self, peer_slug: &str) -> Result<Vec<PeerContextRecord>> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT peer_slug, context_id, session_id, cwd, memory_namespace,
                    closed, share_history_json, read_parent, initial_permission,
                    created_at_ms, updated_at_ms
             FROM peer_contexts
             WHERE peer_slug = ?1
             ORDER BY created_at_ms ASC, context_id ASC",
        )?;
        let rows = stmt.query_map(params![peer_slug], parse_context_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn close_peer_context(&self, peer_slug: &str, context_id: &str) -> Result<bool> {
        let conn = self.lock_conn();
        let changed = conn.execute(
            "UPDATE peer_contexts
             SET closed = 1, updated_at_ms = ?1
             WHERE peer_slug = ?2 AND context_id = ?3",
            params![now_ms(), peer_slug, context_id],
        )?;
        Ok(changed > 0)
    }

    /// Persist a versioned host tool set using optimistic `if_version` CAS.
    #[allow(clippy::too_many_arguments)]
    pub fn put_host_tool_set(
        &self,
        scope_key: &str,
        if_version: Option<u64>,
        tools_json: &str,
        generic_tools_json: Option<&str>,
        call_timeout_ms: u64,
        approval_ttl_secs: u64,
        max_result_bytes: usize,
    ) -> std::result::Result<PeerHostToolSetRecord, HostToolStoreError> {
        let now = now_ms();
        let mut conn = self.lock_conn();
        let tx = conn
            .transaction()
            .map_err(|e| HostToolStoreError::Storage(e.to_string()))?;
        let current_ver: Option<i64> = tx
            .query_row(
                "SELECT version FROM peer_host_tools WHERE scope_key = ?1",
                params![scope_key],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| HostToolStoreError::Storage(e.to_string()))?;
        let actual = current_ver
            .map(|v| u64::try_from(v).unwrap_or(0))
            .unwrap_or(0);
        if let Some(expected) = if_version
            && actual != expected
        {
            return Err(HostToolStoreError::VersionConflict { expected, actual });
        }
        let next_version = actual + 1;
        tx.execute(
            "INSERT INTO peer_host_tools (
                scope_key, version, tools_json, generic_tools_json,
                call_timeout_ms, approval_ttl_secs, max_result_bytes, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(scope_key) DO UPDATE SET
                version = excluded.version,
                tools_json = excluded.tools_json,
                generic_tools_json = excluded.generic_tools_json,
                call_timeout_ms = excluded.call_timeout_ms,
                approval_ttl_secs = excluded.approval_ttl_secs,
                max_result_bytes = excluded.max_result_bytes,
                updated_at_ms = excluded.updated_at_ms",
            params![
                scope_key,
                i64::try_from(next_version).unwrap_or(i64::MAX),
                tools_json,
                generic_tools_json,
                i64::try_from(call_timeout_ms).unwrap_or(i64::MAX),
                i64::try_from(approval_ttl_secs).unwrap_or(i64::MAX),
                i64::try_from(max_result_bytes).unwrap_or(i64::MAX),
                now,
            ],
        )
        .map_err(|e| HostToolStoreError::Storage(e.to_string()))?;
        tx.commit()
            .map_err(|e| HostToolStoreError::Storage(e.to_string()))?;
        Ok(PeerHostToolSetRecord {
            scope_key: scope_key.to_string(),
            version: next_version,
            tools_json: tools_json.to_string(),
            generic_tools_json: generic_tools_json.map(str::to_owned),
            call_timeout_ms,
            approval_ttl_secs,
            max_result_bytes,
            updated_at_ms: now,
        })
    }

    pub fn get_host_tool_set(&self, scope_key: &str) -> Result<Option<PeerHostToolSetRecord>> {
        let conn = self.read_conn();
        let rec = conn
            .query_row(
                "SELECT scope_key, version, tools_json, generic_tools_json,
                        call_timeout_ms, approval_ttl_secs, max_result_bytes, updated_at_ms
                 FROM peer_host_tools WHERE scope_key = ?1",
                params![scope_key],
                |row| {
                    let version: i64 = row.get(1)?;
                    let timeout: i64 = row.get(4)?;
                    let ttl: i64 = row.get(5)?;
                    let max_bytes: i64 = row.get(6)?;
                    Ok(PeerHostToolSetRecord {
                        scope_key: row.get(0)?,
                        version: u64::try_from(version).unwrap_or(1),
                        tools_json: row.get(2)?,
                        generic_tools_json: row.get(3)?,
                        call_timeout_ms: u64::try_from(timeout).unwrap_or(30_000),
                        approval_ttl_secs: u64::try_from(ttl).unwrap_or(3_600),
                        max_result_bytes: usize::try_from(max_bytes).unwrap_or(256 * 1024),
                        updated_at_ms: row.get(7)?,
                    })
                },
            )
            .optional()?;
        Ok(rec)
    }
}

fn parse_peer_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<PeerRecord> {
    let kind_raw: String = row.get(5)?;
    let status_raw: String = row.get(6)?;
    Ok(PeerRecord {
        slug: row.get(0)?,
        originator_session_id: row.get(1)?,
        owner_user_id: row.get(2)?,
        profile_id: row.get(3)?,
        peer_session_id: row.get(4)?,
        kind: PeerKind::parse(&kind_raw).unwrap_or(PeerKind::Task),
        status: PeerStatus::parse(&status_raw).unwrap_or(PeerStatus::Idle),
        cwd: row.get(7)?,
        worktree_branch: row.get(8)?,
        parent_repo_root: row.get(9)?,
        memory_namespace: row.get(10)?,
        host_token_sha256: row.get(11)?,
        board_id: row.get(12)?,
        group_id: row.get(13)?,
        model: row.get(14)?,
        effort: row.get(15)?,
        last_summary: row.get(16)?,
        last_error: row.get(17)?,
        created_at_ms: row.get(18)?,
        updated_at_ms: row.get(19)?,
    })
}

fn parse_context_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<PeerContextRecord> {
    let closed: i64 = row.get(5)?;
    let read_parent: i64 = row.get(7)?;
    Ok(PeerContextRecord {
        peer_slug: row.get(0)?,
        context_id: row.get(1)?,
        session_id: row.get(2)?,
        cwd: row.get(3)?,
        memory_namespace: row.get(4)?,
        closed: closed != 0,
        share_history_json: row.get(6)?,
        read_parent: read_parent != 0,
        initial_permission: row.get(8)?,
        created_at_ms: row.get(9)?,
        updated_at_ms: row.get(10)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_context_and_host_tool_version_cas_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();

        let peer = store
            .create_peer(&NewPeer {
                slug: "calendar",
                originator_session_id: "ses_root",
                owner_user_id: "u1",
                profile_id: "u1",
                peer_session_id: "ses_root#peer-calendar",
                kind: PeerKind::HostApp,
                cwd: "/tmp/calendar",
                worktree_branch: None,
                parent_repo_root: None,
                memory_namespace: Some("app/calendar"),
                host_token_sha256: Some("deadbeef"),
                board_id: "ses_root",
                group_id: None,
                model: None,
                effort: None,
            })
            .unwrap();
        assert_eq!(peer.status, PeerStatus::Idle);
        assert_eq!(store.list_host_bound_peers().unwrap().len(), 1);

        let ctx = store
            .create_peer_context(&NewPeerContext {
                peer_slug: "calendar",
                context_id: "person-1",
                session_id: "ses_root#peerctx-calendar.person-1",
                cwd: "/tmp/calendar/contexts/person-1",
                memory_namespace: "app/calendar/ctx-person-1",
                share_history_json: Some(r#"{"last_n":20,"max_bytes":16384}"#),
                read_parent: true,
                initial_permission: Some("sandbox"),
            })
            .unwrap();
        assert!(!ctx.closed);
        assert!(ctx.read_parent);
        assert!(
            store
                .get_peer_context_by_session("ses_root#peerctx-calendar.person-1")
                .unwrap()
                .is_some()
        );

        let v1 = store
            .put_host_tool_set("peer:calendar", Some(0), "[]", None, 30_000, 3_600, 262_144)
            .unwrap();
        assert_eq!(v1.version, 1);

        let err = store
            .put_host_tool_set("peer:calendar", Some(0), "[]", None, 30_000, 3_600, 262_144)
            .unwrap_err();
        assert!(matches!(
            err,
            HostToolStoreError::VersionConflict {
                expected: 0,
                actual: 1
            }
        ));

        let v2 = store
            .put_host_tool_set("peer:calendar", Some(1), "[]", None, 30_000, 3_600, 262_144)
            .unwrap();
        assert_eq!(v2.version, 2);

        assert!(store.purge_peer("calendar").unwrap());
        let purged = store.get_peer("calendar").unwrap().unwrap();
        assert_eq!(purged.status, PeerStatus::Purged);
        assert!(purged.host_token_sha256.is_none());
        assert!(store.get_host_tool_set("peer:calendar").unwrap().is_none());
        assert!(
            store
                .get_peer_context("calendar", "person-1")
                .unwrap()
                .unwrap()
                .closed
        );
    }
}

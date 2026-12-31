//! Session, message history (SQLite + JSONL mirror), and approval scope storage.

use std::collections::{BTreeMap, HashSet};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;

use eyre::{Result, eyre};
use octos_ui_protocol::{
    ApprovalScope, CitationRef, DailyUsage, MediaAttachment, MessageRecord, PermissionProfile,
    SessionSearchHit, SessionSummary, ToolCallRecord, TurnUsage, UsageSummaryResult, UsageTotals,
    WorkMode,
};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use uuid::Uuid;

use crate::{Store, ms_to_utc, now_ms, set_private_file_mode};

/// Payload for inserting a persisted session message with optional citations.
pub struct NewMessage<'a> {
    pub session_id: &'a str,
    pub turn_id: Option<&'a str>,
    pub role: &'a str,
    pub content: &'a str,
    pub reasoning: Option<&'a str>,
    pub tool_calls: &'a [ToolCallRecord],
    pub media: &'a [MediaAttachment],
    pub usage: Option<&'a TurnUsage>,
    pub citations: &'a [CitationRef],
}

fn row_to_session(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionSummary> {
    let perm_str: String = row.get(6)?;
    let created_ms: i64 = row.get(9)?;
    let updated_ms: i64 = row.get(10)?;
    let work_mode_str: Option<String> = row.get(11)?;
    let msg_count: i64 = row.get(12)?;
    Ok(SessionSummary {
        session_id: row.get(0)?,
        owner_user_id: row.get(1)?,
        profile_id: row.get(2)?,
        workspace_root: row.get(3)?,
        team_workspace_id: row.get(4)?,
        seat: None,
        title: row.get(5)?,
        work_mode: work_mode_str.as_deref().and_then(WorkMode::parse),
        permission_profile: PermissionProfile::parse(&perm_str).unwrap_or_default(),
        model: row.get(7)?,
        effort: row.get(8)?,
        message_count: msg_count.max(0) as usize,
        created_at: ms_to_utc(created_ms),
        updated_at: ms_to_utc(updated_ms),
    })
}

pub(crate) fn row_to_message(row: &rusqlite::Row<'_>) -> rusqlite::Result<MessageRecord> {
    let tool_calls_json: String = row.get(7)?;
    let media_json: String = row.get(8)?;
    let usage_json: Option<String> = row.get(9)?;
    let created_ms: i64 = row.get(10)?;
    let citations_json: String = row.get(11)?;
    Ok(MessageRecord {
        id: row.get(0)?,
        session_id: row.get(1)?,
        seq: row.get(2)?,
        turn_id: row.get(3)?,
        role: row.get(4)?,
        content: row.get(5)?,
        reasoning: row.get(6)?,
        tool_calls: serde_json::from_str(&tool_calls_json).unwrap_or_default(),
        media: serde_json::from_str(&media_json).unwrap_or_default(),
        citations: serde_json::from_str(&citations_json).unwrap_or_default(),
        usage: usage_json.and_then(|s| serde_json::from_str(&s).ok()),
        created_at: ms_to_utc(created_ms),
    })
}

/// Encode a session ID into a collision-free, cross-platform-safe filename stem.
///
/// `[A-Za-z0-9_-]` bytes are kept verbatim; any other byte (such as `:` or `#` from
/// scoped OUP session keys) is escaped as `~<hex>`. Because `validate_session_id`
/// forbids `~`, the mapping is strictly injective across all valid session IDs.
fn encode_session_filename_stem(session_id: &str) -> String {
    let mut safe = String::with_capacity(session_id.len());
    for b in session_id.bytes() {
        if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' {
            safe.push(b as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(safe, "~{b:02x}");
        }
    }
    safe
}

/// Validate that a session ID contains only `[A-Za-z0-9_:#-]`, has length `1..=128`,
/// and encodes to a filename stem within filesystem component limits (`<= 240` bytes).
///
/// Clients (OctosCode TUI/headless/ACP and Web) use scoped keys such as
/// `local:headless-<uuid>`, `local:review#topic`, and `<profile>:api:web-<uuid>`.
/// Combined with [`encode_session_filename_stem`], this keeps `<sessions_dir>/<stem>.jsonl`
/// strictly injective and free of path traversal or Windows-reserved filename characters.
pub fn validate_session_id(session_id: &str) -> Result<()> {
    if session_id.is_empty() || session_id.len() > 128 {
        eyre::bail!("session_id must be 1..=128 characters long");
    }
    if session_id.starts_with('.') || session_id.ends_with('.') || session_id.contains("..") {
        eyre::bail!("session_id may not contain `..` or leading/trailing `.`");
    }
    let mut encoded_len = 0usize;
    for b in session_id.bytes() {
        if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' {
            encoded_len += 1;
        } else if b == b':' || b == b'#' || b == b'.' {
            encoded_len += 3;
        } else {
            eyre::bail!(
                "session_id may contain only ASCII letters, digits, '-', '_', ':', '#' and '.'"
            );
        }
    }
    if encoded_len > 240 {
        eyre::bail!("session_id encoded filename exceeds maximum length");
    }
    Ok(())
}

impl Store {
    fn jsonl_path(&self, session_id: &str) -> PathBuf {
        let safe = encode_session_filename_stem(session_id);
        self.sessions_dir().join(format!("{safe}.jsonl"))
    }

    fn append_jsonl(&self, msg: &MessageRecord) {
        let path = self.jsonl_path(&msg.session_id);
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
            if let Ok(line) = serde_json::to_string(msg) {
                let _ = writeln!(file, "{line}");
            }
            set_private_file_mode(&path);
        }
    }

    pub(crate) fn rewrite_jsonl(&self, session_id: &str, messages: &[MessageRecord]) {
        let path = self.jsonl_path(session_id);
        if let Ok(mut file) = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&path)
        {
            for msg in messages {
                if let Ok(line) = serde_json::to_string(msg) {
                    let _ = writeln!(file, "{line}");
                }
            }
            set_private_file_mode(&path);
        }
    }

    pub fn open_or_create_session(
        &self,
        session_id: Option<&str>,
        owner_user_id: &str,
        profile_id: &str,
        workspace_root: &str,
        team_workspace_id: Option<&str>,
        title: Option<&str>,
    ) -> Result<(SessionSummary, bool)> {
        if let Some(sid) = session_id.filter(|s| !s.trim().is_empty()) {
            validate_session_id(sid)?;
            if let Some(existing) = self.get_session(sid)? {
                return Ok((existing, false));
            }
        }
        let sid = match session_id.filter(|s| !s.trim().is_empty()) {
            Some(sid) => {
                validate_session_id(sid)?;
                sid.to_string()
            }
            None => format!("ses_{}", Uuid::now_v7().simple()),
        };
        let title = title
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("New Session")
            .to_string();
        let now = now_ms();
        let conn = self.lock_conn();
        conn.execute(
            "INSERT INTO sessions (id, owner_user_id, profile_id, workspace_root, team_workspace_id, title, permission_profile, model, effort, created_at_ms, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, NULL, ?8, ?8)",
            params![
                sid,
                owner_user_id,
                profile_id,
                workspace_root,
                team_workspace_id,
                title,
                PermissionProfile::Sandbox.as_str(),
                now
            ],
        )?;
        drop(conn);
        let sess = self
            .get_session(&sid)?
            .ok_or_else(|| eyre!("created session vanished"))?;
        Ok((sess, true))
    }

    /// A voice conversation has one history per owner and authorized workspace.
    /// Reuse a pre-migration session only in the workspace that already owns it.
    pub fn open_voice_session(
        &self,
        user_id: &str,
        workspace: &str,
        team_workspace: Option<&str>,
        legacy_id: &str,
        title: &str,
    ) -> Result<SessionSummary> {
        let id: String = {
            let mut conn = self.lock_conn();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let existing = tx
                .query_row(
                    "SELECT id FROM sessions
                 WHERE owner_user_id = ?1 AND profile_id = ?1 AND workspace_root = ?2
                   AND team_workspace_id IS ?3
                   AND (channel = 'voice' OR (channel IS NULL AND id = ?4))
                 ORDER BY channel IS NULL LIMIT 1",
                    params![user_id, workspace, team_workspace, legacy_id],
                    |r| r.get::<_, String>(0),
                )
                .optional()?;
            let id = if let Some(id) = existing {
                if id == legacy_id {
                    tx.execute(
                        "UPDATE sessions SET channel = 'voice' WHERE id = ?1 AND channel IS NULL",
                        [&id],
                    )?;
                }
                id
            } else {
                let id = format!("ses_{}", Uuid::now_v7().simple());
                tx.execute(
                    "INSERT INTO sessions
                        (id, owner_user_id, profile_id, workspace_root, team_workspace_id, title,
                         permission_profile, created_at_ms, updated_at_ms, channel)
                     VALUES (?1, ?2, ?2, ?3, ?4, ?5, ?6, ?7, ?7, 'voice')",
                    params![
                        id,
                        user_id,
                        workspace,
                        team_workspace,
                        title,
                        PermissionProfile::Sandbox.as_str(),
                        now_ms()
                    ],
                )?;
                id
            };
            tx.commit()?;
            id
        };
        self.get_session(&id)?
            .ok_or_else(|| eyre!("voice session no longer exists"))
    }

    pub fn get_session(&self, session_id: &str) -> Result<Option<SessionSummary>> {
        let conn = self.read_conn();
        let sess = conn
            .query_row(
                "SELECT s.id, s.owner_user_id, s.profile_id, s.workspace_root, s.team_workspace_id,
                        s.title, s.permission_profile, s.model, s.effort, s.created_at_ms, s.updated_at_ms,
                        s.work_mode,
                        (SELECT COUNT(*) FROM messages m WHERE m.session_id = s.id)
                 FROM sessions s WHERE s.id = ?1",
                params![session_id],
                row_to_session,
            )
            .optional()?;
        Ok(sess)
    }

    pub fn list_sessions(
        &self,
        owner_user_id: Option<&str>,
        workspace_root: Option<&str>,
        team_workspace_id: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<SessionSummary>> {
        let conn = self.read_conn();
        let mut sql = String::from(
            "SELECT s.id, s.owner_user_id, s.profile_id, s.workspace_root, s.team_workspace_id,
                    s.title, s.permission_profile, s.model, s.effort, s.created_at_ms, s.updated_at_ms,
                    s.work_mode,
                    (SELECT COUNT(*) FROM messages m WHERE m.session_id = s.id)
             FROM sessions s WHERE 1=1",
        );
        let mut values: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(owner) = owner_user_id {
            sql.push_str(" AND s.owner_user_id = ?");
            values.push(owner.to_string().into());
        }
        if let Some(ws) = workspace_root {
            sql.push_str(" AND s.workspace_root = ?");
            values.push(ws.to_string().into());
        }
        if let Some(tws) = team_workspace_id {
            sql.push_str(" AND s.team_workspace_id = ?");
            values.push(tws.to_string().into());
        }
        sql.push_str(" ORDER BY s.updated_at_ms DESC LIMIT ? OFFSET ?");
        values.push((limit.clamp(1, 500) as i64).into());
        values.push((offset as i64).into());

        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(values), row_to_session)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn update_session_title(&self, session_id: &str, title: &str) -> Result<bool> {
        let conn = self.lock_conn();
        let changed = conn.execute(
            "UPDATE sessions SET title = ?2, updated_at_ms = ?3 WHERE id = ?1",
            params![session_id, title.trim(), now_ms()],
        )?;
        Ok(changed > 0)
    }

    /// Update a session title without touching `updated_at_ms` (used for
    /// startup backfill of placeholder titles so sidebar recency order stays intact).
    pub fn update_session_title_preserving_time(
        &self,
        session_id: &str,
        title: &str,
    ) -> Result<bool> {
        let conn = self.lock_conn();
        let changed = conn.execute(
            "UPDATE sessions SET title = ?2 WHERE id = ?1",
            params![session_id, title.trim()],
        )?;
        Ok(changed > 0)
    }

    pub fn update_session_work_mode(&self, session_id: &str, work_mode: WorkMode) -> Result<bool> {
        let conn = self.lock_conn();
        let changed = conn.execute(
            "UPDATE sessions SET work_mode = ?2, updated_at_ms = ?3 WHERE id = ?1",
            params![session_id, work_mode.as_str(), now_ms()],
        )?;
        Ok(changed > 0)
    }

    pub fn update_session_permission(
        &self,
        session_id: &str,
        profile: PermissionProfile,
    ) -> Result<bool> {
        let conn = self.lock_conn();
        let changed = conn.execute(
            "UPDATE sessions SET permission_profile = ?2, updated_at_ms = ?3 WHERE id = ?1",
            params![session_id, profile.as_str(), now_ms()],
        )?;
        Ok(changed > 0)
    }

    /// Keep the model when omitted. The caller supplies the resolved session
    /// effort override, including `None` to resume following the profile.
    pub fn update_session_model(
        &self,
        session_id: &str,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Result<bool> {
        let conn = self.lock_conn();
        let changed = conn.execute(
            "UPDATE sessions SET model = COALESCE(?2, model), effort = ?3, updated_at_ms = ?4 WHERE id = ?1",
            params![session_id, model, effort, now_ms()],
        )?;
        Ok(changed > 0)
    }

    pub fn delete_session(&self, session_id: &str) -> Result<bool> {
        let mut conn = self.lock_conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM notebook_chunks_fts WHERE session_id = ?1",
            params![session_id],
        )?;
        let changed = tx.execute("DELETE FROM sessions WHERE id = ?1", params![session_id])?;
        tx.commit()?;
        drop(conn);
        if changed > 0 {
            let _ = std::fs::remove_file(self.jsonl_path(session_id));
        }
        Ok(changed > 0)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn append_message(
        &self,
        session_id: &str,
        turn_id: Option<&str>,
        role: &str,
        content: &str,
        reasoning: Option<&str>,
        tool_calls: &[ToolCallRecord],
        media: &[MediaAttachment],
        usage: Option<&TurnUsage>,
    ) -> Result<MessageRecord> {
        self.append_message_with_citations(NewMessage {
            session_id,
            turn_id,
            role,
            content,
            reasoning,
            tool_calls,
            media,
            usage,
            citations: &[],
        })
    }

    /// Persist a message and its grounded inline citations atomically (single SQLite insert + JSONL line).
    pub fn append_message_with_citations(&self, msg: NewMessage<'_>) -> Result<MessageRecord> {
        let id = format!("msg_{}", Uuid::now_v7().simple());
        let now = now_ms();
        let tool_calls_json = serde_json::to_string(msg.tool_calls)?;
        let media_json = serde_json::to_string(msg.media)?;
        let usage_json = msg.usage.map(serde_json::to_string).transpose()?;
        let citations_json = serde_json::to_string(msg.citations)?;

        let mut conn = self.lock_conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let next_seq: i64 = tx.query_row(
            "SELECT COALESCE(MAX(seq), 0) + 1 FROM messages WHERE session_id = ?1",
            params![msg.session_id],
            |r| r.get(0),
        )?;
        let active_leaf: Option<String> = tx
            .query_row(
                "SELECT active_leaf_id FROM sessions WHERE id = ?1",
                params![msg.session_id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        let parent_id: String = match active_leaf {
            Some(leaf) => leaf,
            None => tx
                .query_row(
                    "SELECT id FROM messages WHERE session_id = ?1 ORDER BY seq DESC LIMIT 1",
                    params![msg.session_id],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
                .unwrap_or_else(|| crate::session_tree::EXPLICIT_ROOT_PARENT.to_string()),
        };
        tx.execute(
            "INSERT INTO messages (id, session_id, seq, turn_id, role, content, reasoning, tool_calls_json, media_json, usage_json, created_at_ms, citations_json, parent_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                id,
                msg.session_id,
                next_seq,
                msg.turn_id,
                msg.role,
                msg.content,
                msg.reasoning,
                tool_calls_json,
                media_json,
                usage_json,
                now,
                citations_json,
                parent_id
            ],
        )?;
        tx.execute(
            "UPDATE sessions SET updated_at_ms = ?2, active_leaf_id = ?3 WHERE id = ?1",
            params![msg.session_id, now, id],
        )?;
        tx.commit()?;
        drop(conn);

        let record = MessageRecord {
            id,
            session_id: msg.session_id.to_string(),
            seq: next_seq,
            turn_id: msg.turn_id.map(ToOwned::to_owned),
            role: msg.role.to_string(),
            content: msg.content.to_string(),
            reasoning: msg.reasoning.map(ToOwned::to_owned),
            tool_calls: msg.tool_calls.to_vec(),
            media: msg.media.to_vec(),
            citations: msg.citations.to_vec(),
            usage: msg.usage.cloned(),
            created_at: ms_to_utc(now),
        };
        self.append_jsonl(&record);
        Ok(record)
    }

    /// Persist grounded inline citations onto an existing assistant message and refresh its JSONL mirror.
    pub fn set_message_citations(
        &self,
        session_id: &str,
        message_id: &str,
        citations: &[CitationRef],
    ) -> Result<()> {
        if citations.is_empty() {
            return Ok(());
        }
        let citations_json = serde_json::to_string(citations)?;
        let conn = self.lock_conn();
        conn.execute(
            "UPDATE messages SET citations_json = ?3 WHERE session_id = ?1 AND id = ?2",
            params![session_id, message_id, citations_json],
        )?;
        drop(conn);
        self.rewrite_jsonl(session_id, &self.list_messages_after(session_id, 0)?);
        Ok(())
    }

    /// Fill attachment lists omitted by earlier v2 imports. Leave all other
    /// message fields and any subsequent 3.0 attachments untouched.
    pub fn restore_message_media(
        &self,
        session_id: &str,
        updates: &[(&str, Vec<MediaAttachment>)],
    ) -> Result<()> {
        let mut conn = self.lock_conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for (id, media) in updates {
            let changed = tx.execute(
                "UPDATE messages SET media_json = ?1 WHERE session_id = ?2 AND id = ?3 AND media_json = '[]'",
                params![serde_json::to_string(media)?, session_id, id],
            )?;
            if changed != 1 {
                return Err(eyre!("message {id} changed during migration"));
            }
        }
        tx.commit()?;
        drop(conn);
        self.rewrite_jsonl(session_id, &self.list_messages_after(session_id, 0)?);
        Ok(())
    }

    pub fn list_messages_after(
        &self,
        session_id: &str,
        after_seq: i64,
    ) -> Result<Vec<MessageRecord>> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT id, session_id, seq, turn_id, role, content, reasoning, tool_calls_json, media_json, usage_json, created_at_ms, citations_json
             FROM messages WHERE session_id = ?1 AND seq > ?2 ORDER BY seq ASC",
        )?;
        let rows = stmt
            .query_map(params![session_id, after_seq], row_to_message)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn list_messages_page(
        &self,
        session_id: &str,
        before_seq: Option<i64>,
        limit: usize,
    ) -> Result<(Vec<MessageRecord>, bool, Option<i64>)> {
        let limit = limit.clamp(1, 200);
        // Paginate strictly along the active branch so hydrating a branched session
        // never mixes in messages from abandoned sibling branches.
        let mut branch: Vec<MessageRecord> = self
            .list_active_branch_messages(session_id)?
            .into_iter()
            .filter(|m| before_seq.is_none_or(|before| m.seq < before))
            .collect();
        let has_more = branch.len() > limit;
        if has_more {
            let keep_from = branch.len() - limit;
            branch.drain(..keep_from);
        }
        let next_before = if has_more {
            branch.first().map(|m| m.seq)
        } else {
            None
        };
        Ok((branch, has_more, next_before))
    }

    pub fn fork_session(
        &self,
        source_session_id: &str,
        owner_user_id: &str,
        profile_id: &str,
        up_to_seq: Option<i64>,
        title: Option<&str>,
    ) -> Result<SessionSummary> {
        let src = self
            .get_session(source_session_id)?
            .ok_or_else(|| eyre!("session not found: {source_session_id}"))?;
        let fork_title = title
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("{} (fork)", src.title));
        let (forked, _) = self.open_or_create_session(
            None,
            owner_user_id,
            profile_id,
            &src.workspace_root,
            src.team_workspace_id.as_deref(),
            Some(&fork_title),
        )?;
        if let Some(work_mode) = src.work_mode {
            self.update_session_work_mode(&forked.session_id, work_mode)?;
        }
        let notebook_maps =
            self.clone_notebook_data_for_fork(source_session_id, &forked.session_id)?;

        // Copy strictly from the active branch so sibling/abandoned branch messages
        // never leak into the forked session.
        let msgs = self.list_active_branch_messages(source_session_id)?;
        for msg in msgs {
            if let Some(max_seq) = up_to_seq
                && msg.seq > max_seq
            {
                break;
            }
            let remapped = crate::notebook_fork::remap_citations(
                &msg.citations,
                &notebook_maps.source_ids,
                &notebook_maps.chunk_ids,
            );
            let _ = self.append_message_with_citations(NewMessage {
                session_id: &forked.session_id,
                turn_id: msg.turn_id.as_deref(),
                role: &msg.role,
                content: &msg.content,
                reasoning: msg.reasoning.as_deref(),
                tool_calls: &msg.tool_calls,
                media: &msg.media,
                usage: None,
                citations: &remapped,
            })?;
        }
        self.get_session(&forked.session_id)?
            .ok_or_else(|| eyre!("forked session missing"))
    }

    // -----------------------------------------------------------------------
    // Approval scopes
    // -----------------------------------------------------------------------

    pub fn add_approval_scope(&self, session_id: &str, scope: &str) -> Result<()> {
        let conn = self.lock_conn();
        conn.execute(
            "INSERT OR REPLACE INTO approval_scopes (session_id, scope, granted_at_ms) VALUES (?1, ?2, ?3)",
            params![session_id, scope.trim(), now_ms()],
        )?;
        Ok(())
    }

    pub fn list_approval_scopes(&self, session_id: &str) -> Result<Vec<ApprovalScope>> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT scope, granted_at_ms FROM approval_scopes WHERE session_id = ?1 ORDER BY granted_at_ms ASC",
        )?;
        let rows = stmt
            .query_map(params![session_id], |r| {
                Ok(ApprovalScope {
                    scope: r.get(0)?,
                    granted_at: ms_to_utc(r.get(1)?),
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    // -----------------------------------------------------------------------
    // Usage summary & cross-session search
    // -----------------------------------------------------------------------

    /// Aggregate token usage & turn counts (total and per UTC day) for `profile_id`.
    /// Record what a turn used when it ended without an assistant message:
    /// the usage goes on the turn's user message, so `usage_summary` counts it.
    pub fn set_turn_usage(&self, session_id: &str, turn_id: &str, usage: &TurnUsage) -> Result<()> {
        self.lock_conn().execute(
            "UPDATE messages SET usage_json = ?3
             WHERE session_id = ?1 AND turn_id = ?2 AND role = 'user'",
            params![session_id, turn_id, serde_json::to_string(usage)?],
        )?;
        Ok(())
    }

    pub fn usage_summary(
        &self,
        profile_id: &str,
        since_unix_secs: Option<i64>,
    ) -> Result<UsageSummaryResult> {
        let since_ms = since_unix_secs.map(|s| s.saturating_mul(1000)).unwrap_or(0);
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT m.usage_json, m.created_at_ms
             FROM messages m
             JOIN sessions s ON s.id = m.session_id
             WHERE s.profile_id = ?1 AND m.usage_json IS NOT NULL AND m.created_at_ms >= ?2
             ORDER BY m.created_at_ms ASC",
        )?;

        let mut totals = UsageTotals::default();
        let mut by_day: BTreeMap<String, DailyUsage> = BTreeMap::new();

        let rows = stmt.query_map(params![profile_id, since_ms], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (usage_json, created_ms) = row?;
            let Ok(usage) = serde_json::from_str::<TurnUsage>(&usage_json) else {
                continue;
            };
            totals.input_tokens = totals.input_tokens.saturating_add(usage.input_tokens);
            totals.output_tokens = totals.output_tokens.saturating_add(usage.output_tokens);
            totals.cache_read_tokens = totals
                .cache_read_tokens
                .saturating_add(usage.cache_read_tokens);
            totals.turns = totals.turns.saturating_add(1);

            let date = ms_to_utc(created_ms).format("%Y-%m-%d").to_string();
            let entry = by_day.entry(date.clone()).or_insert_with(|| DailyUsage {
                date,
                input_tokens: 0,
                output_tokens: 0,
                cache_read_tokens: 0,
                turns: 0,
            });
            entry.input_tokens = entry.input_tokens.saturating_add(usage.input_tokens);
            entry.output_tokens = entry.output_tokens.saturating_add(usage.output_tokens);
            entry.cache_read_tokens = entry
                .cache_read_tokens
                .saturating_add(usage.cache_read_tokens);
            entry.turns = entry.turns.saturating_add(1);
        }

        Ok(UsageSummaryResult {
            profile_id: profile_id.to_string(),
            since_unix_secs,
            totals,
            daily: by_day.into_values().collect(),
        })
    }

    /// Search sessions by title and message content for `profile_id`, returning highlighted snippets.
    pub fn search_sessions(
        &self,
        profile_id: &str,
        query: &str,
        limit: usize,
    ) -> Result<Vec<SessionSearchHit>> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let limit = limit.clamp(1, 100);
        let pattern = format!("%{}%", escape_like(trimmed));
        let conn = self.read_conn();

        let mut hits = Vec::new();
        let mut seen = HashSet::new();

        // 1. Message matches (most recent first)
        let mut msg_stmt = conn.prepare(
            "SELECT s.id, s.title, s.workspace_root, m.seq, m.content, s.updated_at_ms
             FROM messages m
             JOIN sessions s ON s.id = m.session_id
             WHERE s.profile_id = ?1 AND LOWER(m.content) LIKE LOWER(?2) ESCAPE '\\'
             ORDER BY m.created_at_ms DESC
             LIMIT ?3",
        )?;
        let msg_rows =
            msg_stmt.query_map(params![profile_id, pattern, (limit * 4) as i64], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, i64>(5)?,
                ))
            })?;
        for row in msg_rows {
            let (sid, title, ws, seq, content, updated_ms) = row?;
            if seen.insert(sid.clone()) {
                hits.push(SessionSearchHit {
                    session_id: sid,
                    title,
                    workspace_root: ws,
                    matched_in: "message".into(),
                    snippet: highlight_snippet(&content, trimmed, 60),
                    message_seq: Some(seq),
                    updated_at: ms_to_utc(updated_ms),
                });
                if hits.len() >= limit {
                    return Ok(hits);
                }
            }
        }

        // 2. Title matches not already included
        let mut title_stmt = conn.prepare(
            "SELECT s.id, s.title, s.workspace_root, s.updated_at_ms
             FROM sessions s
             WHERE s.profile_id = ?1 AND LOWER(s.title) LIKE LOWER(?2) ESCAPE '\\'
             ORDER BY s.updated_at_ms DESC
             LIMIT ?3",
        )?;
        let title_rows = title_stmt.query_map(params![profile_id, pattern, limit as i64], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?;
        for row in title_rows {
            let (sid, title, ws, updated_ms) = row?;
            if seen.insert(sid.clone()) {
                let snippet = highlight_snippet(&title, trimmed, 60);
                hits.push(SessionSearchHit {
                    session_id: sid,
                    title,
                    workspace_root: ws,
                    matched_in: "title".into(),
                    snippet,
                    message_seq: None,
                    updated_at: ms_to_utc(updated_ms),
                });
                if hits.len() >= limit {
                    break;
                }
            }
        }

        hits.sort_by_key(|a| std::cmp::Reverse(a.updated_at));
        hits.truncate(limit);
        Ok(hits)
    }
}

fn escape_like(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if matches!(ch, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn highlight_snippet(text: &str, query: &str, radius: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    let lower_text: Vec<char> = chars.iter().flat_map(|c| c.to_lowercase()).collect();
    let lower_query: Vec<char> = query.chars().flat_map(|c| c.to_lowercase()).collect();
    if lower_query.is_empty() || lower_text.len() != chars.len() {
        return chars.iter().take(radius * 2).collect();
    }
    let pos = lower_text
        .windows(lower_query.len())
        .position(|w| w == lower_query.as_slice());
    let Some(idx) = pos else {
        let preview: String = chars.iter().take(radius * 2).collect();
        return if chars.len() > radius * 2 {
            format!("{preview}…")
        } else {
            preview
        };
    };
    let end_match = idx + lower_query.len();
    let start = idx.saturating_sub(radius);
    let end = (end_match + radius).min(chars.len());
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.extend(&chars[start..idx]);
    out.push_str("**");
    out.extend(&chars[idx..end_match]);
    out.push_str("**");
    out.extend(&chars[end_match..end]);
    if end < chars.len() {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_session_is_scoped_to_user_and_workspace_across_restarts() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        let (old, _) = store.open_or_create_session(
            Some("legacy"),
            "alice",
            "alice",
            "/willow",
            None,
            Some("Personal title"),
        )?;
        let lake = store.open_voice_session("alice", "/lake", None, "legacy", "Voice")?;
        assert_ne!(old.session_id, lake.session_id);
        let willow = store.open_voice_session("alice", "/willow", None, "legacy", "Voice")?;
        assert_eq!(old.session_id, willow.session_id);
        assert_eq!(willow.title, "Personal title");
        let team =
            store.open_voice_session("alice", "/willow", Some("shared"), "legacy", "Voice")?;
        let bob = store.open_voice_session("bob", "/willow", None, "legacy", "Voice")?;
        assert_ne!(willow.session_id, team.session_id);
        assert_ne!(willow.session_id, bob.session_id);
        drop(store);
        let store = Store::open(dir.path())?;
        let reopened = store.open_voice_session("alice", "/lake", None, "legacy", "Voice")?;
        assert_eq!(reopened.session_id, lake.session_id);
        Ok(())
    }

    #[test]
    fn validate_session_id_prevents_jsonl_filename_collisions() {
        for good in [
            "ses_0196abc-123_XYZ",
            "local:headless-0196abc",
            "local:api:web-0196abc",
            "local:review#guide",
        ] {
            assert!(
                validate_session_id(good).is_ok(),
                "expected valid session_id `{good}` to be accepted"
            );
        }
        for bad in [
            "",
            "ses/evil",
            "ses..evil",
            r"ses\evil",
            "ses~3avictim",
            "ses%3avictim",
            "ses victim",
            &"a".repeat(129),
            &":".repeat(81),
        ] {
            assert!(
                validate_session_id(bad).is_err(),
                "expected invalid session_id `{bad}` to be rejected"
            );
        }

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let plain = store.jsonl_path("ses_victim");
        let colon = store.jsonl_path("ses:victim");
        let hash = store.jsonl_path("ses#victim");
        assert_ne!(plain, colon);
        assert_ne!(plain, hash);
        assert_ne!(colon, hash);
        assert_eq!(plain.file_name().unwrap(), "ses_victim.jsonl");
        assert_eq!(colon.file_name().unwrap(), "ses~3avictim.jsonl");
        assert_eq!(hash.file_name().unwrap(), "ses~23victim.jsonl");
    }
}

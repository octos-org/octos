//! Session, message history (SQLite + JSONL mirror), and approval scope storage.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;

use eyre::{Result, eyre};
use octos_ui_protocol::{
    ApprovalScope, MediaAttachment, MessageRecord, PermissionProfile, SessionSummary,
    ToolCallRecord, TurnUsage,
};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use uuid::Uuid;

use crate::{Store, ms_to_utc, now_ms, set_private_file_mode};

fn row_to_session(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionSummary> {
    let perm_str: String = row.get(6)?;
    let created_ms: i64 = row.get(9)?;
    let updated_ms: i64 = row.get(10)?;
    let msg_count: i64 = row.get(11)?;
    Ok(SessionSummary {
        session_id: row.get(0)?,
        owner_user_id: row.get(1)?,
        profile_id: row.get(2)?,
        workspace_root: row.get(3)?,
        team_workspace_id: row.get(4)?,
        title: row.get(5)?,
        permission_profile: PermissionProfile::parse(&perm_str).unwrap_or_default(),
        model: row.get(7)?,
        effort: row.get(8)?,
        message_count: msg_count.max(0) as usize,
        created_at: ms_to_utc(created_ms),
        updated_at: ms_to_utc(updated_ms),
    })
}

fn row_to_message(row: &rusqlite::Row<'_>) -> rusqlite::Result<MessageRecord> {
    let tool_calls_json: String = row.get(7)?;
    let media_json: String = row.get(8)?;
    let usage_json: Option<String> = row.get(9)?;
    let created_ms: i64 = row.get(10)?;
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
        usage: usage_json.and_then(|s| serde_json::from_str(&s).ok()),
        created_at: ms_to_utc(created_ms),
    })
}

impl Store {
    fn jsonl_path(&self, session_id: &str) -> PathBuf {
        let safe: String = session_id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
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

    fn rewrite_jsonl(&self, session_id: &str, messages: &[MessageRecord]) {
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
        if let Some(sid) = session_id.filter(|s| !s.trim().is_empty())
            && let Some(existing) = self.get_session(sid)?
        {
            return Ok((existing, false));
        }
        let sid = session_id
            .filter(|s| !s.trim().is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("ses_{}", Uuid::now_v7().simple()));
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

    pub fn get_session(&self, session_id: &str) -> Result<Option<SessionSummary>> {
        let conn = self.lock_conn();
        let sess = conn
            .query_row(
                "SELECT s.id, s.owner_user_id, s.profile_id, s.workspace_root, s.team_workspace_id,
                        s.title, s.permission_profile, s.model, s.effort, s.created_at_ms, s.updated_at_ms,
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
        let conn = self.lock_conn();
        let mut sql = String::from(
            "SELECT s.id, s.owner_user_id, s.profile_id, s.workspace_root, s.team_workspace_id,
                    s.title, s.permission_profile, s.model, s.effort, s.created_at_ms, s.updated_at_ms,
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

    pub fn update_session_model(
        &self,
        session_id: &str,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Result<bool> {
        let conn = self.lock_conn();
        let changed = conn.execute(
            "UPDATE sessions SET model = COALESCE(?2, model), effort = COALESCE(?3, effort), updated_at_ms = ?4 WHERE id = ?1",
            params![session_id, model, effort, now_ms()],
        )?;
        Ok(changed > 0)
    }

    pub fn delete_session(&self, session_id: &str) -> Result<bool> {
        let conn = self.lock_conn();
        let changed = conn.execute("DELETE FROM sessions WHERE id = ?1", params![session_id])?;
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
        let id = format!("msg_{}", Uuid::now_v7().simple());
        let now = now_ms();
        let tool_calls_json = serde_json::to_string(tool_calls)?;
        let media_json = serde_json::to_string(media)?;
        let usage_json = usage.map(serde_json::to_string).transpose()?;

        let mut conn = self.lock_conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let next_seq: i64 = tx.query_row(
            "SELECT COALESCE(MAX(seq), 0) + 1 FROM messages WHERE session_id = ?1",
            params![session_id],
            |r| r.get(0),
        )?;
        tx.execute(
            "INSERT INTO messages (id, session_id, seq, turn_id, role, content, reasoning, tool_calls_json, media_json, usage_json, created_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                id,
                session_id,
                next_seq,
                turn_id,
                role,
                content,
                reasoning,
                tool_calls_json,
                media_json,
                usage_json,
                now
            ],
        )?;
        tx.execute(
            "UPDATE sessions SET updated_at_ms = ?2 WHERE id = ?1",
            params![session_id, now],
        )?;
        tx.commit()?;
        drop(conn);

        let record = MessageRecord {
            id,
            session_id: session_id.to_string(),
            seq: next_seq,
            turn_id: turn_id.map(ToOwned::to_owned),
            role: role.to_string(),
            content: content.to_string(),
            reasoning: reasoning.map(ToOwned::to_owned),
            tool_calls: tool_calls.to_vec(),
            media: media.to_vec(),
            usage: usage.cloned(),
            created_at: ms_to_utc(now),
        };
        self.append_jsonl(&record);
        Ok(record)
    }

    pub fn list_messages_after(
        &self,
        session_id: &str,
        after_seq: i64,
    ) -> Result<Vec<MessageRecord>> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare(
            "SELECT id, session_id, seq, turn_id, role, content, reasoning, tool_calls_json, media_json, usage_json, created_at_ms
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
        let fetch = (limit + 1) as i64;
        let conn = self.lock_conn();
        let mut rows = if let Some(before) = before_seq {
            let mut stmt = conn.prepare(
                "SELECT id, session_id, seq, turn_id, role, content, reasoning, tool_calls_json, media_json, usage_json, created_at_ms
                 FROM messages WHERE session_id = ?1 AND seq < ?2 ORDER BY seq DESC LIMIT ?3",
            )?;
            stmt.query_map(params![session_id, before, fetch], row_to_message)?
                .collect::<std::result::Result<Vec<_>, _>>()?
        } else {
            let mut stmt = conn.prepare(
                "SELECT id, session_id, seq, turn_id, role, content, reasoning, tool_calls_json, media_json, usage_json, created_at_ms
                 FROM messages WHERE session_id = ?1 ORDER BY seq DESC LIMIT ?2",
            )?;
            stmt.query_map(params![session_id, fetch], row_to_message)?
                .collect::<std::result::Result<Vec<_>, _>>()?
        };

        let has_more = rows.len() > limit;
        if has_more {
            rows.truncate(limit);
        }
        rows.reverse();
        let next_before = if has_more {
            rows.first().map(|m| m.seq)
        } else {
            None
        };
        Ok((rows, has_more, next_before))
    }

    pub fn fork_session(
        &self,
        source_session_id: &str,
        owner_user_id: &str,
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
            &src.profile_id,
            &src.workspace_root,
            src.team_workspace_id.as_deref(),
            Some(&fork_title),
        )?;

        let msgs = self.list_messages_after(source_session_id, 0)?;
        for msg in msgs {
            if let Some(max_seq) = up_to_seq
                && msg.seq > max_seq
            {
                break;
            }
            self.append_message(
                &forked.session_id,
                msg.turn_id.as_deref(),
                &msg.role,
                &msg.content,
                msg.reasoning.as_deref(),
                &msg.tool_calls,
                &msg.media,
                msg.usage.as_ref(),
            )?;
        }
        self.get_session(&forked.session_id)?
            .ok_or_else(|| eyre!("forked session missing"))
    }

    pub fn rollback_session(&self, session_id: &str, to_seq: i64) -> Result<usize> {
        let conn = self.lock_conn();
        let deleted = conn.execute(
            "DELETE FROM messages WHERE session_id = ?1 AND seq > ?2",
            params![session_id, to_seq],
        )?;
        conn.execute(
            "UPDATE sessions SET updated_at_ms = ?2 WHERE id = ?1",
            params![session_id, now_ms()],
        )?;
        drop(conn);
        let remaining = self.list_messages_after(session_id, 0)?;
        self.rewrite_jsonl(session_id, &remaining);
        Ok(deleted)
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
        let conn = self.lock_conn();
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
}

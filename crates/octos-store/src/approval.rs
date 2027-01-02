//! Durable SQLite storage for pending tool approvals across Web, Telegram, Feishu,
//! and background Goals (`pending_approvals` table).

use eyre::Result;
use octos_ui_protocol::PendingApproval;
use rusqlite::{OptionalExtension, params};

use crate::{Store, ms_to_utc, now_ms};

#[derive(Debug, Clone)]
pub struct PendingApprovalRow {
    pub request_id: String,
    pub session_id: String,
    pub turn_id: String,
    pub goal_id: Option<String>,
    pub owner_user_id: String,
    pub tool_name: String,
    pub summary: String,
    pub input_json: String,
    pub suggested_scope: Option<String>,
    pub im_channel_id: Option<String>,
    pub im_chat_id: Option<String>,
    pub im_message_id: Option<String>,
    pub status: String,
    pub decision: Option<String>,
    pub decided_scope: Option<String>,
    pub decided_by: Option<String>,
    pub created_at_ms: i64,
    pub expires_at_ms: i64,
    pub decided_at_ms: Option<i64>,
}

impl PendingApprovalRow {
    pub fn to_wire(&self) -> PendingApproval {
        let input =
            serde_json::from_str(&self.input_json).unwrap_or_else(|_| serde_json::json!({}));
        PendingApproval {
            request_id: self.request_id.clone(),
            session_id: self.session_id.clone(),
            turn_id: self.turn_id.clone(),
            tool_name: self.tool_name.clone(),
            summary: self.summary.clone(),
            input,
            suggested_scope: self.suggested_scope.clone(),
            created_at: ms_to_utc(self.created_at_ms),
        }
    }
}

const COLS: &str = "request_id, session_id, turn_id, goal_id, owner_user_id, tool_name, \
    summary, input_json, suggested_scope, im_channel_id, im_chat_id, im_message_id, \
    status, decision, decided_scope, decided_by, created_at_ms, expires_at_ms, decided_at_ms";

fn row_to_pending_approval(row: &rusqlite::Row<'_>) -> rusqlite::Result<PendingApprovalRow> {
    Ok(PendingApprovalRow {
        request_id: row.get(0)?,
        session_id: row.get(1)?,
        turn_id: row.get(2)?,
        goal_id: row.get(3)?,
        owner_user_id: row.get(4)?,
        tool_name: row.get(5)?,
        summary: row.get(6)?,
        input_json: row.get(7)?,
        suggested_scope: row.get(8)?,
        im_channel_id: row.get(9)?,
        im_chat_id: row.get(10)?,
        im_message_id: row.get(11)?,
        status: row.get(12)?,
        decision: row.get(13)?,
        decided_scope: row.get(14)?,
        decided_by: row.get(15)?,
        created_at_ms: row.get(16)?,
        expires_at_ms: row.get(17)?,
        decided_at_ms: row.get(18)?,
    })
}

impl Store {
    #[allow(clippy::too_many_arguments)]
    pub fn insert_pending_approval(
        &self,
        approval: &PendingApproval,
        goal_id: Option<&str>,
        owner_user_id: &str,
        im_channel_id: Option<&str>,
        im_chat_id: Option<&str>,
        ttl_secs: i64,
    ) -> Result<()> {
        let now = approval.created_at.timestamp_millis();
        let expires = now.saturating_add(ttl_secs.max(30).saturating_mul(1000));
        let input_json = serde_json::to_string(&approval.input)?;
        self.lock_conn().execute(
            "INSERT OR REPLACE INTO pending_approvals (
                request_id, session_id, turn_id, goal_id, owner_user_id, tool_name,
                summary, input_json, suggested_scope, im_channel_id, im_chat_id,
                im_message_id, status, decision, decided_scope, decided_by,
                created_at_ms, expires_at_ms, decided_at_ms
             ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,NULL,'pending',NULL,NULL,NULL,?12,?13,NULL)",
            params![
                &approval.request_id,
                &approval.session_id,
                &approval.turn_id,
                goal_id,
                owner_user_id,
                &approval.tool_name,
                &approval.summary,
                &input_json,
                approval.suggested_scope.as_deref(),
                im_channel_id,
                im_chat_id,
                now,
                expires,
            ],
        )?;
        Ok(())
    }

    pub fn set_pending_approval_im_message(
        &self,
        request_id: &str,
        im_message_id: &str,
    ) -> Result<()> {
        self.lock_conn().execute(
            "UPDATE pending_approvals SET im_message_id = ?1 WHERE request_id = ?2",
            params![im_message_id, request_id],
        )?;
        Ok(())
    }

    pub fn get_pending_approval(&self, request_id: &str) -> Result<Option<PendingApprovalRow>> {
        let sql = format!("SELECT {COLS} FROM pending_approvals WHERE request_id = ?1");
        Ok(self
            .read_conn()
            .query_row(&sql, params![request_id], row_to_pending_approval)
            .optional()?)
    }

    pub fn get_pending_approval_for_goal(&self, goal_id: &str) -> Result<Option<PendingApproval>> {
        let sql = format!(
            "SELECT {COLS} FROM pending_approvals
             WHERE goal_id = ?1 AND status = 'pending'
             ORDER BY created_at_ms DESC LIMIT 1"
        );
        let row = self
            .read_conn()
            .query_row(&sql, params![goal_id], row_to_pending_approval)
            .optional()?;
        Ok(row.map(|r| r.to_wire()))
    }

    /// Find the most recent pending approval dispatched to `(im_channel_id, im_chat_id)`.
    /// If `reply_to_message_id` is supplied and matches an approval card, prefer that exact row.
    pub fn find_pending_approval_for_chat(
        &self,
        im_channel_id: &str,
        im_chat_id: &str,
        reply_to_message_id: Option<&str>,
    ) -> Result<Option<PendingApprovalRow>> {
        let conn = self.read_conn();
        if let Some(mid) = reply_to_message_id.filter(|s| !s.trim().is_empty()) {
            let sql = format!(
                "SELECT {COLS} FROM pending_approvals
                 WHERE im_channel_id = ?1 AND im_chat_id = ?2 AND im_message_id = ?3 AND status = 'pending'
                 LIMIT 1"
            );
            if let Some(row) = conn
                .query_row(
                    &sql,
                    params![im_channel_id, im_chat_id, mid],
                    row_to_pending_approval,
                )
                .optional()?
            {
                return Ok(Some(row));
            }
        }
        let sql = format!(
            "SELECT {COLS} FROM pending_approvals
             WHERE im_channel_id = ?1 AND im_chat_id = ?2 AND status = 'pending'
             ORDER BY created_at_ms DESC LIMIT 1"
        );
        Ok(conn
            .query_row(
                &sql,
                params![im_channel_id, im_chat_id],
                row_to_pending_approval,
            )
            .optional()?)
    }

    /// Atomically claim a `pending` approval row so only the first tap across Web / Telegram / Feishu wins.
    pub fn claim_pending_approval_decision(
        &self,
        request_id: &str,
        session_id: &str,
        next_status: &str,
        decision: &str,
        decided_scope: Option<&str>,
        decided_by: &str,
    ) -> Result<Option<PendingApprovalRow>> {
        let now = now_ms();
        let conn = self.lock_conn();
        let changed = conn.execute(
            "UPDATE pending_approvals
             SET status = ?1, decision = ?2, decided_scope = ?3, decided_by = ?4, decided_at_ms = ?5
             WHERE request_id = ?6 AND session_id = ?7 AND status = 'pending'",
            params![
                next_status,
                decision,
                decided_scope,
                decided_by,
                now,
                request_id,
                session_id,
            ],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        let sql = format!("SELECT {COLS} FROM pending_approvals WHERE request_id = ?1");
        Ok(conn
            .query_row(&sql, params![request_id], row_to_pending_approval)
            .optional()?)
    }

    /// Expire overdue pending approvals and return the expired rows so callers can update cards/goals.
    pub fn expire_overdue_pending_approvals(
        &self,
        now_ms_val: i64,
    ) -> Result<Vec<PendingApprovalRow>> {
        let conn = self.lock_conn();
        let sql = format!(
            "SELECT {COLS} FROM pending_approvals
             WHERE status = 'pending' AND expires_at_ms <= ?1"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows: Vec<PendingApprovalRow> = stmt
            .query_map(params![now_ms_val], row_to_pending_approval)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);
        if !rows.is_empty() {
            conn.execute(
                "UPDATE pending_approvals
                 SET status = 'expired', decision = 'deny', decided_by = 'timeout', decided_at_ms = ?1
                 WHERE status = 'pending' AND expires_at_ms <= ?1",
                params![now_ms_val],
            )?;
        }
        Ok(rows)
    }

    pub fn cancel_pending_approvals_for_goal(&self, goal_id: &str) -> Result<usize> {
        let now = now_ms();
        let n = self.lock_conn().execute(
            "UPDATE pending_approvals
             SET status = 'cancelled', decided_by = 'goal_cancelled', decided_at_ms = ?1
             WHERE goal_id = ?2 AND status = 'pending'",
            params![now, goal_id],
        )?;
        Ok(n)
    }
}

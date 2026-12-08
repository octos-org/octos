//! Durable, owner-scoped team audit log stored inside `team.sqlite` (N184).
//! Privilege mutations insert inside the same `IMMEDIATE` transaction; zero
//! tokens, invite secrets, prompt text, or file contents are ever recorded.
use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, Transaction, params, types::Value as SqlValue};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::team_auth::{TeamAuthError, TeamStore, map_sql, now_ms, ts_to_utc};
use crate::team_auth_ops::TeamActor;

pub const DEFAULT_AUDIT_RETENTION_DAYS: i64 = 90;
pub const MIN_AUDIT_RETENTION_DAYS: i64 = 7;
pub const MAX_AUDIT_RETENTION_DAYS: i64 = 3650;

pub fn configured_audit_retention_days() -> i64 {
    std::env::var("OCTOS_TEAM_AUDIT_RETENTION_DAYS")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .map(|d| d.clamp(MIN_AUDIT_RETENTION_DAYS, MAX_AUDIT_RETENTION_DAYS))
        .unwrap_or(DEFAULT_AUDIT_RETENTION_DAYS)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamAuditEntry {
    pub id: String,
    pub timestamp: DateTime<Utc>,
    pub actor_user_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actor_member_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    pub action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_id: Option<String>,
    pub outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason_kind: Option<String>,
    pub correlation_id: String,
}

#[derive(Debug, Clone, Copy)]
pub struct TeamAuditInput<'a> {
    pub actor_user_id: &'a str,
    pub actor_member_id: Option<&'a str>,
    pub workspace_id: Option<&'a str>,
    pub action: &'a str,
    pub target_id: Option<&'a str>,
    pub outcome: &'a str,
    pub reason_kind: Option<&'a str>,
}

impl<'a> TeamAuditInput<'a> {
    pub fn allowed(
        actor_user_id: &'a str,
        actor_member_id: Option<&'a str>,
        workspace_id: Option<&'a str>,
        action: &'a str,
        target_id: Option<&'a str>,
    ) -> Self {
        Self {
            actor_user_id,
            actor_member_id,
            workspace_id,
            action,
            target_id,
            outcome: "allowed",
            reason_kind: None,
        }
    }

    pub fn denied(
        actor_user_id: &'a str,
        actor_member_id: Option<&'a str>,
        workspace_id: Option<&'a str>,
        action: &'a str,
        target_id: Option<&'a str>,
        reason_kind: &'a str,
    ) -> Self {
        Self {
            actor_user_id,
            actor_member_id,
            workspace_id,
            action,
            target_id,
            outcome: "denied",
            reason_kind: Some(reason_kind),
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct TeamAuditQuery {
    pub actor: Option<String>,
    pub action: Option<String>,
    pub workspace_id: Option<String>,
    pub outcome: Option<String>,
    pub from_ms: Option<i64>,
    pub to_ms: Option<i64>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TeamAuditPage {
    pub entries: Vec<TeamAuditEntry>,
    pub total: usize,
    pub limit: usize,
    pub offset: usize,
    pub retention_days: i64,
}

pub fn table_exists(tx: &Transaction<'_>, name: &str) -> Result<bool, TeamAuthError> {
    Ok(tx
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
            params![name],
            |_| Ok(()),
        )
        .optional()
        .map_err(map_sql)?
        .is_some())
}

fn clamp_str(raw: &str, max_chars: usize) -> String {
    raw.trim().chars().take(max_chars).collect()
}

pub fn prune_expired_audit_tx(
    tx: &Transaction<'_>,
    tenant_id: &str,
    now: i64,
    retention_days: i64,
) -> Result<usize, TeamAuthError> {
    let cutoff = now.saturating_sub(retention_days.saturating_mul(86_400_000));
    tx.execute(
        "DELETE FROM team_audit_log WHERE tenant_id = ?1 AND ts_ms < ?2",
        params![tenant_id, cutoff],
    )
    .map_err(map_sql)
}

pub fn insert_audit_tx(
    tx: &Transaction<'_>,
    tenant_id: &str,
    now: i64,
    input: TeamAuditInput<'_>,
) -> Result<String, TeamAuthError> {
    let id = format!("aud_{}", Uuid::new_v4().simple());
    let corr = format!("cor_{}", Uuid::new_v4().simple());
    let actor = clamp_str(input.actor_user_id, 128);
    let action = clamp_str(input.action, 64);
    let outcome = if input.outcome == "denied" {
        "denied"
    } else {
        "allowed"
    };
    let target = input.target_id.map(|s| clamp_str(s, 256));
    let reason = input.reason_kind.map(|s| clamp_str(s, 64));
    tx.execute(
        "INSERT INTO team_audit_log
         (id, tenant_id, ts_ms, actor_user_id, actor_member_id, workspace_id, action, target_id, outcome, reason_kind, correlation_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![&id, tenant_id, now, &actor, input.actor_member_id, input.workspace_id, &action, target.as_deref(), outcome, reason.as_deref(), &corr],
    )
    .map_err(map_sql)?;
    Ok(id)
}

impl TeamStore {
    pub fn record_audit(&self, input: TeamAuditInput<'_>) -> Result<String, TeamAuthError> {
        let (now, tenant) = (now_ms(), self.tenant_id());
        self.tx(|tx| insert_audit_tx(tx, tenant, now, input))
    }

    pub fn record_denied_for_actor(
        &self,
        actor: TeamActor<'_>,
        workspace_id: Option<&str>,
        action: &str,
        target_id: Option<&str>,
        reason_kind: &str,
    ) -> Result<String, TeamAuthError> {
        let (now, tenant) = (now_ms(), self.tenant_id());
        self.tx(|tx| {
            let mid = Self::active_member(tx, tenant, actor.user_id, actor.created_ms)?
                .map(|(id, _, _)| id);
            insert_audit_tx(
                tx,
                tenant,
                now,
                TeamAuditInput::denied(
                    actor.user_id,
                    mid.as_deref(),
                    workspace_id,
                    action,
                    target_id,
                    reason_kind,
                ),
            )
        })
    }

    pub fn list_audit(
        &self,
        owner: TeamActor<'_>,
        query: &TeamAuditQuery,
    ) -> Result<TeamAuditPage, TeamAuthError> {
        let (now, tenant) = (now_ms(), self.tenant_id());
        let retention_days = configured_audit_retention_days();
        let limit = query.limit.unwrap_or(50).clamp(1, 200);
        let offset = query.offset.unwrap_or(0);
        self.tx(|tx| {
            let _ = Self::require_owner(tx, tenant, owner.user_id, owner.created_ms)?;
            prune_expired_audit_tx(tx, tenant, now, retention_days)?;

            let mut clauses = vec!["tenant_id = ?"];
            let mut bind: Vec<SqlValue> = vec![SqlValue::Text(tenant.to_owned())];
            if let Some(v) = query.actor.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                clauses.push("(actor_user_id = ? OR actor_member_id = ?)");
                bind.push(SqlValue::Text(v.to_owned()));
                bind.push(SqlValue::Text(v.to_owned()));
            }
            for (col, val) in [
                ("action = ?", query.action.as_deref()),
                ("workspace_id = ?", query.workspace_id.as_deref()),
                ("outcome = ?", query.outcome.as_deref()),
            ] {
                if let Some(v) = val.map(str::trim).filter(|s| !s.is_empty()) {
                    clauses.push(col);
                    bind.push(SqlValue::Text(v.to_owned()));
                }
            }
            if let Some(from) = query.from_ms {
                clauses.push("ts_ms >= ?");
                bind.push(SqlValue::Integer(from));
            }
            if let Some(to) = query.to_ms {
                clauses.push("ts_ms <= ?");
                bind.push(SqlValue::Integer(to));
            }
            let where_sql = clauses.join(" AND ");
            let total: i64 = tx
                .query_row(
                    &format!("SELECT COUNT(*) FROM team_audit_log WHERE {where_sql}"),
                    rusqlite::params_from_iter(bind.iter()),
                    |r| r.get(0),
                )
                .map_err(map_sql)?;
            bind.push(SqlValue::Integer(limit as i64));
            bind.push(SqlValue::Integer(offset as i64));
            let mut stmt = tx
                .prepare(&format!(
                    "SELECT id, ts_ms, actor_user_id, actor_member_id, workspace_id, action, target_id, outcome, reason_kind, correlation_id
                     FROM team_audit_log WHERE {where_sql} ORDER BY ts_ms DESC, rowid DESC LIMIT ? OFFSET ?"
                ))
                .map_err(map_sql)?;
            let entries = stmt
                .query_map(rusqlite::params_from_iter(bind.iter()), |r| {
                    Ok(TeamAuditEntry {
                        id: r.get(0)?,
                        timestamp: ts_to_utc(r.get(1)?),
                        actor_user_id: r.get(2)?,
                        actor_member_id: r.get(3)?,
                        workspace_id: r.get(4)?,
                        action: r.get(5)?,
                        target_id: r.get(6)?,
                        outcome: r.get(7)?,
                        reason_kind: r.get(8)?,
                        correlation_id: r.get(9)?,
                    })
                })
                .map_err(map_sql)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(map_sql)?;
            Ok(TeamAuditPage { entries, total: total.max(0) as usize, limit, offset, retention_days })
        })
    }
}

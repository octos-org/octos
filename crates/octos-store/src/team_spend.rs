//! Durable team-scoped spend schema, atomic multi-scope reservations, and
//! idempotent single settlement inside `team.sqlite` (N185).
use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::team_audit::{TeamAuditInput, insert_audit_tx, table_exists};
use crate::team_auth::{
    TeamAuthError, TeamStore, map_sql, now_ms, ts_to_utc, tx_exec, tx_query_opt,
};

pub const MAX_TEAM_SPEND_MICROUSD: u64 = (1_u64 << 53) - 1;

pub const TEAM_SPEND_SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS team_spend_policies (tenant_id TEXT NOT NULL, target_key TEXT NOT NULL, daily_microusd INTEGER, per_session_microusd INTEGER, lifetime_microusd INTEGER, revision INTEGER NOT NULL DEFAULT 1, updated_ms INTEGER NOT NULL, PRIMARY KEY (tenant_id, target_key));
CREATE TABLE IF NOT EXISTS team_spend_balances (scope_key TEXT PRIMARY KEY, charged_microusd INTEGER NOT NULL DEFAULT 0, reserved_microusd INTEGER NOT NULL DEFAULT 0, unknown_count INTEGER NOT NULL DEFAULT 0, updated_ms INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS team_spend_attempts (attempt_id TEXT PRIMARY KEY, tenant_id TEXT NOT NULL, charged_member_id TEXT NOT NULL, charged_user_id TEXT NOT NULL, workspace_id TEXT NOT NULL, session_id TEXT NOT NULL, job_id TEXT, origin_kind TEXT NOT NULL, utc_date TEXT NOT NULL, maximum_microusd INTEGER NOT NULL, charged_microusd INTEGER, state TEXT NOT NULL, provider TEXT, model TEXT, created_ms INTEGER NOT NULL, settled_ms INTEGER);
CREATE INDEX IF NOT EXISTS team_spend_attempts_member_state ON team_spend_attempts(tenant_id, charged_member_id, state);
CREATE TABLE IF NOT EXISTS team_spend_overrides (id TEXT PRIMARY KEY, tenant_id TEXT NOT NULL, attempt_id TEXT NOT NULL UNIQUE, charged_member_id TEXT NOT NULL, charged_user_id TEXT NOT NULL, workspace_id TEXT NOT NULL, session_id TEXT NOT NULL, job_id TEXT, origin_kind TEXT NOT NULL, reason_kind TEXT NOT NULL, model TEXT NOT NULL, route TEXT NOT NULL, estimated_max_microusd INTEGER, affected_json TEXT NOT NULL, policy_revision INTEGER NOT NULL, status TEXT NOT NULL, approved_max_microusd INTEGER, decided_by_member_id TEXT, created_ms INTEGER NOT NULL, decided_ms INTEGER);
CREATE INDEX IF NOT EXISTS team_spend_overrides_tenant_status ON team_spend_overrides(tenant_id, status, created_ms DESC);
CREATE TABLE IF NOT EXISTS team_usage_records (id TEXT PRIMARY KEY, tenant_id TEXT NOT NULL, workspace_id TEXT NOT NULL, session_id TEXT NOT NULL, run_id TEXT NOT NULL, attempt_id TEXT UNIQUE, charged_member_id TEXT, charged_user_id TEXT, job_id TEXT, origin_kind TEXT NOT NULL, provider TEXT, model TEXT, input_tokens INTEGER NOT NULL DEFAULT 0, output_tokens INTEGER NOT NULL DEFAULT 0, cost_microusd INTEGER, utc_date TEXT NOT NULL, ts_ms INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS team_usage_tenant_date ON team_usage_records(tenant_id, utc_date);
CREATE INDEX IF NOT EXISTS team_usage_tenant_member ON team_usage_records(tenant_id, charged_member_id, utc_date);
";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamBlockedLimit {
    pub scope: String,
    pub limit_microusd: u64,
    pub charged_microusd: u64,
    pub reserved_microusd: u64,
    pub remaining_microusd: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extra_microusd: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamSpendOverride {
    pub override_id: String,
    pub attempt_id: String,
    pub charged_member_id: String,
    pub charged_user_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub charged_email: Option<String>,
    pub workspace_id: String,
    pub session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    pub origin_kind: String,
    pub reason_kind: String,
    pub model: String,
    pub route: String,
    pub estimated_max_microusd: Option<u64>,
    pub affected_limits: Vec<TeamBlockedLimit>,
    pub policy_revision: i64,
    pub status: String,
    pub approved_max_microusd: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decided_by_member_id: Option<String>,
    pub created_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decided_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone)]
pub struct TeamAttemptRequest<'a> {
    pub attempt_id: &'a str,
    pub charged_member_id: &'a str,
    pub charged_user_id: &'a str,
    pub workspace_id: &'a str,
    pub session_id: &'a str,
    pub job_id: Option<&'a str>,
    pub origin_kind: &'a str,
    pub provider: Option<&'a str>,
    pub model: &'a str,
    pub route: &'a str,
    pub maximum_microusd: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TeamSpendAdmission {
    Reserved { utc_date: String },
    UnboundedAllowed,
    AlreadyRecorded,
    Pending(Box<TeamSpendOverride>),
    Denied,
}

#[derive(Debug, Clone)]
pub struct TeamAttemptSettlement<'a> {
    pub attempt_id: &'a str,
    pub run_id: &'a str,
    pub actual_microusd: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub record_usage: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TeamSettlementOutcome {
    Settled,
    AlreadySettled,
}

#[derive(Debug, Clone)]
pub struct TeamUsageInput<'a> {
    pub workspace_id: &'a str,
    pub session_id: &'a str,
    pub run_id: &'a str,
    pub attempt_id: Option<&'a str>,
    pub charged_member_id: Option<&'a str>,
    pub charged_user_id: Option<&'a str>,
    pub job_id: Option<&'a str>,
    pub origin_kind: &'a str,
    pub provider: Option<&'a str>,
    pub model: Option<&'a str>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_microusd: Option<u64>,
}

#[derive(Default)]
pub(crate) struct RawPolicy {
    pub daily: Option<u64>,
    pub per_session: Option<u64>,
    pub lifetime: Option<u64>,
    pub revision: i64,
    pub updated_ms: Option<i64>,
}

pub(crate) const OVERRIDE_SELECT: &str = "SELECT o.id, o.attempt_id, o.charged_member_id, o.charged_user_id, o.workspace_id, o.session_id, o.job_id, o.origin_kind, o.reason_kind, o.model, o.route, o.estimated_max_microusd, o.affected_json, o.policy_revision, o.status, o.approved_max_microusd, o.decided_by_member_id, o.created_ms, o.decided_ms, m.email FROM team_spend_overrides o LEFT JOIN team_members m ON m.id = o.charged_member_id";

pub(crate) fn opt_u64(v: Option<i64>) -> Result<Option<u64>, TeamAuthError> {
    v.map(|n| u64::try_from(n).map_err(|_| TeamAuthError::Internal("negative spend".into())))
        .transpose()
}

pub(crate) fn to_i64(v: u64) -> Result<i64, TeamAuthError> {
    if v > MAX_TEAM_SPEND_MICROUSD {
        return Err(TeamAuthError::InvalidInput("spend exceeds range".into()));
    }
    i64::try_from(v).map_err(|_| TeamAuthError::InvalidInput("spend out of range".into()))
}

pub(crate) fn scope_key(kind: &str, tenant: &str, a: &str, b: Option<&str>) -> String {
    b.map_or_else(
        || format!("{kind}:{tenant}:{a}"),
        |s| format!("{kind}:{tenant}:{a}:{s}"),
    )
}

pub(crate) fn load_policy(
    tx: &Transaction<'_>,
    tenant: &str,
    key: &str,
) -> Result<RawPolicy, TeamAuthError> {
    match tx_query_opt(
        tx,
        "SELECT daily_microusd, per_session_microusd, lifetime_microusd, revision, updated_ms FROM team_spend_policies WHERE tenant_id = ?1 AND target_key = ?2",
        params![tenant, key],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    )? {
        Some((d, s, l, rev, updated_ms)) => Ok(RawPolicy {
            daily: opt_u64(d)?,
            per_session: opt_u64(s)?,
            lifetime: opt_u64(l)?,
            revision: rev,
            updated_ms: Some(updated_ms),
        }),
        None => Ok(RawPolicy::default()),
    }
}

pub(crate) fn load_balance(
    tx: &Transaction<'_>,
    key: &str,
) -> Result<(u64, u64, u64), TeamAuthError> {
    let row = tx_query_opt(
        tx,
        "SELECT charged_microusd, reserved_microusd, unknown_count FROM team_spend_balances WHERE scope_key = ?1",
        params![key],
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
            ))
        },
    )?;
    Ok(row.map_or((0, 0, 0), |(c, r, u)| {
        (c.max(0) as u64, r.max(0) as u64, u.max(0) as u64)
    }))
}

fn save_balance(
    tx: &Transaction<'_>,
    key: &str,
    charged: u64,
    reserved: u64,
    unknown: u64,
    now: i64,
) -> Result<(), TeamAuthError> {
    tx_exec(
        tx,
        "INSERT INTO team_spend_balances (scope_key, charged_microusd, reserved_microusd, unknown_count, updated_ms)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(scope_key) DO UPDATE SET charged_microusd = excluded.charged_microusd, reserved_microusd = excluded.reserved_microusd, unknown_count = excluded.unknown_count, updated_ms = excluded.updated_ms",
        params![key, to_i64(charged)?, to_i64(reserved)?, i64::try_from(unknown).unwrap_or(i64::MAX), now],
    )?;
    Ok(())
}

fn attempt_scopes(
    tenant: &str,
    member: &str,
    session: &str,
    job: Option<&str>,
    day: &str,
) -> Vec<(&'static str, String)> {
    let mut s = vec![
        ("team_day", scope_key("team_day", tenant, day, None)),
        (
            "member_day",
            scope_key("member_day", tenant, member, Some(day)),
        ),
        (
            "member_session",
            scope_key("member_session", tenant, member, Some(session)),
        ),
    ];
    if let Some(j) = job {
        s.push((
            "member_job",
            scope_key("member_job", tenant, member, Some(j)),
        ));
    }
    s
}

pub(crate) fn read_override_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<TeamSpendOverride> {
    let affected_raw: String = r.get(12)?;
    Ok(TeamSpendOverride {
        override_id: r.get(0)?,
        attempt_id: r.get(1)?,
        charged_member_id: r.get(2)?,
        charged_user_id: r.get(3)?,
        charged_email: r.get(19)?,
        workspace_id: r.get(4)?,
        session_id: r.get(5)?,
        job_id: r.get(6)?,
        origin_kind: r.get(7)?,
        reason_kind: r.get(8)?,
        model: r.get(9)?,
        route: r.get(10)?,
        estimated_max_microusd: r
            .get::<_, Option<i64>>(11)?
            .and_then(|v| u64::try_from(v).ok()),
        affected_limits: serde_json::from_str(&affected_raw).unwrap_or_default(),
        policy_revision: r.get(13)?,
        status: r.get(14)?,
        approved_max_microusd: r
            .get::<_, Option<i64>>(15)?
            .and_then(|v| u64::try_from(v).ok()),
        decided_by_member_id: r.get(16)?,
        created_at: ts_to_utc(r.get(17)?),
        decided_at: r.get::<_, Option<i64>>(18)?.map(ts_to_utc),
    })
}

pub(crate) fn load_override_by_id(
    tx: &Transaction<'_>,
    id: &str,
) -> Result<TeamSpendOverride, TeamAuthError> {
    tx.query_row(
        &format!("{OVERRIDE_SELECT} WHERE o.id = ?1"),
        params![id],
        read_override_row,
    )
    .map_err(map_sql)
}

fn insert_override_tx(
    tx: &Transaction<'_>,
    tenant: &str,
    now: i64,
    req: &TeamAttemptRequest<'_>,
    reason_kind: &str,
    affected: &[TeamBlockedLimit],
    policy_revision: i64,
) -> Result<TeamSpendOverride, TeamAuthError> {
    let id = format!("ovr_{}", Uuid::new_v4().simple());
    let affected_json =
        serde_json::to_string(affected).map_err(|e| TeamAuthError::Internal(e.to_string()))?;
    let est = req.maximum_microusd.map(to_i64).transpose()?;
    tx.execute(
        "INSERT INTO team_spend_overrides
         (id, tenant_id, attempt_id, charged_member_id, charged_user_id, workspace_id, session_id, job_id,
          origin_kind, reason_kind, model, route, estimated_max_microusd, affected_json, policy_revision,
          status, approved_max_microusd, decided_by_member_id, created_ms, decided_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, 'pending', NULL, NULL, ?16, NULL)",
        params![
            &id, tenant, req.attempt_id, req.charged_member_id, req.charged_user_id, req.workspace_id,
            req.session_id, req.job_id, req.origin_kind, reason_kind, req.model, req.route, est,
            &affected_json, policy_revision, now,
        ],
    )
    .map_err(map_sql)?;
    insert_audit_tx(
        tx,
        tenant,
        now,
        TeamAuditInput::allowed(
            req.charged_user_id,
            Some(req.charged_member_id),
            Some(req.workspace_id),
            "spend.override.request",
            Some(&id),
        ),
    )?;
    load_override_by_id(tx, &id)
}

pub fn cancel_member_pending_overrides_tx(
    tx: &Transaction<'_>,
    membership_id: &str,
    workspace_id: Option<&str>,
    now: i64,
) -> Result<usize, TeamAuthError> {
    if !table_exists(tx, "team_spend_overrides")? {
        return Ok(0);
    }
    tx.execute(
        "UPDATE team_spend_overrides SET status = 'cancelled', decided_ms = ?1
         WHERE charged_member_id = ?2 AND (?3 IS NULL OR workspace_id = ?3) AND status IN ('pending', 'approved')",
        params![now, membership_id, workspace_id],
    )
    .map_err(map_sql)
}

fn collect_limits(
    scopes: &[(&'static str, String, u64, u64, u64, Option<u64>)],
    maximum: Option<u64>,
) -> Vec<TeamBlockedLimit> {
    scopes
        .iter()
        .filter_map(|(n, _, c, r, _, lim)| {
            let limit = (*lim)?;
            let rem = limit.saturating_sub(*c).saturating_sub(*r);
            let extra = match maximum {
                Some(m) if m <= rem => return None,
                Some(m) => Some(m - rem),
                None => None,
            };
            Some(TeamBlockedLimit {
                scope: (*n).to_owned(),
                limit_microusd: limit,
                charged_microusd: *c,
                reserved_microusd: *r,
                remaining_microusd: rem,
                extra_microusd: extra,
            })
        })
        .collect()
}

pub(crate) fn insert_usage_tx(
    tx: &Transaction<'_>,
    tenant: &str,
    utc_date: &str,
    now: i64,
    r: &TeamUsageInput<'_>,
) -> Result<String, TeamAuthError> {
    let (cost, id) = (
        r.cost_microusd.map(to_i64).transpose()?,
        format!("usg_{}", Uuid::new_v4().simple()),
    );
    tx.execute(
        "INSERT INTO team_usage_records (id, tenant_id, workspace_id, session_id, run_id, attempt_id, charged_member_id, charged_user_id, job_id, origin_kind, provider, model, input_tokens, output_tokens, cost_microusd, utc_date, ts_ms) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17) ON CONFLICT(attempt_id) DO NOTHING",
        params![&id, tenant, r.workspace_id, r.session_id, r.run_id, r.attempt_id, r.charged_member_id, r.charged_user_id, r.job_id, r.origin_kind, r.provider, r.model, i64::try_from(r.input_tokens).unwrap_or(i64::MAX), i64::try_from(r.output_tokens).unwrap_or(i64::MAX), cost, utc_date, now],
    )
    .map_err(map_sql)?;
    Ok(id)
}

impl TeamStore {
    pub fn cancel_attempt_override(&self, attempt_id: &str) -> Result<bool, TeamAuthError> {
        let (now, tenant) = (now_ms(), self.tenant_id());
        self.tx(|tx| {
            let n = tx
                .execute(
                    "UPDATE team_spend_overrides SET status = 'cancelled', decided_ms = ?1
                     WHERE tenant_id = ?2 AND attempt_id = ?3 AND status = 'pending'",
                    params![now, tenant, attempt_id],
                )
                .map_err(map_sql)?;
            Ok(n > 0)
        })
    }

    pub fn admit_team_attempt(
        &self,
        req: &TeamAttemptRequest<'_>,
    ) -> Result<TeamSpendAdmission, TeamAuthError> {
        let (now, tenant) = (now_ms(), self.tenant_id());
        if let Some(max) = req.maximum_microusd {
            let _ = to_i64(max)?;
        }
        self.tx(|tx| {
            let is_owner: bool = tx
                .query_row("SELECT is_owner FROM team_members WHERE id = ?1 AND tenant_id = ?2 AND status = 'active'", params![req.charged_member_id, tenant], |r| Ok(r.get::<_, i64>(0)? != 0))
                .optional()
                .map_err(map_sql)?
                .ok_or(TeamAuthError::Revoked)?;
            if !is_owner {
                let seat: Option<String> = tx
                    .query_row("SELECT seat FROM team_grants WHERE membership_id = ?1 AND workspace_id = ?2", params![req.charged_member_id, req.workspace_id], |r| r.get(0))
                    .optional()
                    .map_err(map_sql)?;
                if seat.as_deref() != Some("editor") {
                    return Err(TeamAuthError::Revoked);
                }
            }
            if tx.query_row("SELECT 1 FROM team_spend_attempts WHERE attempt_id = ?1", params![req.attempt_id], |_| Ok(())).optional().map_err(map_sql)?.is_some() {
                return Ok(TeamSpendAdmission::AlreadyRecorded);
            }
            let utc_date = Utc::now().date_naive().to_string();
            let team_pol = load_policy(tx, tenant, "team")?;
            let mem_pol = load_policy(tx, tenant, &format!("member:{}", req.charged_member_id))?;
            let job_pol = req.job_id.map(|j| load_policy(tx, tenant, &format!("job:{j}"))).transpose()?.unwrap_or_default();
            let policy_revision = team_pol.revision + mem_pol.revision + job_pol.revision;
            let mut scope_states = Vec::new();
            for (name, key) in attempt_scopes(tenant, req.charged_member_id, req.session_id, req.job_id, &utc_date) {
                let (c, r, u) = load_balance(tx, &key)?;
                let lim = match name {
                    "team_day" => team_pol.daily,
                    "member_day" => mem_pol.daily,
                    "member_session" => mem_pol.per_session,
                    "member_job" => job_pol.lifetime,
                    _ => None,
                };
                scope_states.push((name, key, c, r, u, lim));
            }
            let existing: Option<TeamSpendOverride> = tx
                .query_row(
                    &format!("{OVERRIDE_SELECT} WHERE o.tenant_id = ?1 AND o.attempt_id = ?2"),
                    params![tenant, req.attempt_id],
                    read_override_row,
                )
                .optional()
                .map_err(map_sql)?;
            if existing.as_ref().is_some_and(|o| matches!(o.status.as_str(), "denied" | "cancelled")) {
                return Ok(TeamSpendAdmission::Denied);
            }
            let Some(maximum) = req.maximum_microusd else {
                if !scope_states.iter().any(|(_, _, _, _, _, l)| l.is_some()) {
                    for (_, key, c, r, u, _) in &scope_states {
                        save_balance(tx, key, *c, *r, u.saturating_add(1), now)?;
                    }
                    return Ok(TeamSpendAdmission::UnboundedAllowed);
                }
                if let Some(ovr) = existing && ovr.status == "pending" {
                    return Ok(TeamSpendAdmission::Pending(Box::new(ovr)));
                }
                let affected = collect_limits(&scope_states, None);
                return Ok(TeamSpendAdmission::Pending(Box::new(insert_override_tx(
                    tx,
                    tenant,
                    now,
                    req,
                    "unknown_price",
                    &affected,
                    policy_revision,
                )?)));
            };
            let blocked = collect_limits(&scope_states, Some(maximum));
            let mut approved_id = None;
            if !blocked.is_empty() {
                if let Some(ovr) = existing {
                    if ovr.status == "pending" && ovr.policy_revision == policy_revision {
                        return Ok(TeamSpendAdmission::Pending(Box::new(ovr)));
                    }
                    let usable = ovr.status == "approved"
                        && ovr.policy_revision == policy_revision
                        && ovr.approved_max_microusd.is_some_and(|cap| cap >= maximum)
                        && ovr.decided_by_member_id.as_deref().is_some_and(|oid| Self::is_active_owner_id(tx, oid).unwrap_or(false));
                    if usable {
                        approved_id = Some(ovr.override_id);
                    } else {
                        tx.execute("UPDATE team_spend_overrides SET status = 'cancelled', decided_ms = ?1 WHERE id = ?2", params![now, &ovr.override_id]).map_err(map_sql)?;
                    }
                }
                if approved_id.is_none() {
                    return Ok(TeamSpendAdmission::Pending(Box::new(insert_override_tx(tx, tenant, now, req, "limit_exceeded", &blocked, policy_revision)?)));
                }
            }
            if let Some(ovr_id) = approved_id {
                tx.execute("UPDATE team_spend_overrides SET status = 'consumed' WHERE id = ?1 AND status = 'approved'", params![&ovr_id]).map_err(map_sql)?;
            }
            for (_, key, c, r, u, _) in &scope_states {
                let next_r = r.checked_add(maximum).ok_or_else(|| TeamAuthError::Internal("spend balance overflow".into()))?;
                save_balance(tx, key, *c, next_r, *u, now)?;
            }
            tx.execute(
                "INSERT INTO team_spend_attempts (attempt_id, tenant_id, charged_member_id, charged_user_id, workspace_id,
                  session_id, job_id, origin_kind, utc_date, maximum_microusd, charged_microusd, state, provider, model, created_ms, settled_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, NULL, 'reserved', ?11, ?12, ?13, NULL)",
                params![req.attempt_id, tenant, req.charged_member_id, req.charged_user_id, req.workspace_id, req.session_id, req.job_id, req.origin_kind, &utc_date, to_i64(maximum)?, req.provider, req.model, now],
            )
            .map_err(map_sql)?;
            Ok(TeamSpendAdmission::Reserved { utc_date })
        })
    }

    pub fn settle_team_attempt(
        &self,
        req: &TeamAttemptSettlement<'_>,
    ) -> Result<TeamSettlementOutcome, TeamAuthError> {
        let (now, tenant, actual_i64) = (now_ms(), self.tenant_id(), to_i64(req.actual_microusd)?);
        let outcome = self.tx(|tx| {
            let (member_id, user_id, workspace_id, session_id, job_id, origin_kind, utc_date, max_i64, prev_charged, state, provider, model): (
                String, String, String, String, Option<String>, String, String, i64, Option<i64>, String, Option<String>, Option<String>,
            ) = tx
                .query_row(
                    "SELECT charged_member_id, charged_user_id, workspace_id, session_id, job_id,
                            origin_kind, utc_date, maximum_microusd, charged_microusd, state, provider, model
                     FROM team_spend_attempts WHERE attempt_id = ?1 AND tenant_id = ?2",
                    params![req.attempt_id, tenant],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?, r.get(10)?, r.get(11)?)),
                )
                .optional()
                .map_err(map_sql)?
                .ok_or_else(|| TeamAuthError::NotFound("unknown spend attempt".into()))?;
            if state == "settled" {
                return if prev_charged == Some(actual_i64) {
                    Ok(Some(TeamSettlementOutcome::AlreadySettled))
                } else {
                    Err(TeamAuthError::Conflict("conflicting settlement amount for attempt".into()))
                };
            }
            let max_u64 = u64::try_from(max_i64).unwrap_or(0);
            if req.actual_microusd > max_u64 {
                insert_audit_tx(
                    tx,
                    tenant,
                    now,
                    TeamAuditInput::denied(
                        &user_id,
                        Some(&member_id),
                        Some(&workspace_id),
                        "spend.settlement.bound_exceeded",
                        Some(req.attempt_id),
                        "team_spend_actual_exceeds_bound",
                    ),
                )?;
                return Ok(None);
            }
            for (_, key) in attempt_scopes(tenant, &member_id, &session_id, job_id.as_deref(), &utc_date) {
                let (c, r, u) = load_balance(tx, &key)?;
                let next_r = r.checked_sub(max_u64).ok_or_else(|| TeamAuthError::Internal("reserved underflow".into()))?;
                let next_c = c.checked_add(req.actual_microusd).ok_or_else(|| TeamAuthError::Internal("charged overflow".into()))?;
                save_balance(tx, &key, next_c, next_r, u, now)?;
            }
            tx.execute("UPDATE team_spend_attempts SET state = 'settled', charged_microusd = ?1, settled_ms = ?2 WHERE attempt_id = ?3", params![actual_i64, now, req.attempt_id]).map_err(map_sql)?;
            if req.record_usage {
                let rec = TeamUsageInput {
                    workspace_id: &workspace_id, session_id: &session_id, run_id: req.run_id,
                    attempt_id: Some(req.attempt_id), charged_member_id: Some(&member_id),
                    charged_user_id: Some(&user_id), job_id: job_id.as_deref(),
                    origin_kind: &origin_kind, provider: provider.as_deref(),
                    model: model.as_deref(), input_tokens: req.input_tokens,
                    output_tokens: req.output_tokens, cost_microusd: Some(req.actual_microusd),
                };
                insert_usage_tx(tx, tenant, &utc_date, now, &rec)?;
            }
            Ok(Some(TeamSettlementOutcome::Settled))
        })?;
        outcome.ok_or_else(|| {
            TeamAuthError::InvalidInput(
                "team_spend_actual_exceeds_bound: actual settlement exceeds reserved bound".into(),
            )
        })
    }
}

//! Owner/member spend policy management, bounded override decisions, and
//! per-member usage rollups stored in `team.sqlite` (N185).
use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

use crate::team_audit::{TeamAuditInput, insert_audit_tx};
use crate::team_auth::{TeamAuthError, TeamStore, map_sql, now_ms, ts_to_utc};
use crate::team_auth_ops::TeamActor;
use crate::team_spend::{
    OVERRIDE_SELECT, TeamSpendOverride, TeamUsageInput, insert_usage_tx, load_balance,
    load_override_by_id, load_policy, opt_u64, read_override_row, scope_key, to_i64,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TeamSpendTarget {
    Team,
    Member { membership_id: String },
    Job { job_id: String },
}

impl TeamSpendTarget {
    pub fn key(&self) -> String {
        match self {
            Self::Team => "team".to_owned(),
            Self::Member { membership_id } => format!("member:{membership_id}"),
            Self::Job { job_id } => format!("job:{job_id}"),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamSpendLimitPatch {
    pub daily_microusd: Option<u64>,
    pub per_session_microusd: Option<u64>,
    pub lifetime_microusd: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamSpendBalance {
    pub scope: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub utc_date: Option<String>,
    pub charged_microusd: u64,
    pub reserved_microusd: u64,
    pub unknown_count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamSpendPolicy {
    pub target: TeamSpendTarget,
    pub revision: i64,
    pub daily_microusd: Option<u64>,
    pub per_session_microusd: Option<u64>,
    pub lifetime_microusd: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub member_user_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub member_email: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub daily_balance: Option<TeamSpendBalance>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamSpendLimitsView {
    pub utc_date: String,
    pub is_owner: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub team: Option<TeamSpendPolicy>,
    pub members: Vec<TeamSpendPolicy>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub jobs: Vec<TeamSpendPolicy>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamUsageTotals {
    pub known_microusd: u64,
    pub unknown_runs: u64,
    pub total_runs: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamMemberUsage {
    pub membership_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    pub totals: TeamUsageTotals,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamUsageSummary {
    pub is_owner: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub team_total: Option<TeamUsageTotals>,
    pub members: Vec<TeamMemberUsage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unattributed: Option<TeamUsageTotals>,
}

fn member_policy_view(
    tx: &Transaction<'_>,
    tenant: &str,
    mid: String,
    uid: String,
    email: Option<String>,
    today: &str,
) -> Result<TeamSpendPolicy, TeamAuthError> {
    let p = load_policy(tx, tenant, &format!("member:{mid}"))?;
    let updated_ms: Option<i64> = tx
        .query_row(
            "SELECT updated_ms FROM team_spend_policies WHERE tenant_id = ?1 AND target_key = ?2",
            params![tenant, format!("member:{mid}")],
            |r| r.get(0),
        )
        .optional()
        .map_err(map_sql)?;
    let (c, r, u) = load_balance(tx, &scope_key("member_day", tenant, &mid, Some(today)))?;
    Ok(TeamSpendPolicy {
        target: TeamSpendTarget::Member { membership_id: mid },
        revision: p.revision,
        daily_microusd: p.daily,
        per_session_microusd: p.per_session,
        lifetime_microusd: None,
        updated_at: updated_ms.map(ts_to_utc),
        member_user_id: Some(uid),
        member_email: email,
        daily_balance: Some(TeamSpendBalance {
            scope: "member_day".into(),
            utc_date: Some(today.to_owned()),
            charged_microusd: c,
            reserved_microusd: r,
            unknown_count: u,
        }),
    })
}

impl TeamStore {
    pub fn record_team_usage(&self, rec: &TeamUsageInput<'_>) -> Result<String, TeamAuthError> {
        let (now, tenant, utc_date) = (
            now_ms(),
            self.tenant_id(),
            Utc::now().date_naive().to_string(),
        );
        self.tx(|tx| insert_usage_tx(tx, tenant, &utc_date, now, rec))
    }

    pub fn get_spend_limits(
        &self,
        caller: TeamActor<'_>,
        target: Option<&TeamSpendTarget>,
    ) -> Result<TeamSpendLimitsView, TeamAuthError> {
        let tenant = self.tenant_id();
        let today = Utc::now().date_naive().to_string();
        self.tx(|tx| {
            let Some((caller_id, is_owner, _)) =
                Self::active_member(tx, tenant, caller.user_id, caller.created_ms)?
            else {
                return Err(TeamAuthError::NotOwner);
            };
            if !is_owner {
                if target.is_some_and(|t| {
                    *t != TeamSpendTarget::Member {
                        membership_id: caller_id.clone(),
                    }
                }) {
                    return Err(TeamAuthError::NotOwner);
                }
                let email = tx
                    .query_row(
                        "SELECT email FROM team_members WHERE id = ?1",
                        params![&caller_id],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(map_sql)?;
                return Ok(TeamSpendLimitsView {
                    utc_date: today.clone(),
                    is_owner: false,
                    team: None,
                    members: vec![member_policy_view(
                        tx,
                        tenant,
                        caller_id,
                        caller.user_id.to_owned(),
                        email,
                        &today,
                    )?],
                    jobs: Vec::new(),
                });
            }
            let tp = load_policy(tx, tenant, "team")?;
            let (tc, tr, tu) = load_balance(tx, &scope_key("team_day", tenant, &today, None))?;
            let team = Some(TeamSpendPolicy {
                target: TeamSpendTarget::Team,
                revision: tp.revision,
                daily_microusd: tp.daily,
                per_session_microusd: None,
                lifetime_microusd: None,
                updated_at: None,
                member_user_id: None,
                member_email: None,
                daily_balance: Some(TeamSpendBalance {
                    scope: "team_day".into(),
                    utc_date: Some(today.clone()),
                    charged_microusd: tc,
                    reserved_microusd: tr,
                    unknown_count: tu,
                }),
            });
            let mut stmt = tx
                .prepare("SELECT id, user_id, email FROM team_members WHERE tenant_id = ?1 AND status = 'active' ORDER BY is_owner DESC, created_ms ASC")
                .map_err(map_sql)?;
            let mrows: Vec<(String, String, String)> = stmt
                .query_map(params![tenant], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .map_err(map_sql)?
                .collect::<std::result::Result<_, _>>()
                .map_err(map_sql)?;
            drop(stmt);
            let mut members = Vec::with_capacity(mrows.len());
            for (mid, uid, email) in mrows {
                members.push(member_policy_view(tx, tenant, mid, uid, Some(email), &today)?);
            }
            let mut jstmt = tx
                .prepare("SELECT target_key, lifetime_microusd, revision, updated_ms FROM team_spend_policies WHERE tenant_id = ?1 AND target_key LIKE 'job:%' ORDER BY target_key ASC")
                .map_err(map_sql)?;
            let jobs = jstmt
                .query_map(params![tenant], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<i64>>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                    ))
                })
                .map_err(map_sql)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(map_sql)?
                .into_iter()
                .filter_map(|(k, l, rev, upd)| {
                    Some(TeamSpendPolicy {
                        target: TeamSpendTarget::Job {
                            job_id: k.strip_prefix("job:")?.to_owned(),
                        },
                        revision: rev,
                        daily_microusd: None,
                        per_session_microusd: None,
                        lifetime_microusd: l.and_then(|v| u64::try_from(v).ok()),
                        updated_at: Some(ts_to_utc(upd)),
                        member_user_id: None,
                        member_email: None,
                        daily_balance: None,
                    })
                })
                .collect();
            Ok(TeamSpendLimitsView {
                utc_date: today,
                is_owner: true,
                team,
                members,
                jobs,
            })
        })
    }

    pub fn set_spend_limits(
        &self,
        owner: TeamActor<'_>,
        target: &TeamSpendTarget,
        expected_revision: i64,
        patch: &TeamSpendLimitPatch,
    ) -> Result<TeamSpendPolicy, TeamAuthError> {
        let (now, tenant) = (now_ms(), self.tenant_id());
        let (daily, per_session, lifetime) = (
            patch.daily_microusd.map(to_i64).transpose()?,
            patch.per_session_microusd.map(to_i64).transpose()?,
            patch.lifetime_microusd.map(to_i64).transpose()?,
        );
        let target_key = target.key();
        self.tx(|tx| {
            let owner_id = Self::require_owner(tx, tenant, owner.user_id, owner.created_ms)?;
            let (mut member_user_id, mut member_email) = (None, None);
            if let TeamSpendTarget::Member { membership_id } = target {
                let (uid, email): (String, String) = tx
                    .query_row(
                        "SELECT user_id, email FROM team_members WHERE id = ?1 AND tenant_id = ?2 AND status = 'active'",
                        params![membership_id, tenant],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(map_sql)?
                    .ok_or_else(|| TeamAuthError::NotFound("active member not found".into()))?;
                member_user_id = Some(uid);
                member_email = Some(email);
            }
            let current = load_policy(tx, tenant, &target_key)?;
            if current.revision != expected_revision {
                return Err(TeamAuthError::Conflict(format!(
                    "spend policy revision mismatch (current revision {}); reload and retry",
                    current.revision
                )));
            }
            let (d, s, l) = match target {
                TeamSpendTarget::Team => (daily, None, None),
                TeamSpendTarget::Member { .. } => (daily, per_session, None),
                TeamSpendTarget::Job { .. } => (None, None, lifetime),
            };
            let next_rev = current.revision + 1;
            tx.execute(
                "INSERT INTO team_spend_policies (tenant_id, target_key, daily_microusd, per_session_microusd, lifetime_microusd, revision, updated_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(tenant_id, target_key) DO UPDATE SET daily_microusd = excluded.daily_microusd, per_session_microusd = excluded.per_session_microusd, lifetime_microusd = excluded.lifetime_microusd, revision = excluded.revision, updated_ms = excluded.updated_ms",
                params![tenant, &target_key, d, s, l, next_rev, now],
            )
            .map_err(map_sql)?;
            insert_audit_tx(
                tx,
                tenant,
                now,
                TeamAuditInput::allowed(
                    owner.user_id,
                    Some(&owner_id),
                    None,
                    "spend.limits.set",
                    Some(&target_key),
                ),
            )?;
            Ok(TeamSpendPolicy {
                target: target.clone(),
                revision: next_rev,
                daily_microusd: opt_u64(d)?,
                per_session_microusd: opt_u64(s)?,
                lifetime_microusd: opt_u64(l)?,
                updated_at: Some(ts_to_utc(now)),
                member_user_id,
                member_email,
                daily_balance: None,
            })
        })
    }

    pub fn list_spend_overrides(
        &self,
        caller: TeamActor<'_>,
        status: Option<&str>,
    ) -> Result<Vec<TeamSpendOverride>, TeamAuthError> {
        let tenant = self.tenant_id();
        self.tx(|tx| {
            let Some((caller_id, is_owner, _)) =
                Self::active_member(tx, tenant, caller.user_id, caller.created_ms)?
            else {
                return Err(TeamAuthError::NotOwner);
            };
            let mut stmt = tx
                .prepare(&format!(
                    "{OVERRIDE_SELECT} WHERE o.tenant_id = ?1 AND (?2 = 1 OR o.charged_member_id = ?3) AND (?4 IS NULL OR o.status = ?4) ORDER BY o.created_ms DESC LIMIT 100"
                ))
                .map_err(map_sql)?;
            stmt.query_map(
                params![tenant, i64::from(is_owner), &caller_id, status],
                read_override_row,
            )
            .map_err(map_sql)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(map_sql)
        })
    }

    pub fn respond_spend_override(
        &self,
        owner: TeamActor<'_>,
        override_id: &str,
        approve: bool,
        approved_max_microusd: Option<u64>,
    ) -> Result<TeamSpendOverride, TeamAuthError> {
        let (now, tenant) = (now_ms(), self.tenant_id());
        self.tx(|tx| {
            let owner_id = Self::require_owner(tx, tenant, owner.user_id, owner.created_ms)?;
            let ovr = tx
                .query_row(
                    &format!("{OVERRIDE_SELECT} WHERE o.id = ?1 AND o.tenant_id = ?2"),
                    params![override_id, tenant],
                    read_override_row,
                )
                .optional()
                .map_err(map_sql)?
                .ok_or_else(|| TeamAuthError::NotFound("spend override not found".into()))?;
            if ovr.status != "pending" {
                return Err(TeamAuthError::Conflict(format!(
                    "spend override is already {}",
                    ovr.status
                )));
            }
            if !approve {
                tx.execute(
                    "UPDATE team_spend_overrides SET status = 'denied', decided_by_member_id = ?1, decided_ms = ?2 WHERE id = ?3",
                    params![&owner_id, now, override_id],
                )
                .map_err(map_sql)?;
                insert_audit_tx(
                    tx,
                    tenant,
                    now,
                    TeamAuditInput::allowed(
                        owner.user_id,
                        Some(&owner_id),
                        Some(&ovr.workspace_id),
                        "spend.override.deny",
                        Some(override_id),
                    ),
                )?;
                return load_override_by_id(tx, override_id);
            }
            let Some(est) = ovr.estimated_max_microusd else {
                return Err(TeamAuthError::InvalidInput(
                    "team_spend_bound_unenforceable: cannot approve unpriced call without configured model pricing".into(),
                ));
            };
            let cap = approved_max_microusd.ok_or_else(|| {
                TeamAuthError::InvalidInput("approved_max_microusd is required to approve".into())
            })?;
            if cap < est {
                return Err(TeamAuthError::InvalidInput(format!(
                    "approved_max_microusd ({cap}) must cover estimated_max_microusd ({est})"
                )));
            }
            tx.execute(
                "UPDATE team_spend_overrides SET status = 'approved', approved_max_microusd = ?1, decided_by_member_id = ?2, decided_ms = ?3 WHERE id = ?4",
                params![to_i64(cap)?, &owner_id, now, override_id],
            )
            .map_err(map_sql)?;
            insert_audit_tx(
                tx,
                tenant,
                now,
                TeamAuditInput::allowed(
                    owner.user_id,
                    Some(&owner_id),
                    Some(&ovr.workspace_id),
                    "spend.override.approve",
                    Some(override_id),
                ),
            )?;
            load_override_by_id(tx, override_id)
        })
    }

    pub fn get_team_usage_summary(
        &self,
        caller: TeamActor<'_>,
        workspace_id: Option<&str>,
        from_date: Option<&str>,
        to_date: Option<&str>,
    ) -> Result<TeamUsageSummary, TeamAuthError> {
        let tenant = self.tenant_id();
        self.tx(|tx| {
            let Some((caller_id, is_owner, _)) =
                Self::active_member(tx, tenant, caller.user_id, caller.created_ms)?
            else {
                return Err(TeamAuthError::NotOwner);
            };
            let mut stmt = tx
                .prepare(
                    "SELECT u.charged_member_id, COALESCE(u.charged_user_id, m.user_id), m.email,
                            u.input_tokens, u.output_tokens, u.cost_microusd
                     FROM team_usage_records u LEFT JOIN team_members m ON m.id = u.charged_member_id
                     WHERE u.tenant_id = ?1 AND (?2 IS NULL OR u.workspace_id = ?2)
                       AND (?3 IS NULL OR u.utc_date >= ?3) AND (?4 IS NULL OR u.utc_date <= ?4)
                       AND (?5 = 1 OR u.charged_member_id = ?6)",
                )
                .map_err(map_sql)?;
            let rows = stmt
                .query_map(
                    params![tenant, workspace_id, from_date, to_date, i64::from(is_owner), &caller_id],
                    |r| {
                        Ok((
                            r.get::<_, Option<String>>(0)?,
                            r.get::<_, Option<String>>(1)?,
                            r.get::<_, Option<String>>(2)?,
                            r.get::<_, i64>(3)?,
                            r.get::<_, i64>(4)?,
                            r.get::<_, Option<i64>>(5)?,
                        ))
                    },
                )
                .map_err(map_sql)?;
            let (mut team_total, mut unattributed) =
                (TeamUsageTotals::default(), TeamUsageTotals::default());
            let mut by_member: BTreeMap<String, TeamMemberUsage> = BTreeMap::new();
            for row in rows {
                let (mid, uid, email, inp, out, cost) = row.map_err(map_sql)?;
                let (inp_u, out_u, cost_u) = (
                    inp.max(0) as u64,
                    out.max(0) as u64,
                    cost.and_then(|v| u64::try_from(v).ok()),
                );
                let add = |t: &mut TeamUsageTotals| {
                    t.total_runs = t.total_runs.saturating_add(1);
                    t.input_tokens = t.input_tokens.saturating_add(inp_u);
                    t.output_tokens = t.output_tokens.saturating_add(out_u);
                    match cost_u {
                        Some(c) => t.known_microusd = t.known_microusd.saturating_add(c),
                        None => t.unknown_runs = t.unknown_runs.saturating_add(1),
                    }
                };
                add(&mut team_total);
                match mid {
                    Some(member_id) => add(
                        &mut by_member
                            .entry(member_id.clone())
                            .or_insert_with(|| TeamMemberUsage {
                                membership_id: member_id,
                                user_id: uid,
                                email,
                                totals: TeamUsageTotals::default(),
                            })
                            .totals,
                    ),
                    None => add(&mut unattributed),
                }
            }
            if !is_owner {
                let own = by_member
                    .remove(&caller_id)
                    .unwrap_or_else(|| TeamMemberUsage {
                        membership_id: caller_id,
                        user_id: Some(caller.user_id.to_owned()),
                        email: None,
                        totals: TeamUsageTotals::default(),
                    });
                return Ok(TeamUsageSummary {
                    is_owner: false,
                    team_total: None,
                    members: vec![own],
                    unattributed: None,
                });
            }
            Ok(TeamUsageSummary {
                is_owner: true,
                team_total: Some(team_total),
                members: by_member.into_values().collect(),
                unattributed: Some(unattributed),
            })
        })
    }
}

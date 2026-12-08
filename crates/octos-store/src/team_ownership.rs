//! Atomic team ownership transfer operations for `TeamStore` (N184).
//! Ensures a team never becomes ownerless: transfer requires an active named
//! successor and atomic acceptance inside a SQLite `IMMEDIATE` transaction.
use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::team_audit::{TeamAuditInput, insert_audit_tx, table_exists};
use crate::team_auth::{TeamAuthError, TeamStore, map_sql, now_ms, ts_to_utc};
use crate::team_auth_ops::TeamActor;

const DEFAULT_TRANSFER_TTL_SECS: i64 = 24 * 3600;
const MIN_TRANSFER_TTL_SECS: i64 = 60;
const MAX_TRANSFER_TTL_SECS: i64 = 7 * 24 * 3600;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OwnershipTransfer {
    pub transfer_id: String,
    pub from_member_id: String,
    pub from_user_id: String,
    pub from_email: String,
    pub to_member_id: String,
    pub to_user_id: String,
    pub to_email: String,
    pub state: String,
    pub expires_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
    pub role: &'static str,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferAcceptance {
    pub transfer_id: String,
    pub new_owner_member_id: String,
    pub new_owner_user_id: String,
    pub new_owner_revision: i64,
    pub previous_owner_member_id: String,
    pub previous_owner_user_id: String,
    pub previous_owner_revision: i64,
}

pub fn cancel_transfers_for_member_tx(
    tx: &Transaction<'_>,
    member_id: &str,
    now: i64,
) -> Result<(), TeamAuthError> {
    if !table_exists(tx, "team_ownership_transfers")? {
        return Ok(());
    }
    tx.execute(
        "UPDATE team_ownership_transfers SET state = 'cancelled', resolved_ms = ?1
         WHERE state = 'pending' AND (from_member_id = ?2 OR to_member_id = ?2)",
        params![now, member_id],
    )
    .map_err(map_sql)?;
    Ok(())
}

fn check_transfer_state(state: &str) -> Result<(), TeamAuthError> {
    match state {
        "cancelled" => Err(TeamAuthError::Revoked),
        "accepted" => Err(TeamAuthError::AlreadyAccepted),
        "expired" => Err(TeamAuthError::Expired),
        _ => Ok(()),
    }
}

fn expire_stale_tx(tx: &Transaction<'_>, tenant: &str, now: i64) -> Result<(), TeamAuthError> {
    tx.execute(
        "UPDATE team_ownership_transfers SET state = 'expired', resolved_ms = ?1
         WHERE tenant_id = ?2 AND state = 'pending' AND expires_ms <= ?1",
        params![now, tenant],
    )
    .map_err(map_sql)?;
    Ok(())
}

impl TeamStore {
    pub fn create_ownership_transfer(
        &self,
        owner: TeamActor<'_>,
        target_membership_id: &str,
        expected_owner_revision: Option<i64>,
        ttl_secs: Option<i64>,
    ) -> Result<OwnershipTransfer, TeamAuthError> {
        let ttl = ttl_secs.unwrap_or(DEFAULT_TRANSFER_TTL_SECS);
        if !(MIN_TRANSFER_TTL_SECS..=MAX_TRANSFER_TTL_SECS).contains(&ttl) {
            return Err(TeamAuthError::InvalidInput(
                "expires_in_secs must be 60..=604800".into(),
            ));
        }
        let (now, tenant, transfer_id) = (
            now_ms(),
            self.tenant_id(),
            format!("own_{}", Uuid::new_v4().simple()),
        );
        let exp = now + ttl * 1000;
        self.tx(|tx| {
            let Some((from_id, true, from_rev)) = Self::active_member(tx, tenant, owner.user_id, owner.created_ms)? else {
                return Err(TeamAuthError::NotOwner);
            };
            if expected_owner_revision.is_some_and(|e| e != from_rev) {
                return Err(TeamAuthError::Conflict(format!("owner state changed (revision {from_rev}); reload and retry")));
            }
            let from_email: String = tx
                .query_row("SELECT email FROM team_members WHERE id = ?1", params![&from_id], |r| r.get(0))
                .map_err(map_sql)?;
            let Some((to_user_id, to_email, target_is_owner, status)): Option<(String, String, bool, String)> = tx
                .query_row(
                    "SELECT user_id, email, is_owner, status FROM team_members WHERE id = ?1 AND tenant_id = ?2",
                    params![target_membership_id, tenant],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? != 0, r.get(3)?)),
                )
                .optional()
                .map_err(map_sql)?
            else {
                return Err(TeamAuthError::NotFound("active successor member not found".into()));
            };
            if status != "active" {
                return Err(TeamAuthError::NotFound("active successor member not found".into()));
            }
            if target_is_owner || target_membership_id == from_id {
                return Err(TeamAuthError::InvalidInput("successor must be an active non-owner member".into()));
            }
            expire_stale_tx(tx, tenant, now)?;
            let exists = tx
                .query_row("SELECT 1 FROM team_ownership_transfers WHERE tenant_id = ?1 AND state = 'pending'", params![tenant], |_| Ok(()))
                .optional()
                .map_err(map_sql)?
                .is_some();
            if exists {
                return Err(TeamAuthError::Conflict("an ownership transfer is already pending; cancel it first".into()));
            }
            tx.execute(
                "INSERT INTO team_ownership_transfers (id, tenant_id, from_member_id, to_member_id, state, created_ms, expires_ms)
                 VALUES (?1, ?2, ?3, ?4, 'pending', ?5, ?6)",
                params![&transfer_id, tenant, &from_id, target_membership_id, now, exp],
            )
            .map_err(map_sql)?;
            insert_audit_tx(tx, tenant, now, TeamAuditInput::allowed(owner.user_id, Some(&from_id), None, "ownership.transfer.create", Some(target_membership_id)))?;
            Ok(OwnershipTransfer {
                transfer_id, from_member_id: from_id, from_user_id: owner.user_id.to_owned(), from_email,
                to_member_id: target_membership_id.to_owned(), to_user_id, to_email,
                state: "pending".into(), expires_at: ts_to_utc(exp), created_at: ts_to_utc(now), role: "sender",
            })
        })
    }

    pub fn get_pending_transfer(
        &self,
        actor: TeamActor<'_>,
    ) -> Result<Option<OwnershipTransfer>, TeamAuthError> {
        let (now, tenant) = (now_ms(), self.tenant_id());
        self.tx(|tx| {
            let Some((caller_id, _, _)) = Self::active_member(tx, tenant, actor.user_id, actor.created_ms)? else {
                return Ok(None);
            };
            expire_stale_tx(tx, tenant, now)?;
            tx.query_row(
                "SELECT t.id, t.from_member_id, fm.user_id, fm.email, t.to_member_id, tm.user_id, tm.email, t.created_ms, t.expires_ms
                 FROM team_ownership_transfers t
                 JOIN team_members fm ON fm.id = t.from_member_id AND fm.status = 'active' AND fm.is_owner = 1
                 JOIN team_members tm ON tm.id = t.to_member_id AND tm.status = 'active' AND tm.is_owner = 0
                 WHERE t.tenant_id = ?1 AND t.state = 'pending' AND (t.from_member_id = ?2 OR t.to_member_id = ?2)",
                params![tenant, &caller_id],
                |r| {
                    let from_member_id: String = r.get(1)?;
                    let role = if from_member_id == caller_id { "sender" } else { "recipient" };
                    Ok(OwnershipTransfer {
                        transfer_id: r.get(0)?, from_member_id, from_user_id: r.get(2)?, from_email: r.get(3)?,
                        to_member_id: r.get(4)?, to_user_id: r.get(5)?, to_email: r.get(6)?,
                        state: "pending".into(), created_at: ts_to_utc(r.get(7)?), expires_at: ts_to_utc(r.get(8)?), role,
                    })
                },
            )
            .optional()
            .map_err(map_sql)
        })
    }

    pub fn accept_ownership_transfer(
        &self,
        actor: TeamActor<'_>,
        transfer_id: &str,
    ) -> Result<TransferAcceptance, TeamAuthError> {
        let (now, tenant) = (now_ms(), self.tenant_id());
        self.tx(|tx| {
            let Some((from_id, to_id, state, exp_ms)): Option<(String, String, String, i64)> = tx
                .query_row(
                    "SELECT from_member_id, to_member_id, state, expires_ms FROM team_ownership_transfers WHERE id = ?1 AND tenant_id = ?2",
                    params![transfer_id, tenant],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()
                .map_err(map_sql)?
            else {
                return Err(TeamAuthError::NotFound("ownership transfer not found".into()));
            };
            check_transfer_state(&state)?;
            if exp_ms <= now {
                tx.execute("UPDATE team_ownership_transfers SET state = 'expired', resolved_ms = ?1 WHERE id = ?2", params![now, transfer_id])
                    .map_err(map_sql)?;
                return Err(TeamAuthError::Expired);
            }
            let Some((caller_id, false, to_rev)) = Self::active_member(tx, tenant, actor.user_id, actor.created_ms)? else {
                return Err(TeamAuthError::WrongAccount);
            };
            if caller_id != to_id {
                return Err(TeamAuthError::WrongAccount);
            }
            let Some((from_uid, true, from_status, from_rev)): Option<(String, bool, String, i64)> = tx
                .query_row(
                    "SELECT user_id, is_owner, status, revision FROM team_members WHERE id = ?1 AND tenant_id = ?2",
                    params![&from_id, tenant],
                    |r| Ok((r.get(0)?, r.get::<_, i64>(1)? != 0, r.get(2)?, r.get(3)?)),
                )
                .optional()
                .map_err(map_sql)?
            else {
                return Err(TeamAuthError::Conflict("ownership has already changed".into()));
            };
            if from_status != "active" {
                return Err(TeamAuthError::Conflict("current owner is no longer active".into()));
            }
            let (prev_next_rev, new_next_rev) = (from_rev + 1, to_rev + 1);
            tx.execute("UPDATE team_members SET is_owner = 0, revision = ?1 WHERE id = ?2", params![prev_next_rev, &from_id]).map_err(map_sql)?;
            tx.execute(
                "INSERT INTO team_grants (membership_id, workspace_id, seat, revision, updated_ms)
                 SELECT ?1, id, 'editor', 1, ?2 FROM team_workspaces WHERE tenant_id = ?3
                 ON CONFLICT(membership_id, workspace_id) DO UPDATE
                 SET seat = 'editor', revision = team_grants.revision + 1, updated_ms = excluded.updated_ms",
                params![&from_id, now, tenant],
            )
            .map_err(map_sql)?;
            tx.execute("UPDATE team_members SET is_owner = 1, revision = ?1 WHERE id = ?2", params![new_next_rev, &to_id]).map_err(map_sql)?;
            tx.execute("DELETE FROM team_grants WHERE membership_id = ?1", params![&to_id]).map_err(map_sql)?;
            tx.execute("UPDATE team_invitations SET state = 'revoked', revoked_ms = ?1 WHERE issuer_member_id = ?2 AND state = 'open'", params![now, &from_id]).map_err(map_sql)?;
            tx.execute("UPDATE team_ownership_transfers SET state = 'accepted', resolved_ms = ?1 WHERE id = ?2", params![now, transfer_id]).map_err(map_sql)?;
            insert_audit_tx(tx, tenant, now, TeamAuditInput::allowed(actor.user_id, Some(&to_id), None, "ownership.transfer.accept", Some(transfer_id)))?;
            Ok(TransferAcceptance {
                transfer_id: transfer_id.to_owned(),
                new_owner_member_id: to_id, new_owner_user_id: actor.user_id.to_owned(), new_owner_revision: new_next_rev,
                previous_owner_member_id: from_id, previous_owner_user_id: from_uid, previous_owner_revision: prev_next_rev,
            })
        })
    }

    pub fn cancel_ownership_transfer(
        &self,
        actor: TeamActor<'_>,
        transfer_id: &str,
    ) -> Result<String, TeamAuthError> {
        let (now, tenant) = (now_ms(), self.tenant_id());
        self.tx(|tx| {
            let Some((from_id, to_id, state)): Option<(String, String, String)> = tx
                .query_row("SELECT from_member_id, to_member_id, state FROM team_ownership_transfers WHERE id = ?1 AND tenant_id = ?2", params![transfer_id, tenant], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .optional()
                .map_err(map_sql)?
            else {
                return Err(TeamAuthError::NotFound("ownership transfer not found".into()));
            };
            let Some((caller_id, _, _)) = Self::active_member(tx, tenant, actor.user_id, actor.created_ms)? else {
                return Err(TeamAuthError::WrongAccount);
            };
            if caller_id != from_id && caller_id != to_id {
                return Err(TeamAuthError::WrongAccount);
            }
            check_transfer_state(&state)?;
            tx.execute("UPDATE team_ownership_transfers SET state = 'cancelled', resolved_ms = ?1 WHERE id = ?2", params![now, transfer_id]).map_err(map_sql)?;
            insert_audit_tx(tx, tenant, now, TeamAuditInput::allowed(actor.user_id, Some(&caller_id), None, "ownership.transfer.cancel", Some(transfer_id)))?;
            Ok(transfer_id.to_owned())
        })
    }
}

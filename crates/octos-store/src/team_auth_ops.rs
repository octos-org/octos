//! Invitation lifecycle, roster queries, seat updates, and revocation operations for TeamStore.
//! Only SHA-256 digests of single-use invitation secrets are persisted; raw tokens are returned once.
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::team_audit::{TeamAuditInput, insert_audit_tx, table_exists};
use crate::team_auth::{
    EffectiveGrant, RosterGrant, TeamAuthError, TeamSeat, TeamStore, map_sql, normalize_email,
    now_ms, ts_to_utc,
};
use crate::team_ownership::cancel_transfers_for_member_tx;

const DEFAULT_INVITE_TTL_SECS: i64 = 7 * 24 * 3600;
const MAX_INVITE_TTL_SECS: i64 = 30 * 24 * 3600;
const MIN_INVITE_TTL_SECS: i64 = 60;

#[derive(Debug, Clone, Copy)]
pub struct TeamActor<'a> {
    pub user_id: &'a str,
    pub created_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreatedInvitation {
    pub invitation_id: String,
    pub token: String,
    pub workspace_id: String,
    pub workspace_label: String,
    pub email: String,
    pub seat: TeamSeat,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvitationPreview {
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seat: Option<TeamSeat>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvitationAcceptance {
    pub membership_id: String,
    pub workspace_id: String,
    pub workspace_label: String,
    pub seat: TeamSeat,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RosterMember {
    pub membership_id: String,
    pub user_id: String,
    pub email: String,
    pub is_owner: bool,
    pub revision: i64,
    pub grants: Vec<RosterGrant>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PendingInvitation {
    pub invitation_id: String,
    pub email: String,
    pub workspace_id: String,
    pub workspace_label: String,
    pub seat: TeamSeat,
    pub expires_at: DateTime<Utc>,
    pub issuer_member_id: String,
    /// `pending` (open, unexpired), `expired` (open, past expiry) or
    /// `revoked`: the owner must be able to tell them apart to resend.
    pub state: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct TeamRoster {
    pub tenant_id: String,
    pub owner_member_id: Option<String>,
    pub members: Vec<RosterMember>,
    pub pending_invitations: Vec<PendingInvitation>,
}

#[derive(Debug, Clone)]
pub struct SeatUpdateOutcome {
    pub membership_id: String,
    pub user_id: String,
    pub workspace_id: String,
    pub seat: Option<TeamSeat>,
    pub member_revision: i64,
    pub grant_revision: i64,
    pub revoked_or_downgraded: bool,
}

#[derive(Debug, Clone)]
pub struct RemovedMember {
    pub membership_id: String,
    pub user_id: String,
    pub member_revision: i64,
}

struct InvitationRow {
    id: String,
    recipient_email: String,
    workspace_id: String,
    workspace_label: String,
    seat_raw: String,
    issuer_member_id: String,
    expires_ms: i64,
    state: String,
    accepted_by: Option<String>,
}

fn preview_state(state: &'static str) -> InvitationPreview {
    InvitationPreview {
        state,
        workspace_label: None,
        seat: None,
        expires_at: None,
    }
}

fn digest_token(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}

fn load_member(
    tx: &Transaction<'_>,
    tenant: &str,
    mid: &str,
) -> Result<Option<(String, bool, String, i64)>, TeamAuthError> {
    tx.query_row(
        "SELECT user_id, is_owner, status, revision FROM team_members WHERE id = ?1 AND tenant_id = ?2",
        params![mid, tenant],
        |r| Ok((r.get(0)?, r.get::<_, i64>(1)? != 0, r.get(2)?, r.get(3)?)),
    )
    .optional()
    .map_err(map_sql)
}

fn mark_member_removed(
    tx: &Transaction<'_>,
    mid: &str,
    rev: i64,
    now: i64,
) -> Result<(), TeamAuthError> {
    tx.execute(
        "UPDATE team_members SET status = 'removed', removed_ms = ?1, revision = ?2 WHERE id = ?3",
        params![now, rev, mid],
    )
    .map_err(map_sql)?;
    crate::team_spend::cancel_member_pending_overrides_tx(tx, mid, None, now)?;
    tx.execute(
        "DELETE FROM team_grants WHERE membership_id = ?1",
        params![mid],
    )
    .map_err(map_sql)?;
    tx.execute(
        "UPDATE team_invitations SET state = 'revoked', revoked_ms = ?1
         WHERE issuer_member_id = ?2 AND state = 'open'",
        params![now, mid],
    )
    .map_err(map_sql)?;
    cancel_transfers_for_member_tx(tx, mid, now)?;
    Ok(())
}

fn lookup_invitation(
    tx: &Transaction<'_>,
    tenant: &str,
    digest: &[u8],
) -> Result<Option<InvitationRow>, TeamAuthError> {
    tx.query_row(
        "SELECT i.id, i.recipient_email, i.workspace_id, w.label, i.seat, i.issuer_member_id,
                i.expires_ms, i.state, i.accepted_by_member_id
         FROM team_invitations i JOIN team_workspaces w ON w.id = i.workspace_id
         WHERE i.token_digest = ?1 AND i.tenant_id = ?2",
        params![digest, tenant],
        |r| {
            Ok(InvitationRow {
                id: r.get(0)?,
                recipient_email: r.get(1)?,
                workspace_id: r.get(2)?,
                workspace_label: r.get(3)?,
                seat_raw: r.get(4)?,
                issuer_member_id: r.get(5)?,
                expires_ms: r.get(6)?,
                state: r.get(7)?,
                accepted_by: r.get(8)?,
            })
        },
    )
    .optional()
    .map_err(map_sql)
}

fn classify_invitation(
    tx: &Transaction<'_>,
    tenant: &str,
    inv: &InvitationRow,
    actor: TeamActor<'_>,
    email: &str,
    now: i64,
) -> Result<Result<(), &'static str>, TeamAuthError> {
    if inv.recipient_email != email {
        return Ok(Err("wrong_account"));
    }
    if inv.state == "revoked" || !TeamStore::is_active_owner_id(tx, &inv.issuer_member_id)? {
        return Ok(Err("revoked"));
    }
    if inv.state == "accepted" {
        let same_active = TeamStore::active_member(tx, tenant, actor.user_id, actor.created_ms)?
            .is_some_and(|(mid, _, _)| inv.accepted_by.as_deref() == Some(mid.as_str()));
        return Ok(Err(if same_active { "accepted" } else { "revoked" }));
    }
    if inv.expires_ms <= now {
        return Ok(Err("expired"));
    }
    Ok(Ok(()))
}

impl TeamStore {
    pub fn check_grant_revision(
        &self,
        actor: TeamActor<'_>,
        workspace_id: &str,
        membership_id: &str,
        member_revision: i64,
        grant_revision: i64,
        require_write: bool,
    ) -> Result<Option<EffectiveGrant>, TeamAuthError> {
        let Some(g) = self.resolve_grant(actor.user_id, actor.created_ms, workspace_id)? else {
            return Ok(None);
        };
        let valid = g.membership_id == membership_id
            && g.member_revision == member_revision
            && g.grant_revision == grant_revision
            && (!require_write || g.seat.can_write());
        Ok(valid.then_some(g))
    }

    pub fn create_invitation(
        &self,
        owner: TeamActor<'_>,
        recipient_email: &str,
        workspace_id: &str,
        seat: TeamSeat,
        ttl_secs: Option<i64>,
    ) -> Result<CreatedInvitation, TeamAuthError> {
        if !matches!(seat, TeamSeat::Editor | TeamSeat::Reviewer) {
            return Err(TeamAuthError::InvalidInput(
                "invitation seat must be editor or reviewer".into(),
            ));
        }
        let email = normalize_email(recipient_email)?;
        let ttl = ttl_secs.unwrap_or(DEFAULT_INVITE_TTL_SECS);
        if !(MIN_INVITE_TTL_SECS..=MAX_INVITE_TTL_SECS).contains(&ttl) {
            return Err(TeamAuthError::InvalidInput(
                "expires_in_secs out of range".into(),
            ));
        }
        let mut raw = [0u8; 32];
        getrandom::getrandom(&mut raw)
            .map_err(|e| TeamAuthError::Internal(format!("random failed: {e}")))?;
        let token = URL_SAFE_NO_PAD.encode(raw);
        let digest = digest_token(&token);
        let (now, inv_id, tenant) = (
            now_ms(),
            format!("inv_{}", Uuid::new_v4().simple()),
            self.tenant_id(),
        );
        let expires_ms = now + ttl * 1000;
        let workspace_label = self.tx(|tx| {
            let issuer_id = Self::require_owner(tx, tenant, owner.user_id, owner.created_ms)?;
            let label: String = tx
                .query_row(
                    "SELECT label FROM team_workspaces WHERE id = ?1 AND tenant_id = ?2",
                    params![workspace_id, tenant],
                    |r| r.get(0),
                )
                .optional()
                .map_err(map_sql)?
                .ok_or_else(|| TeamAuthError::NotFound("workspace not found".into()))?;
            tx.execute(
                "UPDATE team_invitations SET state = 'revoked', revoked_ms = ?1
                 WHERE tenant_id = ?2 AND recipient_email = ?3 AND workspace_id = ?4 AND state = 'open'",
                params![now, tenant, &email, workspace_id],
            )
            .map_err(map_sql)?;
            tx.execute(
                "INSERT INTO team_invitations
                 (id, tenant_id, token_digest, recipient_email, workspace_id, seat, issuer_member_id, created_ms, expires_ms, state)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'open')",
                params![&inv_id, tenant, &digest, &email, workspace_id, seat.as_str(), &issuer_id, now, expires_ms],
            )
            .map_err(map_sql)?;
            insert_audit_tx(tx, tenant, now, TeamAuditInput::allowed(owner.user_id, Some(&issuer_id), Some(workspace_id), "invitation.create", Some(&inv_id)))?;
            Ok(label)
        })?;
        Ok(CreatedInvitation {
            invitation_id: inv_id,
            token,
            workspace_id: workspace_id.to_owned(),
            workspace_label,
            email,
            seat,
            expires_at: ts_to_utc(expires_ms),
        })
    }

    pub fn preview_invitation(
        &self,
        raw_token: &str,
        actor: TeamActor<'_>,
        caller_email: &str,
    ) -> Result<InvitationPreview, TeamAuthError> {
        let (email, digest, now, tenant) = (
            normalize_email(caller_email)?,
            digest_token(raw_token),
            now_ms(),
            self.tenant_id(),
        );
        self.tx(|tx| {
            let inv = lookup_invitation(tx, tenant, &digest)?
                .ok_or_else(|| TeamAuthError::NotFound("invitation not found".into()))?;
            if let Err(state) = classify_invitation(tx, tenant, &inv, actor, &email, now)? {
                return Ok(preview_state(state));
            }
            Ok(InvitationPreview {
                state: "open",
                workspace_label: Some(inv.workspace_label),
                seat: TeamSeat::parse_grant(&inv.seat_raw),
                expires_at: Some(ts_to_utc(inv.expires_ms)),
            })
        })
    }

    pub fn accept_invitation(
        &self,
        raw_token: &str,
        actor: TeamActor<'_>,
        caller_email: &str,
    ) -> Result<InvitationAcceptance, TeamAuthError> {
        let (email, digest, now, tenant) = (
            normalize_email(caller_email)?,
            digest_token(raw_token),
            now_ms(),
            self.tenant_id(),
        );
        self.tx(|tx| {
            let inv = lookup_invitation(tx, tenant, &digest)?
                .ok_or_else(|| TeamAuthError::NotFound("invitation not found".into()))?;
            if let Err(state) = classify_invitation(tx, tenant, &inv, actor, &email, now)? {
                return Err(match state {
                    "wrong_account" => TeamAuthError::WrongAccount,
                    "expired" => TeamAuthError::Expired,
                    "accepted" => TeamAuthError::AlreadyAccepted,
                    _ => TeamAuthError::Revoked,
                });
            }
            let seat = TeamSeat::parse_grant(&inv.seat_raw)
                .ok_or_else(|| TeamAuthError::Internal("invalid stored seat".into()))?;
            let member_id = if let Some((id, _, _)) = Self::active_member(tx, tenant, actor.user_id, actor.created_ms)? {
                tx.execute("UPDATE team_members SET revision = revision + 1, email = ?1 WHERE id = ?2", params![&email, &id])
                    .map_err(map_sql)?;
                id
            } else {
                let id = format!("mem_{}", Uuid::new_v4().simple());
                tx.execute(
                    "INSERT INTO team_members
                     (id, tenant_id, user_id, account_created_ms, email, is_owner, status, revision, created_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, 0, 'active', 1, ?6)",
                    params![&id, tenant, actor.user_id, actor.created_ms, &email, now],
                )
                .map_err(map_sql)?;
                id
            };
            let consumed = tx
                .execute(
                    "UPDATE team_invitations SET state = 'accepted', accepted_by_member_id = ?1, accepted_ms = ?2
                     WHERE id = ?3 AND state = 'open' AND expires_ms > ?4",
                    params![&member_id, now, &inv.id, now],
                )
                .map_err(map_sql)?;
            if consumed != 1 {
                return Err(TeamAuthError::AlreadyAccepted);
            }
            tx.execute(
                "INSERT INTO team_grants (membership_id, workspace_id, seat, revision, updated_ms)
                 VALUES (?1, ?2, ?3, 1, ?4)
                 ON CONFLICT(membership_id, workspace_id) DO UPDATE
                 SET seat = excluded.seat, revision = team_grants.revision + 1, updated_ms = excluded.updated_ms",
                params![&member_id, &inv.workspace_id, seat.as_str(), now],
            )
            .map_err(map_sql)?;
            insert_audit_tx(tx, tenant, now, TeamAuditInput::allowed(actor.user_id, Some(&member_id), Some(&inv.workspace_id), "invitation.accept", Some(&inv.id)))?;
            Ok(InvitationAcceptance {
                membership_id: member_id,
                workspace_id: inv.workspace_id,
                workspace_label: inv.workspace_label,
                seat,
            })
        })
    }

    pub fn revoke_invitation(
        &self,
        owner: TeamActor<'_>,
        invitation_id: &str,
    ) -> Result<(), TeamAuthError> {
        let (now, tenant) = (now_ms(), self.tenant_id());
        self.tx(|tx| {
            let owner_id = Self::require_owner(tx, tenant, owner.user_id, owner.created_ms)?;
            let updated = tx
                .execute(
                    "UPDATE team_invitations SET state = 'revoked', revoked_ms = ?1
                     WHERE id = ?2 AND tenant_id = ?3 AND state = 'open'",
                    params![now, invitation_id, tenant],
                )
                .map_err(map_sql)?;
            if updated == 0 {
                return Err(TeamAuthError::NotFound("open invitation not found".into()));
            }
            insert_audit_tx(
                tx,
                tenant,
                now,
                TeamAuditInput::allowed(
                    owner.user_id,
                    Some(&owner_id),
                    None,
                    "invitation.revoke",
                    Some(invitation_id),
                ),
            )?;
            Ok(())
        })
    }

    /// Re-issue the latest invitation for `(recipient_email, workspace_id)` with
    /// a fresh single-use token, TTL, and current active owner as issuer.
    /// Rejects with `Conflict` if the row was accepted or superseded by a newer
    /// (or another open) invitation for the same recipient+workspace so at most
    /// one open invitation exists and a superseded higher-privilege invitation
    /// can never resurrect. The plaintext token appears only in this receipt.
    pub fn resend_invitation(
        &self,
        owner: TeamActor<'_>,
        invitation_id: &str,
        ttl_secs: Option<i64>,
    ) -> Result<CreatedInvitation, TeamAuthError> {
        let ttl = ttl_secs.unwrap_or(DEFAULT_INVITE_TTL_SECS);
        if !(MIN_INVITE_TTL_SECS..=MAX_INVITE_TTL_SECS).contains(&ttl) {
            return Err(TeamAuthError::InvalidInput(
                "expires_in_secs out of range".into(),
            ));
        }
        let mut raw = [0u8; 32];
        getrandom::getrandom(&mut raw)
            .map_err(|e| TeamAuthError::Internal(format!("random failed: {e}")))?;
        let token = URL_SAFE_NO_PAD.encode(raw);
        let digest = digest_token(&token);
        let (now, tenant) = (now_ms(), self.tenant_id());
        let expires_ms = now + ttl * 1000;
        self.tx(|tx| {
            let issuer_id = Self::require_owner(tx, tenant, owner.user_id, owner.created_ms)?;
            let (inv_rowid, email, workspace_id, workspace_label, seat_raw, state): (
                i64,
                String,
                String,
                String,
                String,
                String,
            ) = tx
                .query_row(
                    "SELECT i.rowid, i.recipient_email, i.workspace_id, w.label, i.seat, i.state
                     FROM team_invitations i JOIN team_workspaces w ON w.id = i.workspace_id
                     WHERE i.id = ?1 AND i.tenant_id = ?2",
                    params![invitation_id, tenant],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                        ))
                    },
                )
                .optional()
                .map_err(map_sql)?
                .ok_or_else(|| TeamAuthError::NotFound("invitation not found".into()))?;
            if state == "accepted" {
                return Err(TeamAuthError::Conflict(
                    "invitation was accepted concurrently; reload the roster".into(),
                ));
            }
            let superseded = tx
                .query_row(
                    "SELECT 1 FROM team_invitations
                     WHERE tenant_id = ?1 AND recipient_email = ?2 AND workspace_id = ?3
                       AND id != ?4 AND (rowid > ?5 OR state = 'open')
                     LIMIT 1",
                    params![tenant, &email, &workspace_id, invitation_id, inv_rowid],
                    |_| Ok(()),
                )
                .optional()
                .map_err(map_sql)?
                .is_some();
            if superseded {
                return Err(TeamAuthError::Conflict(
                    "invitation was superseded by a newer invitation; reload the roster".into(),
                ));
            }
            let seat = TeamSeat::parse_grant(&seat_raw)
                .ok_or_else(|| TeamAuthError::Internal("invalid stored seat".into()))?;
            let rotated = tx
                .execute(
                    "UPDATE team_invitations
                     SET token_digest = ?1, expires_ms = ?2, issuer_member_id = ?3, state = 'open', revoked_ms = NULL
                     WHERE id = ?4 AND state != 'accepted'",
                    params![&digest, expires_ms, &issuer_id, invitation_id],
                )
                .map_err(map_sql)?;
            if rotated == 0 {
                return Err(TeamAuthError::Conflict(
                    "invitation was accepted concurrently; reload the roster".into(),
                ));
            }
            insert_audit_tx(tx, tenant, now, TeamAuditInput::allowed(owner.user_id, Some(&issuer_id), Some(&workspace_id), "invitation.resend", Some(invitation_id)))?;
            Ok(CreatedInvitation {
                invitation_id: invitation_id.to_owned(),
                token,
                workspace_id,
                workspace_label,
                email,
                seat,
                expires_at: ts_to_utc(expires_ms),
            })
        })
    }

    pub fn roster(&self, owner: TeamActor<'_>) -> Result<TeamRoster, TeamAuthError> {
        let (now, tenant) = (now_ms(), self.tenant_id());
        self.tx(|tx| {
            let owner_id = Self::require_owner(tx, tenant, owner.user_id, owner.created_ms)?;
            let mut mstmt = tx
                .prepare("SELECT id, user_id, email, is_owner, revision FROM team_members WHERE tenant_id = ?1 AND status = 'active' ORDER BY created_ms ASC")
                .map_err(map_sql)?;
            let mrows: Vec<(String, String, String, bool, i64)> = mstmt
                .query_map(params![tenant], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, i64>(3)? != 0, r.get(4)?)))
                .map_err(map_sql)?
                .collect::<std::result::Result<_, _>>()
                .map_err(map_sql)?;
            drop(mstmt);
            let mut members = Vec::with_capacity(mrows.len());
            for (membership_id, user_id, email, is_owner, revision) in mrows {
                let grants = Self::member_grants(tx, &membership_id)?;
                members.push(RosterMember { membership_id, user_id, email, is_owner, revision, grants });
            }
            let mut istmt = tx
                .prepare(
                    "SELECT i.id, i.recipient_email, i.workspace_id, w.label, i.seat, i.expires_ms, i.issuer_member_id, i.state
                     FROM team_invitations i JOIN team_workspaces w ON w.id = i.workspace_id
                     WHERE i.tenant_id = ?1 AND i.state IN ('open', 'revoked') ORDER BY i.created_ms DESC",
                )
                .map_err(map_sql)?;
            let mut pending_invitations = Vec::new();
            for row in istmt
                .query_map(params![tenant], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get::<_, String>(4)?, r.get(5)?, r.get(6)?, r.get::<_, String>(7)?))
                })
                .map_err(map_sql)?
            {
                let (invitation_id, email, workspace_id, workspace_label, seat_raw, exp_ms, issuer_member_id, raw_state) =
                    row.map_err(map_sql)?;
                if let Some(seat) = TeamSeat::parse_grant(&seat_raw) {
                    let state = if raw_state == "revoked" || issuer_member_id != owner_id {
                        "revoked"
                    } else if exp_ms <= now {
                        "expired"
                    } else {
                        "pending"
                    };
                    pending_invitations.push(PendingInvitation {
                        invitation_id,
                        email,
                        workspace_id,
                        workspace_label,
                        seat,
                        expires_at: ts_to_utc(exp_ms),
                        issuer_member_id,
                        state,
                    });
                }
            }
            Ok(TeamRoster { tenant_id: tenant.to_owned(), owner_member_id: Some(owner_id), members, pending_invitations })
        })
    }

    pub fn set_member_seat(
        &self,
        owner: TeamActor<'_>,
        membership_id: &str,
        workspace_id: &str,
        seat: Option<TeamSeat>,
        expected: Option<(i64, i64)>,
    ) -> Result<SeatUpdateOutcome, TeamAuthError> {
        if seat.is_some_and(|s| !matches!(s, TeamSeat::Editor | TeamSeat::Reviewer)) {
            return Err(TeamAuthError::InvalidInput(
                "seat must be editor, reviewer, or null".into(),
            ));
        }
        let (now, tenant) = (now_ms(), self.tenant_id());
        self.tx(|tx| {
            let owner_id = Self::require_owner(tx, tenant, owner.user_id, owner.created_ms)?;
            let Some((user_id, is_owner, status, old_rev)) =
                load_member(tx, tenant, membership_id)?
            else {
                return Err(TeamAuthError::NotFound("active member not found".into()));
            };
            if status != "active" {
                return if expected.is_some() {
                    Err(TeamAuthError::Conflict(format!(
                        "roster changed since it was read (member is {status}, revision {old_rev}); reload and retry"
                    )))
                } else {
                    Err(TeamAuthError::NotFound("active member not found".into()))
                };
            }
            if is_owner {
                return Err(TeamAuthError::InvalidInput("cannot reassign owner seat".into()));
            }
            if tx
                .query_row("SELECT 1 FROM team_workspaces WHERE id = ?1 AND tenant_id = ?2", params![workspace_id, tenant], |_| Ok(()))
                .optional()
                .map_err(map_sql)?
                .is_none()
            {
                return Err(TeamAuthError::NotFound("workspace not found".into()));
            }
            let prev: Option<(String, i64)> = tx
                .query_row("SELECT seat, revision FROM team_grants WHERE membership_id = ?1 AND workspace_id = ?2", params![membership_id, workspace_id], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()
                .map_err(map_sql)?;
            if let Some((member_rev, grant_rev)) = expected {
                let current_grant = prev.as_ref().map_or(0, |(_, r)| *r);
                if old_rev != member_rev || current_grant != grant_rev {
                    return Err(TeamAuthError::Conflict(format!(
                        "roster changed since it was read (member revision {old_rev}, grant revision {current_grant}); reload and retry"
                    )));
                }
            }
            let member_revision = old_rev + 1;
            tx.execute("UPDATE team_members SET revision = ?1 WHERE id = ?2", params![member_revision, membership_id])
                .map_err(map_sql)?;
            let (grant_revision, revoked_or_downgraded) = match seat {
                Some(new_seat) => {
                    let next_grant = prev.as_ref().map_or(1, |(_, r)| r + 1);
                    tx.execute(
                        "INSERT INTO team_grants (membership_id, workspace_id, seat, revision, updated_ms)
                         VALUES (?1, ?2, ?3, ?4, ?5)
                         ON CONFLICT(membership_id, workspace_id) DO UPDATE
                         SET seat = excluded.seat, revision = excluded.revision, updated_ms = excluded.updated_ms",
                        params![membership_id, workspace_id, new_seat.as_str(), next_grant, now],
                    )
                    .map_err(map_sql)?;
                    let downgraded = matches!((prev.as_ref().map(|(s, _)| s.as_str()), new_seat), (Some("editor"), TeamSeat::Reviewer));
                    (next_grant, downgraded)
                }
                None => {
                    tx.execute("DELETE FROM team_grants WHERE membership_id = ?1 AND workspace_id = ?2", params![membership_id, workspace_id])
                        .map_err(map_sql)?;
                    (0, true)
                }
            };
            if revoked_or_downgraded {
                crate::team_spend::cancel_member_pending_overrides_tx(
                    tx,
                    membership_id,
                    Some(workspace_id),
                    now,
                )?;
            }
            insert_audit_tx(tx, tenant, now, TeamAuditInput::allowed(owner.user_id, Some(&owner_id), Some(workspace_id), "member.seat.set", Some(membership_id)))?;
            Ok(SeatUpdateOutcome {
                membership_id: membership_id.to_owned(),
                user_id,
                workspace_id: workspace_id.to_owned(),
                seat,
                member_revision,
                grant_revision,
                revoked_or_downgraded,
            })
        })
    }

    pub fn remove_member(
        &self,
        owner: TeamActor<'_>,
        membership_id: &str,
        expected_member_revision: Option<i64>,
    ) -> Result<RemovedMember, TeamAuthError> {
        let (now, tenant) = (now_ms(), self.tenant_id());
        self.tx(|tx| {
            let owner_id = Self::require_owner(tx, tenant, owner.user_id, owner.created_ms)?;
            let Some((user_id, is_owner, status, old_rev)) =
                load_member(tx, tenant, membership_id)?
            else {
                return Err(TeamAuthError::NotFound("active member not found".into()));
            };
            if status != "active" {
                return if expected_member_revision.is_some() {
                    Err(TeamAuthError::Conflict(format!(
                        "roster changed since it was read (member is {status}, revision {old_rev}); reload and retry"
                    )))
                } else {
                    Err(TeamAuthError::NotFound("active member not found".into()))
                };
            }
            if is_owner {
                return Err(TeamAuthError::CannotRemoveOwner);
            }
            if let Some(expected) = expected_member_revision {
                if old_rev != expected {
                    return Err(TeamAuthError::Conflict(format!(
                        "roster changed since it was read (member revision {old_rev}); reload and retry"
                    )));
                }
            }
            let member_revision = old_rev + 1;
            mark_member_removed(tx, membership_id, member_revision, now)?;
            insert_audit_tx(tx, tenant, now, TeamAuditInput::allowed(owner.user_id, Some(&owner_id), None, "member.remove", Some(membership_id)))?;
            Ok(RemovedMember {
                membership_id: membership_id.to_owned(),
                user_id,
                member_revision,
            })
        })
    }

    pub fn revoke_user_account(&self, user_id: &str) -> Result<Vec<RemovedMember>, TeamAuthError> {
        let (now, tenant) = (now_ms(), self.tenant_id());
        self.tx(|tx| {
            let mut stmt = tx
                .prepare("SELECT id, revision FROM team_members WHERE tenant_id = ?1 AND user_id = ?2 AND status = 'active'")
                .map_err(map_sql)?;
            let rows: Vec<(String, i64)> = stmt
                .query_map(params![tenant, user_id], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(map_sql)?
                .collect::<std::result::Result<_, _>>()
                .map_err(map_sql)?;
            drop(stmt);
            let has_audit = table_exists(tx, "team_audit_log")?;
            let mut removed = Vec::with_capacity(rows.len());
            for (membership_id, rev) in rows {
                let member_revision = rev + 1;
                mark_member_removed(tx, &membership_id, member_revision, now)?;
                if has_audit {
                    insert_audit_tx(tx, tenant, now, TeamAuditInput::allowed(user_id, Some(&membership_id), None, "account.delete.revoke", Some(&membership_id)))?;
                }
                removed.push(RemovedMember { membership_id, user_id: user_id.to_owned(), member_revision });
            }
            Ok(removed)
        })
    }
}

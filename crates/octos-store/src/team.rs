//! Minimal team workspaces, invitations, and per-workspace RBAC (`owner` / `editor` / `reviewer`).
//!
//! All mutations execute inside `IMMEDIATE` transactions; memberships bind to
//! `(user_id, account_created_ms)` so recreated accounts never inherit prior grants.

use std::path::PathBuf;

use octos_ui_protocol::{
    TeamInvitationPreviewResult, TeamInvitationSummary, TeamMemberSummary, TeamRosterGrant,
    TeamRosterResult, TeamSeat, TeamWorkspaceSummary,
};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use uuid::Uuid;

use crate::{
    Store, ensure_private_dir, generate_token, ms_to_utc, normalize_email, now_ms, sha256_hex,
};

const INVITE_TTL_MS: i64 = 7 * 24 * 3600 * 1000; // 7 days

#[derive(Debug, Clone, Copy)]
pub struct TeamActor<'a> {
    pub user_id: &'a str,
    pub created_ms: i64,
}

#[derive(Debug, Clone)]
pub struct EffectiveGrant {
    pub membership_id: String,
    pub member_revision: i64,
    pub workspace_id: String,
    pub workspace_label: String,
    pub workspace_root: PathBuf,
    pub seat: TeamSeat,
    pub grant_revision: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TeamError {
    NotOwner,
    CannotRemoveOwner,
    InvalidInput(String),
    NotFound(String),
    WrongAccount,
    Expired,
    Revoked,
    AlreadyAccepted,
    Conflict(String),
    Internal(String),
}

impl std::fmt::Display for TeamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotOwner => write!(f, "team owner authority required"),
            Self::CannotRemoveOwner => write!(f, "cannot remove the team owner"),
            Self::InvalidInput(m) | Self::NotFound(m) | Self::Conflict(m) | Self::Internal(m) => {
                f.write_str(m)
            }
            Self::WrongAccount => write!(f, "invitation belongs to a different account"),
            Self::Expired => write!(f, "invitation has expired"),
            Self::Revoked => write!(f, "invitation was revoked"),
            Self::AlreadyAccepted => write!(f, "invitation has already been accepted"),
        }
    }
}

impl std::error::Error for TeamError {}

fn map_sql(err: rusqlite::Error) -> TeamError {
    TeamError::Internal(err.to_string())
}

fn current_owner_tx(tx: &Transaction<'_>) -> Result<Option<String>, TeamError> {
    tx.query_row(
        "SELECT owner_user_id FROM team_state WHERE singleton = 1",
        [],
        |r| r.get(0),
    )
    .optional()
    .map_err(map_sql)
}

fn require_owner_tx(tx: &Transaction<'_>, actor_user_id: &str) -> Result<(), TeamError> {
    match current_owner_tx(tx)? {
        Some(owner) if owner == actor_user_id => Ok(()),
        _ => Err(TeamError::NotOwner),
    }
}

fn invitation_status(
    accepted_ms: Option<i64>,
    revoked_ms: Option<i64>,
    expires_ms: i64,
    now: i64,
) -> &'static str {
    if revoked_ms.is_some() {
        "revoked"
    } else if accepted_ms.is_some() {
        "accepted"
    } else if expires_ms <= now {
        "expired"
    } else {
        "pending"
    }
}

impl Store {
    pub fn get_team_owner(&self) -> Result<Option<String>, TeamError> {
        let conn = self.lock_conn();
        conn.query_row(
            "SELECT owner_user_id FROM team_state WHERE singleton = 1",
            [],
            |r| r.get(0),
        )
        .optional()
        .map_err(map_sql)
    }

    pub fn set_team_owner(&self, user_id: &str) -> Result<(), TeamError> {
        let now = now_ms();
        let mut conn = self.lock_conn();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql)?;
        let created_ms: Option<i64> = tx
            .query_row(
                "SELECT created_at_ms FROM users WHERE id = ?1",
                params![user_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(map_sql)?;
        let Some(account_created_ms) = created_ms else {
            return Err(TeamError::NotFound(format!("user not found: {user_id}")));
        };
        tx.execute(
            "INSERT INTO team_state (singleton, owner_user_id, updated_at_ms) VALUES (1, ?1, ?2)
             ON CONFLICT(singleton) DO UPDATE SET owner_user_id = excluded.owner_user_id, updated_at_ms = excluded.updated_at_ms",
            params![user_id, now],
        )
        .map_err(map_sql)?;

        // Ensure owner is also in team_members
        let mid = format!("mem_{}", Uuid::now_v7().simple());
        tx.execute(
            "INSERT INTO team_members (membership_id, user_id, account_created_ms, revision, created_at_ms)
             VALUES (?1, ?2, ?3, 1, ?4)
             ON CONFLICT(user_id) DO UPDATE SET account_created_ms = excluded.account_created_ms",
            params![mid, user_id, account_created_ms, now],
        )
        .map_err(map_sql)?;
        tx.commit().map_err(map_sql)?;
        Ok(())
    }

    pub fn create_team_workspace(
        &self,
        actor_user_id: &str,
        label: &str,
        custom_root: Option<&str>,
    ) -> Result<TeamWorkspaceSummary, TeamError> {
        let label = label.trim();
        if label.is_empty() || label.len() > 120 {
            return Err(TeamError::InvalidInput(
                "workspace label must be 1..120 chars".into(),
            ));
        }
        let ws_id = format!("tws_{}", Uuid::now_v7().simple());
        let root_path = match custom_root.map(str::trim).filter(|s| !s.is_empty()) {
            Some(p) => PathBuf::from(p),
            None => self.team_workspaces_dir().join(&ws_id),
        };
        ensure_private_dir(&root_path)
            .map_err(|e| TeamError::Internal(format!("failed to create workspace dir: {e}")))?;
        let root_str = root_path.to_string_lossy().to_string();
        let now = now_ms();

        let mut conn = self.lock_conn();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql)?;
        require_owner_tx(&tx, actor_user_id)?;
        tx.execute(
            "INSERT INTO team_workspaces (workspace_id, label, root, created_by, created_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![ws_id, label, root_str, actor_user_id, now],
        )
        .map_err(map_sql)?;
        tx.commit().map_err(map_sql)?;

        Ok(TeamWorkspaceSummary {
            workspace_id: ws_id,
            label: label.to_string(),
            root: root_str,
            seat: TeamSeat::Owner,
            grant_revision: 1,
            created_at: ms_to_utc(now),
        })
    }

    pub fn get_team_workspace(
        &self,
        workspace_id: &str,
    ) -> Result<Option<(String, String, PathBuf, i64)>, TeamError> {
        let conn = self.lock_conn();
        conn.query_row(
            "SELECT workspace_id, label, root, created_at_ms FROM team_workspaces WHERE workspace_id = ?1",
            params![workspace_id],
            |r| {
                let root: String = r.get(2)?;
                Ok((r.get(0)?, r.get(1)?, PathBuf::from(root), r.get(3)?))
            },
        )
        .optional()
        .map_err(map_sql)
    }

    pub fn effective_grant_for_user(
        &self,
        actor: TeamActor<'_>,
        workspace_id: &str,
    ) -> Result<Option<EffectiveGrant>, TeamError> {
        let conn = self.lock_conn();
        let owner: Option<String> = conn
            .query_row(
                "SELECT owner_user_id FROM team_state WHERE singleton = 1",
                [],
                |r| r.get(0),
            )
            .optional()
            .map_err(map_sql)?;
        if owner.as_deref() == Some(actor.user_id) {
            let ws = conn
                .query_row(
                    "SELECT workspace_id, label, root FROM team_workspaces WHERE workspace_id = ?1",
                    params![workspace_id],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                        ))
                    },
                )
                .optional()
                .map_err(map_sql)?;
            return Ok(ws.map(|(wid, label, root)| EffectiveGrant {
                membership_id: "owner".into(),
                member_revision: 1,
                workspace_id: wid,
                workspace_label: label,
                workspace_root: PathBuf::from(root),
                seat: TeamSeat::Owner,
                grant_revision: 1,
            }));
        }

        let grant = conn
            .query_row(
                "SELECT m.membership_id, m.revision, w.workspace_id, w.label, w.root, g.seat, g.revision
                 FROM team_members m
                 JOIN team_grants g ON g.membership_id = m.membership_id
                 JOIN team_workspaces w ON w.workspace_id = g.workspace_id
                 WHERE m.user_id = ?1 AND m.account_created_ms = ?2 AND w.workspace_id = ?3",
                params![actor.user_id, actor.created_ms, workspace_id],
                |r| {
                    let seat_str: String = r.get(5)?;
                    let root: String = r.get(4)?;
                    Ok(EffectiveGrant {
                        membership_id: r.get(0)?,
                        member_revision: r.get(1)?,
                        workspace_id: r.get(2)?,
                        workspace_label: r.get(3)?,
                        workspace_root: PathBuf::from(root),
                        seat: TeamSeat::parse_grant(&seat_str).unwrap_or(TeamSeat::Reviewer),
                        grant_revision: r.get(6)?,
                    })
                },
            )
            .optional()
            .map_err(map_sql)?;
        Ok(grant)
    }

    pub fn list_team_workspaces_for_user(
        &self,
        actor: TeamActor<'_>,
    ) -> Result<Vec<TeamWorkspaceSummary>, TeamError> {
        let conn = self.lock_conn();
        let owner: Option<String> = conn
            .query_row(
                "SELECT owner_user_id FROM team_state WHERE singleton = 1",
                [],
                |r| r.get(0),
            )
            .optional()
            .map_err(map_sql)?;

        if owner.as_deref() == Some(actor.user_id) {
            let mut stmt = conn
                .prepare(
                    "SELECT workspace_id, label, root, created_at_ms
                     FROM team_workspaces ORDER BY created_at_ms ASC",
                )
                .map_err(map_sql)?;
            let rows = stmt
                .query_map([], |r| {
                    Ok(TeamWorkspaceSummary {
                        workspace_id: r.get(0)?,
                        label: r.get(1)?,
                        root: r.get(2)?,
                        seat: TeamSeat::Owner,
                        grant_revision: 1,
                        created_at: ms_to_utc(r.get(3)?),
                    })
                })
                .map_err(map_sql)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(map_sql)?;
            return Ok(rows);
        }

        let mut stmt = conn
            .prepare(
                "SELECT w.workspace_id, w.label, w.root, g.seat, g.revision, w.created_at_ms
                 FROM team_members m
                 JOIN team_grants g ON g.membership_id = m.membership_id
                 JOIN team_workspaces w ON w.workspace_id = g.workspace_id
                 WHERE m.user_id = ?1 AND m.account_created_ms = ?2
                 ORDER BY w.created_at_ms ASC",
            )
            .map_err(map_sql)?;
        let rows = stmt
            .query_map(params![actor.user_id, actor.created_ms], |r| {
                let seat_str: String = r.get(3)?;
                Ok(TeamWorkspaceSummary {
                    workspace_id: r.get(0)?,
                    label: r.get(1)?,
                    root: r.get(2)?,
                    seat: TeamSeat::parse_grant(&seat_str).unwrap_or(TeamSeat::Reviewer),
                    grant_revision: r.get(4)?,
                    created_at: ms_to_utc(r.get(5)?),
                })
            })
            .map_err(map_sql)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(map_sql)?;
        Ok(rows)
    }

    pub fn get_team_roster(&self, actor_user_id: &str) -> Result<TeamRosterResult, TeamError> {
        let now = now_ms();
        let conn = self.lock_conn();
        let owner: Option<String> = conn
            .query_row(
                "SELECT owner_user_id FROM team_state WHERE singleton = 1",
                [],
                |r| r.get(0),
            )
            .optional()
            .map_err(map_sql)?;
        if owner.as_deref() != Some(actor_user_id) {
            return Err(TeamError::NotOwner);
        }

        let mut ws_stmt = conn
            .prepare("SELECT workspace_id, label, root, created_at_ms FROM team_workspaces ORDER BY created_at_ms ASC")
            .map_err(map_sql)?;
        let workspaces = ws_stmt
            .query_map([], |r| {
                Ok(TeamWorkspaceSummary {
                    workspace_id: r.get(0)?,
                    label: r.get(1)?,
                    root: r.get(2)?,
                    seat: TeamSeat::Owner,
                    grant_revision: 1,
                    created_at: ms_to_utc(r.get(3)?),
                })
            })
            .map_err(map_sql)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(map_sql)?;

        let mut mem_stmt = conn
            .prepare(
                "SELECT m.membership_id, m.user_id, u.email, u.name, m.revision
                 FROM team_members m
                 JOIN users u ON u.id = m.user_id
                 ORDER BY m.created_at_ms ASC",
            )
            .map_err(map_sql)?;
        let raw_members = mem_stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                ))
            })
            .map_err(map_sql)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(map_sql)?;

        let mut members = Vec::with_capacity(raw_members.len());
        for (mid, uid, email, name, rev) in raw_members {
            let is_owner = owner.as_deref() == Some(uid.as_str());
            let mut g_stmt = conn
                .prepare(
                    "SELECT g.workspace_id, w.label, g.seat, g.revision
                     FROM team_grants g
                     JOIN team_workspaces w ON w.workspace_id = g.workspace_id
                     WHERE g.membership_id = ?1 ORDER BY w.created_at_ms ASC",
                )
                .map_err(map_sql)?;
            let grants = g_stmt
                .query_map(params![mid], |r| {
                    let seat_str: String = r.get(2)?;
                    Ok(TeamRosterGrant {
                        workspace_id: r.get(0)?,
                        workspace_label: r.get(1)?,
                        seat: TeamSeat::parse_grant(&seat_str).unwrap_or(TeamSeat::Reviewer),
                        revision: r.get(3)?,
                    })
                })
                .map_err(map_sql)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(map_sql)?;
            members.push(TeamMemberSummary {
                membership_id: mid,
                user_id: uid,
                email,
                name,
                is_owner,
                revision: rev,
                grants,
            });
        }

        let mut inv_stmt = conn
            .prepare(
                "SELECT i.invitation_id, i.email, i.workspace_id, w.label, i.seat, i.expires_at_ms, i.created_at_ms, i.accepted_at_ms, i.revoked_at_ms
                 FROM team_invitations i
                 JOIN team_workspaces w ON w.workspace_id = i.workspace_id
                 ORDER BY i.created_at_ms DESC",
            )
            .map_err(map_sql)?;
        let invitations = inv_stmt
            .query_map([], |r| {
                let seat_str: String = r.get(4)?;
                let expires_ms: i64 = r.get(5)?;
                let created_ms: i64 = r.get(6)?;
                let accepted_ms: Option<i64> = r.get(7)?;
                let revoked_ms: Option<i64> = r.get(8)?;
                Ok(TeamInvitationSummary {
                    invitation_id: r.get(0)?,
                    email: r.get(1)?,
                    workspace_id: r.get(2)?,
                    workspace_label: r.get(3)?,
                    seat: TeamSeat::parse_grant(&seat_str).unwrap_or(TeamSeat::Reviewer),
                    status: invitation_status(accepted_ms, revoked_ms, expires_ms, now).into(),
                    expires_at: ms_to_utc(expires_ms),
                    created_at: ms_to_utc(created_ms),
                })
            })
            .map_err(map_sql)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(map_sql)?;

        Ok(TeamRosterResult {
            owner_user_id: owner,
            workspaces,
            members,
            invitations,
        })
    }

    pub fn create_invitation(
        &self,
        actor_user_id: &str,
        email: &str,
        workspace_id: &str,
        seat: TeamSeat,
    ) -> Result<(TeamInvitationSummary, String), TeamError> {
        if seat == TeamSeat::Owner {
            return Err(TeamError::InvalidInput(
                "invitations can only grant editor or reviewer seats".into(),
            ));
        }
        let email = normalize_email(email).map_err(|e| TeamError::InvalidInput(e.to_string()))?;
        let inv_id = format!("inv_{}", Uuid::now_v7().simple());
        let token = generate_token();
        let token_hash = sha256_hex(&token);
        let now = now_ms();
        let expires = now + INVITE_TTL_MS;

        let mut conn = self.lock_conn();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql)?;
        require_owner_tx(&tx, actor_user_id)?;
        let ws_label: Option<String> = tx
            .query_row(
                "SELECT label FROM team_workspaces WHERE workspace_id = ?1",
                params![workspace_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(map_sql)?;
        let Some(workspace_label) = ws_label else {
            return Err(TeamError::NotFound(format!(
                "workspace not found: {workspace_id}"
            )));
        };
        tx.execute(
            "INSERT INTO team_invitations (invitation_id, token_hash, email, workspace_id, seat, invited_by, created_at_ms, expires_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![inv_id, token_hash, email, workspace_id, seat.as_str(), actor_user_id, now, expires],
        )
        .map_err(map_sql)?;
        tx.commit().map_err(map_sql)?;

        Ok((
            TeamInvitationSummary {
                invitation_id: inv_id,
                email,
                workspace_id: workspace_id.to_string(),
                workspace_label,
                seat,
                status: "pending".into(),
                expires_at: ms_to_utc(expires),
                created_at: ms_to_utc(now),
            },
            token,
        ))
    }

    pub fn preview_invitation(
        &self,
        token: &str,
    ) -> Result<TeamInvitationPreviewResult, TeamError> {
        let hash = sha256_hex(token.trim());
        let now = now_ms();
        let conn = self.lock_conn();
        let row = conn
            .query_row(
                "SELECT i.invitation_id, i.email, i.workspace_id, w.label, i.seat, i.expires_at_ms, i.accepted_at_ms, i.revoked_at_ms
                 FROM team_invitations i
                 JOIN team_workspaces w ON w.workspace_id = i.workspace_id
                 WHERE i.token_hash = ?1",
                params![hash],
                |r| {
                    let seat_str: String = r.get(4)?;
                    let expires_ms: i64 = r.get(5)?;
                    let accepted_ms: Option<i64> = r.get(6)?;
                    let revoked_ms: Option<i64> = r.get(7)?;
                    Ok(TeamInvitationPreviewResult {
                        invitation_id: r.get(0)?,
                        email: r.get(1)?,
                        workspace_id: r.get(2)?,
                        workspace_label: r.get(3)?,
                        seat: TeamSeat::parse_grant(&seat_str).unwrap_or(TeamSeat::Reviewer),
                        status: invitation_status(accepted_ms, revoked_ms, expires_ms, now).into(),
                        expires_at: ms_to_utc(expires_ms),
                    })
                },
            )
            .optional()
            .map_err(map_sql)?;
        row.ok_or_else(|| TeamError::NotFound("invitation not found".into()))
    }

    /// Return the email bound to a still-open invitation (for `POST /api/auth/invite`).
    pub fn open_invitation_email(&self, token: &str) -> Result<String, TeamError> {
        let preview = self.preview_invitation(token)?;
        match preview.status.as_str() {
            "pending" => Ok(preview.email),
            "accepted" => Err(TeamError::AlreadyAccepted),
            "revoked" => Err(TeamError::Revoked),
            "expired" => Err(TeamError::Expired),
            _ => Err(TeamError::NotFound("invitation not valid".into())),
        }
    }

    pub fn accept_invitation(
        &self,
        token: &str,
        actor: TeamActor<'_>,
        actor_email: &str,
    ) -> Result<EffectiveGrant, TeamError> {
        let hash = sha256_hex(token.trim());
        let actor_email =
            normalize_email(actor_email).map_err(|e| TeamError::InvalidInput(e.to_string()))?;
        let now = now_ms();

        let mut conn = self.lock_conn();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql)?;

        type InvitationRow = (
            String,
            String,
            String,
            String,
            i64,
            Option<i64>,
            Option<i64>,
        );
        let row: Option<InvitationRow> = tx
            .query_row(
                "SELECT invitation_id, email, workspace_id, seat, expires_at_ms, accepted_at_ms, revoked_at_ms
                 FROM team_invitations WHERE token_hash = ?1",
                params![hash],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                    ))
                },
            )
            .optional()
            .map_err(map_sql)?;

        let Some((inv_id, inv_email, ws_id, seat_str, expires_ms, accepted_ms, revoked_ms)) = row
        else {
            return Err(TeamError::NotFound("invitation not found".into()));
        };
        if revoked_ms.is_some() {
            return Err(TeamError::Revoked);
        }
        if accepted_ms.is_some() {
            return Err(TeamError::AlreadyAccepted);
        }
        if expires_ms <= now {
            return Err(TeamError::Expired);
        }
        if inv_email != actor_email {
            return Err(TeamError::WrongAccount);
        }

        let seat = TeamSeat::parse_grant(&seat_str).unwrap_or(TeamSeat::Reviewer);

        // Ensure membership row bound to (user_id, account_created_ms)
        let existing_mid: Option<(String, i64)> = tx
            .query_row(
                "SELECT membership_id, account_created_ms FROM team_members WHERE user_id = ?1",
                params![actor.user_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(map_sql)?;

        let membership_id = match existing_mid {
            Some((mid, created)) if created == actor.created_ms => mid,
            Some((stale_mid, _)) => {
                // Account was recreated with same id — wipe stale membership first
                tx.execute(
                    "DELETE FROM team_members WHERE membership_id = ?1",
                    params![stale_mid],
                )
                .map_err(map_sql)?;
                let mid = format!("mem_{}", Uuid::now_v7().simple());
                tx.execute(
                    "INSERT INTO team_members (membership_id, user_id, account_created_ms, revision, created_at_ms)
                     VALUES (?1, ?2, ?3, 1, ?4)",
                    params![mid, actor.user_id, actor.created_ms, now],
                )
                .map_err(map_sql)?;
                mid
            }
            None => {
                let mid = format!("mem_{}", Uuid::now_v7().simple());
                tx.execute(
                    "INSERT INTO team_members (membership_id, user_id, account_created_ms, revision, created_at_ms)
                     VALUES (?1, ?2, ?3, 1, ?4)",
                    params![mid, actor.user_id, actor.created_ms, now],
                )
                .map_err(map_sql)?;
                mid
            }
        };

        tx.execute(
            "INSERT INTO team_grants (membership_id, workspace_id, seat, revision, updated_at_ms)
             VALUES (?1, ?2, ?3, 1, ?4)
             ON CONFLICT(membership_id, workspace_id) DO UPDATE SET
               seat = excluded.seat,
               revision = team_grants.revision + 1,
               updated_at_ms = excluded.updated_at_ms",
            params![membership_id, ws_id, seat.as_str(), now],
        )
        .map_err(map_sql)?;

        tx.execute(
            "UPDATE team_invitations SET accepted_at_ms = ?2 WHERE invitation_id = ?1",
            params![inv_id, now],
        )
        .map_err(map_sql)?;

        tx.commit().map_err(map_sql)?;
        drop(conn);

        self.effective_grant_for_user(actor, &ws_id)?
            .ok_or_else(|| TeamError::Internal("grant missing after accept".into()))
    }

    pub fn revoke_invitation(
        &self,
        actor_user_id: &str,
        invitation_id: &str,
    ) -> Result<(), TeamError> {
        let now = now_ms();
        let mut conn = self.lock_conn();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql)?;
        require_owner_tx(&tx, actor_user_id)?;
        let changed = tx
            .execute(
                "UPDATE team_invitations SET revoked_at_ms = ?2 WHERE invitation_id = ?1 AND accepted_at_ms IS NULL",
                params![invitation_id, now],
            )
            .map_err(map_sql)?;
        tx.commit().map_err(map_sql)?;
        if changed == 0 {
            return Err(TeamError::NotFound("pending invitation not found".into()));
        }
        Ok(())
    }

    pub fn resend_invitation(
        &self,
        actor_user_id: &str,
        invitation_id: &str,
    ) -> Result<(TeamInvitationSummary, String), TeamError> {
        let now = now_ms();
        let new_token = generate_token();
        let new_hash = sha256_hex(&new_token);
        let new_expires = now + INVITE_TTL_MS;

        let mut conn = self.lock_conn();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql)?;
        require_owner_tx(&tx, actor_user_id)?;
        type InvitationRow = (
            String,
            String,
            String,
            String,
            i64,
            Option<i64>,
            Option<i64>,
        );
        let row: Option<InvitationRow> = tx
            .query_row(
                "SELECT i.email, i.workspace_id, w.label, i.seat, i.created_at_ms, i.accepted_at_ms, i.revoked_at_ms
                 FROM team_invitations i
                 JOIN team_workspaces w ON w.workspace_id = i.workspace_id
                 WHERE i.invitation_id = ?1",
                params![invitation_id],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                    ))
                },
            )
            .optional()
            .map_err(map_sql)?;
        let Some((email, ws_id, ws_label, seat_str, created_ms, accepted_ms, revoked_ms)) = row
        else {
            return Err(TeamError::NotFound("invitation not found".into()));
        };
        if accepted_ms.is_some() {
            return Err(TeamError::AlreadyAccepted);
        }
        if revoked_ms.is_some() {
            return Err(TeamError::Revoked);
        }
        tx.execute(
            "UPDATE team_invitations SET token_hash = ?2, expires_at_ms = ?3 WHERE invitation_id = ?1",
            params![invitation_id, new_hash, new_expires],
        )
        .map_err(map_sql)?;
        tx.commit().map_err(map_sql)?;

        Ok((
            TeamInvitationSummary {
                invitation_id: invitation_id.to_string(),
                email,
                workspace_id: ws_id,
                workspace_label: ws_label,
                seat: TeamSeat::parse_grant(&seat_str).unwrap_or(TeamSeat::Reviewer),
                status: "pending".into(),
                expires_at: ms_to_utc(new_expires),
                created_at: ms_to_utc(created_ms),
            },
            new_token,
        ))
    }

    pub fn set_member_seat(
        &self,
        actor_user_id: &str,
        target_user_id: &str,
        workspace_id: &str,
        seat: TeamSeat,
        expected_revision: Option<i64>,
    ) -> Result<i64, TeamError> {
        if seat == TeamSeat::Owner {
            return Err(TeamError::InvalidInput(
                "use team/owner/set to change owner".into(),
            ));
        }
        let now = now_ms();
        let mut conn = self.lock_conn();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql)?;
        require_owner_tx(&tx, actor_user_id)?;

        let mid: Option<String> = tx
            .query_row(
                "SELECT membership_id FROM team_members WHERE user_id = ?1",
                params![target_user_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(map_sql)?;
        let Some(membership_id) = mid else {
            return Err(TeamError::NotFound("member not found".into()));
        };

        let cur_rev: Option<i64> = tx
            .query_row(
                "SELECT revision FROM team_grants WHERE membership_id = ?1 AND workspace_id = ?2",
                params![membership_id, workspace_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(map_sql)?;

        if let Some(exp) = expected_revision
            && cur_rev.unwrap_or(0) != exp
        {
            return Err(TeamError::Conflict(format!(
                "seat grant revision mismatch: expected {exp}, actual {}",
                cur_rev.unwrap_or(0)
            )));
        }

        let new_rev = cur_rev.unwrap_or(0) + 1;
        tx.execute(
            "INSERT INTO team_grants (membership_id, workspace_id, seat, revision, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(membership_id, workspace_id) DO UPDATE SET
               seat = excluded.seat,
               revision = excluded.revision,
               updated_at_ms = excluded.updated_at_ms",
            params![membership_id, workspace_id, seat.as_str(), new_rev, now],
        )
        .map_err(map_sql)?;
        tx.execute(
            "UPDATE team_members SET revision = revision + 1 WHERE membership_id = ?1",
            params![membership_id],
        )
        .map_err(map_sql)?;
        tx.commit().map_err(map_sql)?;
        Ok(new_rev)
    }

    pub fn remove_member(
        &self,
        actor_user_id: &str,
        target_user_id: &str,
        expected_revision: Option<i64>,
    ) -> Result<(), TeamError> {
        let mut conn = self.lock_conn();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql)?;
        require_owner_tx(&tx, actor_user_id)?;
        if current_owner_tx(&tx)?.as_deref() == Some(target_user_id) {
            return Err(TeamError::CannotRemoveOwner);
        }

        let row: Option<(String, i64)> = tx
            .query_row(
                "SELECT membership_id, revision FROM team_members WHERE user_id = ?1",
                params![target_user_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(map_sql)?;
        let Some((mid, rev)) = row else {
            return Err(TeamError::NotFound("member not found".into()));
        };
        if let Some(exp) = expected_revision
            && rev != exp
        {
            return Err(TeamError::Conflict(format!(
                "member revision mismatch: expected {exp}, actual {rev}"
            )));
        }
        tx.execute(
            "DELETE FROM team_members WHERE membership_id = ?1",
            params![mid],
        )
        .map_err(map_sql)?;
        tx.commit().map_err(map_sql)?;
        Ok(())
    }

    pub fn is_team_member(&self, user_id: &str) -> Result<bool, TeamError> {
        let conn = self.lock_conn();
        let exists: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM team_members WHERE user_id = ?1",
                params![user_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(map_sql)?;
        Ok(exists.is_some())
    }
}

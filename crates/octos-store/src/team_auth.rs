//! Durable SQLite store for opt-in team workspaces, memberships, and workspace grants (N175).
//! All mutations execute inside SQLite `IMMEDIATE` transactions; memberships are bound to
//! `(tenant_id, user_id, account_created_ms)` so recreated accounts never inherit prior grants.
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use chrono::{DateTime, Utc};
use eyre::{Result, WrapErr, ensure};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::team_audit::{
    TeamAuditInput, configured_audit_retention_days, insert_audit_tx, prune_expired_audit_tx,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TeamSeat {
    Owner,
    Editor,
    Reviewer,
}

impl TeamSeat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Editor => "editor",
            Self::Reviewer => "reviewer",
        }
    }

    pub fn parse_grant(raw: &str) -> Option<Self> {
        match raw {
            "editor" => Some(Self::Editor),
            "reviewer" => Some(Self::Reviewer),
            _ => None,
        }
    }

    pub fn can_write(self) -> bool {
        matches!(self, Self::Owner | Self::Editor)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamWorkspace {
    pub workspace_id: String,
    pub label: String,
    pub root: PathBuf,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveGrant {
    pub membership_id: String,
    pub member_revision: i64,
    pub workspace_id: String,
    pub workspace_label: String,
    pub workspace_root: PathBuf,
    pub seat: TeamSeat,
    pub grant_revision: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RosterGrant {
    pub workspace_id: String,
    pub workspace_label: String,
    pub seat: TeamSeat,
    pub revision: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TeamAuthError {
    NotOwner,
    OwnerAlreadySet,
    CannotRemoveOwner,
    InvalidInput(String),
    NotFound(String),
    WrongAccount,
    Expired,
    Revoked,
    AlreadyAccepted,
    /// Conditional write lost the race: the roster revision the client
    /// submitted no longer matches the server's current state.
    Conflict(String),
    Internal(String),
}

impl std::fmt::Display for TeamAuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotOwner => write!(f, "team owner authority required"),
            Self::OwnerAlreadySet => write!(f, "a team owner is already designated"),
            Self::CannotRemoveOwner => write!(f, "cannot remove the team owner"),
            Self::InvalidInput(m) | Self::NotFound(m) | Self::Internal(m) => f.write_str(m),
            Self::WrongAccount => write!(f, "invitation belongs to a different account"),
            Self::Expired => write!(f, "invitation has expired"),
            Self::Revoked => write!(f, "invitation was revoked"),
            Self::AlreadyAccepted => write!(f, "invitation has already been accepted"),
            Self::Conflict(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for TeamAuthError {}

pub struct TeamStore {
    connection: Mutex<Connection>,
    roots_dir: PathBuf,
    tenant_id: String,
}

pub fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

pub fn ts_to_utc(ms: i64) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(ms).unwrap_or_else(Utc::now)
}

pub fn normalize_email(raw: &str) -> Result<String, TeamAuthError> {
    let email = raw.trim().to_ascii_lowercase();
    let Some((local, domain)) = email.split_once('@') else {
        return Err(TeamAuthError::InvalidInput(
            "valid email is required".into(),
        ));
    };
    if local.is_empty() || domain.is_empty() || domain.contains('@') || email.len() > 254 {
        return Err(TeamAuthError::InvalidInput(
            "valid email is required".into(),
        ));
    }
    Ok(email)
}

pub fn map_sql(err: rusqlite::Error) -> TeamAuthError {
    TeamAuthError::Internal(err.to_string())
}

fn ensure_private_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).wrap_err_with(|| format!("create team dir {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

impl TeamStore {
    pub fn open(team_dir: &Path, tenant_id: impl Into<String>) -> Result<Self> {
        ensure_private_dir(team_dir)?;
        let roots_dir = team_dir.join("roots");
        ensure_private_dir(&roots_dir)?;
        let db_path = team_dir.join("team.sqlite");
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        if let Err(err) = opts.open(&db_path)
            && err.kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(err).wrap_err("prepare team sqlite database");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta = db_path.symlink_metadata()?;
            ensure!(
                meta.is_file() && meta.permissions().mode() & 0o077 == 0,
                "team database must be a private regular file"
            );
        }
        let mut db = Connection::open_with_flags(
            &db_path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        ensure!(
            !db.is_readonly(rusqlite::MAIN_DB)?,
            "team database is read-only"
        );
        db.busy_timeout(Duration::from_secs(5))?;
        db.execute_batch(
            "PRAGMA foreign_keys=ON; PRAGMA secure_delete=ON;
             CREATE TABLE IF NOT EXISTS team_members (
                 id TEXT PRIMARY KEY, tenant_id TEXT NOT NULL, user_id TEXT NOT NULL,
                 account_created_ms INTEGER NOT NULL, email TEXT NOT NULL,
                 is_owner INTEGER NOT NULL DEFAULT 0, status TEXT NOT NULL,
                 revision INTEGER NOT NULL DEFAULT 1, created_ms INTEGER NOT NULL, removed_ms INTEGER
             );
             CREATE UNIQUE INDEX IF NOT EXISTS team_members_active_account
                 ON team_members(tenant_id, user_id, account_created_ms) WHERE status = 'active';
             CREATE TABLE IF NOT EXISTS team_workspaces (
                 id TEXT PRIMARY KEY, tenant_id TEXT NOT NULL, label TEXT NOT NULL,
                 created_by_member_id TEXT NOT NULL, created_ms INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS team_grants (
                 membership_id TEXT NOT NULL REFERENCES team_members(id) ON DELETE CASCADE,
                 workspace_id TEXT NOT NULL REFERENCES team_workspaces(id) ON DELETE CASCADE,
                 seat TEXT NOT NULL, revision INTEGER NOT NULL DEFAULT 1, updated_ms INTEGER NOT NULL,
                 PRIMARY KEY (membership_id, workspace_id)
             );
             CREATE TABLE IF NOT EXISTS team_invitations (
                 id TEXT PRIMARY KEY, tenant_id TEXT NOT NULL, token_digest BLOB NOT NULL UNIQUE,
                 recipient_email TEXT NOT NULL,
                 workspace_id TEXT NOT NULL REFERENCES team_workspaces(id) ON DELETE CASCADE,
                 seat TEXT NOT NULL, issuer_member_id TEXT NOT NULL REFERENCES team_members(id),
                 created_ms INTEGER NOT NULL, expires_ms INTEGER NOT NULL, state TEXT NOT NULL,
                 accepted_by_member_id TEXT, accepted_ms INTEGER, revoked_ms INTEGER
             );
             CREATE INDEX IF NOT EXISTS team_inv_open_lookup
                 ON team_invitations(tenant_id, recipient_email, workspace_id, state);
             CREATE TABLE IF NOT EXISTS team_ownership_transfers (
                 id TEXT PRIMARY KEY, tenant_id TEXT NOT NULL,
                 from_member_id TEXT NOT NULL REFERENCES team_members(id),
                 to_member_id TEXT NOT NULL REFERENCES team_members(id),
                 state TEXT NOT NULL, created_ms INTEGER NOT NULL,
                 expires_ms INTEGER NOT NULL, resolved_ms INTEGER
             );
             CREATE UNIQUE INDEX IF NOT EXISTS team_ownership_one_pending
                 ON team_ownership_transfers(tenant_id) WHERE state = 'pending';
             CREATE TABLE IF NOT EXISTS team_audit_log (
                 id TEXT PRIMARY KEY, tenant_id TEXT NOT NULL, ts_ms INTEGER NOT NULL,
                 actor_user_id TEXT NOT NULL, actor_member_id TEXT, workspace_id TEXT,
                 action TEXT NOT NULL, target_id TEXT, outcome TEXT NOT NULL,
                 reason_kind TEXT, correlation_id TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS team_audit_tenant_ts
                 ON team_audit_log(tenant_id, ts_ms DESC);
             CREATE INDEX IF NOT EXISTS team_audit_ws_ts
                 ON team_audit_log(tenant_id, workspace_id, ts_ms DESC);",
        )?;
        db.execute_batch(crate::team_spend::TEAM_SPEND_SCHEMA_SQL)?;
        // Upgrade cleanup: an `open` invitation may remain open only if it is
        // the latest row (across ALL states: open, accepted, revoked, expired)
        // for `(tenant_id, recipient_email, workspace_id)`. Revoke any older
        // superseded `open` rows atomically before enforcing the unique index.
        let now = now_ms();
        let tenant_id = tenant_id.into();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE team_invitations
             SET state = 'revoked', revoked_ms = COALESCE(revoked_ms, ?1)
             WHERE state = 'open' AND rowid NOT IN (
                 SELECT MAX(rowid) FROM team_invitations
                 GROUP BY tenant_id, recipient_email, workspace_id
             )",
            params![now],
        )?;
        tx.execute(
            "CREATE UNIQUE INDEX IF NOT EXISTS team_inv_one_open_per_recipient_ws
             ON team_invitations(tenant_id, recipient_email, workspace_id)
             WHERE state = 'open'",
            [],
        )?;
        let _ = prune_expired_audit_tx(&tx, &tenant_id, now, configured_audit_retention_days());
        tx.commit()?;
        let roots_dir = std::fs::canonicalize(&roots_dir).unwrap_or(roots_dir);
        Ok(Self {
            connection: Mutex::new(db),
            roots_dir,
            tenant_id,
        })
    }

    /// Open an already-existing team SQLite store without creating directories,
    /// files, or tables. Returns `Ok(None)` strictly when `team.sqlite` does not
    /// exist (`NotFound`), and fails closed on permission, symlink, mode, or I/O
    /// errors so disabled deployments never silently skip team revocation.
    pub fn open_existing(team_dir: &Path, tenant_id: impl Into<String>) -> Result<Option<Self>> {
        let db_path = team_dir.join("team.sqlite");
        let meta = match db_path.symlink_metadata() {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(err).wrap_err_with(|| format!("stat team db {}", db_path.display()));
            }
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            ensure!(
                meta.is_file() && meta.permissions().mode() & 0o077 == 0,
                "team database must be a private regular file"
            );
        }
        #[cfg(not(unix))]
        ensure!(meta.is_file(), "team database must be a regular file");
        let db = Connection::open_with_flags(
            &db_path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        ensure!(
            !db.is_readonly(rusqlite::MAIN_DB)?,
            "team database is read-only"
        );
        db.busy_timeout(Duration::from_secs(5))?;
        db.execute_batch("PRAGMA foreign_keys=ON; PRAGMA secure_delete=ON;")?;
        let roots_dir = team_dir.join("roots");
        let roots_dir = std::fs::canonicalize(&roots_dir).unwrap_or(roots_dir);
        Ok(Some(Self {
            connection: Mutex::new(db),
            roots_dir,
            tenant_id: tenant_id.into(),
        }))
    }

    pub fn roots_dir(&self) -> &Path {
        &self.roots_dir
    }

    pub fn tenant_id(&self) -> &str {
        &self.tenant_id
    }

    pub fn tx<T>(
        &self,
        f: impl FnOnce(&Transaction<'_>) -> Result<T, TeamAuthError>,
    ) -> Result<T, TeamAuthError> {
        let mut db = self
            .connection
            .lock()
            .map_err(|_| TeamAuthError::Internal("team store lock poisoned".into()))?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql)?;
        let out = f(&tx)?;
        tx.commit().map_err(map_sql)?;
        Ok(out)
    }

    pub fn active_member(
        tx: &Transaction<'_>,
        tenant_id: &str,
        user_id: &str,
        account_created_ms: i64,
    ) -> Result<Option<(String, bool, i64)>, TeamAuthError> {
        tx.query_row(
            "SELECT id, is_owner, revision FROM team_members
             WHERE tenant_id = ?1 AND user_id = ?2 AND account_created_ms = ?3 AND status = 'active'",
            params![tenant_id, user_id, account_created_ms],
            |r| Ok((r.get(0)?, r.get::<_, i64>(1)? != 0, r.get(2)?)),
        )
        .optional()
        .map_err(map_sql)
    }

    pub fn require_owner(
        tx: &Transaction<'_>,
        tenant_id: &str,
        user_id: &str,
        account_created_ms: i64,
    ) -> Result<String, TeamAuthError> {
        match Self::active_member(tx, tenant_id, user_id, account_created_ms)? {
            Some((id, true, _)) => Ok(id),
            _ => Err(TeamAuthError::NotOwner),
        }
    }

    pub fn is_active_owner_id(
        tx: &Transaction<'_>,
        member_id: &str,
    ) -> Result<bool, TeamAuthError> {
        Ok(tx
            .query_row(
                "SELECT 1 FROM team_members WHERE id = ?1 AND status = 'active' AND is_owner = 1",
                params![member_id],
                |_| Ok(()),
            )
            .optional()
            .map_err(map_sql)?
            .is_some())
    }

    pub fn member_grants(
        tx: &Transaction<'_>,
        membership_id: &str,
    ) -> Result<Vec<RosterGrant>, TeamAuthError> {
        let mut stmt = tx
            .prepare(
                "SELECT g.workspace_id, w.label, g.seat, g.revision
                 FROM team_grants g JOIN team_workspaces w ON w.id = g.workspace_id
                 WHERE g.membership_id = ?1 ORDER BY w.created_ms ASC",
            )
            .map_err(map_sql)?;
        let rows = stmt
            .query_map(params![membership_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })
            .map_err(map_sql)?;
        let mut out = Vec::new();
        for row in rows {
            let (workspace_id, workspace_label, seat_raw, revision) = row.map_err(map_sql)?;
            if let Some(seat) = TeamSeat::parse_grant(&seat_raw) {
                out.push(RosterGrant {
                    workspace_id,
                    workspace_label,
                    seat,
                    revision,
                });
            }
        }
        Ok(out)
    }

    pub fn designate_owner(
        &self,
        user_id: &str,
        account_created_ms: i64,
        email: &str,
    ) -> Result<(String, i64), TeamAuthError> {
        let email = normalize_email(email)?;
        let now = now_ms();
        self.tx(|tx| {
            let existing = tx
                .query_row(
                    "SELECT id, user_id, account_created_ms, revision FROM team_members
                     WHERE tenant_id = ?1 AND status = 'active' AND is_owner = 1",
                    params![&self.tenant_id],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, i64>(2)?,
                            r.get::<_, i64>(3)?,
                        ))
                    },
                )
                .optional()
                .map_err(map_sql)?;
            if let Some((id, uid, created, rev)) = existing {
                return if uid == user_id && created == account_created_ms {
                    Ok((id, rev))
                } else {
                    Err(TeamAuthError::OwnerAlreadySet)
                };
            }
            if let Some((id, _, rev)) =
                Self::active_member(tx, &self.tenant_id, user_id, account_created_ms)?
            {
                let next_rev = rev + 1;
                tx.execute(
                    "UPDATE team_members SET is_owner = 1, email = ?1, revision = ?2 WHERE id = ?3",
                    params![email, next_rev, &id],
                )
                .map_err(map_sql)?;
                tx.execute(
                    "DELETE FROM team_grants WHERE membership_id = ?1",
                    params![&id],
                )
                .map_err(map_sql)?;
                insert_audit_tx(
                    tx,
                    &self.tenant_id,
                    now,
                    TeamAuditInput::allowed(user_id, Some(&id), None, "owner.set", Some(&id)),
                )?;
                return Ok((id, next_rev));
            }
            let id = format!("mem_{}", Uuid::new_v4().simple());
            tx.execute(
                "INSERT INTO team_members
                 (id, tenant_id, user_id, account_created_ms, email, is_owner, status, revision, created_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, 1, 'active', 1, ?6)",
                params![&id, &self.tenant_id, user_id, account_created_ms, email, now],
            )
            .map_err(map_sql)?;
            insert_audit_tx(
                tx,
                &self.tenant_id,
                now,
                TeamAuditInput::allowed(user_id, Some(&id), None, "owner.set", Some(&id)),
            )?;
            Ok((id, 1))
        })
    }

    pub fn create_workspace(
        &self,
        owner_user_id: &str,
        owner_created_ms: i64,
        label: &str,
    ) -> Result<TeamWorkspace, TeamAuthError> {
        let label = label.trim();
        if label.is_empty() || label.len() > 120 {
            return Err(TeamAuthError::InvalidInput(
                "workspace label must be 1..120 characters".into(),
            ));
        }
        let now = now_ms();
        let workspace_id = format!("tws_{}", Uuid::new_v4().simple());
        let root = self.roots_dir.join(&workspace_id);
        self.tx(|tx| {
            let owner_id =
                Self::require_owner(tx, &self.tenant_id, owner_user_id, owner_created_ms)?;
            ensure_private_dir(&root).map_err(|e| TeamAuthError::Internal(e.to_string()))?;
            tx.execute(
                "INSERT INTO team_workspaces (id, tenant_id, label, created_by_member_id, created_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![&workspace_id, &self.tenant_id, label, &owner_id, now],
            )
            .map_err(map_sql)?;
            insert_audit_tx(
                tx,
                &self.tenant_id,
                now,
                TeamAuditInput::allowed(
                    owner_user_id,
                    Some(&owner_id),
                    Some(&workspace_id),
                    "workspace.create",
                    Some(&workspace_id),
                ),
            )?;
            Ok(())
        })?;
        Ok(TeamWorkspace {
            workspace_id,
            label: label.to_owned(),
            root: std::fs::canonicalize(&root).unwrap_or(root),
            created_at: ts_to_utc(now),
        })
    }

    pub fn workspace_for_path(&self, path: &Path) -> Option<String> {
        let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let first = canonical
            .strip_prefix(&self.roots_dir)
            .ok()?
            .components()
            .next()?
            .as_os_str()
            .to_str()?;
        first.starts_with("tws_").then(|| first.to_owned())
    }

    pub fn workspace_root(&self, workspace_id: &str) -> Option<PathBuf> {
        if !workspace_id.starts_with("tws_")
            || workspace_id.contains(['/', '\\'])
            || workspace_id.contains("..")
        {
            return None;
        }
        std::fs::canonicalize(self.roots_dir.join(workspace_id))
            .ok()
            .filter(|p| p.starts_with(&self.roots_dir))
    }

    pub fn resolve_grant(
        &self,
        user_id: &str,
        account_created_ms: i64,
        workspace_id: &str,
    ) -> Result<Option<EffectiveGrant>, TeamAuthError> {
        self.tx(|tx| {
            let Some((member_id, is_owner, member_rev)) =
                Self::active_member(tx, &self.tenant_id, user_id, account_created_ms)?
            else {
                return Ok(None);
            };
            let Some(label) = tx
                .query_row(
                    "SELECT label FROM team_workspaces WHERE id = ?1 AND tenant_id = ?2",
                    params![workspace_id, &self.tenant_id],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .map_err(map_sql)?
            else {
                return Ok(None);
            };
            let workspace_root = self
                .workspace_root(workspace_id)
                .unwrap_or_else(|| self.roots_dir.join(workspace_id));
            if is_owner {
                return Ok(Some(EffectiveGrant {
                    membership_id: member_id,
                    member_revision: member_rev,
                    workspace_id: workspace_id.to_owned(),
                    workspace_label: label,
                    workspace_root,
                    seat: TeamSeat::Owner,
                    grant_revision: member_rev,
                }));
            }
            let Some((seat_raw, grant_rev)) = tx
                .query_row(
                    "SELECT seat, revision FROM team_grants WHERE membership_id = ?1 AND workspace_id = ?2",
                    params![&member_id, workspace_id],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
                )
                .optional()
                .map_err(map_sql)?
            else {
                return Ok(None);
            };
            Ok(TeamSeat::parse_grant(&seat_raw).map(|seat| EffectiveGrant {
                membership_id: member_id,
                member_revision: member_rev,
                workspace_id: workspace_id.to_owned(),
                workspace_label: label,
                workspace_root,
                seat,
                grant_revision: grant_rev,
            }))
        })
    }

    /// Active `(user_id, account_created_ms)` accounts that currently hold a
    /// writable seat (`Owner` or `Editor`) on `workspace_id`.
    pub fn active_writable_accounts(
        &self,
        workspace_id: &str,
    ) -> Result<Vec<(String, i64)>, TeamAuthError> {
        self.tx(|tx| {
            let exists = tx
                .query_row(
                    "SELECT 1 FROM team_workspaces WHERE id = ?1 AND tenant_id = ?2",
                    params![workspace_id, &self.tenant_id],
                    |_| Ok(()),
                )
                .optional()
                .map_err(map_sql)?
                .is_some();
            if !exists {
                return Ok(Vec::new());
            }
            let mut stmt = tx
                .prepare(
                    "SELECT m.user_id, m.account_created_ms
                     FROM team_members m
                     LEFT JOIN team_grants g
                       ON g.membership_id = m.id AND g.workspace_id = ?2
                     WHERE m.tenant_id = ?1
                       AND m.status = 'active'
                       AND (m.is_owner = 1 OR g.seat = 'editor')
                     ORDER BY m.created_ms ASC",
                )
                .map_err(map_sql)?;
            let rows = stmt
                .query_map(params![&self.tenant_id, workspace_id], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                })
                .map_err(map_sql)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(map_sql)
        })
    }

    pub fn list_grants_for_account(
        &self,
        user_id: &str,
        account_created_ms: i64,
    ) -> Result<Vec<EffectiveGrant>, TeamAuthError> {
        self.tx(|tx| {
            let Some((member_id, is_owner, member_rev)) =
                Self::active_member(tx, &self.tenant_id, user_id, account_created_ms)?
            else {
                return Ok(Vec::new());
            };
            if is_owner {
                let mut stmt = tx
                    .prepare(
                        "SELECT id, label FROM team_workspaces WHERE tenant_id = ?1 ORDER BY created_ms ASC",
                    )
                    .map_err(map_sql)?;
                let rows = stmt
                    .query_map(params![&self.tenant_id], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    })
                    .map_err(map_sql)?;
                return rows
                    .map(|row| {
                        let (ws_id, label) = row.map_err(map_sql)?;
                        let workspace_root = self
                            .workspace_root(&ws_id)
                            .unwrap_or_else(|| self.roots_dir.join(&ws_id));
                        Ok(EffectiveGrant {
                            membership_id: member_id.clone(),
                            member_revision: member_rev,
                            workspace_id: ws_id,
                            workspace_label: label,
                            workspace_root,
                            seat: TeamSeat::Owner,
                            grant_revision: member_rev,
                        })
                    })
                    .collect();
            }
            Ok(Self::member_grants(tx, &member_id)?
                .into_iter()
                .map(|g| EffectiveGrant {
                    membership_id: member_id.clone(),
                    member_revision: member_rev,
                    workspace_root: self
                        .workspace_root(&g.workspace_id)
                        .unwrap_or_else(|| self.roots_dir.join(&g.workspace_id)),
                    workspace_id: g.workspace_id,
                    workspace_label: g.workspace_label,
                    seat: g.seat,
                    grant_revision: g.revision,
                })
                .collect())
        })
    }
}

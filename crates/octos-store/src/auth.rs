//! Users, session tokens, one-time login links, and admin bootstrap token storage.

use chrono::{DateTime, Utc};
use eyre::{Result, eyre};
use octos_ui_protocol::{UserRecord, UserRole};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use uuid::Uuid;

use crate::{Store, ct_eq, generate_token, ms_to_utc, normalize_email, now_ms, sha256_hex};

const META_ADMIN_TOKEN_HASH: &str = "admin_token_hash";
const META_SIGNING_SECRET: &str = "preview_signing_secret";

#[derive(Debug, Clone)]
pub struct AuthSessionRecord {
    pub user_id: String,
    pub role: UserRole,
    pub is_admin_token: bool,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    NotFound(String),
    AlreadyExists(String),
    InvalidInput(String),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(m) | Self::AlreadyExists(m) | Self::InvalidInput(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for StoreError {}

fn row_to_user(row: &rusqlite::Row<'_>) -> rusqlite::Result<UserRecord> {
    let role_str: String = row.get(3)?;
    let created_ms: i64 = row.get(4)?;
    let last_login_ms: Option<i64> = row.get(5)?;
    Ok(UserRecord {
        id: row.get(0)?,
        email: row.get(1)?,
        name: row.get(2)?,
        role: UserRole::parse(&role_str).unwrap_or(UserRole::User),
        created_at: ms_to_utc(created_ms),
        last_login_at: last_login_ms.map(ms_to_utc),
    })
}

impl Store {
    // -----------------------------------------------------------------------
    // Users
    // -----------------------------------------------------------------------

    pub fn create_user(&self, email: &str, name: &str, role: UserRole) -> Result<UserRecord> {
        let email = normalize_email(email)?;
        let name = if name.trim().is_empty() {
            email.split('@').next().unwrap_or("User").to_string()
        } else {
            name.trim().to_string()
        };
        let id = format!("usr_{}", Uuid::now_v7().simple());
        let now = now_ms();
        let conn = self.lock_conn();
        conn.execute(
            "INSERT INTO users (id, email, name, role, created_at_ms, last_login_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, NULL)",
            params![id, email, name, role.as_str(), now],
        )
        .map_err(|e| eyre!("failed to create user: {e}"))?;

        Ok(UserRecord {
            id,
            email,
            name,
            role,
            created_at: ms_to_utc(now),
            last_login_at: None,
        })
    }

    pub fn ensure_user_with_id(
        &self,
        id: &str,
        email: &str,
        name: &str,
        role: UserRole,
    ) -> Result<UserRecord> {
        if let Some(existing) = self.get_user(id)? {
            return Ok(existing);
        }
        let email = normalize_email(email)?;
        let now = now_ms();
        let conn = self.lock_conn();
        conn.execute(
            "INSERT OR IGNORE INTO users (id, email, name, role, created_at_ms, last_login_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, NULL)",
            params![id, email, name.trim(), role.as_str(), now],
        )?;
        drop(conn);
        self.get_user(id)?
            .ok_or_else(|| eyre!("failed to ensure user {id}"))
    }

    pub fn get_user(&self, id: &str) -> Result<Option<UserRecord>> {
        let conn = self.read_conn();
        let user = conn
            .query_row(
                "SELECT id, email, name, role, created_at_ms, last_login_at_ms
                 FROM users WHERE id = ?1",
                params![id],
                row_to_user,
            )
            .optional()?;
        Ok(user)
    }

    pub fn get_user_by_email(&self, email: &str) -> Result<Option<UserRecord>> {
        let Ok(email) = normalize_email(email) else {
            return Ok(None);
        };
        let conn = self.read_conn();
        let user = conn
            .query_row(
                "SELECT id, email, name, role, created_at_ms, last_login_at_ms
                 FROM users WHERE email = ?1",
                params![email],
                row_to_user,
            )
            .optional()?;
        Ok(user)
    }

    pub fn list_users(&self) -> Result<Vec<UserRecord>> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT id, email, name, role, created_at_ms, last_login_at_ms
             FROM users ORDER BY created_at_ms ASC",
        )?;
        let rows = stmt
            .query_map([], row_to_user)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn update_user_role(&self, id: &str, role: UserRole) -> Result<Option<UserRecord>> {
        let conn = self.lock_conn();
        let changed = conn.execute(
            "UPDATE users SET role = ?2 WHERE id = ?1",
            params![id, role.as_str()],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        conn.execute(
            "UPDATE auth_sessions SET role = ?2 WHERE user_id = ?1",
            params![id, role.as_str()],
        )?;
        drop(conn);
        self.get_user(id)
    }

    pub fn touch_user_login(&self, id: &str) -> Result<()> {
        let conn = self.lock_conn();
        conn.execute(
            "UPDATE users SET last_login_at_ms = ?2 WHERE id = ?1",
            params![id, now_ms()],
        )?;
        Ok(())
    }

    pub fn delete_user(&self, id: &str) -> Result<bool> {
        let conn = self.lock_conn();
        conn.execute("DELETE FROM auth_sessions WHERE user_id = ?1", params![id])?;
        conn.execute("DELETE FROM team_members WHERE user_id = ?1", params![id])?;
        let changed = conn.execute("DELETE FROM users WHERE id = ?1", params![id])?;
        Ok(changed > 0)
    }

    // -----------------------------------------------------------------------
    // Auth sessions
    // -----------------------------------------------------------------------

    pub fn create_auth_session(
        &self,
        user_id: &str,
        role: UserRole,
        is_admin_token: bool,
        ttl_secs: i64,
    ) -> Result<String> {
        let token = generate_token();
        let hash = sha256_hex(&token);
        let now = now_ms();
        let expires = now + ttl_secs.max(60) * 1000;
        let conn = self.lock_conn();
        conn.execute(
            "INSERT INTO auth_sessions (token_hash, user_id, role, is_admin_token, created_at_ms, expires_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![hash, user_id, role.as_str(), i32::from(is_admin_token), now, expires],
        )?;
        drop(conn);
        let _ = self.touch_user_login(user_id);
        Ok(token)
    }

    pub fn get_auth_session(&self, token: &str) -> Result<Option<AuthSessionRecord>> {
        if token.trim().is_empty() {
            return Ok(None);
        }
        let hash = sha256_hex(token.trim());
        let now = now_ms();
        let row = {
            let conn = self.read_conn();
            conn.query_row(
                "SELECT user_id, role, is_admin_token, created_at_ms, expires_at_ms
                 FROM auth_sessions WHERE token_hash = ?1",
                params![hash],
                |r| {
                    let role_str: String = r.get(1)?;
                    let is_admin_tok: i32 = r.get(2)?;
                    let created_ms: i64 = r.get(3)?;
                    let expires_ms: i64 = r.get(4)?;
                    Ok((
                        r.get::<_, String>(0)?,
                        role_str,
                        is_admin_tok != 0,
                        created_ms,
                        expires_ms,
                    ))
                },
            )
            .optional()?
        };
        let Some((user_id, role_str, is_admin_token, created_ms, expires_ms)) = row else {
            return Ok(None);
        };
        if expires_ms <= now {
            let _ = self.lock_conn().execute(
                "DELETE FROM auth_sessions WHERE token_hash = ?1 AND expires_at_ms <= ?2",
                params![hash, now],
            );
            return Ok(None);
        }
        Ok(Some(AuthSessionRecord {
            user_id,
            role: UserRole::parse(&role_str).unwrap_or(UserRole::User),
            is_admin_token,
            created_at: ms_to_utc(created_ms),
            expires_at: ms_to_utc(expires_ms),
        }))
    }

    pub fn revoke_auth_session(&self, token: &str) -> Result<bool> {
        let hash = sha256_hex(token.trim());
        let conn = self.lock_conn();
        let changed = conn.execute(
            "DELETE FROM auth_sessions WHERE token_hash = ?1",
            params![hash],
        )?;
        Ok(changed > 0)
    }

    // -----------------------------------------------------------------------
    // One-time login links (24h default, atomic single-use consume)
    // -----------------------------------------------------------------------

    pub fn create_login_link(
        &self,
        user_id: &str,
        ttl_secs: i64,
    ) -> Result<(String, DateTime<Utc>)> {
        let token = generate_token();
        let hash = sha256_hex(&token);
        let now = now_ms();
        let expires = now + ttl_secs.max(60) * 1000;
        let conn = self.lock_conn();
        conn.execute(
            "INSERT INTO login_links (token_hash, user_id, created_at_ms, expires_at_ms, used_at_ms)
             VALUES (?1, ?2, ?3, ?4, NULL)",
            params![hash, user_id, now, expires],
        )?;
        Ok((token, ms_to_utc(expires)))
    }

    pub fn consume_login_link(&self, token: &str) -> Result<Option<String>> {
        if token.trim().is_empty() {
            return Ok(None);
        }
        let hash = sha256_hex(token.trim());
        let now = now_ms();
        let mut conn = self.lock_conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let row: Option<(String, i64, Option<i64>)> = tx
            .query_row(
                "SELECT user_id, expires_at_ms, used_at_ms FROM login_links WHERE token_hash = ?1",
                params![hash],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((user_id, expires_ms, used_ms)) = row else {
            tx.commit()?;
            return Ok(None);
        };
        if used_ms.is_some() || expires_ms <= now {
            tx.commit()?;
            return Ok(None);
        }
        tx.execute(
            "UPDATE login_links SET used_at_ms = ?2 WHERE token_hash = ?1 AND used_at_ms IS NULL",
            params![hash, now],
        )?;
        tx.commit()?;
        Ok(Some(user_id))
    }

    // -----------------------------------------------------------------------
    // Admin bootstrap token & HMAC signing secret
    // -----------------------------------------------------------------------

    pub fn has_admin_token(&self) -> Result<bool> {
        let conn = self.read_conn();
        let val: Option<String> = conn
            .query_row(
                "SELECT value FROM kv_meta WHERE key = ?1",
                params![META_ADMIN_TOKEN_HASH],
                |r| r.get(0),
            )
            .optional()?;
        Ok(val.is_some())
    }

    pub fn set_admin_token(&self, raw_token: &str) -> Result<()> {
        let hash = sha256_hex(raw_token.trim());
        let conn = self.lock_conn();
        conn.execute(
            "INSERT INTO kv_meta (key, value, updated_at_ms) VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at_ms = excluded.updated_at_ms",
            params![META_ADMIN_TOKEN_HASH, hash, now_ms()],
        )?;
        Ok(())
    }

    pub fn rotate_admin_token(&self) -> Result<String> {
        let token = generate_token();
        self.set_admin_token(&token)?;
        Ok(token)
    }

    pub fn verify_admin_token(&self, candidate: &str) -> Result<bool> {
        if candidate.trim().is_empty() {
            return Ok(false);
        }
        let conn = self.read_conn();
        let stored: Option<String> = conn
            .query_row(
                "SELECT value FROM kv_meta WHERE key = ?1",
                params![META_ADMIN_TOKEN_HASH],
                |r| r.get(0),
            )
            .optional()?;
        let Some(stored_hash) = stored else {
            return Ok(false);
        };
        let candidate_hash = sha256_hex(candidate.trim());
        Ok(ct_eq(&stored_hash, &candidate_hash))
    }

    /// Return (or lazily create) a persistent secret used to sign team preview URLs.
    pub fn get_or_create_signing_secret(&self) -> Result<String> {
        {
            let conn = self.read_conn();
            if let Some(stored) = conn
                .query_row(
                    "SELECT value FROM kv_meta WHERE key = ?1",
                    params![META_SIGNING_SECRET],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
            {
                return self.master_key.decrypt_if_encrypted(&stored);
            }
        }
        let conn = self.lock_conn();
        if let Some(stored) = conn
            .query_row(
                "SELECT value FROM kv_meta WHERE key = ?1",
                params![META_SIGNING_SECRET],
                |r| r.get::<_, String>(0),
            )
            .optional()?
        {
            return self.master_key.decrypt_if_encrypted(&stored);
        }
        let secret = generate_token();
        let encrypted = self.master_key.encrypt(&secret)?;
        let changed = conn.execute(
            "INSERT OR IGNORE INTO kv_meta (key, value, updated_at_ms) VALUES (?1, ?2, ?3)",
            params![META_SIGNING_SECRET, encrypted, now_ms()],
        )?;
        if changed == 0
            && let Some(stored) = conn
                .query_row(
                    "SELECT value FROM kv_meta WHERE key = ?1",
                    params![META_SIGNING_SECRET],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
        {
            return self.master_key.decrypt_if_encrypted(&stored);
        }
        Ok(secret)
    }
}

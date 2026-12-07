//! User management for multi-user dashboard deployments.
//!
//! Each user is stored as an individual JSON file in `{data_dir}/users/`.
//! The user's `id` field doubles as their profile ID (1:1 mapping).

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use eyre::{Result, WrapErr, bail};
use serde::{Deserialize, Serialize};

/// User role for access control.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UserRole {
    Admin,
    User,
}

/// A registered user.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct User {
    /// Unique identifier (slug: lowercase alphanumeric + hyphens).
    /// Also serves as the profile ID.
    pub id: String,
    /// Email address (used for OTP login).
    pub email: String,
    /// Display name.
    pub name: String,
    /// Role-based access control.
    pub role: UserRole,
    /// When this user was created.
    pub created_at: DateTime<Utc>,
    /// When this user last logged in.
    #[serde(default)]
    pub last_login_at: Option<DateTime<Utc>>,
}

/// Manages user storage as individual JSON files.
pub struct UserStore {
    users_dir: PathBuf,
}

impl UserStore {
    /// Open (or create) the user store at `data_dir/users/`.
    pub fn open(data_dir: &Path) -> Result<Self> {
        let users_dir = data_dir.join("users");
        std::fs::create_dir_all(&users_dir)
            .wrap_err_with(|| format!("failed to create users dir: {}", users_dir.display()))?;
        Ok(Self { users_dir })
    }

    /// List all users sorted by name.
    pub fn list(&self) -> Result<Vec<User>> {
        let mut users = Vec::new();
        let entries = match std::fs::read_dir(&self.users_dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(users),
            Err(e) => return Err(e).wrap_err("failed to read users directory"),
        };
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "json") {
                match std::fs::read_to_string(&path) {
                    Ok(content) => match serde_json::from_str::<User>(&content) {
                        Ok(user) => users.push(user),
                        Err(e) => {
                            tracing::warn!(path = %path.display(), error = %e, "skipping invalid user");
                        }
                    },
                    Err(e) => {
                        tracing::warn!(path = %path.display(), error = %e, "failed to read user");
                    }
                }
            }
        }
        users.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(users)
    }

    /// Get a single user by ID.
    pub fn get(&self, id: &str) -> Result<Option<User>> {
        validate_user_id(id)?;
        let content = match std::fs::read_to_string(self.user_path(id)) {
            Ok(content) => content,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).wrap_err_with(|| format!("failed to read user: {id}")),
        };
        let user = serde_json::from_str(&content)
            .wrap_err_with(|| format!("failed to parse user: {id}"))?;
        Ok(Some(user))
    }

    /// Find a user by email address.
    pub fn get_by_email(&self, email: &str) -> Result<Option<User>> {
        let users = self.list()?;
        if email.is_ascii() {
            return Ok(users
                .into_iter()
                .find(|u| u.email.eq_ignore_ascii_case(email)));
        }
        let email_lower = email.to_lowercase();
        Ok(users
            .into_iter()
            .find(|u| u.email.to_lowercase() == email_lower))
    }

    /// Save a user (create or update).
    pub fn save(&self, user: &User) -> Result<()> {
        validate_user_id(&user.id)?;
        let path = self.user_path(&user.id);
        let content = serde_json::to_string_pretty(user).wrap_err("failed to serialize user")?;
        crate::private_file::write_private_atomic(&path, content.as_bytes())
            .wrap_err_with(|| format!("failed to write user: {}", path.display()))
    }

    /// Delete a user by ID. The id is tombstoned: self-registration must
    /// never re-issue it, so a deleted identity cannot be silently rebuilt
    /// from a surviving invitation (T-0923).
    pub fn delete(&self, id: &str) -> Result<bool> {
        validate_user_id(id)?;
        // Tombstone BEFORE removing the record (alan0x P1): a crash or a
        // failed marker write must never leave the id reusable — the record
        // survives a failed tombstone, and a retry after an interrupted
        // delete (record gone, marker missing) repairs the marker.
        self.tombstone(id)?;
        match std::fs::remove_file(self.user_path(id)) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e).wrap_err_with(|| format!("failed to delete user: {id}")),
        }
    }

    /// Record `id` as deleted. Idempotent; the marker is a small JSON file
    /// under `.deleted/` (skipped by `list`, which only reads `*.json`).
    pub fn tombstone(&self, id: &str) -> Result<()> {
        validate_user_id(id)?;
        let path = self.tombstone_path(id);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).wrap_err("failed to create tombstone dir")?;
        }
        std::fs::write(
            path,
            format!("{{\"deleted_at\":\"{}\"}}", Utc::now().to_rfc3339()),
        )
        .wrap_err_with(|| format!("failed to tombstone user: {id}"))
    }

    /// Whether `id` was deleted before (tombstoned). Registration treats a
    /// tombstoned id as taken, advancing to the suffix candidates.
    pub fn is_tombstoned(&self, id: &str) -> bool {
        validate_user_id(id).is_ok() && self.tombstone_path(id).exists()
    }

    fn user_path(&self, id: &str) -> PathBuf {
        self.users_dir.join(format!("{id}.json"))
    }

    fn tombstone_path(&self, id: &str) -> PathBuf {
        self.users_dir.join(".deleted").join(format!("{id}.json"))
    }
}

/// Derive a user ID (slug) from an email address.
/// Converts `alice@example.com` → `alice`.
/// If only numeric or too short, uses the full local part with domain.
pub fn email_to_user_id(email: &str) -> String {
    let local = email.split('@').next().unwrap_or(email);
    let mut result = String::with_capacity(local.len().min(63));
    let mut pending_hyphen = false;
    for c in local.chars() {
        if c.is_ascii_alphanumeric() {
            if pending_hyphen && !result.is_empty() {
                if result.len() >= 63 {
                    break;
                }
                result.push('-');
            }
            if result.len() >= 63 {
                break;
            }
            result.push(c.to_ascii_lowercase());
            pending_hyphen = false;
        } else {
            pending_hyphen = true;
        }
    }
    while result.ends_with('-') {
        result.pop();
    }
    let id = if result.is_empty() {
        "user".into()
    } else {
        result
    };
    // The user id doubles as the auto-created profile id, and profile
    // ids reject reserved channel names (they make profiled session
    // keys ambiguous — see validate_profile_id). Disambiguate at the
    // mint so provisioning never persists a user whose profile can't
    // be created (codex #1613 r5): `api@…` → `api-user`. Reserved
    // names are short registry words, so the suffix stays within the
    // 64-char slug limit; the registration collision loop appends
    // `-N` if `api-user` is taken.
    if octos_core::is_reserved_channel_name(&id) {
        format!("{id}-user")
    } else {
        id
    }
}

/// Validate a user ID (slug format).
fn validate_user_id(id: &str) -> Result<()> {
    if id.is_empty() || id.len() > 64 {
        bail!("user ID must be 1-64 characters");
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        bail!("user ID must contain only lowercase letters, digits, and hyphens");
    }
    if id.starts_with('-') || id.ends_with('-') {
        bail!("user ID must not start or end with a hyphen");
    }
    Ok(())
}

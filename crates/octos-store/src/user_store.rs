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
        let path = self.user_path(id);
        if !path.exists() {
            return Ok(None);
        }
        let content = std::fs::read_to_string(&path)
            .wrap_err_with(|| format!("failed to read user: {id}"))?;
        let user = serde_json::from_str(&content)
            .wrap_err_with(|| format!("failed to parse user: {id}"))?;
        Ok(Some(user))
    }

    /// Find a user by email address.
    pub fn get_by_email(&self, email: &str) -> Result<Option<User>> {
        let email_lower = email.to_lowercase();
        let users = self.list()?;
        Ok(users
            .into_iter()
            .find(|u| u.email.to_lowercase() == email_lower))
    }

    /// Save a user (create or update).
    pub fn save(&self, user: &User) -> Result<()> {
        validate_user_id(&user.id)?;

        let path = self.user_path(&user.id);
        let content = serde_json::to_string_pretty(user).wrap_err("failed to serialize user")?;

        // Atomic write: write to temp file then rename
        let tmp_path = path.with_extension("json.tmp");
        std::fs::write(&tmp_path, &content)
            .wrap_err_with(|| format!("failed to write user: {}", tmp_path.display()))?;
        std::fs::rename(&tmp_path, &path)
            .wrap_err_with(|| format!("failed to rename user file: {}", path.display()))?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perms = std::fs::Permissions::from_mode(0o600);
            if let Err(e) = std::fs::set_permissions(&path, perms) {
                tracing::warn!(
                    path = %path.display(),
                    error = %e,
                    "failed to set restrictive permissions on user file"
                );
            }
        }

        Ok(())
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
        let path = self.user_path(id);
        if !path.exists() {
            return Ok(false);
        }
        std::fs::remove_file(&path).wrap_err_with(|| format!("failed to delete user: {id}"))?;
        Ok(true)
    }

    /// Record `id` as deleted. Idempotent; the marker is a small JSON file
    /// under `.deleted/` (skipped by `list`, which only reads `*.json`).
    pub fn tombstone(&self, id: &str) -> Result<()> {
        validate_user_id(id)?;
        let dir = self.users_dir.join(".deleted");
        std::fs::create_dir_all(&dir).wrap_err("failed to create tombstone dir")?;
        std::fs::write(
            dir.join(format!("{id}.json")),
            format!("{{\"deleted_at\":\"{}\"}}", Utc::now().to_rfc3339()),
        )
        .wrap_err_with(|| format!("failed to tombstone user: {id}"))
    }

    /// Whether `id` was deleted before (tombstoned). Registration treats a
    /// tombstoned id as taken, advancing to the suffix candidates.
    pub fn is_tombstoned(&self, id: &str) -> bool {
        validate_user_id(id).is_ok()
            && self
                .users_dir
                .join(".deleted")
                .join(format!("{id}.json"))
                .exists()
    }

    fn user_path(&self, id: &str) -> PathBuf {
        self.users_dir.join(format!("{id}.json"))
    }
}

/// Derive a user ID (slug) from an email address.
/// Converts `alice@example.com` → `alice`.
/// If only numeric or too short, uses the full local part with domain.
pub fn email_to_user_id(email: &str) -> String {
    let local = email.split('@').next().unwrap_or(email);
    let slug: String = local
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    // Trim leading/trailing hyphens, collapse consecutive hyphens
    let slug = slug.trim_matches('-').to_string();
    let mut result = String::new();
    let mut last_was_hyphen = false;
    for c in slug.chars() {
        if c == '-' {
            if !last_was_hyphen {
                result.push(c);
                last_was_hyphen = true;
            }
        } else {
            result.push(c);
            last_was_hyphen = false;
        }
    }
    // Truncate to 63 chars to stay within slug limits
    let mut result: String = result.chars().take(63).collect();
    // Trim any trailing hyphen produced by truncation
    while result.ends_with('-') {
        result.pop();
    }
    let id = if result.is_empty() {
        "user".into()
    } else if !result.starts_with(|c: char| c.is_ascii_alphanumeric()) {
        // Ensure the slug starts with an alphanumeric character
        format!("u{result}")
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delete_tombstones_the_id_forever() {
        let temp = tempfile::tempdir().unwrap();
        let store = UserStore::open(temp.path()).unwrap();
        let user = User {
            id: "alice".into(),
            email: "alice@x.io".into(),
            name: "Alice".into(),
            role: UserRole::User,
            created_at: Utc::now(),
            last_login_at: None,
        };
        store.save(&user).unwrap();
        assert!(!store.is_tombstoned("alice"));
        assert!(store.delete("alice").unwrap());
        assert!(store.get("alice").unwrap().is_none());
        assert!(store.is_tombstoned("alice"));
        // Tombstones survive a restart and stay invisible to list().
        let store = UserStore::open(temp.path()).unwrap();
        assert!(store.is_tombstoned("alice"));
        assert!(store.list().unwrap().is_empty());
        // An explicit admin save still works; the tombstone outlives it.
        store.save(&user).unwrap();
        assert!(store.get("alice").unwrap().is_some());
        assert!(store.is_tombstoned("alice"));
    }

    /// alan0x P1: an interrupted delete (record gone, marker missing) is
    /// repaired by a retry, and a failed tombstone write keeps the record.
    #[test]
    fn interrupted_delete_repairs_and_failed_tombstone_keeps_the_record() {
        let temp = tempfile::tempdir().unwrap();
        let store = UserStore::open(temp.path()).unwrap();
        let user = User {
            id: "carol".into(),
            email: "carol@x.io".into(),
            name: "Carol".into(),
            role: UserRole::User,
            created_at: Utc::now(),
            last_login_at: None,
        };
        store.save(&user).unwrap();
        // Simulate a crash between remove_file and the tombstone write.
        std::fs::remove_file(temp.path().join("users/carol.json")).unwrap();
        assert!(!store.delete("carol").unwrap(), "record already gone");
        assert!(store.is_tombstoned("carol"), "retry repaired the marker");

        // A tombstone write that cannot succeed blocks the delete.
        store.save(&user).unwrap();
        let marker_dir = temp.path().join("users/.deleted");
        std::fs::remove_dir_all(&marker_dir).unwrap();
        std::fs::write(&marker_dir, "a file blocks the directory").unwrap();
        assert!(store.delete("carol").is_err(), "tombstone write failed");
        assert!(store.get("carol").unwrap().is_some(), "record kept");
    }

    #[test]
    fn test_validate_user_id() {
        assert!(validate_user_id("alice").is_ok());
        assert!(validate_user_id("team-bot").is_ok());
        assert!(validate_user_id("user123").is_ok());
        assert!(validate_user_id("").is_err());
        assert!(validate_user_id("-bad").is_err());
        assert!(validate_user_id("bad-").is_err());
        assert!(validate_user_id("UPPER").is_err());
        assert!(validate_user_id("has space").is_err());
        assert!(validate_user_id(&"a".repeat(65)).is_err());
    }

    #[test]
    fn should_disambiguate_reserved_channel_names_when_minting_user_ids() {
        // codex #1613 r5: the user id doubles as the auto-created
        // profile id, and profile ids reject reserved channel names
        // (ambiguous session keys). Provisioning must therefore never
        // MINT one: `api@example.com` used to become user `api`, get
        // persisted, and then dead-end when the profile save was
        // rejected — a valid login with no usable profile.
        assert_eq!(email_to_user_id("api@example.com"), "api-user");
        assert_eq!(email_to_user_id("slack@corp.co"), "slack-user");
        assert_eq!(email_to_user_id("line@corp.co"), "line-user");
        // Non-reserved local parts are untouched.
        assert_eq!(email_to_user_id("apiteam@example.com"), "apiteam");
        // The disambiguated id passes user-id validation.
        assert!(validate_user_id("api-user").is_ok());
    }

    #[test]
    fn test_user_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let store = UserStore::open(dir.path()).unwrap();

        let user = User {
            id: "alice".into(),
            email: "alice@example.com".into(),
            name: "Alice".into(),
            role: UserRole::User,
            created_at: Utc::now(),
            last_login_at: None,
        };

        store.save(&user).unwrap();
        let loaded = store.get("alice").unwrap().unwrap();
        assert_eq!(loaded.email, "alice@example.com");
        assert_eq!(loaded.role, UserRole::User);

        let by_email = store.get_by_email("alice@example.com").unwrap().unwrap();
        assert_eq!(by_email.id, "alice");

        let users = store.list().unwrap();
        assert_eq!(users.len(), 1);

        assert!(store.delete("alice").unwrap());
        assert!(store.get("alice").unwrap().is_none());
    }

    #[test]
    fn test_user_file_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let store = UserStore::open(dir.path()).unwrap();
        let user = User {
            id: "perms".into(),
            email: "p@test.com".into(),
            name: "Perms".into(),
            role: UserRole::Admin,
            created_at: Utc::now(),
            last_login_at: None,
        };
        store.save(&user).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta = std::fs::metadata(store.user_path("perms")).unwrap();
            assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        }
    }
}

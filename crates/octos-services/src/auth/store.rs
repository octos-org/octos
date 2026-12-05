//! Auth credential storage (mode 0600).
//!
//! The store path is `auth_home/auth.json`, where `auth_home` comes from the
//! canonical [`ConfigContext`](crate::config_context::ConfigContext) — GLOBAL
//! (XDG) unless `OCTOS_CONFIG_DIR` is set. The store NEVER recomputes its path
//! from the environment on its own; callers pass the resolved location via
//! [`AuthStore::open`] or [`AuthStore::at`]. There is intentionally no no-arg
//! `load()` so no site can diverge from the resolver.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use eyre::{Result, WrapErr};
use serde::{Deserialize, Serialize};

use crate::config_context::ConfigContext;

/// A stored authentication credential.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthCredential {
    pub access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
    pub provider: String,
    /// "oauth", "device_code", or "paste_token".
    pub auth_method: String,
}

impl AuthCredential {
    /// Whether this credential has expired.
    pub fn is_expired(&self) -> bool {
        self.expires_at.is_some_and(|exp| exp < Utc::now())
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct AuthData {
    credentials: HashMap<String, AuthCredential>,
}

/// Manages persisted auth credentials.
pub struct AuthStore {
    path: PathBuf,
    data: AuthData,
}

impl AuthStore {
    /// Open the auth store at the context's `auth_home` (i.e.
    /// `auth_home/auth.json`). This is the canonical entrypoint.
    pub fn open(ctx: &ConfigContext) -> Result<Self> {
        Self::at(&ctx.auth_home)
    }

    /// Open the auth store at `auth_home/auth.json` (or create empty in memory).
    pub fn at(auth_home: &Path) -> Result<Self> {
        let path = auth_home.join("auth.json");
        // Harden an existing store on open: a credential file created by an
        // older octos (or copied in by hand) may be 0644. `save()` always
        // writes 0600, but a file we only ever READ would stay world/group
        // readable forever — tighten it best-effort whenever we open it.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            if let Ok(meta) = std::fs::metadata(&path) {
                if meta.permissions().mode() & 0o077 != 0 {
                    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
                }
            }
        }
        let data = Self::auth_data_from_read(auth_home, &path, std::fs::read_to_string(&path))?;
        Ok(Self { path, data })
    }

    fn auth_data_from_read(
        auth_home: &Path,
        path: &Path,
        result: std::io::Result<String>,
    ) -> Result<AuthData> {
        match result {
            Ok(content) => serde_json::from_str(&content).map_err(|error| {
                // serde data errors may quote the offending credential value.
                // Preserve actionable JSON category/location without content.
                eyre::eyre!(
                    "failed to parse auth store at {}: JSON {:?} error at line {} column {}",
                    path.display(),
                    error.classify(),
                    error.line(),
                    error.column()
                )
            }),
            // Windows maps a non-directory path component to NotFound too.
            // Only a store beneath a real directory (or an entirely absent
            // home) is genuinely missing; an existing non-directory home or
            // an unreadable home must retain the original read failure.
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    && Self::auth_store_may_be_absent(auth_home) =>
            {
                Ok(AuthData::default())
            }
            Err(error) => Err(error)
                .wrap_err_with(|| format!("failed to read auth store at {}", path.display())),
        }
    }

    fn auth_store_may_be_absent(auth_home: &Path) -> bool {
        match std::fs::metadata(auth_home) {
            Ok(metadata) => metadata.is_dir(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
            Err(_) => false,
        }
    }

    /// Get credential for a provider.
    pub fn get(&self, provider: &str) -> Option<&AuthCredential> {
        self.data.credentials.get(provider)
    }

    /// Store a credential and persist to disk.
    pub fn set(&mut self, provider: &str, cred: AuthCredential) -> Result<()> {
        self.data.credentials.insert(provider.to_string(), cred);
        self.save()
    }

    /// Remove a credential and persist.
    pub fn remove(&mut self, provider: &str) -> Result<bool> {
        let removed = self.data.credentials.remove(provider).is_some();
        if removed {
            self.save()?;
        }
        Ok(removed)
    }

    /// Iterate over all stored credentials.
    pub fn list(&self) -> impl Iterator<Item = (&str, &AuthCredential)> {
        self.data.credentials.iter().map(|(k, v)| (k.as_str(), v))
    }

    /// Save to disk atomically with restrictive (`0600`) permissions set at creation time.
    fn save(&self) -> Result<()> {
        use std::io::Write;
        use std::sync::atomic::{AtomicU64, Ordering};

        static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

        let dir = self
            .path
            .parent()
            .ok_or_else(|| eyre::eyre!("auth store path has no parent directory"))?;
        std::fs::create_dir_all(dir)?;

        let json = serde_json::to_string_pretty(&self.data)?;
        let file_name = self
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("auth.json");
        let tmp_path = dir.join(format!(
            ".{file_name}.tmp.{}.{}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));

        let write_result = (|| -> std::io::Result<()> {
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut file = opts.open(&tmp_path)?;
            file.write_all(json.as_bytes())?;
            file.sync_all()?;
            Ok(())
        })();

        if let Err(err) = write_result {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err.into());
        }
        if let Err(err) = std::fs::rename(&tmp_path, &self.path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err.into());
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_save_auth_store_atomically_with_0600_mode() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json");
        let mut store = AuthStore::at(tmp.path()).expect("open");
        store
            .set(
                "openai",
                AuthCredential {
                    access_token: "sk-test-t06".into(),
                    refresh_token: None,
                    expires_at: None,
                    provider: "openai".into(),
                    auth_method: "paste_token".into(),
                },
            )
            .expect("set");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).expect("meta").permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let reloaded = AuthStore::at(tmp.path()).expect("reload");
        assert!(reloaded.get("openai").is_some());
    }
}

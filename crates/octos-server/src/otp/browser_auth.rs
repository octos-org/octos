//! Additional workspace bindings for private browser frames on a multi-user server.
use super::AuthManager;
use octos_core::constant_time_eq;
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;

#[derive(serde::Deserialize)]
struct BrowserGrant {
    profile_id: String,
    workspace_id: String,
    bearer_sha256: String,
}

impl AuthManager {
    /// Reload operator bindings beside the login-session database, so a removed
    /// grant takes effect on open sockets. A binding never authenticates a bearer.
    pub(crate) async fn owns_browser_workspace(
        &self,
        bearer: &str,
        profile: &str,
        workspace: &str,
    ) -> bool {
        let Some(dir) = &self.data_dir else {
            return false;
        };
        let path = dir.join("browser_workspace_owners.json");
        let mut options = tokio::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        let Ok(file) = options.open(path).await else {
            return false;
        };
        let Ok(metadata) = file.metadata().await else {
            return false;
        };
        if !metadata.is_file() {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if metadata.permissions().mode() & 0o022 != 0 {
                return false;
            }
        }
        const MAX: u64 = 64 * 1024;
        let mut bytes = Vec::new();
        if file.take(MAX + 1).read_to_end(&mut bytes).await.is_err() || bytes.len() as u64 > MAX {
            return false;
        }
        let Ok(grants) = serde_json::from_slice::<Vec<BrowserGrant>>(&bytes) else {
            return false;
        };
        let digest = format!("{:x}", Sha256::digest(bearer.as_bytes()));
        grants.iter().any(|grant| {
            grant.profile_id == profile
                && grant.workspace_id == workspace
                && constant_time_eq(grant.bearer_sha256.as_bytes(), digest.as_bytes())
        })
    }
}

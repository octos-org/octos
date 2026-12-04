//! Hashed admin auth token stored at `{data_dir}/admin_token.json`.
//! Replaces the static config/env bootstrap token once rotated.

use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::time::SystemTime;

use chrono::{DateTime, Utc};
use eyre::{Result, WrapErr};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const FILE_NAME: &str = "admin_token.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminTokenRecord {
    /// 16 random bytes, base64 (URL-safe, no padding).
    pub salt: String,
    /// sha256(salt_bytes || token_bytes), base64 (URL-safe, no padding).
    pub hash: String,
    pub created_at: DateTime<Utc>,
    pub created_by: String,
}

impl AdminTokenRecord {
    pub fn from_plaintext(token: &str) -> Self {
        use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
        let mut salt_bytes = [0u8; 16];
        getrandom::getrandom(&mut salt_bytes).expect("getrandom failed");
        let salt = URL_SAFE_NO_PAD.encode(salt_bytes);
        let hash = hash_with_salt(&salt_bytes, token);
        Self {
            salt,
            hash,
            created_at: Utc::now(),
            created_by: "bootstrap-rotation".into(),
        }
    }

    pub fn verify(&self, token: &str) -> bool {
        use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
        let Ok(salt_bytes) = URL_SAFE_NO_PAD.decode(&self.salt) else {
            return false;
        };
        let expected = hash_with_salt(&salt_bytes, token);
        constant_time_eq::constant_time_eq(expected.as_bytes(), self.hash.as_bytes())
    }
}

fn hash_with_salt(salt: &[u8], token: &str) -> String {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    let mut hasher = Sha256::new();
    hasher.update(salt);
    hasher.update(token.as_bytes());
    URL_SAFE_NO_PAD.encode(hasher.finalize())
}

#[derive(Clone)]
struct CachedAdminToken {
    stamp: Option<(u64, Option<SystemTime>)>,
    record: Option<AdminTokenRecord>,
}

pub struct AdminTokenStore {
    path: PathBuf,
    cache: RwLock<Option<CachedAdminToken>>,
}

impl AdminTokenStore {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            path: data_dir.join(FILE_NAME),
            cache: RwLock::new(None),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn exists(&self) -> bool {
        self.path.exists()
    }

    fn current_file_stamp(&self) -> Option<(u64, Option<SystemTime>)> {
        let meta = std::fs::metadata(&self.path).ok()?;
        Some((meta.len(), meta.modified().ok()))
    }

    pub fn load(&self) -> Result<Option<AdminTokenRecord>> {
        let stamp = self.current_file_stamp();
        if let Some(cached) = self
            .cache
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .filter(|c| c.stamp == stamp)
        {
            return Ok(cached.record.clone());
        }
        let record = if stamp.is_none() {
            None
        } else {
            let body = std::fs::read_to_string(&self.path)
                .wrap_err_with(|| format!("failed to read {}", self.path.display()))?;
            let record = serde_json::from_str(&body)
                .wrap_err_with(|| format!("failed to parse {}", self.path.display()))?;
            Some(record)
        };
        *self.cache.write().unwrap_or_else(|e| e.into_inner()) = Some(CachedAdminToken {
            stamp,
            record: record.clone(),
        });
        Ok(record)
    }

    pub fn save(&self, record: &AdminTokenRecord) -> Result<()> {
        let body = serde_json::to_string_pretty(record)?;
        crate::private_file::write_private_atomic(&self.path, body.as_bytes())
            .wrap_err_with(|| format!("failed to write {}", self.path.display()))?;
        let stamp = self.current_file_stamp();
        *self.cache.write().unwrap_or_else(|e| e.into_inner()) = Some(CachedAdminToken {
            stamp,
            record: Some(record.clone()),
        });
        Ok(())
    }

    pub fn clear(&self) -> Result<()> {
        let res = match std::fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e).wrap_err_with(|| format!("failed to delete {}", self.path.display())),
        };
        if res.is_ok() {
            *self.cache.write().unwrap_or_else(|e| e.into_inner()) = Some(CachedAdminToken {
                stamp: None,
                record: None,
            });
        }
        res
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_save_admin_token_with_0600_and_cache_loaded_record() {
        let dir = std::env::temp_dir().join(format!(
            "octos-store-admin-token-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let store = AdminTokenStore::new(&dir);
        assert!(store.load().expect("empty load").is_none());

        let rec = AdminTokenRecord::from_plaintext("admin-t06-secret");
        store.save(&rec).expect("save");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(store.path())
                .expect("meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        let loaded = store.load().expect("load").expect("present");
        assert!(loaded.verify("admin-t06-secret"));
        assert!(!loaded.verify("wrong"));

        store.clear().expect("clear");
        assert!(store.load().expect("after clear").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

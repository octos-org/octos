//! SMTP password stored at `{data_dir}/smtp_secret.json`.
//! Replaces the `SMTP_PASSWORD` environment variable so the plaintext
//! secret no longer has to live inside launchd plists / systemd units.

use std::path::{Path, PathBuf};

use eyre::{Result, WrapErr};
use serde::{Deserialize, Serialize};

const FILE_NAME: &str = "smtp_secret.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SmtpSecretRecord {
    password: String,
}

pub struct SmtpSecretStore {
    path: PathBuf,
}

impl SmtpSecretStore {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            path: data_dir.join(FILE_NAME),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn exists(&self) -> bool {
        self.path.exists()
    }

    pub fn load(&self) -> Result<Option<String>> {
        Ok(
            crate::private_file::read_json_optional::<SmtpSecretRecord>(&self.path)?
                .map(|r| r.password),
        )
    }

    pub fn save(&self, password: &str) -> Result<()> {
        let body = serde_json::to_string_pretty(&SmtpSecretRecord {
            password: password.to_string(),
        })?;
        crate::private_file::write_private_atomic(&self.path, body.as_bytes())
            .wrap_err_with(|| format!("failed to write {}", self.path.display()))
    }

    pub fn clear(&self) -> Result<()> {
        crate::private_file::remove_if_exists(&self.path)
    }
}

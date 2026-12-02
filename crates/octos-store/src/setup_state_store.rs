//! Persistent setup-wizard state stored at `{data_dir}/setup_state.json`.
//!
//! Tracks wizard completion/skip status and the furthest step reached so the
//! dashboard can resume or gate the first-run flow across sessions.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use eyre::{Result, WrapErr};
use serde::{Deserialize, Serialize};

const FILE_NAME: &str = "setup_state.json";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SetupState {
    #[serde(default)]
    pub wizard_completed_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub wizard_skipped: bool,
    #[serde(default)]
    pub wizard_last_step_reached: u32,
}

pub struct SetupStateStore {
    path: PathBuf,
}

impl SetupStateStore {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            path: data_dir.join(FILE_NAME),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load(&self) -> Result<SetupState> {
        if !self.path.exists() {
            return Ok(SetupState::default());
        }
        let body = std::fs::read_to_string(&self.path)
            .wrap_err_with(|| format!("failed to read {}", self.path.display()))?;
        let state = serde_json::from_str(&body)
            .wrap_err_with(|| format!("failed to parse {}", self.path.display()))?;
        Ok(state)
    }

    pub fn update_last_step(&self, step: u32) -> Result<()> {
        let mut state = self.load()?;
        state.wizard_last_step_reached = state.wizard_last_step_reached.max(step);
        self.save(&state)
    }

    pub fn mark_complete(&self) -> Result<()> {
        let mut state = self.load()?;
        state.wizard_completed_at = Some(Utc::now());
        state.wizard_skipped = false;
        self.save(&state)
    }

    pub fn mark_skipped(&self) -> Result<()> {
        let mut state = self.load()?;
        state.wizard_completed_at = Some(Utc::now());
        state.wizard_skipped = true;
        self.save(&state)
    }

    fn save(&self, state: &SetupState) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .wrap_err_with(|| format!("failed to create dir: {}", parent.display()))?;
        }
        let body = serde_json::to_string_pretty(state)?;
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, &body)
            .wrap_err_with(|| format!("failed to write {}", tmp.display()))?;
        std::fs::rename(&tmp, &self.path)
            .wrap_err_with(|| format!("failed to rename into {}", self.path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perms = std::fs::Permissions::from_mode(0o600);
            if let Err(e) = std::fs::set_permissions(&self.path, perms) {
                tracing::warn!(
                    path = %self.path.display(),
                    error = %e,
                    "failed to chmod setup_state.json"
                );
            }
        }
        Ok(())
    }
}

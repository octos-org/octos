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
        Ok(crate::private_file::read_json_optional(&self.path)?.unwrap_or_default())
    }

    fn update(&self, mutate: impl FnOnce(&mut SetupState)) -> Result<()> {
        let mut state = self.load()?;
        mutate(&mut state);
        let body = serde_json::to_string_pretty(&state)?;
        crate::private_file::write_private_atomic(&self.path, body.as_bytes())
            .wrap_err_with(|| format!("failed to write {}", self.path.display()))
    }

    pub fn update_last_step(&self, step: u32) -> Result<()> {
        self.update(|s| s.wizard_last_step_reached = s.wizard_last_step_reached.max(step))
    }

    pub fn mark_complete(&self) -> Result<()> {
        self.update(|s| {
            s.wizard_completed_at = Some(Utc::now());
            s.wizard_skipped = false;
        })
    }

    pub fn mark_skipped(&self) -> Result<()> {
        self.update(|s| {
            s.wizard_completed_at = Some(Utc::now());
            s.wizard_skipped = true;
        })
    }
}

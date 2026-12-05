//! A profile owns its workspace policy database outside the workspace tree.
use eyre::{Result, ensure};
use octos_store::resource_rules::{Policy, Rules};
use std::path::{Path, PathBuf};

pub(crate) struct WorkspaceRules {
    pub key: String,
    pub private_dir: PathBuf,
}

impl WorkspaceRules {
    pub fn bind(data_dir: &Path, owner_key: &str, root: &Path) -> Result<Self> {
        let private_dir = data_dir.join("approval-rules");
        ensure!(
            root.is_absolute() && !private_dir.starts_with(root) && !root.starts_with(&private_dir),
            "approval storage must be outside the workspace"
        );
        let identity = super::chat_workspace::root_identity(root)?;
        let key = serde_json::to_string(&(owner_key, root, identity))?;
        Ok(Self { key, private_dir })
    }

    pub fn policy(&self) -> Result<Policy> {
        match Rules::existing(&self.private_dir)? {
            Some(store) => store.list(&self.key),
            None => Ok(Policy::default()),
        }
    }

    pub fn database(&self) -> Result<Rules> {
        Rules::existing(&self.private_dir)?
            .ok_or_else(|| eyre::eyre!("workspace policy unavailable"))
    }
}

//! A profile owns its workspace policy database outside the workspace tree.
use eyre::{Result, ensure};
#[cfg(feature = "api")]
use octos_store::resource_rules::Policy;
use octos_store::resource_rules::Rules;
use std::path::Path;

fn workspace_key(private_dir: &Path, owner_key: &str, root: &Path) -> Result<String> {
    ensure!(
        root.is_absolute() && !private_dir.starts_with(root) && !root.starts_with(private_dir),
        "approval storage must be outside the workspace"
    );
    let identity = super::chat_workspace::root_identity(root)?;
    Ok(serde_json::to_string(&(owner_key, root, identity))?)
}

#[cfg(feature = "api")]
pub(crate) struct WorkspaceRules {
    pub key: String,
    private_dir: std::path::PathBuf,
}

#[cfg(feature = "api")]
impl WorkspaceRules {
    pub fn bind(data_dir: &Path, owner_key: &str, root: &Path) -> Result<Self> {
        let private_dir = data_dir.join("approval-rules");
        let key = workspace_key(&private_dir, owner_key, root)?;
        Ok(Self { key, private_dir })
    }

    pub fn policy(&self) -> Result<Policy> {
        match Rules::existing(&self.private_dir)? {
            Some(store) => store.list(&self.key),
            None => Ok(Policy::default()),
        }
    }

    pub fn activate_database(&self) -> Result<Rules> {
        octos_bus::media::ensure_private_dir(&self.private_dir)?;
        Rules::open(&self.private_dir)
    }

    pub fn database(&self) -> Result<Rules> {
        Rules::existing(&self.private_dir)?
            .ok_or_else(|| eyre::eyre!("workspace policy unavailable"))
    }
}

#[cfg(unix)]
pub(super) fn resolver(
    data_dir: &Path,
    home: &Path,
    profile: &crate::profiles::UserProfile,
    users: Option<std::sync::Arc<crate::user_store::UserStore>>,
) -> octos_agent::tools::resource_approval::LoadPolicy {
    let (private_dir, home) = (data_dir.join("approval-rules"), home.to_owned());
    let (profile, created) = (profile.id.clone(), profile.created_at);
    std::sync::Arc::new(move |root| {
        let Some(db) = Rules::existing(&private_dir)? else {
            return Ok(None);
        };
        let Some((key, policy)) = db.managed_at(root)? else {
            return Ok(None);
        };
        let account = match &users {
            Some(store) => store.get(&profile)?,
            None => crate::user_store::UserStore::open(&home)?.get(&profile)?,
        };
        let owner = serde_json::to_string(&(&profile, created, account.map(|a| a.created_at)))?;
        ensure!(
            workspace_key(&private_dir, &owner, root)? == key,
            "managed workspace binding changed"
        );
        Ok(Some((key, policy)))
    })
}

//! Local frontend bootstrap for the canonical OUP dispatcher.
//!
//! No model loop, transcript vector or compaction implementation lives here.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use eyre::{Result, WrapErr};
use octos_agent::profile::ProfileDefinition;
use octos_llm::LlmProvider;

use super::turn_engine::{self, LocalProfileBootstrapOptions};
use crate::api::AppState;
use crate::config::Config;
use crate::profiles::UserProfile;

pub use turn_engine::{local_profile, resolve_stored_profile};

pub struct LocalOupOptions {
    pub config: Config,
    pub profile: UserProfile,
    pub data_dir: PathBuf,
    pub config_home: PathBuf,
    pub no_retry: bool,
    pub provider: Option<Arc<dyn LlmProvider>>,
    pub tool_profile: Option<ProfileDefinition>,
    pub save_episodes: bool,
    /// One message, then exit: see `GatewayPromptParts::one_shot`.
    pub one_shot: bool,
}

pub async fn bootstrap(options: LocalOupOptions) -> Result<Arc<AppState>> {
    let profile_data_dir = options.data_dir.clone();
    bootstrap_with_profile_root(options, &profile_data_dir, false).await
}

/// An ephemeral frontend keeps profile context and explicitly invoked shared
/// tools, but writes its transcript and OUP/session sidecars only to its
/// temporary runtime root. No databases are copied or reopened under aliases.
pub async fn bootstrap_ephemeral(
    options: LocalOupOptions,
    profile_data_dir: &Path,
) -> Result<Arc<AppState>> {
    bootstrap_with_profile_root(options, profile_data_dir, true).await
}

async fn bootstrap_with_profile_root(
    options: LocalOupOptions,
    profile_data_dir: &Path,
    ephemeral: bool,
) -> Result<Arc<AppState>> {
    let data_dir = options.data_dir.clone();
    let runtime = turn_engine::bootstrap_local_profile_runtime(
        LocalProfileBootstrapOptions {
            config: options.config,
            profile: options.profile,
            data_dir: options.data_dir,
            config_home: options.config_home,
            no_retry: options.no_retry,
            provider: options.provider,
            tool_profile: options.tool_profile,
            save_episodes: options.save_episodes,
            one_shot: options.one_shot,
        },
        profile_data_dir,
        ephemeral,
    )
    .await?;
    let mut state = AppState::without_services(&data_dir);
    state.sessions = Some(Arc::new(tokio::sync::Mutex::new(
        octos_bus::SessionManager::open(&data_dir).wrap_err("open local OUP session store")?,
    )));
    // This state is reachable only through an in-process pipe. No network
    // listener or login endpoint is exposed by local frontend bootstrap.
    state.solo_login_enabled = true;
    state.default_network_denied = !runtime.default_sandbox.allow_network;
    state.task_query_store = Some(crate::session_actor::SessionTaskQueryStore::default());
    if let Some(lifecycle) = runtime.runtime_lifecycle.as_ref() {
        lifecycle.attach_server_runtime(state.server_runtime().clone());
    }
    state.profiles.insert(runtime.profile_id.clone(), runtime);
    Ok(Arc::new(state))
}

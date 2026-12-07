use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use octos_bus::ChannelManager;

use super::require_env_setting;
use crate::config::ChannelEntry;

pub fn register(
    channel_mgr: &mut ChannelManager,
    entry: &ChannelEntry,
    shutdown: &Arc<AtomicBool>,
    media_dir: &Path,
) -> eyre::Result<()> {
    let token = require_env_setting(&entry.settings, "token_env", "DISCORD_BOT_TOKEN")?;
    // #1506 — explicit channel/guild → profile map. A malformed map is a
    // hard config error (channel refused at startup), never a silent
    // fall-back to the default profile.
    let profile_map = octos_bus::profile_map::ChatProfileMap::from_settings(&entry.settings)
        .map_err(|error| eyre::eyre!("discord chat_profile_map config error: {error}"))?;
    channel_mgr.register(Arc::new(
        octos_bus::DiscordChannel::new(
            &token,
            entry.allowed_senders.clone(),
            shutdown.clone(),
            media_dir.to_path_buf(),
        )
        .with_profile_map(profile_map),
    ));
    Ok(())
}

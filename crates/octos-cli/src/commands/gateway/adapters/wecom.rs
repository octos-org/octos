use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use octos_bus::ChannelManager;

use super::{require_env_setting, settings_str, settings_u64};
use crate::config::ChannelEntry;

pub fn register(
    channel_mgr: &mut ChannelManager,
    entry: &ChannelEntry,
    shutdown: &Arc<AtomicBool>,
    media_dir: &Path,
) -> eyre::Result<()> {
    let corp_id = require_env_setting(&entry.settings, "corp_id_env", "WECOM_CORP_ID")?;
    let agent_secret =
        require_env_setting(&entry.settings, "agent_secret_env", "WECOM_AGENT_SECRET")?;
    let agent_id = settings_str(&entry.settings, "agent_id", "");
    let verification_token = settings_str(&entry.settings, "verification_token", "");
    let encoding_aes_key = settings_str(&entry.settings, "encoding_aes_key", "");
    let webhook_port: u16 = settings_u64(&entry.settings, "webhook_port", 9322) as u16;
    channel_mgr.register(Arc::new(
        octos_bus::WeComChannel::new(
            &corp_id,
            &agent_id,
            &agent_secret,
            &verification_token,
            &encoding_aes_key,
            entry.allowed_senders.clone(),
            shutdown.clone(),
            media_dir.to_path_buf(),
        )
        .with_webhook_port(webhook_port),
    ));
    Ok(())
}

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use eyre::WrapErr;
use octos_bus::ChannelManager;

use super::{settings_str, settings_u64};
use crate::config::ChannelEntry;

pub fn register(
    channel_mgr: &mut ChannelManager,
    entry: &ChannelEntry,
    shutdown: &Arc<AtomicBool>,
) -> eyre::Result<()> {
    let imap_host = settings_str(&entry.settings, "imap_host", "");
    let imap_port = settings_u64(&entry.settings, "imap_port", 993) as u16;
    let smtp_host = settings_str(&entry.settings, "smtp_host", "");
    let smtp_port = settings_u64(&entry.settings, "smtp_port", 465) as u16;
    let user_env = settings_str(&entry.settings, "username_env", "EMAIL_USERNAME");
    let pass_env = settings_str(&entry.settings, "password_env", "EMAIL_PASSWORD");
    let username = std::env::var(&user_env).wrap_err_with(|| format!("{user_env} not set"))?;
    let password = std::env::var(&pass_env).wrap_err_with(|| format!("{pass_env} not set"))?;
    let from_address = settings_str(&entry.settings, "from_address", &username);
    let poll_interval = settings_u64(&entry.settings, "poll_interval_secs", 30);
    let max_body_chars = settings_u64(&entry.settings, "max_body_chars", 10000) as usize;

    let email_config = octos_bus::email_channel::EmailConfig {
        imap_host,
        imap_port,
        smtp_host,
        smtp_port,
        username,
        password,
        from_address,
        poll_interval_secs: poll_interval,
        allowed_senders: entry.allowed_senders.clone(),
        max_body_chars,
    };
    channel_mgr.register(Arc::new(octos_bus::EmailChannel::new(
        email_config,
        shutdown.clone(),
    )));
    Ok(())
}

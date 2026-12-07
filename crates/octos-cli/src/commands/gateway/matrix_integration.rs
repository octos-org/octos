use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use async_trait::async_trait;
use eyre::{Result, WrapErr};
use tracing::warn;

use crate::cron_tool::CronTool;

use super::prompt::settings_str;

const MATRIX_DEFAULT_HOMESERVER: &str = "http://localhost:6167";

fn bool_setting(settings: &serde_json::Value, snake: &str, camel: &str, default: bool) -> bool {
    settings
        .get(snake)
        .or_else(|| settings.get(camel))
        .and_then(|v| v.as_bool())
        .unwrap_or(default)
}

fn non_empty_str<'a>(settings: &'a serde_json::Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| settings.get(key)?.as_str().filter(|s| !s.trim().is_empty()))
}

/// Returns `true` when the channel entry selects user-account (client) mode.
/// Defaults to appservice mode when `mode` is unset.
pub(super) fn matrix_is_user_mode(entry: &crate::config::ChannelEntry) -> bool {
    entry
        .settings
        .get("mode")
        .and_then(|v| v.as_str())
        .is_some_and(|mode| mode.eq_ignore_ascii_case("user"))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct MatrixChannelSettings {
    pub(super) homeserver: String,
    pub(super) as_token: String,
    pub(super) hs_token: String,
    pub(super) server_name: String,
    pub(super) sender_localpart: String,
    pub(super) user_prefix: String,
    pub(super) port: u16,
    pub(super) allowed_senders: Vec<String>,
    /// Appservice mention-only gating. When `true` (the default), a bot in a
    /// multi-participant room only replies when explicitly addressed; a 1:1 DM
    /// still replies to everything.
    pub(super) mention_only: bool,
    /// #1546: senders whose inbound messages are dropped before any handler
    /// runs — typically other bots sharing a room, to break bot-to-bot
    /// `m.text` reply loops.
    pub(super) ignored_senders: Vec<String>,
}

impl MatrixChannelSettings {
    pub(super) fn from_entry(entry: &crate::config::ChannelEntry) -> Result<Self> {
        let s = &entry.settings;
        let as_token = settings_str(s, "as_token", "");
        let hs_token = settings_str(s, "hs_token", "");
        if as_token.is_empty() || hs_token.is_empty() {
            eyre::bail!("matrix channel requires settings.as_token and settings.hs_token");
        }

        let port = match s.get("port").and_then(|v| v.as_u64()) {
            Some(raw) => u16::try_from(raw)
                .map_err(|_| eyre::eyre!("matrix channel port out of range: {raw}"))?,
            None => 8009,
        };

        // Safe-by-default: gate replies behind an explicit mention in
        // multi-participant rooms unless the operator opts out.
        let mention_only = bool_setting(s, "mention_only", "mentionOnly", true);

        Ok(Self {
            homeserver: settings_str(s, "homeserver", MATRIX_DEFAULT_HOMESERVER),
            as_token,
            hs_token,
            server_name: settings_str(s, "server_name", "localhost"),
            sender_localpart: settings_str(s, "sender_localpart", "bot"),
            user_prefix: settings_str(s, "user_prefix", "bot_"),
            port,
            allowed_senders: entry.allowed_senders.clone(),
            mention_only,
            ignored_senders: s
                .get("ignored_senders")
                .and_then(|v| v.as_array())
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default(),
        })
    }

    pub(super) fn build_channel(
        &self,
        shutdown: Arc<AtomicBool>,
        data_dir: &std::path::Path,
    ) -> Arc<octos_bus::MatrixChannel> {
        Arc::new(
            octos_bus::MatrixChannel::new(
                &self.homeserver,
                &self.as_token,
                &self.hs_token,
                &self.server_name,
                &self.sender_localpart,
                &self.user_prefix,
                self.port,
                shutdown,
            )
            .with_admin_allowed_senders(self.allowed_senders.clone())
            .with_ignored_senders(self.ignored_senders.clone())
            .with_media_dir(data_dir.join("media"))
            .with_mention_only(self.mention_only)
            .with_bot_router(data_dir),
        )
    }
}

/// Settings for the user-account (client) Matrix channel.
///
/// Logs in as a regular Matrix account via an access token or password and
/// long-polls `/sync` — no homeserver-side appservice registration needed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct MatrixUserChannelSettings {
    pub(super) homeserver: String,
    pub(super) user_id: Option<String>,
    pub(super) access_token: Option<String>,
    pub(super) password: Option<String>,
    pub(super) device_name: Option<String>,
    pub(super) rooms: Vec<String>,
    pub(super) auto_join: octos_bus::MatrixAutoJoin,
    pub(super) auto_join_allowlist: Vec<String>,
    pub(super) group_policy: octos_bus::MatrixGroupPolicy,
    pub(super) require_mention: bool,
    pub(super) mention_policy: octos_bus::MatrixMentionPolicy,
    pub(super) allowed_senders: Vec<String>,
}

impl MatrixUserChannelSettings {
    pub(super) fn from_entry(entry: &crate::config::ChannelEntry) -> Result<Self> {
        let s = &entry.settings;
        let opt = |key: &str| non_empty_str(s, &[key]).map(str::to_owned);

        let access_token = opt("access_token");
        let user_id = opt("user_id");
        let password = opt("password");
        if access_token.is_none() && (user_id.is_none() || password.is_none()) {
            eyre::bail!(
                "matrix user channel requires settings.access_token or settings.user_id + settings.password"
            );
        }

        let string_array = |keys: &[&str]| {
            keys.iter()
                .find_map(|key| s.get(key))
                .and_then(|value| {
                    if let Some(arr) = value.as_array() {
                        Some(
                            arr.iter()
                                .filter_map(|v| v.as_str().map(str::to_owned))
                                .collect(),
                        )
                    } else {
                        value.as_str().map(|raw| {
                            raw.split(',')
                                .map(str::trim)
                                .filter(|item| !item.is_empty())
                                .map(str::to_owned)
                                .collect()
                        })
                    }
                })
                .unwrap_or_default()
        };

        let auto_join = non_empty_str(s, &["auto_join", "autoJoin"])
            .map(octos_bus::MatrixAutoJoin::parse)
            .unwrap_or_default();
        let group_policy = non_empty_str(s, &["group_policy", "groupPolicy"])
            .map(octos_bus::MatrixGroupPolicy::parse)
            .unwrap_or_default();
        let require_mention = bool_setting(s, "require_mention", "requireMention", true);
        let mention_policy = non_empty_str(s, &["mention_policy", "mentionPolicy"])
            .map(|raw| {
                let trimmed = raw.trim();
                if !trimmed.eq_ignore_ascii_case("open") && !trimmed.eq_ignore_ascii_case("strict")
                {
                    warn!(
                        value = %raw,
                        "unrecognized matrix mention_policy; falling back to strict"
                    );
                }
                octos_bus::MatrixMentionPolicy::parse(raw)
            })
            .unwrap_or_default();

        Ok(Self {
            homeserver: settings_str(s, "homeserver", MATRIX_DEFAULT_HOMESERVER),
            user_id,
            access_token,
            password,
            device_name: opt("device_name"),
            rooms: string_array(&["rooms"]),
            auto_join,
            auto_join_allowlist: string_array(&["auto_join_allowlist", "autoJoinAllowlist"]),
            group_policy,
            require_mention,
            mention_policy,
            allowed_senders: entry.allowed_senders.clone(),
        })
    }

    pub(super) fn build_channel(
        &self,
        shutdown: Arc<AtomicBool>,
        data_dir: &std::path::Path,
        channel_index: usize,
    ) -> Arc<octos_bus::MatrixUserChannel> {
        Arc::new(
            octos_bus::MatrixUserChannel::new(
                &self.homeserver,
                self.user_id.clone(),
                self.access_token.clone(),
                self.password.clone(),
                self.device_name.clone(),
                self.rooms.clone(),
                self.auto_join,
                self.auto_join_allowlist.clone(),
                self.group_policy,
                self.require_mention,
                self.mention_policy,
                self.allowed_senders.clone(),
                shutdown,
            )
            .with_channel_index(channel_index)
            .with_invite_store(octos_bus::MatrixInviteStore::for_profile_data_dir(data_dir)),
        )
    }
}

/// Bot lifecycle manager for slash commands in Matrix rooms.
///
/// Operates inside the running gateway (async context), uses `MatrixChannel`
/// directly for virtual user registration (no HTTP round-trip to self).
pub(super) struct GatewayBotManager {
    pub(super) store: Arc<crate::profiles::ProfileStore>,
    pub(super) channel: Arc<octos_bus::MatrixChannel>,
    pub(super) parent_profile_id: String,
    pub(super) cron_service: Arc<octos_bus::CronService>,
}

#[async_trait]
impl octos_bus::BotManager for GatewayBotManager {
    async fn create_bot(
        &self,
        username: &str,
        name: &str,
        system_prompt: Option<&str>,
        sender: &str,
        visibility: octos_bus::BotVisibility,
    ) -> eyre::Result<String> {
        use crate::profiles::GatewaySettings;

        if username.is_empty()
            || !username
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        {
            eyre::bail!(
                "username `{username}` is invalid — only lowercase letters, digits, and underscores are allowed"
            );
        }

        let parent = self
            .store
            .get(&self.parent_profile_id)?
            .ok_or_else(|| eyre::eyre!("parent profile '{}' not found", self.parent_profile_id))?;

        let (server_name, user_prefix) = parent
            .config
            .channels
            .iter()
            .find_map(|ch| match ch {
                crate::profiles::ChannelCredentials::Matrix {
                    server_name,
                    user_prefix,
                    ..
                } => Some((server_name.as_str(), user_prefix.as_str())),
                _ => None,
            })
            .ok_or_else(|| eyre::eyre!("parent profile has no Matrix channel"))?;

        let matrix_user_id = format!("@{user_prefix}{username}:{server_name}");

        let gateway = GatewaySettings {
            system_prompt: system_prompt.map(str::to_string),
            ..Default::default()
        };
        let mut sub = self.store.create_sub_account(
            &self.parent_profile_id,
            username,
            username,
            name,
            vec![],
            gateway,
        )?;
        sub.name = name.to_string();
        sub.config.env_vars.insert(
            "OCTOS_MATRIX_BOT_USER_ID".to_string(),
            matrix_user_id.clone(),
        );
        sub.updated_at = chrono::Utc::now();
        self.store.save(&sub)?;

        if let Err(e) = self
            .channel
            .register_bot_owned(&matrix_user_id, &sub.id, sender, visibility)
            .await
        {
            if let Err(delete_error) = self.store.delete(&sub.id) {
                warn!(
                    profile_id = %sub.id,
                    error = %delete_error,
                    "failed to roll back Matrix bot profile after registration failure"
                );
            }
            eyre::bail!("Failed to register Matrix user: {e}");
        }

        let visibility_label = match visibility {
            octos_bus::BotVisibility::Public => "public",
            octos_bus::BotVisibility::Private => "private",
        };

        Ok(format!(
            "Bot **{name}** created successfully!\n\
             \n\
             - Matrix ID: `{matrix_user_id}`\n\
             - Profile ID: `{}`\n\
             - Visibility: `{visibility_label}`\n\
             \n\
             You can now send a direct message to `{matrix_user_id}` to start chatting.",
            sub.id
        ))
    }

    async fn delete_bot(&self, matrix_user_id: &str, sender: &str) -> eyre::Result<String> {
        let botfather_user_id = self.channel.bot_user_id();
        if matrix_user_id == botfather_user_id {
            eyre::bail!("the BotFather bot (`{botfather_user_id}`) cannot be deleted");
        }

        let entry = self
            .channel
            .bot_router()
            .get_entry(matrix_user_id)
            .await
            .ok_or_else(|| {
                eyre::eyre!(
                    "bot `{matrix_user_id}` not found — use `/listbots` to see registered bots"
                )
            })?;
        if !self.channel.is_operator_sender(sender) {
            if entry.owner.is_empty() {
                eyre::bail!(
                    "bot `{matrix_user_id}` is a legacy bot and can only be deleted by an operator"
                );
            }
            if entry.owner != sender {
                eyre::bail!("You can only delete bots you created.");
            }
        }
        let profile_id = entry.profile_id;

        if profile_id == self.parent_profile_id {
            eyre::bail!("the parent profile cannot be deleted");
        }

        let profile = self
            .store
            .get(&profile_id)?
            .ok_or_else(|| eyre::eyre!("profile `{profile_id}` no longer exists"))?;

        if !self.store.delete(&profile_id)? {
            eyre::bail!("profile `{profile_id}` no longer exists");
        }

        if let Err(error) = self.channel.unregister_bot(matrix_user_id).await {
            self.store.save(&profile).wrap_err_with(|| {
                format!(
                    "failed to unregister bot `{matrix_user_id}` and failed to restore profile `{profile_id}`"
                )
            })?;
            return Err(error.wrap_err(format!(
                "failed to unregister bot `{matrix_user_id}`; profile `{profile_id}` restored"
            )));
        }

        // Released only once deletion is final: the failure path above
        // restores the profile, which would then point at a released item.
        crate::profiles::release_deleted_profiles_keychain_items(
            &self.store,
            std::iter::once(&profile),
        );

        Ok(format!(
            "Bot `{matrix_user_id}` deleted (profile `{profile_id}` removed)."
        ))
    }

    async fn list_bots(&self, sender: &str) -> eyre::Result<String> {
        let mut public_lines = Vec::new();
        let mut private_lines = Vec::new();
        let is_operator = self.channel.is_operator_sender(sender);

        let mut entries = self.channel.bot_router().list_entries().await;
        entries.sort_by(|a, b| a.0.cmp(&b.0));

        for (matrix_id, entry) in entries {
            let name = self
                .store
                .get(&entry.profile_id)
                .ok()
                .flatten()
                .map(|p| p.name)
                .filter(|n| !n.is_empty());
            let display = match name {
                Some(name) => format!("**{name}** `{matrix_id}`"),
                None => format!("`{matrix_id}`"),
            };

            match entry.visibility {
                octos_bus::BotVisibility::Public => {
                    let legacy = if entry.owner.is_empty() && is_operator {
                        " [legacy-ownerless]"
                    } else {
                        ""
                    };
                    let yours = if entry.owner == sender {
                        " (yours)"
                    } else {
                        ""
                    };
                    public_lines.push(format!("• {display}{legacy}{yours}"));
                }
                octos_bus::BotVisibility::Private if entry.owner == sender => {
                    private_lines.push(format!("• {display}"));
                }
                octos_bus::BotVisibility::Private => {}
            }
        }

        let mut output = Vec::new();
        if !public_lines.is_empty() {
            output.push("**Public bots:**".to_string());
            output.extend(public_lines);
        }
        if !private_lines.is_empty() {
            if !output.is_empty() {
                output.push(String::new());
            }
            output.push("**Your private bots:**".to_string());
            output.extend(private_lines);
        }
        if output.is_empty() {
            return Ok("No bots available.".to_string());
        }

        Ok(output.join("\n"))
    }

    async fn schedule_bot_task(
        &self,
        request: &str,
        _sender: &str,
        room_id: &str,
    ) -> eyre::Result<String> {
        Ok(CronTool::add_natural_language_for_context(
            &self.cron_service,
            "matrix",
            room_id,
            request,
        )?
        .output)
    }

    async fn list_schedules(&self, _sender: &str, room_id: &str) -> eyre::Result<String> {
        Ok(CronTool::list_jobs_for_context(self.cron_service.as_ref(), "matrix", room_id).output)
    }

    async fn unschedule_bot_task(
        &self,
        job_id: &str,
        _sender: &str,
        room_id: &str,
    ) -> eyre::Result<String> {
        Ok(CronTool::remove_job_for_context(&self.cron_service, "matrix", room_id, job_id).output)
    }
}

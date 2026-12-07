//! /account command handler for sub-account management.

use std::sync::Arc;

/// Verify a sub-account belongs to the given parent, returning the profile or an error message.
fn verify_sub_account(
    store: &crate::profiles::ProfileStore,
    sub_id: &str,
    parent_id: &str,
) -> Result<crate::profiles::UserProfile, String> {
    match store.get(sub_id) {
        Ok(Some(p)) if p.parent_id.as_deref() == Some(parent_id) => Ok(p),
        Ok(Some(_)) => Err(format!("'{sub_id}' is not a sub-account of this profile.")),
        Ok(None) => Err(format!("Sub-account '{sub_id}' not found.")),
        Err(e) => Err(format!("Error: {e}")),
    }
}

fn set_sub_account_enabled(
    store: &crate::profiles::ProfileStore,
    sub_id: &str,
    parent_id: &str,
    enable: bool,
) -> String {
    let (usage_cmd, verb, action) = if enable {
        ("start", "Enabled", "start")
    } else {
        ("stop", "Disabled", "stop")
    };
    if sub_id.is_empty() {
        return format!("Usage: /account {usage_cmd} <sub-id>");
    }
    let mut profile = match verify_sub_account(store, sub_id, parent_id) {
        Ok(p) => p,
        Err(msg) => return msg,
    };
    profile.enabled = enable;
    profile.updated_at = chrono::Utc::now();
    match store.save(&profile) {
        Ok(()) => format!("{verb} sub-account: {sub_id}\nGateway will {action} within ~5 seconds."),
        Err(e) => format!("Error saving: {e}"),
    }
}

/// Handle /account command — sub-account CRUD operations.
pub async fn handle_account_command(
    args: &str,
    parent_profile_id: Option<&str>,
    profile_store: &Option<Arc<crate::profiles::ProfileStore>>,
) -> String {
    let Some(parent_id) = parent_profile_id else {
        return "Account management requires a profile-based gateway.".to_string();
    };
    let Some(store) = profile_store else {
        return "Account management is not available (no octos-home configured).".to_string();
    };

    let (cmd, rest) = args
        .split_once(' ')
        .map_or((args, ""), |(c, r)| (c, r.trim()));
    match cmd {
        "" | "list" => match store.list_sub_accounts(parent_id) {
            Ok(subs) if subs.is_empty() => {
                "No sub-accounts.\nCreate one with: /account create <sub-account-id> <public-subdomain> <display name>".to_string()
            }
            Ok(subs) => {
                let mut lines = vec!["Sub-accounts:".to_string()];
                for s in &subs {
                    let status = if s.enabled { "enabled" } else { "disabled" };
                    let ch_types: Vec<&str> = s
                        .config
                        .channels
                        .iter()
                        .map(crate::commands::account::channel_type)
                        .collect();
                    let sb = if s.config.sandbox.enabled {
                        " | sandbox: ON"
                    } else {
                        ""
                    };
                    lines.push(format!(
                        "  {} — {} ({}) [{}]{sb}",
                        s.id,
                        s.name,
                        status,
                        ch_types.join(", ")
                    ));
                }
                lines.join("\n")
            }
            Err(e) => format!("Error: {e}"),
        },

        "create" => {
            let mut fields = rest.splitn(3, ' ');
            let sub_account_id = fields.next().unwrap_or("").trim();
            let public_subdomain = fields.next().unwrap_or("").trim();
            let name = fields.next().unwrap_or("").trim();
            if sub_account_id.is_empty() || public_subdomain.is_empty() || name.is_empty() {
                return "Usage: /account create <sub-account-id> <public-subdomain> <display name>".to_string();
            }
            match store.create_sub_account(
                parent_id,
                sub_account_id,
                public_subdomain,
                name,
                vec![],
                crate::profiles::GatewaySettings::default(),
            ) {
                Ok(sub) => format!(
                    "Created sub-account: {}\nAdd channels via dashboard or CLI:\n  octos account create --profile {} --sub-account-id {} --public-subdomain {} {} --telegram-token <token>",
                    sub.id, parent_id, sub_account_id, public_subdomain, name
                ),
                Err(e) => format!("Error: {e}"),
            }
        }

        "delete" => {
            if rest.is_empty() {
                return "Usage: /account delete <sub-id>".to_string();
            }
            let profile = match verify_sub_account(store, rest, parent_id) {
                Ok(profile) => profile,
                Err(msg) => return msg,
            };
            match store.delete(rest) {
                Ok(true) => {
                    crate::profiles::release_deleted_profiles_keychain_items(
                        store,
                        std::iter::once(&profile),
                    );
                    format!("Deleted sub-account: {rest}")
                }
                Ok(false) => format!("Sub-account '{rest}' not found"),
                Err(e) => format!("Error: {e}"),
            }
        }

        "update" => handle_account_update(rest, parent_id, store),

        // /account start <sub-id> — enable and trigger gateway start
        "start" | "enable" => set_sub_account_enabled(store, rest, parent_id, true),

        // /account stop <sub-id> — disable and trigger gateway stop
        "stop" | "disable" => set_sub_account_enabled(store, rest, parent_id, false),

        // /account restart <sub-id> — touch profile to trigger gateway restart
        "restart" => {
            if rest.is_empty() {
                return "Usage: /account restart <sub-id>".to_string();
            }
            let mut profile = match verify_sub_account(store, rest, parent_id) {
                Ok(p) => p,
                Err(msg) => return msg,
            };
            if !profile.enabled {
                return format!(
                    "Sub-account '{rest}' is disabled. Use /account start {rest} first."
                );
            }
            profile.updated_at = chrono::Utc::now();
            match store.save(&profile) {
                Ok(()) => format!(
                    "Restarting sub-account: {rest}\nGateway will restart within ~5 seconds."
                ),
                Err(e) => format!("Error saving: {e}"),
            }
        }

        other => format!(
            "Unknown sub-command: {other}\nUsage: /account [list|create|update|delete|start|stop|restart]\n  /account list — list sub-accounts\n  /account create <name> — create sub-account\n  /account update <sub-id> key=value ... — update config\n  /account start <sub-id> — enable & start gateway\n  /account stop <sub-id> — disable & stop gateway\n  /account restart <sub-id> — restart gateway\n  /account delete <sub-id> — delete sub-account"
        ),
    }
}

/// Handle /account update <sub-id> key=value key=value ...
fn handle_account_update(
    rest: &str,
    parent_id: &str,
    store: &crate::profiles::ProfileStore,
) -> String {
    let rest = rest.trim();
    let mut tokens = rest.splitn(2, ' ');
    let sub_id = tokens.next().unwrap_or("").trim();
    let kv_str = tokens.next().unwrap_or("").trim();
    if sub_id.is_empty() || kv_str.is_empty() {
        return "Usage: /account update <sub-id> key=value [key=value ...]\n\
            Keys: telegram-token, telegram-senders, \
            feishu-app-id, feishu-app-secret, system-prompt, enabled, \
            sandbox, sandbox-mode, sandbox-network\n\
            Example: /account update my--bot sandbox=true sandbox-mode=auto"
            .to_string();
    }
    let mut profile = match verify_sub_account(store, sub_id, parent_id) {
        Ok(p) => p,
        Err(msg) => return msg,
    };

    let name_slug = profile.name.to_uppercase().replace([' ', '-'], "_");
    let mut changed = Vec::new();

    // Parse key=value pairs (simple split on '=')
    for pair in kv_str.split_whitespace() {
        let (key, val) = pair.split_once('=').unwrap_or((pair, ""));
        match key {
            "telegram-token" => {
                let env_name = format!("TELEGRAM_BOT_TOKEN_{name_slug}");
                profile.config.channels.retain(|ch| {
                    !matches!(ch, crate::profiles::ChannelCredentials::Telegram { .. })
                });
                profile
                    .config
                    .channels
                    .push(crate::profiles::ChannelCredentials::Telegram {
                        token_env: env_name.clone(),
                        allowed_senders: String::new(),
                    });
                profile.config.env_vars.insert(env_name, val.to_string());
                changed.push("telegram channel");
            }
            "telegram-senders" => {
                let mut found = false;
                for ch in &mut profile.config.channels {
                    if let crate::profiles::ChannelCredentials::Telegram {
                        allowed_senders, ..
                    } = ch
                    {
                        *allowed_senders = val.to_string();
                        found = true;
                    }
                }
                if found {
                    changed.push("telegram senders");
                } else {
                    return "No Telegram channel to update senders on. Set telegram-token first."
                        .to_string();
                }
            }
            "feishu-app-id" | "feishu-app-secret" => {
                let id_env = format!("LARK_APP_ID_{name_slug}");
                let secret_env = format!("LARK_APP_SECRET_{name_slug}");
                if key == "feishu-app-id" {
                    profile
                        .config
                        .env_vars
                        .insert(id_env.clone(), val.to_string());
                } else {
                    profile
                        .config
                        .env_vars
                        .insert(secret_env.clone(), val.to_string());
                }
                // Ensure Feishu channel exists
                if !profile
                    .config
                    .channels
                    .iter()
                    .any(|ch| matches!(ch, crate::profiles::ChannelCredentials::Feishu { .. }))
                {
                    profile
                        .config
                        .channels
                        .push(crate::profiles::ChannelCredentials::Feishu {
                            app_id_env: id_env,
                            app_secret_env: secret_env,
                            mode: "webhook".to_string(),
                            region: String::new(),
                            webhook_port: None,
                            verification_token_env: String::new(),
                            encrypt_key_env: String::new(),
                        });
                }
                changed.push("feishu channel");
            }
            "system-prompt" => {
                profile.config.gateway.system_prompt = if val.is_empty() {
                    None
                } else {
                    Some(val.to_string())
                };
                changed.push("system prompt");
            }
            "enabled" => {
                let en = val == "true" || val == "1";
                profile.enabled = en;
                changed.push(if en { "enabled" } else { "disabled" });
            }
            "sandbox" => {
                let on = val == "true" || val == "1" || val == "on";
                profile.config.sandbox.enabled = on;
                changed.push(if on {
                    "sandbox enabled"
                } else {
                    "sandbox disabled"
                });
            }
            "sandbox-mode" => {
                profile.config.sandbox.mode = match val {
                    "auto" => octos_agent::SandboxMode::Auto,
                    "macos" => octos_agent::SandboxMode::Macos,
                    "docker" => octos_agent::SandboxMode::Docker,
                    "bwrap" => octos_agent::SandboxMode::Bwrap,
                    "landlock" => octos_agent::SandboxMode::Landlock,
                    "appcontainer" => octos_agent::SandboxMode::AppContainer,
                    _ => {
                        return format!(
                            "Invalid sandbox mode: {val}\nValid modes: auto, macos, docker, bwrap, landlock, appcontainer"
                        );
                    }
                };
                changed.push("sandbox mode");
            }
            "sandbox-network" => {
                let net = val == "true" || val == "1";
                profile.config.sandbox.allow_network = net;
                changed.push(if net {
                    "sandbox network allowed"
                } else {
                    "sandbox network blocked"
                });
            }
            _ => {
                return format!(
                    "Unknown key: {key}\nValid keys: telegram-token, telegram-senders, feishu-app-id, feishu-app-secret, system-prompt, enabled, sandbox, sandbox-mode, sandbox-network"
                );
            }
        }
    }

    if changed.is_empty() {
        return "Nothing to update.".to_string();
    }

    profile.updated_at = chrono::Utc::now();
    match store.save(&profile) {
        Ok(()) => {
            let mut msg = format!("Updated sub-account: {sub_id}");
            for c in &changed {
                msg.push_str(&format!("\n  - {c}"));
            }
            msg.push_str("\nGateway will auto-restart to pick up changes.");
            msg
        }
        Err(e) => format!("Error saving: {e}"),
    }
}

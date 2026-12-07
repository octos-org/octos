//! Channels CLI subcommands for showing channel configuration.

use std::path::PathBuf;

use clap::{Args, Subcommand};
use colored::Colorize;
use eyre::{Result, WrapErr};

use super::Executable;
use crate::config::Config;

/// Manage messaging channels.
#[derive(Debug, Args)]
pub struct ChannelsCommand {
    /// Working directory (defaults to current directory).
    #[arg(short, long)]
    pub cwd: Option<PathBuf>,

    #[command(subcommand)]
    pub subcommand: ChannelsSubcommand,
}

#[derive(Debug, Subcommand)]
pub enum ChannelsSubcommand {
    /// Show configured channels and their status.
    Status,
}

impl Executable for ChannelsCommand {
    fn execute(self) -> Result<()> {
        let cwd = match self.cwd {
            Some(p) => p,
            None => std::env::current_dir().wrap_err("failed to get current directory")?,
        };

        match self.subcommand {
            ChannelsSubcommand::Status => cmd_status(&cwd),
        }
    }
}

fn cmd_status(cwd: &std::path::Path) -> Result<()> {
    let ctx = super::resolve_command_context(None)?;
    let config = Config::load_with_context(cwd, &ctx)?;

    let channels = match &config.gateway {
        Some(gw) => &gw.channels,
        None => {
            println!("No gateway configuration found.");
            println!(
                "{}",
                "Add a 'gateway' section to .octos/config.json to enable channels.".dimmed()
            );
            return Ok(());
        }
    };

    if channels.is_empty() {
        println!("No channels configured.");
        return Ok(());
    }

    println!("{}", "Channel Status".cyan().bold());
    println!("{}", "=".repeat(60));
    println!();

    println!(
        "  {:<14} {:<12} {:<32}",
        "Channel".bold(),
        "Compiled".bold(),
        "Configuration".bold()
    );
    println!("  {}", "-".repeat(56));

    for entry in channels {
        let compiled = is_channel_compiled(&entry.channel_type);
        let compiled_str = if compiled {
            "yes".green().to_string()
        } else {
            "no".red().to_string()
        };

        let config_info = channel_config_summary(&entry.channel_type, &entry.settings);

        let senders = if entry.allowed_senders.is_empty() {
            String::new()
        } else {
            format!(" (allow: {})", entry.allowed_senders.join(", "))
        };

        println!(
            "  {:<14} {:<12} {}{}",
            entry.channel_type.cyan(),
            compiled_str,
            config_info,
            senders.dimmed(),
        );
    }

    println!();
    Ok(())
}

fn is_channel_compiled(channel_type: &str) -> bool {
    match channel_type {
        "cli" => true,
        #[cfg(feature = "telegram")]
        "telegram" => true,
        #[cfg(feature = "discord")]
        "discord" => true,
        #[cfg(feature = "feishu")]
        "feishu" | "lark" => true,
        #[cfg(feature = "wecom-bot")]
        "wecom-bot" => true,
        #[cfg(feature = "matrix")]
        "matrix" => true,
        _ => false,
    }
}

fn env_var_status(settings: &serde_json::Value, key: &str, default_env: &str) -> String {
    let env = settings
        .get(key)
        .and_then(|v| v.as_str())
        .unwrap_or(default_env);
    let state = if std::env::var(env).is_ok() {
        "set"
    } else {
        "not set"
    };
    format!("{env}: {state}")
}

fn channel_config_summary(channel_type: &str, settings: &serde_json::Value) -> String {
    match channel_type {
        "cli" => "built-in".into(),
        "telegram" => env_var_status(settings, "token_env", "TELEGRAM_BOT_TOKEN"),
        "discord" => env_var_status(settings, "token_env", "DISCORD_BOT_TOKEN"),
        "feishu" | "lark" => env_var_status(settings, "app_id_env", "FEISHU_APP_ID"),
        other => format!("unknown: {other}"),
    }
}

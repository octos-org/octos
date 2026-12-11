//! Official on-demand extension manager (`octos ext`) and local skill manager (`octos skill`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use clap::Subcommand;
use eyre::{Result, WrapErr, bail, eyre};
use octos_server::mcp::{install_skill, list_local_skills, remove_skill};
use octos_store::Store;
use octos_ui_protocol::McpTransport;
use tokio::process::Command;

#[derive(Debug, Clone, Copy)]
pub struct OfficialExtension {
    pub name: &'static str,
    pub package: &'static str,
    pub binary: &'static str,
    pub repo: &'static str,
    pub description: &'static str,
    pub mcp_args: &'static [&'static str],
    pub register_mcp: bool,
    pub has_skill: bool,
}

pub const OFFICIAL_EXTENSIONS: &[OfficialExtension] = &[
    OfficialExtension {
        name: "web-tools",
        package: "octos-web-tools",
        binary: "octos-web-tools",
        repo: "https://github.com/octos-org/octos-web-tools",
        description: "Browser automation, web fetch & web search (MCP)",
        mcp_args: &[],
        register_mcp: true,
        has_skill: true,
    },
    OfficialExtension {
        name: "office",
        package: "octos-office",
        binary: "octos-office",
        repo: "https://github.com/octos-org/octos-office",
        description: "DOCX / XLSX / PPTX creation, extraction & OOXML tools (CLI + MCP)",
        mcp_args: &["mcp"],
        register_mcp: true,
        has_skill: true,
    },
    OfficialExtension {
        name: "voice",
        package: "octos-voice",
        binary: "octos-voice",
        repo: "https://github.com/octos-org/octos-voice",
        description: "OpenAI-compatible & local TTS / STT voice server (MCP)",
        mcp_args: &[],
        register_mcp: true,
        has_skill: true,
    },
    OfficialExtension {
        name: "channels",
        package: "octos-channels",
        binary: "octos-channels",
        repo: "https://github.com/octos-org/octos-channels",
        description: "Standalone IM bridge (Telegram, Discord, Feishu, WeCom, Matrix) over OUP",
        mcp_args: &[],
        register_mcp: false,
        has_skill: false,
    },
];

#[derive(Debug, Subcommand)]
pub enum ExtCommands {
    /// List official opt-in extensions and their installation status.
    List,
    /// Install one or more official extensions (builds binary, registers MCP, installs SKILL.md).
    Install {
        /// Extension names (web-tools, office, voice, channels).
        #[arg(required = true)]
        names: Vec<String>,
    },
    /// Remove one or more extensions (removes binary, unregisters MCP, removes SKILL.md).
    Remove {
        /// Extension names (web-tools, office, voice, channels).
        #[arg(required = true)]
        names: Vec<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum SkillCommands {
    /// List installed local skills (workspace + data directory).
    List {
        /// Optional workspace directory to scan alongside the data directory.
        #[arg(short, long)]
        workspace: Option<PathBuf>,
    },
    /// Install a SKILL.md from a Git URL, raw URL, or local file/directory.
    Install {
        /// Git repository URL, raw markdown URL, or local path containing SKILL.md.
        source: String,
        /// Override local skill directory name.
        #[arg(long)]
        name: Option<String>,
    },
    /// Remove an installed skill by name.
    Remove {
        /// Installed skill directory name.
        name: String,
    },
}

pub fn find_extension(raw: &str) -> Option<&'static OfficialExtension> {
    let key = raw.trim().to_ascii_lowercase();
    let normalized = key.strip_prefix("octos-").unwrap_or(&key);
    OFFICIAL_EXTENSIONS.iter().find(|e| e.name == normalized)
}

fn extension_bin_path(data_dir: &Path, ext: &OfficialExtension) -> PathBuf {
    data_dir
        .join("bin")
        .join(format!("{}{}", ext.binary, std::env::consts::EXE_SUFFIX))
}

fn extension_skill_path(data_dir: &Path, ext: &OfficialExtension) -> PathBuf {
    data_dir.join("skills").join(ext.name).join("SKILL.md")
}

fn valid_ext_names() -> String {
    OFFICIAL_EXTENSIONS
        .iter()
        .map(|e| e.name)
        .collect::<Vec<_>>()
        .join(", ")
}

pub async fn run_ext(
    data_dir: &Path,
    store: &Store,
    profile: &str,
    action: ExtCommands,
) -> Result<()> {
    match action {
        ExtCommands::List => {
            println!(
                "{:<11} {:<10} {:<11} {:<7} {:<44} PURPOSE",
                "NAME", "BINARY", "MCP", "SKILL", "REPOSITORY"
            );
            for ext in OFFICIAL_EXTENSIONS {
                let bin_ok = extension_bin_path(data_dir, ext).is_file();
                let mcp_state = if !ext.register_mcp {
                    "n/a (oup)"
                } else if store
                    .find_mcp_connector_by_id_or_name(profile, ext.name)?
                    .or(store.find_mcp_connector_by_id_or_name(profile, ext.package)?)
                    .is_some()
                {
                    "registered"
                } else {
                    "no"
                };
                let skill_state = if !ext.has_skill {
                    "n/a"
                } else if extension_skill_path(data_dir, ext).is_file() {
                    "yes"
                } else {
                    "no"
                };
                println!(
                    "{:<11} {:<10} {:<11} {:<7} {:<44} {}",
                    ext.name,
                    if bin_ok { "installed" } else { "no" },
                    mcp_state,
                    skill_state,
                    ext.repo,
                    ext.description
                );
            }
            Ok(())
        }

        ExtCommands::Install { names } => {
            let mut targets = Vec::with_capacity(names.len());
            for raw in &names {
                let Some(ext) = find_extension(raw) else {
                    bail!(
                        "unknown extension `{raw}`; available: {}",
                        valid_ext_names()
                    );
                };
                if !targets
                    .iter()
                    .any(|e: &&OfficialExtension| e.name == ext.name)
                {
                    targets.push(ext);
                }
            }

            std::fs::create_dir_all(data_dir.join("bin"))?;
            for ext in targets {
                install_one_extension(data_dir, store, profile, ext).await?;
            }
            Ok(())
        }

        ExtCommands::Remove { names } => {
            let mut targets = Vec::with_capacity(names.len());
            for raw in &names {
                let Some(ext) = find_extension(raw) else {
                    bail!(
                        "unknown extension `{raw}`; available: {}",
                        valid_ext_names()
                    );
                };
                if !targets
                    .iter()
                    .any(|e: &&OfficialExtension| e.name == ext.name)
                {
                    targets.push(ext);
                }
            }

            for ext in targets {
                remove_one_extension(data_dir, store, profile, ext).await?;
            }
            Ok(())
        }
    }
}

async fn install_one_extension(
    data_dir: &Path,
    store: &Store,
    profile: &str,
    ext: &OfficialExtension,
) -> Result<()> {
    println!("Installing `{}` from {} ...", ext.name, ext.repo);
    let status = Command::new("cargo")
        .args(["install", "--root"])
        .arg(data_dir)
        .args(["--git", ext.repo, "--force"])
        .status()
        .await
        .wrap_err("failed to invoke `cargo` (ensure Rust/cargo is in PATH)")?;
    if !status.success() {
        bail!(
            "`cargo install` failed for `{}` (exit code {:?})",
            ext.name,
            status.code()
        );
    }

    let bin_path = extension_bin_path(data_dir, ext);
    if !bin_path.is_file() {
        bail!(
            "installation finished but expected binary not found at {}",
            bin_path.display()
        );
    }
    println!("  Binary: {}", bin_path.display());

    if ext.register_mcp {
        let transport = McpTransport::Stdio {
            command: bin_path.to_string_lossy().to_string(),
            args: ext.mcp_args.iter().map(|s| (*s).to_string()).collect(),
            env: BTreeMap::new(),
        };
        if let Some(existing) = store.find_mcp_connector_by_id_or_name(profile, ext.name)? {
            store.update_mcp_connector(&existing.id, None, Some(&transport), Some(true))?;
            println!(
                "  MCP:    updated connector `{}` ({})",
                ext.name, existing.id
            );
        } else {
            let conn = store.create_mcp_connector(profile, ext.name, &transport, true)?;
            println!(
                "  MCP:    registered connector `{}` ({})",
                conn.name, conn.id
            );
        }
    }

    if ext.has_skill {
        match install_skill(data_dir, ext.repo, Some(ext.name)).await {
            Ok(summary) => println!("  Skill:  {}", summary.path),
            Err(err) => eprintln!(
                "  Warning: failed to install SKILL.md for `{}`: {err}",
                ext.name
            ),
        }
    }

    if ext.name == "channels" {
        let cfg_path = data_dir.join("channels.toml");
        if !cfg_path.exists() {
            let gen_status = Command::new(&bin_path)
                .args(["init-config", "--output"])
                .arg(&cfg_path)
                .status()
                .await;
            if gen_status.is_ok_and(|s| s.success()) {
                println!("  Config: generated starter {}", cfg_path.display());
            }
        } else {
            println!("  Config: keeping existing {}", cfg_path.display());
        }
        println!(
            "  Run:    {} --config {} --octos-url http://127.0.0.1:8080",
            bin_path.display(),
            cfg_path.display()
        );
        println!(
            "  Test:   {} --octos-url http://127.0.0.1:8080 send \"Hello from channels\"",
            bin_path.display()
        );
    }

    Ok(())
}

async fn remove_one_extension(
    data_dir: &Path,
    store: &Store,
    profile: &str,
    ext: &OfficialExtension,
) -> Result<()> {
    let mut removed_any = false;

    let bin_path = extension_bin_path(data_dir, ext);
    let had_bin = bin_path.is_file();

    let _ = Command::new("cargo")
        .args(["uninstall", "--root"])
        .arg(data_dir)
        .arg(ext.package)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await;

    if bin_path.is_file() {
        std::fs::remove_file(&bin_path)?;
    }
    if had_bin && !bin_path.is_file() {
        println!("  Binary: removed {}", bin_path.display());
        removed_any = true;
    }

    if ext.register_mcp {
        for candidate in [ext.name, ext.package] {
            if let Some(conn) = store.find_mcp_connector_by_id_or_name(profile, candidate)? {
                store.delete_mcp_connector(&conn.id)?;
                println!("  MCP:    unregistered `{}` ({})", conn.name, conn.id);
                removed_any = true;
            }
        }
    }

    if ext.has_skill && remove_skill(data_dir, ext.name)? {
        println!(
            "  Skill:  removed {}",
            data_dir.join("skills").join(ext.name).display()
        );
        removed_any = true;
    }

    if removed_any {
        println!("Removed extension `{}`.", ext.name);
    } else {
        println!("Extension `{}` was not installed.", ext.name);
    }
    Ok(())
}

pub async fn run_skill(data_dir: &Path, action: SkillCommands) -> Result<()> {
    match action {
        SkillCommands::List { workspace } => {
            let ws = workspace
                .or_else(|| std::env::current_dir().ok())
                .unwrap_or_else(|| data_dir.to_path_buf());
            let skills = list_local_skills(&[ws.as_path(), data_dir]);
            if skills.is_empty() {
                println!("No local skills installed.");
            } else {
                for s in skills {
                    println!(
                        "{}\t{}\t{}",
                        s.name,
                        s.path,
                        s.description.unwrap_or_default()
                    );
                }
            }
            Ok(())
        }
        SkillCommands::Install { source, name } => {
            let summary = install_skill(data_dir, &source, name.as_deref())
                .await
                .map_err(|e| eyre!("failed to install skill: {e}"))?;
            println!("Installed skill `{}` -> {}", summary.name, summary.path);
            Ok(())
        }
        SkillCommands::Remove { name } => {
            if remove_skill(data_dir, &name)? {
                println!("Removed skill `{name}`.");
            } else {
                println!("Skill `{name}` not found.");
            }
            Ok(())
        }
    }
}

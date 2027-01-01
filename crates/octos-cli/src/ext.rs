//! Official on-demand extension manager (`octos ext`) and local skill manager (`octos skill`).
//!
//! Delegates core extension registry, install/remove, and bundled-binary seeding to
//! `octos_server::ext` so CLI and Web UI (`/api/extensions`) share one single source of truth.

use std::path::{Path, PathBuf};

use clap::Subcommand;
use eyre::{Result, bail, eyre};
pub use octos_server::ext::sync_bundled_extensions;
use octos_server::ext::{
    OFFICIAL_EXTENSIONS, OfficialExtension, extension_states, find_extension,
    install_extension_with_progress, remove_extension_with_progress, short_rev, valid_ext_names,
    validate_git_rev,
};
use octos_server::skills::{install_skill_from_source, list_local_skills, remove_skill};
use octos_store::Store;

#[derive(Debug, Subcommand)]
pub enum ExtCommands {
    /// List official opt-in extensions and their installation status.
    List,
    /// Install one or more official extensions (builds binary, registers MCP, installs SKILL.md).
    Install {
        /// Extension names (web-tools, office, media, creative, voice, channels).
        #[arg(required = true)]
        names: Vec<String>,
        /// Override the pinned git revision (commit SHA, tag, or branch) for a single extension.
        #[arg(long)]
        rev: Option<String>,
    },
    /// Remove one or more extensions (removes binary, unregisters MCP, removes SKILL.md).
    Remove {
        /// Extension names (web-tools, office, media, creative, voice, channels).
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
    /// Install a SKILL.md (or multi-skill bundle) from a GitHub repo, Git URL, raw URL, or local path.
    Install {
        /// GitHub `owner/repo`, Git repository URL, raw markdown URL, or local path containing SKILL.md.
        source: String,
        /// Override local skill directory name (for single-skill sources).
        #[arg(long)]
        name: Option<String>,
        /// Optional Git revision (commit SHA, tag, or branch) to pin when cloning a repository.
        #[arg(long)]
        rev: Option<String>,
    },
    /// Remove an installed skill by name.
    Remove {
        /// Installed skill directory name.
        name: String,
    },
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
                "{:<11} {:<10} {:<11} {:<10} {:<9} {:<44} PURPOSE",
                "NAME", "BINARY", "MCP", "SKILL", "REV", "REPOSITORY"
            );
            for ext in OFFICIAL_EXTENSIONS {
                let (bin_state, mcp_state, skill_state) =
                    extension_states(data_dir, store, profile, ext)?;
                println!(
                    "{:<11} {:<10} {:<11} {:<10} {:<9} {:<44} {}",
                    ext.name,
                    bin_state,
                    mcp_state,
                    skill_state,
                    short_rev(ext.rev),
                    ext.repo,
                    ext.description
                );
            }
            Ok(())
        }

        ExtCommands::Install { names, rev } => {
            if rev.is_some() && names.len() > 1 {
                bail!("`--rev` can only be specified when installing a single extension");
            }
            if let Some(ref custom_rev) = rev {
                validate_git_rev(custom_rev)?;
            }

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
                let target_rev = rev.as_deref().unwrap_or(ext.rev);
                println!(
                    "Installing `{}` from {} @ {} ...",
                    ext.name,
                    ext.repo,
                    short_rev(target_rev)
                );
                let report = install_extension_with_progress(
                    data_dir,
                    store,
                    profile,
                    ext,
                    target_rev,
                    &|_phase| {},
                    &|line| println!("  {line}"),
                )
                .await?;
                if ext.name == "channels" {
                    let cfg_path = data_dir.join("channels.toml");
                    println!(
                        "  Run:    {} --config {} --octos-url http://127.0.0.1:8080",
                        report.binary_path.display(),
                        cfg_path.display()
                    );
                }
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
                let removed =
                    remove_extension_with_progress(data_dir, store, profile, ext, &|line| {
                        println!("  {line}");
                    })
                    .await?;
                if removed {
                    println!("Removed extension `{}`.", ext.name);
                } else {
                    println!("Extension `{}` was not installed.", ext.name);
                }
            }
            Ok(())
        }
    }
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
        SkillCommands::Install { source, name, rev } => {
            let summaries =
                install_skill_from_source(data_dir, &source, rev.as_deref(), name.as_deref())
                    .await
                    .map_err(|e| eyre!("failed to install skill: {e}"))?;
            for summary in summaries {
                println!("Installed skill `{}` -> {}", summary.name, summary.path);
            }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn install_rejects_rev_override_with_multiple_extensions() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let err = run_ext(
            dir.path(),
            &store,
            "local",
            ExtCommands::Install {
                names: vec!["web-tools".into(), "office".into()],
                rev: Some("deadbeef".into()),
            },
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("single extension"));
    }
}

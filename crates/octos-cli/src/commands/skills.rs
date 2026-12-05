//! Skills CLI subcommand wrapper.
//!
//! All skill-management operations live in `octos_services::skills_manager` so
//! `api/` and `runtime/` never depend upward on `crate::commands::`.

use std::path::PathBuf;

use clap::{Args, Subcommand};
use eyre::{Result, WrapErr};

use super::{Executable, skills_dev};

pub use octos_services::skills_manager::*;

/// Manage agent skills.
#[derive(Debug, Args)]
pub struct SkillsCommand {
    /// Working directory (defaults to current directory).
    #[arg(short, long)]
    pub cwd: Option<PathBuf>,

    /// Profile ID — install/manage skills in the profile's data directory
    /// (shared by the profile and its sub-accounts).
    #[arg(long)]
    pub profile: Option<String>,

    #[command(subcommand)]
    pub subcommand: SkillsSubcommand,
}

#[derive(Debug, Subcommand)]
pub enum SkillsSubcommand {
    /// List installed skills.
    List,
    /// Install skills from GitHub shorthand, a full Git URL, or a local path.
    Install {
        /// Source: user/repo, user/repo/skill-name, full Git URL, or local path.
        /// Omit when using --all.
        repo: Option<String>,
        /// Install all packages from the registry.
        #[arg(long)]
        all: bool,
        /// Overwrite existing skills.
        #[arg(long)]
        force: bool,
        /// Git branch or tag to clone (default: main).
        #[arg(long, default_value = "main")]
        branch: String,
    },
    /// Remove an installed skill.
    Remove {
        /// Skill name to remove.
        name: String,
    },
    /// Search available skill packages from the registry.
    Search {
        /// Optional search query to filter results.
        query: Option<String>,
        /// Custom registry URL.
        #[arg(long)]
        registry: Option<String>,
    },
    /// Show detailed information about an installed skill.
    Info {
        /// Skill name.
        name: String,
    },
    /// Update an installed skill package from its source.
    Update {
        /// Skill name (or "all" to update everything).
        name: String,
        /// Git branch or tag (overrides stored branch).
        #[arg(long)]
        branch: Option<String>,
    },
    /// Register a skill crate to run from its Rust source through the Relax
    /// JIT (experimental): a source edit is live on the next tool call.
    Dev {
        /// Skill crate folder (Cargo.toml, manifest.json, SKILL.md).
        path: PathBuf,
        /// Environment for the skill, written into its launcher: NAME=VALUE,
        /// or NAME to take the current value. Repeatable.
        #[arg(long = "env", value_name = "NAME[=VALUE]")]
        env: Vec<String>,
        /// Skip the first run, which compiles and caches the skill.
        #[arg(long)]
        no_warm: bool,
        /// Replace an installed skill of the same name.
        #[arg(long)]
        force: bool,
    },
    /// Call one tool of a skill from its Rust source through the Relax JIT
    /// (experimental). The call runs in the current folder.
    Run {
        /// A skill crate folder, or the name of a skill registered with `dev`.
        skill: String,
        /// Tool name.
        tool: String,
        /// JSON input. Default: stdin, or {} when stdin is a terminal.
        input: Option<String>,
    },
    /// Type- and borrow-check a skill's Rust source through the Relax JIT
    /// (experimental). The skill is not run; build scripts and procedural
    /// macros are.
    Check {
        /// A skill crate folder, or the name of a skill registered with `dev`.
        skill: String,
    },
    /// Create a starter skill crate: Cargo.toml, src/main.rs, manifest.json
    /// and SKILL.md.
    New {
        /// Skill name: lower-case letters, digits and hyphens.
        name: String,
        /// Folder to create the crate in (default: the current folder).
        #[arg(long, default_value = ".")]
        path: PathBuf,
    },
    /// Set up or inspect the Relax JIT that runs skills from source
    /// (experimental).
    Jit {
        #[command(subcommand)]
        command: JitSubcommand,
    },
}

#[derive(Debug, Subcommand)]
pub enum JitSubcommand {
    /// Fetch the pinned Relax, apply the fixes this binary carries and build
    /// it under ~/.octos-jit/relax (or OCTOS_RELAX_DIR). Needs git and cargo.
    Setup,
    /// Show which Relax and cargo the source runtime would use.
    Status,
}

impl Executable for SkillsCommand {
    fn execute(self) -> Result<()> {
        let cwd = match self.cwd {
            Some(p) => p,
            None => std::env::current_dir().wrap_err("failed to get current directory")?,
        };

        // Resolve skills directory: per-profile or global
        let skills_dir = if let Some(ref profile_id) = self.profile {
            let data_dir = super::resolve_data_dir(None)?;
            let store = crate::profiles::ProfileStore::open_unified(&data_dir)?;
            resolve_profile_skills_dir(&store, profile_id)?
        } else {
            cwd.join(".octos").join("skills")
        };

        match self.subcommand {
            SkillsSubcommand::List => cmd_list(&skills_dir),
            SkillsSubcommand::Install {
                repo,
                all,
                force,
                branch,
            } => {
                if all {
                    cmd_install_all(&skills_dir, force, &branch)
                } else if let Some(repo) = repo {
                    cmd_install(&skills_dir, &repo, force, &branch)
                } else {
                    eyre::bail!(
                        "Provide a skill source (e.g. user/repo, https://host/org/repo.git, or ./path/to/skill) or use --all to install everything from the registry"
                    )
                }
            }
            SkillsSubcommand::Remove { name } => cmd_remove(&skills_dir, &name),
            SkillsSubcommand::Search { query, registry } => {
                cmd_search(query.as_deref(), registry.as_deref())
            }
            SkillsSubcommand::Info { name } => cmd_info(&skills_dir, &name),
            SkillsSubcommand::Update { name, branch } => {
                cmd_update(&skills_dir, &name, branch.as_deref())
            }
            SkillsSubcommand::Dev {
                path,
                env,
                no_warm,
                force,
            } => skills_dev::cmd_dev(&skills_dir, &path, &env, !no_warm, force),
            SkillsSubcommand::Run { skill, tool, input } => {
                skills_dev::cmd_run(&skills_dir, &skill, &tool, input.as_deref())
            }
            SkillsSubcommand::Check { skill } => skills_dev::cmd_check(&skills_dir, &skill),
            SkillsSubcommand::New { name, path } => skills_dev::cmd_new(&name, &path),
            SkillsSubcommand::Jit { command } => match command {
                JitSubcommand::Setup => skills_dev::cmd_jit_setup(),
                JitSubcommand::Status => skills_dev::cmd_jit_status(),
            },
        }
    }
}

/// Resolve the installed customer skills directory for exactly the requested account.
pub fn resolve_profile_skills_dir(
    store: &crate::profiles::ProfileStore,
    profile_id: &str,
) -> Result<PathBuf> {
    crate::skills_scope::resolve_account_skills_dir(store, profile_id)
}

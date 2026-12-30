//! Official on-demand extension manager (`octos ext`) and local skill manager (`octos skill`).

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use clap::Subcommand;
use eyre::{Result, WrapErr, bail, eyre};
use octos_server::skills::{install_skill, install_skill_bundle, list_local_skills, remove_skill};
use octos_store::Store;
use octos_ui_protocol::McpTransport;
use tokio::process::Command;

#[derive(Debug, Clone, Copy)]
pub struct OfficialExtension {
    pub name: &'static str,
    pub package: &'static str,
    pub binary: &'static str,
    pub repo: &'static str,
    pub rev: &'static str,
    pub description: &'static str,
    pub mcp_args: &'static [&'static str],
    pub register_mcp: bool,
    pub has_skill: bool,
    pub extra_skills: &'static [&'static str],
    pub font_bundle: Option<(&'static str, &'static str)>,
}

const CRAFT_FONTS_REPO: &str = "https://github.com/storytold/craft-fonts.git";
const CRAFT_FONTS_REV: &str = "37827adc41fd165f9a9234ac40f94dbad353aa69";

pub const OFFICIAL_EXTENSIONS: &[OfficialExtension] = &[
    OfficialExtension {
        name: "web-tools",
        package: "octos-web-tools",
        binary: "octos-web-tools",
        repo: "https://github.com/octos-org/octos-web-tools",
        rev: "b211b26ff3466c8ec2505978ca56bd5a42f2e76a",
        description: "Metasearch (18 engines), deep research workflow, recursive crawl, web fetch & browser (MCP)",
        mcp_args: &[],
        register_mcp: true,
        has_skill: true,
        extra_skills: &["deep-research", "deep-crawl"],
        font_bundle: None,
    },
    OfficialExtension {
        name: "office",
        package: "octos-office",
        binary: "octos-office",
        repo: "https://github.com/octos-org/octos-office",
        rev: "01142eaf615b27a297f21f1d247a175cc7e832e4",
        description: "DOCX / XLSX / DeckCraft PPTX & DesignCraft Editorial (PDF/X-4, IDML), OCR, vector tracing & restyle workflow driver (CLI + MCP)",
        mcp_args: &["mcp"],
        register_mcp: true,
        has_skill: true,
        extra_skills: &["pptx", "designcraft-editorial", "pdfcraft"],
        font_bundle: Some((CRAFT_FONTS_REPO, CRAFT_FONTS_REV)),
    },
    OfficialExtension {
        name: "voice",
        package: "octos-voice",
        binary: "octos-voice",
        repo: "https://github.com/octos-org/octos-voice",
        rev: "f01ead1dee9398371ca6b7132a94cc9152337891",
        description: "OpenAI-compatible & local TTS / STT voice server (MCP)",
        mcp_args: &[],
        register_mcp: true,
        has_skill: true,
        extra_skills: &[],
        font_bundle: None,
    },
    OfficialExtension {
        name: "channels",
        package: "octos-channels",
        binary: "octos-channels",
        repo: "https://github.com/octos-org/octos-channels",
        rev: "e096d03db658901b63769a30b1031f973a0d3688",
        description: "Standalone IM bridge (Telegram, Discord, Feishu, WeCom, Matrix) over OUP",
        mcp_args: &[],
        register_mcp: false,
        has_skill: false,
        extra_skills: &[],
        font_bundle: None,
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
        /// Override the pinned git revision (commit SHA, tag, or branch) for a single extension.
        #[arg(long)]
        rev: Option<String>,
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

fn bundled_extension_bin_for_exe(exe: &Path, ext: &OfficialExtension) -> Option<PathBuf> {
    let bin_name = format!("{}{}", ext.binary, std::env::consts::EXE_SUFFIX);
    if let Some(parent) = exe.parent() {
        let sibling = parent.join(&bin_name);
        if sibling.is_file() {
            return Some(sibling);
        }
    }
    if let Ok(canon) = exe.canonicalize()
        && canon != exe
        && let Some(parent) = canon.parent()
    {
        let sibling = parent.join(&bin_name);
        if sibling.is_file() {
            return Some(sibling);
        }
    }
    None
}

fn bundled_extension_bin(ext: &OfficialExtension) -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    bundled_extension_bin_for_exe(&exe, ext)
}

fn bundled_seed_meta_key(profile: &str, ext_name: &str) -> String {
    format!("bundled_ext_seeded:{profile}:{ext_name}")
}

/// Auto-register pre-bundled extension binaries co-located next to the running `octos`
/// executable so release bundles work out of the box without `octos ext install`.
///
/// Seeds each extension at most once per profile (tracked in `kv_meta`), so explicit
/// `octos mcp disable`, `octos mcp remove`, or `octos ext remove` choices are preserved.
/// If an existing registration points to a missing absolute path after a bundle upgrade,
/// updates its binary path while preserving `enabled` and encrypted `env`.
pub fn sync_bundled_extensions(store: &Store, profile: &str) -> Result<()> {
    let exe = std::env::current_exe().ok();
    sync_bundled_extensions_for_exe(store, profile, exe.as_deref())
}

fn sync_bundled_extensions_for_exe(store: &Store, profile: &str, exe: Option<&Path>) -> Result<()> {
    let Some(exe) = exe else {
        return Ok(());
    };
    for ext in OFFICIAL_EXTENSIONS {
        if !ext.register_mcp {
            continue;
        }
        let Some(bundled_bin) = bundled_extension_bin_for_exe(exe, ext) else {
            continue;
        };
        let meta_key = bundled_seed_meta_key(profile, ext.name);
        let existing = store
            .find_mcp_connector_by_id_or_name(profile, ext.name)?
            .or(store.find_mcp_connector_by_id_or_name(profile, ext.package)?);

        if let Some(conn) = existing {
            if let McpTransport::Stdio { command, args, env } = conn.transport
                && Path::new(&command).is_absolute()
                && !Path::new(&command).is_file()
            {
                let repaired = McpTransport::Stdio {
                    command: bundled_bin.to_string_lossy().to_string(),
                    args,
                    env,
                };
                store.update_mcp_connector(&conn.id, None, Some(&repaired), Some(conn.enabled))?;
            }
            if store.get_meta(&meta_key)?.is_none() {
                store.set_meta(&meta_key, "1")?;
            }
            continue;
        }

        if store.get_meta(&meta_key)?.is_some() {
            continue;
        }

        let transport = McpTransport::Stdio {
            command: bundled_bin.to_string_lossy().to_string(),
            args: ext.mcp_args.iter().map(|s| (*s).to_string()).collect(),
            env: BTreeMap::new(),
        };
        store.create_mcp_connector(profile, ext.name, &transport, true)?;
        store.set_meta(&meta_key, "1")?;
    }
    Ok(())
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

fn validate_git_rev(rev: &str) -> Result<()> {
    if rev.is_empty() {
        bail!("git revision must not be empty");
    }
    if rev.len() > 128 {
        bail!("git revision exceeds maximum length of 128 characters");
    }
    if rev.starts_with('-') {
        bail!("git revision must not start with `-`");
    }
    if !rev
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-'))
    {
        bail!(
            "git revision `{rev}` contains invalid characters (allowed: ASCII alphanumeric, `.`, `_`, `/`, `-`)"
        );
    }
    Ok(())
}

fn build_cargo_install_args(data_dir: &Path, ext: &OfficialExtension, rev: &str) -> Vec<OsString> {
    vec![
        OsString::from("install"),
        OsString::from("--root"),
        data_dir.as_os_str().to_os_string(),
        OsString::from("--git"),
        OsString::from(ext.repo),
        OsString::from("--rev"),
        OsString::from(rev),
        OsString::from("--locked"),
        OsString::from("--force"),
        OsString::from(ext.package),
    ]
}

fn short_rev(rev: &str) -> &str {
    rev.get(..8).unwrap_or(rev)
}

pub async fn run_ext(
    data_dir: &Path,
    store: &Store,
    profile: &str,
    action: ExtCommands,
) -> Result<()> {
    match action {
        ExtCommands::List => {
            let bundled_skills = octos_harness::bundled_skills_dir();
            println!(
                "{:<11} {:<10} {:<11} {:<8} {:<9} {:<44} PURPOSE",
                "NAME", "BINARY", "MCP", "SKILL", "REV", "REPOSITORY"
            );
            for ext in OFFICIAL_EXTENSIONS {
                let bin_state = if extension_bin_path(data_dir, ext).is_file() {
                    "installed"
                } else if bundled_extension_bin(ext).is_some() {
                    "bundled"
                } else {
                    "no"
                };
                let mcp_state = if !ext.register_mcp {
                    "n/a (oup)"
                } else if let Some(conn) = store
                    .find_mcp_connector_by_id_or_name(profile, ext.name)?
                    .or(store.find_mcp_connector_by_id_or_name(profile, ext.package)?)
                {
                    if conn.enabled {
                        "registered"
                    } else {
                        "disabled"
                    }
                } else {
                    "no"
                };
                let skill_state = if !ext.has_skill {
                    "n/a"
                } else if extension_skill_path(data_dir, ext).is_file() {
                    "yes"
                } else if bundled_skills
                    .as_ref()
                    .is_some_and(|d| d.join(ext.name).join("SKILL.md").is_file())
                {
                    "bundled"
                } else {
                    "no"
                };
                println!(
                    "{:<11} {:<10} {:<11} {:<8} {:<9} {:<44} {}",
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

            std::fs::create_dir_all(data_dir.join("bin"))?;
            for ext in targets {
                let target_rev = rev.as_deref().unwrap_or(ext.rev);
                install_one_extension(data_dir, store, profile, ext, target_rev).await?;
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

async fn run_git_in(dir: &Path, args: &[&str]) -> Result<()> {
    let status = Command::new("git")
        .args(args)
        .current_dir(dir)
        .status()
        .await
        .wrap_err("failed to invoke `git` for font bundle")?;
    if !status.success() {
        bail!("git {args:?} failed for font bundle");
    }
    Ok(())
}

async fn ensure_font_bundle(data_dir: &Path, repo: &str, rev: &str) -> Result<PathBuf> {
    if let Ok(existing) = std::env::var("CRAFT_FONTS_DIR")
        && !existing.trim().is_empty()
    {
        let p = PathBuf::from(existing);
        if p.join("fonts/manifest.txt").is_file() {
            return Ok(p);
        }
    }
    let dir = data_dir
        .join("cache")
        .join(format!("octos-pptx-fonts-{rev}"));
    if !dir.join("fonts/manifest.txt").is_file() {
        println!("  Fonts:  fetching font bundle @ {} ...", short_rev(rev));
        if dir.exists() && !dir.join(".git").is_dir() {
            std::fs::remove_dir_all(&dir)?;
        }
        std::fs::create_dir_all(&dir)?;
        if !dir.join(".git").is_dir() {
            run_git_in(&dir, &["init", "-q"]).await?;
        }
        run_git_in(&dir, &["fetch", "-q", "--depth=1", repo, rev]).await?;
        run_git_in(&dir, &["checkout", "-q", "--detach", "FETCH_HEAD"]).await?;
    }
    Ok(dir.canonicalize().unwrap_or(dir))
}

async fn install_one_extension(
    data_dir: &Path,
    store: &Store,
    profile: &str,
    ext: &OfficialExtension,
    rev: &str,
) -> Result<()> {
    validate_git_rev(rev)?;
    let args = build_cargo_install_args(data_dir, ext, rev);
    println!(
        "Installing `{}` from {} @ {} ...",
        ext.name,
        ext.repo,
        short_rev(rev)
    );
    let mut cmd = Command::new("cargo");
    cmd.args(&args);
    if let Some((font_repo, font_rev)) = ext.font_bundle {
        let font_dir = ensure_font_bundle(data_dir, font_repo, font_rev).await?;
        cmd.env("CRAFT_FONTS_DIR", &font_dir)
            .env("CRAFT_FONTS_REQUIRED", "1");
    }
    let status = cmd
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
        let (action, id) = upsert_extension_mcp_connector(store, profile, ext, &bin_path)?;
        println!("  MCP:    {action} connector `{}` ({id})", ext.name);
    }

    if ext.has_skill {
        match install_skill_bundle(data_dir, ext.repo, Some(rev), ext.name).await {
            Ok(summaries) => {
                for summary in summaries {
                    println!("  Skill:  {}", summary.path);
                }
            }
            Err(err) => eprintln!(
                "  Warning: failed to install skills for `{}`: {err}",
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

fn upsert_extension_mcp_connector(
    store: &Store,
    profile: &str,
    ext: &OfficialExtension,
    bin_path: &Path,
) -> Result<(&'static str, String)> {
    let args: Vec<String> = ext.mcp_args.iter().map(|s| (*s).to_string()).collect();
    if let Some(existing) = store.find_mcp_connector_by_id_or_name(profile, ext.name)? {
        let preserved_env = match existing.transport {
            McpTransport::Stdio { env, .. } => env,
            McpTransport::Http { .. } => BTreeMap::new(),
        };
        let transport = McpTransport::Stdio {
            command: bin_path.to_string_lossy().to_string(),
            args,
            env: preserved_env,
        };
        store.update_mcp_connector(&existing.id, None, Some(&transport), Some(true))?;
        Ok(("updated", existing.id))
    } else {
        let transport = McpTransport::Stdio {
            command: bin_path.to_string_lossy().to_string(),
            args,
            env: BTreeMap::new(),
        };
        let conn = store.create_mcp_connector(profile, ext.name, &transport, true)?;
        Ok(("registered", conn.id))
    }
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
        // Keep bundled auto-registration from re-adding an explicitly removed extension.
        let _ = store.set_meta(&bundled_seed_meta_key(profile, ext.name), "1");
    }

    if ext.has_skill {
        for skill_name in std::iter::once(ext.name).chain(ext.extra_skills.iter().copied()) {
            if remove_skill(data_dir, skill_name)? {
                println!(
                    "  Skill:  removed {}",
                    data_dir.join("skills").join(skill_name).display()
                );
                removed_any = true;
            }
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn official_extensions_have_valid_pinned_revs() {
        assert_eq!(OFFICIAL_EXTENSIONS.len(), 4);
        for ext in OFFICIAL_EXTENSIONS {
            assert_eq!(
                ext.rev.len(),
                40,
                "extension `{}` rev must be a full 40-char commit SHA",
                ext.name
            );
            assert!(
                ext.rev.bytes().all(|b| b.is_ascii_hexdigit()),
                "extension `{}` rev must be hex",
                ext.name
            );
            validate_git_rev(ext.rev).unwrap();
        }
    }

    #[test]
    fn build_cargo_install_args_pins_rev_and_locks_dependencies() {
        let ext = find_extension("web-tools").unwrap();
        let data_dir = Path::new("/tmp/octos-data");
        let args = build_cargo_install_args(data_dir, ext, ext.rev);
        let expected: Vec<OsString> = vec![
            "install".into(),
            "--root".into(),
            "/tmp/octos-data".into(),
            "--git".into(),
            ext.repo.into(),
            "--rev".into(),
            ext.rev.into(),
            "--locked".into(),
            "--force".into(),
            ext.package.into(),
        ];
        assert_eq!(args, expected);
    }

    #[test]
    fn office_extension_registers_pptx_and_designcraft_editorial_skills() {
        let ext = find_extension("office").unwrap();
        assert_eq!(ext.package, "octos-office");
        assert_eq!(ext.binary, "octos-office");
        assert!(ext.has_skill);
        assert_eq!(
            ext.extra_skills,
            &["pptx", "designcraft-editorial", "pdfcraft"]
        );
        assert!(ext.font_bundle.is_some());
    }

    #[test]
    fn validate_git_rev_accepts_safe_refs_and_rejects_malformed() {
        for valid in [
            "7703be791d07f208a5629b8414370836aceb571f",
            "93f292d",
            "v1.2.3",
            "release/2026.12_rc-1",
            "main",
            &"a".repeat(128),
        ] {
            assert!(
                validate_git_rev(valid).is_ok(),
                "expected `{valid}` to be valid"
            );
        }

        let too_long = "a".repeat(129);
        for invalid in [
            "",
            "-",
            "--force",
            "-abc",
            "main branch",
            " main",
            "main ",
            "main;rm -rf /",
            "$(whoami)",
            "v1.0`id`",
            "v1.0|cat",
            "v1.0&echo",
            "v1.0\nmain",
            "v1.0'quote",
            &too_long,
        ] {
            assert!(
                validate_git_rev(invalid).is_err(),
                "expected `{invalid}` to be rejected"
            );
        }
    }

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
                rev: Some("7703be791d07f208a5629b8414370836aceb571f".into()),
            },
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("--rev"), "unexpected error: {err}");
    }

    #[test]
    fn upsert_extension_mcp_connector_preserves_existing_encrypted_env() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let ext = find_extension("web-tools").unwrap();
        let bin = dir.path().join("bin/octos-web-tools");

        // Initial install creates connector with empty env.
        let (action1, id) = upsert_extension_mcp_connector(&store, "local", ext, &bin).unwrap();
        assert_eq!(action1, "registered");

        // Operator configures encrypted search keys on the connector.
        let mut seeded = BTreeMap::new();
        seeded.insert("TAVILY_API_KEY".into(), "tvly-secret-123".into());
        seeded.insert("SEARXNG_URL".into(), "http://127.0.0.1:8888".into());
        let seeded_transport = McpTransport::Stdio {
            command: bin.to_string_lossy().to_string(),
            args: Vec::new(),
            env: seeded.clone(),
        };
        store
            .update_mcp_connector(&id, None, Some(&seeded_transport), None)
            .unwrap();

        // Re-installing/upgrading preserves the existing env map.
        let bin_v2 = dir.path().join("bin/octos-web-tools-v2");
        let (action2, id2) = upsert_extension_mcp_connector(&store, "local", ext, &bin_v2).unwrap();
        assert_eq!(action2, "updated");
        assert_eq!(id2, id);

        let after = store
            .find_mcp_connector_by_id_or_name("local", "web-tools")
            .unwrap()
            .unwrap();
        match after.transport {
            McpTransport::Stdio { command, env, .. } => {
                assert_eq!(command, bin_v2.to_string_lossy());
                assert_eq!(env, seeded);
            }
            other => panic!("expected stdio transport, got {other:?}"),
        }
    }

    #[test]
    fn sync_bundled_extensions_seeds_once_and_respects_disable_and_remove() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();

        let octos_exe = bundle
            .path()
            .join(format!("octos{}", std::env::consts::EXE_SUFFIX));
        let office_bin = bundle
            .path()
            .join(format!("octos-office{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&octos_exe, b"").unwrap();
        std::fs::write(&office_bin, b"").unwrap();

        // First startup seeds `office` pointing at the co-located binary.
        sync_bundled_extensions_for_exe(&store, "local", Some(&octos_exe)).unwrap();
        let conn = store
            .find_mcp_connector_by_id_or_name("local", "office")
            .unwrap()
            .expect("bundled office connector should be registered");
        assert!(conn.enabled);
        match &conn.transport {
            McpTransport::Stdio { command, args, .. } => {
                assert_eq!(command, &office_bin.to_string_lossy());
                assert_eq!(args, &vec!["mcp".to_string()]);
            }
            other => panic!("expected stdio transport, got {other:?}"),
        }

        // Disabling `office` is preserved across subsequent startups.
        store.set_mcp_connector_enabled(&conn.id, false).unwrap();
        sync_bundled_extensions_for_exe(&store, "local", Some(&octos_exe)).unwrap();
        let still_disabled = store
            .find_mcp_connector_by_id_or_name("local", "office")
            .unwrap()
            .unwrap();
        assert!(!still_disabled.enabled);

        // Removing `office` is preserved across subsequent startups (no resurrection).
        store.delete_mcp_connector(&conn.id).unwrap();
        sync_bundled_extensions_for_exe(&store, "local", Some(&octos_exe)).unwrap();
        assert!(
            store
                .find_mcp_connector_by_id_or_name("local", "office")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn sync_bundled_extensions_repairs_stale_absolute_path_preserving_env_and_enabled() {
        let dir = tempfile::tempdir().unwrap();
        let old_bundle = tempfile::tempdir().unwrap();
        let new_bundle = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();

        let old_bin = old_bundle.path().join("octos-office");
        let new_exe = new_bundle
            .path()
            .join(format!("octos{}", std::env::consts::EXE_SUFFIX));
        let new_bin = new_bundle
            .path()
            .join(format!("octos-office{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&new_exe, b"").unwrap();
        std::fs::write(&new_bin, b"").unwrap();

        let mut env = BTreeMap::new();
        env.insert("OCTOS_IMAGE_BACKEND".into(), "custom".into());
        let conn = store
            .create_mcp_connector(
                "local",
                "office",
                &McpTransport::Stdio {
                    command: old_bin.to_string_lossy().to_string(),
                    args: vec!["mcp".into()],
                    env: env.clone(),
                },
                false,
            )
            .unwrap();

        // old_bin does not exist on disk -> path updates to new_bin, while env & disabled state stay.
        sync_bundled_extensions_for_exe(&store, "local", Some(&new_exe)).unwrap();
        let after = store.get_mcp_connector(&conn.id).unwrap().unwrap();
        assert!(!after.enabled);
        match after.transport {
            McpTransport::Stdio {
                command,
                args,
                env: after_env,
            } => {
                assert_eq!(command, new_bin.to_string_lossy());
                assert_eq!(args, vec!["mcp".to_string()]);
                assert_eq!(after_env, env);
            }
            other => panic!("expected stdio transport, got {other:?}"),
        }
    }

    #[test]
    fn sync_bundled_extensions_is_noop_without_sibling_binary() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let octos_exe = bundle.path().join("octos");
        std::fs::write(&octos_exe, b"").unwrap();

        sync_bundled_extensions_for_exe(&store, "local", Some(&octos_exe)).unwrap();
        assert!(store.list_mcp_connectors("local").unwrap().is_empty());
    }
}

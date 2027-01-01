//! Official opt-in extension manager shared by `octos ext` CLI and Web UI (`/api/extensions`).
//!
//! Supports listing, installing (building pinned Git revisions via `cargo install`, fetching
//! required font bundles, registering stdio MCP connectors, and installing bundled skills),
//! and removing official Octos extensions with live background progress and bounded log tails.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use chrono::Utc;
use eyre::{Result, WrapErr, bail};
use octos_store::Store;
use octos_ui_protocol::McpTransport;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

use crate::AppState;
use crate::auth::AuthIdentity;
use crate::skills::{install_skill_bundle, remove_skill};

const MAX_LOG_LINES: usize = 80;
const MAX_LOG_LINE_CHARS: usize = 400;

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
        rev: "d98ce18f7d51320b15c0c2b69284a998c20f835a",
        description: "GridCraft XLSX, WordCraft DOCX, PdfCraft PDF, DeckCraft PPTX & DesignCraft Editorial (CLI + MCP)",
        mcp_args: &["mcp"],
        register_mcp: true,
        has_skill: true,
        extra_skills: &[
            "pptx",
            "designcraft-editorial",
            "gridcraft",
            "wordcraft",
            "pdfcraft",
        ],
        font_bundle: Some((CRAFT_FONTS_REPO, CRAFT_FONTS_REV)),
    },
    OfficialExtension {
        name: "media",
        package: "octos-media",
        binary: "octos-media",
        repo: "https://github.com/octos-org/octos-media",
        rev: "0d6d99ffd0b69b8ab4e5b6cdc357c5b8aec52490",
        description: "FilmCraft video NLE, SoundCraft audio DAW & EffectCraft motion graphics (CLI + MCP)",
        mcp_args: &["mcp"],
        register_mcp: true,
        has_skill: true,
        extra_skills: &["filmcraft", "soundcraft", "effectcraft"],
        font_bundle: None,
    },
    OfficialExtension {
        name: "creative",
        package: "octos-creative",
        binary: "octos-creative",
        repo: "https://github.com/octos-org/octos-creative",
        rev: "58ccf1eabe8b87028c3f990542038c6b758e0679",
        description: "FigCraft UI/UX design, PhotoCraft raster/PSD & VectorCraft SVG authoring (CLI + MCP)",
        mcp_args: &["mcp"],
        register_mcp: true,
        has_skill: true,
        extra_skills: &["figcraft", "photocraft", "vectorcraft"],
        font_bundle: None,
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

pub fn find_extension(raw: &str) -> Option<&'static OfficialExtension> {
    let key = raw.trim().to_ascii_lowercase();
    let normalized = key.strip_prefix("octos-").unwrap_or(&key);
    OFFICIAL_EXTENSIONS.iter().find(|e| e.name == normalized)
}

pub fn valid_ext_names() -> String {
    OFFICIAL_EXTENSIONS
        .iter()
        .map(|e| e.name)
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn short_rev(rev: &str) -> &str {
    rev.get(..8).unwrap_or(rev)
}

pub fn extension_bin_path(data_dir: &Path, ext: &OfficialExtension) -> PathBuf {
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

pub fn bundled_extension_bin(ext: &OfficialExtension) -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    bundled_extension_bin_for_exe(&exe, ext)
}

fn bundled_seed_meta_key(profile: &str, ext_name: &str) -> String {
    format!("bundled_ext_seeded:{profile}:{ext_name}")
}

/// Auto-register pre-bundled extension binaries co-located next to the running `octos`
/// executable so release bundles work out of the box without `octos ext install`.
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

pub fn validate_git_rev(rev: &str) -> Result<()> {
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

pub fn build_cargo_install_args(
    data_dir: &Path,
    ext: &OfficialExtension,
    rev: &str,
) -> Vec<OsString> {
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

fn extension_skill_installed(data_dir: &Path, ext: &OfficialExtension) -> bool {
    let root = data_dir.join("skills");
    std::iter::once(ext.name)
        .chain(ext.extra_skills.iter().copied())
        .any(|s| root.join(s).join("SKILL.md").is_file())
}

fn extension_skill_bundled(bundled_dir: Option<&Path>, ext: &OfficialExtension) -> bool {
    let Some(dir) = bundled_dir else {
        return false;
    };
    std::iter::once(ext.name)
        .chain(ext.extra_skills.iter().copied())
        .any(|s| dir.join(s).join("SKILL.md").is_file())
}

pub fn extension_states(
    data_dir: &Path,
    store: &Store,
    profile: &str,
    ext: &OfficialExtension,
) -> Result<(&'static str, &'static str, &'static str)> {
    let bundled_skills = octos_harness::bundled_skills_dir();
    let bin_state = if extension_bin_path(data_dir, ext).is_file() {
        "installed"
    } else if bundled_extension_bin(ext).is_some() {
        "bundled"
    } else {
        "none"
    };
    let mcp_state = if !ext.register_mcp {
        "n/a"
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
        "none"
    };
    let skill_state = if !ext.has_skill {
        "n/a"
    } else if extension_skill_installed(data_dir, ext) {
        "installed"
    } else if extension_skill_bundled(bundled_skills.as_deref(), ext) {
        "bundled"
    } else {
        "none"
    };
    Ok((bin_state, mcp_state, skill_state))
}

pub fn upsert_extension_mcp_connector(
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

async fn run_git_in(dir: &Path, args: &[&str]) -> Result<()> {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .await
        .wrap_err("failed to invoke `git` for font bundle")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("git {args:?} failed for font bundle: {}", stderr.trim());
    }
    Ok(())
}

async fn ensure_font_bundle(
    data_dir: &Path,
    repo: &str,
    rev: &str,
    on_log: &(dyn Fn(&str) + Send + Sync),
) -> Result<PathBuf> {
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
        on_log(&format!("Fetching font bundle @ {} ...", short_rev(rev)));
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

#[derive(Debug, Clone, Default)]
pub struct InstallReport {
    pub binary_path: PathBuf,
    pub mcp_action: Option<(&'static str, String)>,
    pub skills_installed: Vec<String>,
    pub warnings: Vec<String>,
}

/// Install a single official extension with phase & log callbacks shared by CLI and Web.
pub async fn install_extension_with_progress(
    data_dir: &Path,
    store: &Store,
    profile: &str,
    ext: &OfficialExtension,
    rev: &str,
    on_phase: &(dyn Fn(&str) + Send + Sync),
    on_log: &(dyn Fn(&str) + Send + Sync),
) -> Result<InstallReport> {
    validate_git_rev(rev)?;
    std::fs::create_dir_all(data_dir.join("bin"))?;

    let mut cmd = Command::new("cargo");
    cmd.args(build_cargo_install_args(data_dir, ext, rev))
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());

    if let Some((font_repo, font_rev)) = ext.font_bundle {
        on_phase("fetching_fonts");
        let font_dir = ensure_font_bundle(data_dir, font_repo, font_rev, on_log).await?;
        cmd.env("CRAFT_FONTS_DIR", &font_dir)
            .env("CRAFT_FONTS_REQUIRED", "1");
    }

    on_phase("building");
    on_log(&format!(
        "cargo install {} from {} @ {} ...",
        ext.package,
        ext.repo,
        short_rev(rev)
    ));

    let mut child = cmd
        .spawn()
        .wrap_err("failed to invoke `cargo` (ensure Rust/cargo is installed and in PATH)")?;

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(128);
    if let Some(out) = stdout {
        let tx = tx.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(out).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if tx.send(line).await.is_err() {
                    break;
                }
            }
        });
    }
    if let Some(err) = stderr {
        let tx = tx.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(err).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if tx.send(line).await.is_err() {
                    break;
                }
            }
        });
    }
    drop(tx);

    while let Some(line) = rx.recv().await {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            on_log(trimmed);
        }
    }

    let status = child.wait().await?;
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
    on_log(&format!("Binary ready: {}", bin_path.display()));

    let mut report = InstallReport {
        binary_path: bin_path.clone(),
        ..Default::default()
    };

    if ext.register_mcp {
        on_phase("registering_mcp");
        let (action, id) = upsert_extension_mcp_connector(store, profile, ext, &bin_path)?;
        on_log(&format!("MCP: {action} connector `{}` ({id})", ext.name));
        report.mcp_action = Some((action, id));
    }

    if ext.has_skill {
        on_phase("installing_skills");
        match install_skill_bundle(data_dir, ext.repo, Some(rev), ext.name).await {
            Ok(summaries) => {
                for summary in summaries {
                    on_log(&format!("Skill: {}", summary.path));
                    report.skills_installed.push(summary.path);
                }
            }
            Err(err) => {
                let warn = format!("failed to install skills for `{}`: {err}", ext.name);
                on_log(&format!("Warning: {warn}"));
                report.warnings.push(warn);
            }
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
                on_log(&format!("Generated starter {}", cfg_path.display()));
            }
        }
    }

    Ok(report)
}

/// Remove an official extension binary, MCP connector registration, and bundled skills.
pub async fn remove_extension_with_progress(
    data_dir: &Path,
    store: &Store,
    profile: &str,
    ext: &OfficialExtension,
    on_log: &(dyn Fn(&str) + Send + Sync),
) -> Result<bool> {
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
        on_log(&format!("Binary: removed {}", bin_path.display()));
        removed_any = true;
    }

    if ext.register_mcp {
        for candidate in [ext.name, ext.package] {
            if let Some(conn) = store.find_mcp_connector_by_id_or_name(profile, candidate)? {
                store.delete_mcp_connector(&conn.id)?;
                on_log(&format!("MCP: unregistered `{}` ({})", conn.name, conn.id));
                removed_any = true;
            }
        }
        let _ = store.set_meta(&bundled_seed_meta_key(profile, ext.name), "1");
    }

    if ext.has_skill {
        for skill_name in std::iter::once(ext.name).chain(ext.extra_skills.iter().copied()) {
            if remove_skill(data_dir, skill_name)? {
                on_log(&format!(
                    "Skill: removed {}",
                    data_dir.join("skills").join(skill_name).display()
                ));
                removed_any = true;
            }
        }
    }

    Ok(removed_any)
}

#[derive(Debug, Clone, Serialize)]
pub struct ExtensionJobView {
    pub action: String,
    pub phase: String,
    pub running: bool,
    pub started_at: i64,
    pub finished_at: Option<i64>,
    pub error: Option<String>,
    pub log_tail: Vec<String>,
}

#[derive(Debug, Clone)]
struct ExtensionJobState {
    action: String,
    phase: String,
    running: bool,
    started_at: i64,
    finished_at: Option<i64>,
    error: Option<String>,
    log_tail: VecDeque<String>,
}

impl ExtensionJobState {
    fn to_view(&self) -> ExtensionJobView {
        ExtensionJobView {
            action: self.action.clone(),
            phase: self.phase.clone(),
            running: self.running,
            started_at: self.started_at,
            finished_at: self.finished_at,
            error: self.error.clone(),
            log_tail: self.log_tail.iter().cloned().collect(),
        }
    }
}

/// Tracks active and recent extension install/remove background tasks per extension name.
#[derive(Default)]
pub struct ExtensionManager {
    jobs: Mutex<HashMap<String, ExtensionJobState>>,
}

impl ExtensionManager {
    pub fn new() -> Self {
        Self::default()
    }

    fn try_begin(&self, name: &str, action: &str, initial_phase: &str) -> bool {
        let mut jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        if jobs.get(name).is_some_and(|j| j.running) {
            return false;
        }
        jobs.insert(
            name.to_string(),
            ExtensionJobState {
                action: action.to_string(),
                phase: initial_phase.to_string(),
                running: true,
                started_at: Utc::now().timestamp(),
                finished_at: None,
                error: None,
                log_tail: VecDeque::new(),
            },
        );
        true
    }

    fn set_phase(&self, name: &str, phase: &str) {
        let mut jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(job) = jobs.get_mut(name) {
            job.phase = phase.to_string();
        }
    }

    fn push_log(&self, name: &str, line: &str) {
        let mut jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(job) = jobs.get_mut(name) {
            let truncated = if line.chars().count() > MAX_LOG_LINE_CHARS {
                let prefix: String = line.chars().take(MAX_LOG_LINE_CHARS).collect();
                format!("{prefix}…")
            } else {
                line.to_string()
            };
            if job.log_tail.len() >= MAX_LOG_LINES {
                job.log_tail.pop_front();
            }
            job.log_tail.push_back(truncated);
        }
    }

    fn finish(&self, name: &str, result: Result<()>) {
        let mut jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(job) = jobs.get_mut(name) {
            job.running = false;
            job.finished_at = Some(Utc::now().timestamp());
            match result {
                Ok(()) => {
                    job.phase = "succeeded".to_string();
                    job.error = None;
                }
                Err(err) => {
                    job.phase = "failed".to_string();
                    job.error = Some(err.to_string());
                }
            }
        }
    }

    pub fn job_view(&self, name: &str) -> Option<ExtensionJobView> {
        let jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        jobs.get(name).map(ExtensionJobState::to_view)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ExtensionStatusView {
    pub name: String,
    pub package: String,
    pub binary: String,
    pub repo: String,
    pub rev: String,
    pub description: String,
    pub register_mcp: bool,
    pub has_skill: bool,
    pub skills: Vec<String>,
    pub binary_state: String,
    pub mcp_state: String,
    pub skill_state: String,
    pub installed: bool,
    pub job: Option<ExtensionJobView>,
}

fn can_manage_extensions(state: &AppState, identity: &AuthIdentity) -> bool {
    state.config.solo_mode || identity.is_admin()
}

fn build_extension_view(
    state: &AppState,
    profile: &str,
    ext: &OfficialExtension,
) -> Result<ExtensionStatusView> {
    let (binary_state, mcp_state, skill_state) =
        extension_states(state.store.data_dir(), &state.store, profile, ext)?;
    let installed = binary_state != "none" || mcp_state == "registered";
    let mut skills = Vec::new();
    if ext.has_skill {
        if ext.extra_skills.is_empty() {
            skills.push(ext.name.to_string());
        } else {
            skills.extend(ext.extra_skills.iter().map(|s| (*s).to_string()));
        }
    }
    Ok(ExtensionStatusView {
        name: ext.name.to_string(),
        package: ext.package.to_string(),
        binary: ext.binary.to_string(),
        repo: ext.repo.to_string(),
        rev: ext.rev.to_string(),
        description: ext.description.to_string(),
        register_mcp: ext.register_mcp,
        has_skill: ext.has_skill,
        skills,
        binary_state: binary_state.to_string(),
        mcp_state: mcp_state.to_string(),
        skill_state: skill_state.to_string(),
        installed,
        job: state.extensions.job_view(ext.name),
    })
}

fn err_json(status: StatusCode, msg: impl Into<String>) -> (StatusCode, Json<Value>) {
    (status, Json(json!({ "error": msg.into() })))
}

/// `GET /api/extensions` — list official extensions and their installation / background job states.
pub async fn list_extensions(
    State(state): State<Arc<AppState>>,
    axum::Extension(identity): axum::Extension<AuthIdentity>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let profile = &identity.user.id;
    let mut items = Vec::with_capacity(OFFICIAL_EXTENSIONS.len());
    for ext in OFFICIAL_EXTENSIONS {
        let view = build_extension_view(&state, profile, ext)
            .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        items.push(view);
    }
    Ok(Json(json!({
        "can_manage": can_manage_extensions(&state, &identity),
        "extensions": items,
    })))
}

#[derive(Debug, Default, Deserialize)]
pub struct InstallExtensionRequest {
    pub rev: Option<String>,
}

/// `POST /api/extensions/{name}/install` — start an async background install for an official extension.
pub async fn install_extension(
    State(state): State<Arc<AppState>>,
    axum::Extension(identity): axum::Extension<AuthIdentity>,
    AxumPath(name): AxumPath<String>,
    body: Option<Json<InstallExtensionRequest>>,
) -> Result<(StatusCode, Json<Value>), (StatusCode, Json<Value>)> {
    if !can_manage_extensions(&state, &identity) {
        return Err(err_json(
            StatusCode::FORBIDDEN,
            "only administrators or solo-mode owners can install official extensions",
        ));
    }
    let Some(ext) = find_extension(&name) else {
        return Err(err_json(
            StatusCode::NOT_FOUND,
            format!(
                "unknown extension `{name}`; available: {}",
                valid_ext_names()
            ),
        ));
    };
    let target_rev = body
        .and_then(|Json(b)| b.rev)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| ext.rev.to_string());
    if let Err(err) = validate_git_rev(&target_rev) {
        return Err(err_json(StatusCode::BAD_REQUEST, err.to_string()));
    }

    if !state.extensions.try_begin(ext.name, "install", "starting") {
        return Err(err_json(
            StatusCode::CONFLICT,
            format!(
                "an operation for extension `{}` is already running",
                ext.name
            ),
        ));
    }

    let profile = identity.user.id.clone();
    let state_bg = Arc::clone(&state);
    tokio::spawn(async move {
        let data_dir = state_bg.store.data_dir().to_path_buf();
        let mgr = Arc::clone(&state_bg.extensions);
        let mgr_phase = Arc::clone(&mgr);
        let mgr_log = Arc::clone(&mgr);
        let name_phase = ext.name;
        let name_log = ext.name;
        let res = install_extension_with_progress(
            &data_dir,
            &state_bg.store,
            &profile,
            ext,
            &target_rev,
            &move |phase| mgr_phase.set_phase(name_phase, phase),
            &move |line| mgr_log.push_log(name_log, line),
        )
        .await
        .map(|_| ());
        mgr.finish(ext.name, res);
    });

    let view = build_extension_view(&state, &identity.user.id, ext)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok((StatusCode::ACCEPTED, Json(json!({ "extension": view }))))
}

/// `POST /api/extensions/{name}/remove` — remove an installed official extension.
pub async fn remove_extension(
    State(state): State<Arc<AppState>>,
    axum::Extension(identity): axum::Extension<AuthIdentity>,
    AxumPath(name): AxumPath<String>,
) -> Result<(StatusCode, Json<Value>), (StatusCode, Json<Value>)> {
    if !can_manage_extensions(&state, &identity) {
        return Err(err_json(
            StatusCode::FORBIDDEN,
            "only administrators or solo-mode owners can remove official extensions",
        ));
    }
    let Some(ext) = find_extension(&name) else {
        return Err(err_json(
            StatusCode::NOT_FOUND,
            format!(
                "unknown extension `{name}`; available: {}",
                valid_ext_names()
            ),
        ));
    };

    if !state.extensions.try_begin(ext.name, "remove", "removing") {
        return Err(err_json(
            StatusCode::CONFLICT,
            format!(
                "an operation for extension `{}` is already running",
                ext.name
            ),
        ));
    }

    let profile = identity.user.id.clone();
    let mgr_log = Arc::clone(&state.extensions);
    let ext_name = ext.name;
    let res = remove_extension_with_progress(
        state.store.data_dir(),
        &state.store,
        &profile,
        ext,
        &move |line| mgr_log.push_log(ext_name, line),
    )
    .await
    .map(|_| ());
    state.extensions.finish(ext.name, res);

    let view = build_extension_view(&state, &identity.user.id, ext)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok((StatusCode::OK, Json(json!({ "extension": view }))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ServerConfig;
    use crate::backend::StubTurnBackend;
    use octos_ui_protocol::UserRole;

    fn mk_identity(store: &Store, email: &str, role: UserRole) -> AuthIdentity {
        let user = store.create_user(email, "Test User", role).unwrap();
        AuthIdentity {
            user,
            is_admin_token: false,
            raw_token: None,
        }
    }

    #[test]
    fn official_extensions_have_valid_pinned_revs() {
        assert_eq!(OFFICIAL_EXTENSIONS.len(), 6);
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
    fn office_media_and_creative_extensions_register_expected_skills() {
        let office = find_extension("office").unwrap();
        assert!(office.extra_skills.contains(&"pptx"));
        assert!(office.extra_skills.contains(&"designcraft-editorial"));
        assert!(office.extra_skills.contains(&"gridcraft"));
        assert!(office.extra_skills.contains(&"wordcraft"));
        assert!(office.extra_skills.contains(&"pdfcraft"));

        let media = find_extension("media").unwrap();
        assert_eq!(media.mcp_args, &["mcp"]);
        assert!(media.extra_skills.contains(&"filmcraft"));
        assert!(media.extra_skills.contains(&"soundcraft"));
        assert!(media.extra_skills.contains(&"effectcraft"));

        let creative = find_extension("creative").unwrap();
        assert_eq!(creative.mcp_args, &["mcp"]);
        assert!(creative.extra_skills.contains(&"figcraft"));
        assert!(creative.extra_skills.contains(&"photocraft"));
        assert!(creative.extra_skills.contains(&"vectorcraft"));
    }

    #[test]
    fn sync_bundled_extensions_seeds_once_and_respects_disable_and_remove() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let bundle = tempfile::tempdir().unwrap();
        let exe = bundle.path().join("octos");
        let bundled_office = bundle
            .path()
            .join(format!("octos-office{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&exe, b"bin").unwrap();
        std::fs::write(&bundled_office, b"office").unwrap();

        sync_bundled_extensions_for_exe(&store, "local", Some(&exe)).unwrap();
        let conn = store
            .find_mcp_connector_by_id_or_name("local", "office")
            .unwrap()
            .expect("bundled office connector seeded");
        assert!(conn.enabled);

        store.delete_mcp_connector(&conn.id).unwrap();
        sync_bundled_extensions_for_exe(&store, "local", Some(&exe)).unwrap();
        assert!(
            store
                .find_mcp_connector_by_id_or_name("local", "office")
                .unwrap()
                .is_none(),
            "explicitly removed bundled connector must not be re-seeded"
        );
    }

    #[tokio::test]
    async fn extension_rest_endpoints_enforce_admin_rbac_and_validation() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let state = AppState::new(
            ServerConfig::new(
                "127.0.0.1:0".parse().unwrap(),
                false, // multi-user mode
                dir.path().to_path_buf(),
            ),
            store.clone(),
            Arc::new(StubTurnBackend::new()),
        );
        let admin = mk_identity(&store, "admin@example.com", UserRole::Admin);
        let user = mk_identity(&store, "user@example.com", UserRole::User);

        // Regular user can list with can_manage=false
        let Json(list_val) = list_extensions(State(state.clone()), axum::Extension(user.clone()))
            .await
            .unwrap();
        assert_eq!(list_val["can_manage"], json!(false));
        assert_eq!(list_val["extensions"].as_array().unwrap().len(), 6);

        // Negative RBAC: Regular user gets 403 on install and remove
        let (st_install, _) = install_extension(
            State(state.clone()),
            axum::Extension(user.clone()),
            AxumPath("office".into()),
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(st_install, StatusCode::FORBIDDEN);

        let (st_remove, _) = remove_extension(
            State(state.clone()),
            axum::Extension(user),
            AxumPath("office".into()),
        )
        .await
        .unwrap_err();
        assert_eq!(st_remove, StatusCode::FORBIDDEN);

        // Unknown extension returns 404 for admin
        let (st_unknown, _) = install_extension(
            State(state.clone()),
            axum::Extension(admin.clone()),
            AxumPath("nonexistent".into()),
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(st_unknown, StatusCode::NOT_FOUND);

        // Invalid git rev returns 400 for admin
        let (st_bad_rev, _) = install_extension(
            State(state.clone()),
            axum::Extension(admin.clone()),
            AxumPath("office".into()),
            Some(Json(InstallExtensionRequest {
                rev: Some("--upload-pack=pwn".into()),
            })),
        )
        .await
        .unwrap_err();
        assert_eq!(st_bad_rev, StatusCode::BAD_REQUEST);

        // Removing an uninstalled extension as admin succeeds cleanly (200)
        let (st_ok, Json(val)) = remove_extension(
            State(state),
            axum::Extension(admin),
            AxumPath("voice".into()),
        )
        .await
        .unwrap();
        assert_eq!(st_ok, StatusCode::OK);
        assert_eq!(val["extension"]["installed"], json!(false));
    }
}

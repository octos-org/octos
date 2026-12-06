//! Git-backed workspace snapshots for undoing agent file mutations
//! (issue #1768, core mechanism).
//!
//! [`SnapshotManager`] records the state of a workspace directory into a
//! **separate** git directory (`<data_dir>/snapshots/<workspace-hash>`)
//! driven via `git --git-dir <snapshot-git-dir> --work-tree <workspace>`.
//! The user's own repository — `.git`, index, HEAD, hooks, config — is
//! **never** read from or written to, even when the workspace itself is a
//! git checkout: every invocation pins `--git-dir` explicitly, scrubs all
//! `GIT_*` redirection variables from the environment, and neutralises
//! global/system git config so behaviour never depends on the user's
//! personal git setup (`commit.gpgsign`, hooks, global excludes, ...).
//!
//! Snapshots are parentless commits addressed by refs under
//! `refs/octos/snapshots/<sortable-name>`. Because there is no parent
//! chain, pruning old snapshots is a ref deletion (no history rewrite),
//! and unchanged content is deduplicated by git's content-addressed
//! object store. `.gitignore` files inside the workspace are respected,
//! so build artifacts are neither recorded nor touched on restore.
//!
//! # Wall-clock cost
//!
//! `take_snapshot` costs roughly one `git add -A` plus object writes for
//! changed files:
//!
//! * The **first** snapshot of a workspace hashes every non-ignored file.
//!   On a large tree (multi-GB, hundreds of thousands of files) this can
//!   take seconds to minutes — comparable to `git add -A` in a fresh
//!   clone.
//! * **Subsequent** snapshots reuse the snapshot repo's index stat-cache
//!   and only re-hash files whose stat info changed; on a typical project
//!   this is tens of milliseconds.
//!
//! Because the cost scales with workspace size, the feature is **opt-in
//! and default OFF** ([`SnapshotConfig::enabled`]); hosts call
//! [`SnapshotManager::take_snapshot_async`] so the work runs on a
//! blocking thread instead of stalling the agent loop.
//!
//! # Known limitations
//!
//! * Two processes snapshotting the same workspace + data dir contend on
//!   the snapshot repo's `index.lock`; the loser's snapshot fails (the
//!   agent logs and continues — a failed snapshot never blocks a tool).
//! * Only file content/paths are restored. File modes are preserved by
//!   git's usual executable-bit handling; other metadata (mtimes,
//!   xattrs) is not.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write as _};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use eyre::{Result, WrapErr, bail, eyre};
use fs2::FileExt as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Default number of snapshots retained per workspace (prune policy).
pub const DEFAULT_SNAPSHOT_KEEP_LAST: usize = 20;

/// Default maximum snapshot storage per workspace (512 MiB).
pub const DEFAULT_SNAPSHOT_MAX_BYTES: u64 = 512 * 1024 * 1024;
/// Minimum configurable per-workspace snapshot disk budget (1 MiB).
pub const MIN_SNAPSHOT_MAX_BYTES: u64 = 1024 * 1024;
/// Upper ceiling for per-workspace snapshot disk budget (2 GiB).
pub const MAX_SNAPSHOT_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;

const ESTIMATE_MAX_ENTRIES: usize = 50_000;
const ESTIMATE_TIMEOUT: Duration = Duration::from_millis(1500);
const TRACKED_LS_MAX_BYTES: usize = 8 * 1024 * 1024;
const TRACKED_LS_TIMEOUT: Duration = Duration::from_secs(5);

static SNAPSHOT_LOCKS: LazyLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn default_snapshot_max_bytes() -> u64 {
    DEFAULT_SNAPSHOT_MAX_BYTES
}

/// Snapshot refused because estimated or actual snapshot storage exceeds `max_bytes`.
#[derive(Debug, Clone, Copy)]
pub struct SnapshotLimitExceeded {
    pub actual_bytes: u64,
    pub max_bytes: u64,
}

impl std::fmt::Display for SnapshotLimitExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "workspace snapshot size ({} bytes) exceeds disk limit ({} bytes)",
            self.actual_bytes, self.max_bytes
        )
    }
}

impl std::error::Error for SnapshotLimitExceeded {}

/// Snapshot aborted via caller cancellation signal.
#[derive(Debug, Clone, Copy)]
pub struct SnapshotCancelled;

impl std::fmt::Display for SnapshotCancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("snapshot cancelled")
    }
}

impl std::error::Error for SnapshotCancelled {}

/// Read-only pre-capture estimate of workspace snapshot size and time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotEstimate {
    pub file_count: u64,
    pub estimated_bytes: u64,
    pub estimated_ms: u64,
    pub max_bytes: u64,
    pub exceeds_limit: bool,
    pub sampled: bool,
    pub has_gitignore: bool,
    pub warning: Option<String>,
}

fn is_safe_rel(rel: &str) -> bool {
    !rel.is_empty()
        && Path::new(rel)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
}

fn is_sensitive_rel(rel: &str) -> bool {
    let lower = Path::new(rel)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(
        lower.as_str(),
        ".env" | "credentials.env" | "id_rsa" | "id_ed25519"
    ) || lower.starts_with(".env.")
        || lower.starts_with("id_rsa.")
        || lower.starts_with("id_ed25519.")
        || lower.ends_with(".pem")
        || lower.ends_with(".key")
}

fn dir_disk_bytes(root: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&p) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push(p);
            } else if meta.is_file() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

/// Ref namespace holding one ref per retained snapshot.
const SNAPSHOT_REF_PREFIX: &str = "refs/octos/snapshots";

/// Ref namespace for the temporary pin a restore places on its target so
/// the pre-restore snapshot's prune can never reclaim the commit that is
/// about to be checked out. Outside [`SNAPSHOT_REF_PREFIX`], so pins are
/// never listed or counted against `keep_last`.
const RESTORE_PIN_REF_PREFIX: &str = "refs/octos/restore-pin";

/// Ref recording the commit the most recent restore checked out — the known
/// state the workspace was left in. The next restore's conflict guard reads
/// it to detect files edited after that point (T-0346 follow-up). Outside
/// the snapshot namespace, so it is never listed or pruned as an undo point.
const LAST_RESTORE_REF: &str = "refs/octos/last-restore";

/// T-0467: a restore refused because files were edited after the snapshot.
/// Carries the workspace-RELATIVE conflicting paths so the RPC layer can attach
/// a structured `reason`/`paths` (no absolute paths or credentials) while the
/// Display text stays identical to the pre-existing message (the file names
/// stay in the client-visible message, per T-0434).
#[derive(Debug)]
pub struct SnapshotEditConflict {
    pub paths: Vec<String>,
}

impl std::fmt::Display for SnapshotEditConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "these files changed after the last snapshot/restore and a restore would \
             overwrite your edits: {}. Re-snapshot or re-read them first.",
            self.paths.join(", ")
        )
    }
}

impl std::error::Error for SnapshotEditConflict {}

/// Default object-reclaim grace for `git prune`. NOT `now`: two processes
/// snapshotting the same workspace race commit-tree/update-ref against
/// each other's prune, and an immediate expiry could reclaim the other
/// process's just-written (still unreachable) commit — leaving a dangling
/// ref that poisons dedup. A grace period spares freshly written objects;
/// unreachable objects are still reclaimed by a later prune once older
/// than this.
const DEFAULT_PRUNE_EXPIRE: &str = "1.hour.ago";

/// Maximum bytes of a snapshot label kept in the commit message.
const MAX_LABEL_BYTES: usize = 200;

/// Tool names whose execution can mutate workspace files. A snapshot is
/// taken before a tool batch containing any of these (when the feature is
/// enabled). Plugin/MCP tools are intentionally not classified here —
/// their side effects are unknown, and snapshotting before every unknown
/// tool would defeat the opt-in cost model.
pub(crate) const MUTATING_TOOLS: &[&str] = &[
    // group:fs write tools
    "write_file",
    "edit_file",
    "apply_patch",
    "diff_edit",
    // group:runtime — shell can write anywhere in the workspace
    "shell",
    "exec_command",
    "write_stdin",
    "bash",
    // Sub-agent dispatch tools: spawned workers run fs/shell tools in the
    // parent's workspace but do NOT inherit the snapshot manager (a
    // shared manager would make N concurrent children contend on the
    // snapshot index and churn the keep-last window with per-batch
    // snapshots). Classifying the dispatch tools as mutating instead
    // records ONE pre-spawn undo point that covers everything the
    // delegated subtree goes on to do.
    "spawn",
    "spawn_agent",
    "delegate",
    "delegate_task",
];

/// Whether `name` is a built-in tool that can mutate workspace files.
pub(crate) fn is_mutating_tool(name: &str) -> bool {
    MUTATING_TOOLS.contains(&name)
}

/// Opt-in configuration for workspace snapshots (config key `snapshots`).
///
/// Default is **disabled**: snapshotting costs a `git add -A` per
/// mutating tool batch (see module docs), so users must opt in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SnapshotConfig {
    /// Master switch. `false` (default) = no snapshots are ever taken.
    pub enabled: bool,
    /// Retain at most this many snapshots per workspace (default 20).
    /// Values below 1 are clamped to 1.
    pub keep_last: usize,
    /// Maximum snapshot storage per workspace in bytes (default 512 MiB).
    #[serde(default = "default_snapshot_max_bytes")]
    pub max_bytes: u64,
}

impl Default for SnapshotConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            keep_last: DEFAULT_SNAPSHOT_KEEP_LAST,
            max_bytes: DEFAULT_SNAPSHOT_MAX_BYTES,
        }
    }
}

/// Identifier of one snapshot — the full hex hash of its commit in the
/// snapshot repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotId(String);

impl SnapshotId {
    /// Wrap a user-supplied id (e.g. from a future `octos snapshot
    /// restore <id>` command). Validated against the object store when
    /// used.
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for SnapshotId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// One entry from [`SnapshotManager::list_snapshots`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotInfo {
    pub id: SnapshotId,
    /// The label passed to [`SnapshotManager::take_snapshot`].
    pub label: String,
    /// Creation time, seconds since the Unix epoch.
    pub timestamp_unix: i64,
}

/// Stable 16-hex-char hash of a workspace path, used as the snapshot
/// git-dir name so distinct workspaces sharing one data dir never mix.
pub fn workspace_hash(workspace: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(workspace.to_string_lossy().as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(16);
    for byte in digest.iter().take(8) {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Process-wide cached `git` binary discovery (`which`/`where` semantics
/// via the `which` crate, which honours `PATHEXT` on Windows).
static GIT_BINARY: OnceLock<Option<PathBuf>> = OnceLock::new();
/// Ensures the "git missing" warning is logged exactly once per process.
static MISSING_GIT_LOGGED: OnceLock<()> = OnceLock::new();

fn discover_git() -> Option<PathBuf> {
    GIT_BINARY.get_or_init(|| which::which("git").ok()).clone()
}

/// Whether the workspace path `path` (from its top, `/`-separated) lies in
/// one of `folders`.
fn in_any(folders: &[String], path: &str) -> bool {
    folders.iter().any(|folder| {
        path.strip_prefix(folder.as_str())
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    })
}

/// Platform null device, used to neutralise global/system git config.
fn null_device() -> &'static str {
    if cfg!(windows) { "NUL" } else { "/dev/null" }
}

/// `GIT_*` environment variables that could redirect our commands at the
/// user's repository (or elsewhere). All are scrubbed before every git
/// invocation; `--git-dir`/`--work-tree` are always passed explicitly.
const SCRUBBED_GIT_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_NAMESPACE",
    "GIT_CEILING_DIRECTORIES",
    "GIT_TEMPLATE_DIR",
    "GIT_INDEX_VERSION",
];

/// Git-backed snapshot store for one workspace. See module docs.
pub struct SnapshotManager {
    /// Absolute path of the `git` binary.
    git: PathBuf,
    /// Parent directory holding all per-workspace snapshot repos
    /// (conventionally `<data_dir>/snapshots`).
    snapshots_root: PathBuf,
    /// This workspace's dedicated git dir:
    /// `<snapshots_root>/<workspace_hash>`.
    git_dir: PathBuf,
    /// Canonicalized workspace root; scope of every snapshot.
    workspace: PathBuf,
    /// Prune policy: retain at most this many snapshots (>= 1).
    keep_last: usize,
    /// Maximum snapshot storage in bytes before refusing capture.
    max_bytes: u64,
    /// `git prune --expire=<this>` grace period (see
    /// [`DEFAULT_PRUNE_EXPIRE`]; tests shorten it to `now` to assert
    /// reclaim deterministically).
    prune_expire: String,
    /// Per-process tiebreaker making ref names unique within one
    /// millisecond.
    seq: AtomicU64,
    /// One-shot latch for the nested-git-repository (gitlink) advisory —
    /// warn once per manager, not once per snapshot.
    gitlink_warned: AtomicBool,
    /// Folders snapshots leave out (see [`Self::with_hidden_folders`]).
    hidden: Option<octos_runtime_support::HiddenFolders>,
}

impl SnapshotManager {
    /// Create a manager rooted at `snapshots_root` (conventionally
    /// `<data_dir>/snapshots`) for `workspace`.
    ///
    /// Returns `None` when no `git` binary is on `PATH` — the feature is
    /// then silently unavailable (a warning is logged once per process).
    pub fn new(
        snapshots_root: impl Into<PathBuf>,
        workspace: impl Into<PathBuf>,
        keep_last: usize,
    ) -> Option<Self> {
        Self::new_with_discovery(discover_git(), snapshots_root, workspace, keep_last)
    }

    /// Injection point for git discovery (tested directly; `new` passes
    /// the process-wide cached discovery result).
    pub(crate) fn new_with_discovery(
        git: Option<PathBuf>,
        snapshots_root: impl Into<PathBuf>,
        workspace: impl Into<PathBuf>,
        keep_last: usize,
    ) -> Option<Self> {
        match git {
            Some(git) => Some(Self::with_git_binary(
                git,
                snapshots_root,
                workspace,
                keep_last,
            )),
            None => {
                MISSING_GIT_LOGGED.get_or_init(|| {
                    tracing::warn!(
                        "git binary not found on PATH; workspace snapshots are unavailable"
                    );
                });
                None
            }
        }
    }

    /// Construct with an explicit git binary (bypasses discovery).
    pub(crate) fn with_git_binary(
        git: PathBuf,
        snapshots_root: impl Into<PathBuf>,
        workspace: impl Into<PathBuf>,
        keep_last: usize,
    ) -> Self {
        let snapshots_root = snapshots_root.into();
        let workspace: PathBuf = workspace.into();
        // Canonicalize so the workspace hash (and therefore the git dir)
        // is stable regardless of how the caller spelled the path. A
        // not-yet-existing workspace keeps the literal path; git commands
        // will fail with a clear error later.
        let workspace = workspace.canonicalize().unwrap_or(workspace);
        let git_dir = snapshots_root.join(workspace_hash(&workspace));
        Self {
            git,
            snapshots_root,
            git_dir,
            workspace,
            keep_last: keep_last.max(1),
            max_bytes: DEFAULT_SNAPSHOT_MAX_BYTES,
            prune_expire: DEFAULT_PRUNE_EXPIRE.to_string(),
            seq: AtomicU64::new(0),
            gitlink_warned: AtomicBool::new(false),
            hidden: None,
        }
    }

    /// Configure the maximum snapshot storage budget in bytes (clamped to
    /// `[MIN_SNAPSHOT_MAX_BYTES, MAX_SNAPSHOT_MAX_BYTES]`).
    pub fn with_max_bytes(mut self, max_bytes: u64) -> Self {
        self.max_bytes = max_bytes.clamp(MIN_SNAPSHOT_MAX_BYTES, MAX_SNAPSHOT_MAX_BYTES);
        self
    }

    /// Configured disk limit in bytes for this workspace's snapshot store.
    pub fn max_bytes(&self) -> u64 {
        self.max_bytes
    }

    /// Serialize snapshot mutations across sessions and processes via an
    /// in-process mutex plus an OS advisory lock file outside `git_dir`.
    fn with_workspace_lock<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        let proc_lock = {
            let mut map = SNAPSHOT_LOCKS.lock().unwrap_or_else(|e| e.into_inner());
            Arc::clone(
                map.entry(self.git_dir.clone())
                    .or_insert_with(|| Arc::new(Mutex::new(()))),
            )
        };
        let _proc_guard = proc_lock.lock().unwrap_or_else(|e| e.into_inner());
        std::fs::create_dir_all(&self.snapshots_root).wrap_err("create snapshots root failed")?;
        let lock_path = self
            .snapshots_root
            .join(format!("{}.lock", workspace_hash(&self.workspace)));
        let lock_file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&lock_path)
            .wrap_err("open snapshot lock failed")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&lock_path, std::fs::Permissions::from_mode(0o600));
        }
        lock_file
            .lock_exclusive()
            .wrap_err("acquire workspace snapshot lock failed")?;
        let res = f();
        let _ = lock_file.unlock();
        res
    }

    /// Read-only pre-capture estimate of workspace snapshot size and wall-clock cost.
    /// Honors workspace `.gitignore`, `.git/info/exclude`, sensitive exclusions,
    /// hidden chat folders, and never follows symlinks.
    pub fn estimate_workspace(&self) -> Result<SnapshotEstimate> {
        let hidden = self.hidden_inside();
        let mut skip_dirs = hidden.clone();
        skip_dirs.push(".git".to_owned());
        if let Ok(rel) = self
            .snapshots_root
            .canonicalize()
            .unwrap_or_else(|_| self.snapshots_root.clone())
            .strip_prefix(&self.workspace)
        {
            let s = rel.to_string_lossy().replace('\\', "/");
            if !s.is_empty() {
                skip_dirs.push(s);
            }
        }
        let started = Instant::now();
        let (mut file_count, mut estimated_bytes, mut sampled) = (0u64, 0u64, false);
        let mut seen = HashSet::new();
        let file_bytes = |p: &Path| {
            std::fs::symlink_metadata(p)
                .ok()
                .filter(|m| !m.file_type().is_symlink() && m.is_file())
                .map(|m| m.len())
        };
        let mut builder = ignore::WalkBuilder::new(&self.workspace);
        builder
            .hidden(false)
            .git_ignore(true)
            .git_exclude(true)
            .git_global(false)
            .parents(false)
            .require_git(false)
            .follow_links(false);
        for entry in builder.build().flatten() {
            if file_count as usize >= ESTIMATE_MAX_ENTRIES || started.elapsed() >= ESTIMATE_TIMEOUT
            {
                sampled = true;
                break;
            }
            let Ok(rel_path) = entry.path().strip_prefix(&self.workspace) else {
                continue;
            };
            let rel = rel_path.to_string_lossy().replace('\\', "/");
            if rel.is_empty() || in_any(&skip_dirs, &rel) || is_sensitive_rel(&rel) {
                continue;
            }
            if let Some(len) = file_bytes(entry.path()) {
                file_count += 1;
                estimated_bytes = estimated_bytes.saturating_add(len);
                if seen.len() < ESTIMATE_MAX_ENTRIES {
                    seen.insert(rel);
                }
            }
        }
        if !sampled {
            for rel in self.tracked_user_repo_paths(&hidden) {
                if file_count as usize >= ESTIMATE_MAX_ENTRIES {
                    sampled = true;
                    break;
                }
                if !seen.contains(&rel)
                    && let Some(len) = file_bytes(&self.workspace.join(&rel))
                {
                    file_count += 1;
                    estimated_bytes = estimated_bytes.saturating_add(len);
                }
            }
        }
        let estimated_ms = 50u64
            .saturating_add(estimated_bytes / 40_000)
            .saturating_add(file_count / 4);
        let exceeds_limit = estimated_bytes > self.max_bytes;
        let has_gitignore = self.workspace.join(".gitignore").is_file();
        let warning = if exceeds_limit {
            Some("Workspace exceeds the snapshot disk limit.".to_owned())
        } else if sampled {
            Some("Workspace is very large; estimate was sampled.".to_owned())
        } else if !has_gitignore && estimated_bytes > 32 * 1024 * 1024 {
            Some("No .gitignore found; build outputs or dependencies may be included.".to_owned())
        } else {
            None
        };
        Ok(SnapshotEstimate {
            file_count,
            estimated_bytes,
            estimated_ms,
            max_bytes: self.max_bytes,
            exceeds_limit,
            sampled,
            has_gitignore,
            warning,
        })
    }

    /// Leave the folders of `hidden` that lie in the workspace out of every
    /// snapshot and restore, as they are at the time, so neither reads or
    /// rewrites them (UPCR-2026-R1EFC56A3: another chat's).
    pub fn with_hidden_folders(mut self, hidden: octos_runtime_support::HiddenFolders) -> Self {
        self.hidden = Some(hidden);
        self
    }

    /// The hidden folders inside the workspace, as paths from its top.
    fn hidden_inside(&self) -> Vec<String> {
        let Some(hidden) = &self.hidden else {
            return Vec::new();
        };
        let hidden = hidden.folders().into_iter();
        hidden
            .map(|folder| folder.canonicalize().unwrap_or(folder))
            .filter_map(|folder| {
                let rel = folder.strip_prefix(&self.workspace).ok()?;
                let rel: Vec<String> = rel
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect();
                (!rel.is_empty()).then(|| rel.join("/"))
            })
            .collect()
    }

    /// Run git with `args` over the whole workspace but `hidden`, by magic
    /// pathspecs: unlike ignore rules, no file in the workspace can override
    /// them.
    fn run_git_without(&self, args: &[&str], hidden: &[String]) -> Result<String> {
        self.run_git_without_cancellable(args, hidden, None, false)
    }

    fn run_git_without_cancellable(
        &self,
        args: &[&str],
        hidden: &[String],
        cancel: Option<&AtomicBool>,
        enforce_disk_cap: bool,
    ) -> Result<String> {
        let excluded: Vec<String> = hidden
            .iter()
            .map(|rel| format!(":(top,exclude,literal){rel}"))
            .collect();
        let mut args = args.to_vec();
        args.extend(["--", ":/"]);
        args.extend(excluded.iter().map(String::as_str));
        self.run_git_cancellable(&args, None, cancel, enforce_disk_cap)
    }

    /// The workspace this manager snapshots.
    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    /// The dedicated git dir backing this manager (never the user's
    /// `.git`).
    pub fn git_dir(&self) -> &Path {
        &self.git_dir
    }

    /// Record the current workspace state and return its id.
    ///
    /// Respects `.gitignore` files inside the workspace (plus non-sensitive
    /// tracked-but-ignored files when the workspace is a Git repo). Serialized
    /// across sessions and processes via [`Self::with_workspace_lock`], bounded
    /// by `max_bytes`, and sweeps temporary files on failure.
    pub fn take_snapshot(&self, label: &str) -> Result<SnapshotId> {
        self.take_snapshot_cancellable(label, None)
    }

    /// Like [`Self::take_snapshot`], polling `cancel` so an in-flight initial
    /// snapshot can be aborted promptly without leaving temporary files behind.
    pub fn take_snapshot_cancellable(
        &self,
        label: &str,
        cancel: Option<&AtomicBool>,
    ) -> Result<SnapshotId> {
        self.with_workspace_lock(|| self.take_snapshot_locked(label, cancel))
    }

    fn take_snapshot_locked(&self, label: &str, cancel: Option<&AtomicBool>) -> Result<SnapshotId> {
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err(SnapshotCancelled.into());
        }
        let had_prior = self.git_dir.join("HEAD").exists()
            && self.newest_snapshot_commit().ok().flatten().is_some();
        if !had_prior {
            let est = self.estimate_workspace()?;
            if est.estimated_bytes > self.max_bytes {
                return Err(SnapshotLimitExceeded {
                    actual_bytes: est.estimated_bytes,
                    max_bytes: self.max_bytes,
                }
                .into());
            }
        }
        let res = self.take_snapshot_inner(label, cancel);
        if res.is_err() {
            self.cleanup_temp_files();
            if !had_prior && self.git_dir.exists() {
                let _ = std::fs::remove_dir_all(&self.git_dir);
            }
        }
        res
    }

    fn take_snapshot_inner(&self, label: &str, cancel: Option<&AtomicBool>) -> Result<SnapshotId> {
        self.ensure_repo()?;
        let label = Self::sanitize_label(label);

        let hidden = self.hidden_inside();
        if !hidden.is_empty() {
            let purge: Vec<String> = hidden
                .iter()
                .map(|rel| format!(":(top,literal){rel}"))
                .collect();
            let mut args = vec!["rm", "-r", "--cached", "-f", "-q", "--ignore-unmatch", "--"];
            args.extend(purge.iter().map(String::as_str));
            self.run_git_cancellable(&args, None, cancel, true)
                .wrap_err("failed to unstage hidden folders for snapshot")?;
        }
        self.run_git_without_cancellable(&["add", "-A"], &hidden, cancel, true)
            .wrap_err("failed to stage workspace state for snapshot")?;
        self.stage_tracked_ignored_files(&hidden, cancel)?;
        let tree = self
            .run_git_cancellable(&["write-tree"], None, cancel, true)?
            .trim()
            .to_string();

        // Nested git repositories are staged as gitlinks (mode 160000):
        // their FILES are absent from the snapshot and restore cannot
        // recover them. Covering them would mean writing into their own
        // `.git` — which this module promises never to do — so surface the
        // hole loudly (once per manager) instead of leaving it silent.
        if !self.gitlink_warned.swap(true, Ordering::Relaxed) {
            let nested: Vec<String> = self
                .run_git(&["ls-tree", "-r", &tree])
                .unwrap_or_default()
                .lines()
                .filter(|line| line.starts_with("160000 "))
                .filter_map(|line| line.split('\t').nth(1).map(str::to_string))
                .collect();
            if !nested.is_empty() {
                tracing::warn!(
                    nested_repos = %nested.join(", "),
                    "nested git repositories are NOT covered by workspace snapshots; \
                     files under them cannot be restored"
                );
            }
        }

        // Dedup: identical tree to the newest snapshot → reuse it instead
        // of minting an empty-diff snapshot (which would erode the
        // keep-last window with no-ops). Dedup is an optimisation only: a
        // cross-process prune race can leave the newest ref dangling
        // (its commit object reclaimed), and failing here would wedge
        // every subsequent snapshot — and, via the pre-restore snapshot,
        // every restore — so an unreadable newest snapshot just skips
        // dedup.
        if let Some(newest) = self.newest_snapshot_commit()? {
            // Turn-scoped undo points are identified by their LABEL
            // (`pre-turn <turn_id>`), not by the tree: a chat-only turn and
            // the file-writing turn after it can share a tree, yet each must
            // keep its own row or the turn would have no undo point
            // (T-0434). Dedup only when the newest snapshot also carries the
            // SAME label, or the label is not turn-scoped at all (the no-op
            // case the keep-last window is protected from).
            let newest_label = self
                .run_git(&["log", "-1", "--format=%s", &newest])
                .map(|subject| subject.trim().to_string())
                .unwrap_or_default();
            let same_label = newest_label == label;
            match self.run_git(&["rev-parse", &format!("{newest}^{{tree}}")]) {
                Ok(newest_tree)
                    if newest_tree.trim() == tree
                        && (same_label || !label.starts_with("pre-turn ")) =>
                {
                    return Ok(SnapshotId(newest));
                }
                Ok(_) => {}
                Err(err) => {
                    tracing::debug!(error = %err,
                        "newest snapshot ref is unreadable (dangling?); skipping dedup");
                }
            }
        }

        // Parentless commit: prune stays a ref deletion (no history
        // rewrite) and ids stay stable.
        let commit = self
            .run_git(&["commit-tree", "-m", &label, &tree])?
            .trim()
            .to_string();
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        let short = &commit[..commit.len().min(8)];
        // Zero-padded millis + per-process seq make the ref name
        // lexicographically chronological, so `--sort=-refname` is
        // newest-first even for sub-second bursts.
        let ref_name = format!("{SNAPSHOT_REF_PREFIX}/{millis:016}-{seq:06}-{short}");
        self.run_git(&["update-ref", &ref_name, &commit])?;

        self.restrict_permissions();
        if let Err(err) = self.prune() {
            tracing::warn!(error = %err, "snapshot prune failed");
        }
        let disk_bytes = dir_disk_bytes(&self.git_dir);
        if disk_bytes > self.max_bytes {
            let _ = self.run_git(&["update-ref", "-d", &ref_name]);
            let _ = self.run_git(&["prune", "--expire=now"]);
            self.cleanup_temp_files();
            return Err(SnapshotLimitExceeded {
                actual_bytes: disk_bytes,
                max_bytes: self.max_bytes,
            }
            .into());
        }
        // A new turn invalidates the "workspace still matches the last
        // restore" assumption the conflict guard relies on: changes the agent
        // makes from here are its own work, not user edits to protect
        // (T-0434). Clearing the marker keeps undoing THIS turn possible
        // while a redo straight after an undo (no new turn) still refuses to
        // clobber genuine user edits. Only pre-turn labels disarm — the
        // pre-restore snapshot taken by a restore must stay armed.
        if label.starts_with("pre-turn ") {
            self.run_git(&["update-ref", "-d", LAST_RESTORE_REF])
                .wrap_err("failed to reset last-restore marker for the new turn")?;
        }
        Ok(SnapshotId(commit))
    }

    /// [`Self::take_snapshot`] on a blocking worker thread, so the agent
    /// loop never stalls on git.
    pub async fn take_snapshot_async(
        self: &Arc<Self>,
        label: impl Into<String>,
    ) -> Result<SnapshotId> {
        let manager = Arc::clone(self);
        let label = label.into();
        tokio::task::spawn_blocking(move || manager.take_snapshot(&label))
            .await
            .map_err(|err| eyre!("snapshot task join error: {err}"))?
    }

    /// Restore the workspace to the state recorded in `id`.
    ///
    /// * Files modified or deleted since the snapshot get their snapshot
    ///   content back.
    /// * Non-ignored files created since the snapshot are removed.
    /// * Ignored files (build artifacts, ...) are never touched.
    ///
    /// A `pre-restore` snapshot of the current state is taken first, so a
    /// restore is itself undoable. The restore target is pinned (a ref
    /// outside the snapshot namespace) while the restore runs, so the
    /// pre-restore snapshot's prune can never delete the very snapshot
    /// being restored — even when the store is at `keep_last` capacity
    /// and the target is the oldest snapshot.
    pub fn restore(&self, id: &SnapshotId) -> Result<()> {
        self.with_workspace_lock(|| self.restore_locked(id))
    }

    fn restore_locked(&self, id: &SnapshotId) -> Result<()> {
        if !self.git_dir.join("HEAD").exists() {
            bail!("no snapshots have been taken for this workspace");
        }
        // Snapshot ids are (possibly abbreviated) commit hashes. Reject
        // anything else BEFORE handing the string to git so a crafted id
        // can never be parsed as a flag or revspec (`--force`, `HEAD`,
        // ranges, ...).
        let raw = id.as_str();
        if raw.len() < 4 || raw.len() > 64 || !raw.chars().all(|c| c.is_ascii_hexdigit()) {
            bail!("invalid snapshot id {raw:?}: expected a hex commit hash");
        }
        let full = self
            .run_git(&[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{raw}^{{commit}}"),
            ])
            .map_err(|_| eyre!("snapshot {raw} not found"))?
            .trim()
            .to_string();

        let pin_ref = format!("{RESTORE_PIN_REF_PREFIX}/{full}");
        self.run_git(&["update-ref", &pin_ref, &full])
            .wrap_err("failed to pin restore target")?;
        let result = self.restore_pinned(&full);
        if let Err(err) = self.run_git(&["update-ref", "-d", &pin_ref]) {
            tracing::debug!(error = %err, "failed to remove restore pin ref");
        }
        if result.is_err() {
            self.cleanup_temp_files();
        }
        result
    }

    /// [`Self::restore`] after id validation, running with `full` pinned.
    fn restore_pinned(&self, full: &str) -> Result<()> {
        // Record the current state first so the restore is itself
        // undoable. This also stages the current tree (`add -A`), which
        // the created-file diff below relies on.
        let pre_restore = self
            .take_snapshot_locked("pre-restore", None)
            .wrap_err("failed to record pre-restore snapshot")?;

        // T-0346 follow-up: refuse to clobber a file the user edited AFTER
        // the pre-restore point. A path the restore would overwrite whose
        // current bytes differ from BOTH the restore target and the
        // pre-restore snapshot was changed externally in that window —
        // overwriting it would silently destroy the user's edit. Detect and
        // fail honestly BEFORE touching the work tree, naming the paths.
        // (Redo — restoring the pre-restore point itself — has no such
        // conflict, because current == pre-restore there.)
        self.refuse_overwrite_of_later_edits(full, &pre_restore)
            .wrap_err("restore refused: files were edited after the snapshot was taken")?;

        // Files in the index (current state) but absent from the snapshot
        // were created after it and must be removed to reach the snapshot
        // state. Ignored files are not in the index, so they are never
        // listed here.
        let hidden = self.hidden_inside();
        let created_raw = self.run_git_without(
            &[
                "diff",
                "--cached",
                "--name-only",
                "--diff-filter=A",
                "-z",
                full,
            ],
            &hidden,
        )?;

        // Write snapshot content over the work tree (restores modified
        // AND deleted files). Skipped for an empty snapshot tree, where
        // the pathspec would match nothing and git would error.
        // An older snapshot may still hold files from a hidden folder: they
        // are never written back.
        let has_content = self
            .run_git(&["ls-tree", "-r", "--name-only", "-z", full])?
            .split('\0')
            .any(|path| !path.is_empty() && !in_any(&hidden, path));
        if has_content {
            self.run_git_without(&["checkout", "-f", full], &hidden)
                .wrap_err("failed to check out snapshot content")?;
        }

        let mut created_dirs: std::collections::BTreeSet<PathBuf> = Default::default();
        let mut failed_removals: Vec<String> = Vec::new();
        for rel in created_raw
            .split('\0')
            .filter(|p| !p.is_empty() && !in_any(&hidden, p))
        {
            let path = Path::new(rel);
            // git emits workspace-relative paths; refuse anything absolute
            // or traversing (defence in depth against a tampered snapshot
            // repo).
            let suspicious = path.is_absolute()
                || path
                    .components()
                    .any(|c| !matches!(c, Component::Normal(_)));
            if suspicious {
                tracing::warn!(
                    path = rel,
                    "skipping suspicious path during snapshot restore"
                );
                continue;
            }
            match std::fs::remove_file(self.workspace.join(path)) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => {
                    tracing::warn!(path = rel, error = %err,
                        "failed to remove file created after the snapshot");
                    // T-0464: a file that could not be removed means the
                    // workspace is NOT back at the snapshot state — the restore
                    // must fail honestly (naming the file) instead of
                    // reporting success and leaving it behind.
                    failed_removals.push(rel.to_string());
                }
            }
            // Remember the parent chain: removing the created files can
            // leave freshly created directory shells behind.
            let mut parent = path.parent();
            while let Some(dir) = parent {
                if dir.as_os_str().is_empty() {
                    break;
                }
                created_dirs.insert(dir.to_path_buf());
                parent = dir.parent();
            }
        }
        // Sweep now-empty directories deepest-first so the restored
        // workspace matches the snapshot's shape (git cannot represent an
        // empty directory, so anything the removals emptied did not exist
        // in the snapshot tree). `remove_dir` is non-recursive: a directory
        // that still holds (e.g. ignored) content simply refuses, which is
        // exactly the conservative behavior wanted here.
        for dir in created_dirs.iter().rev() {
            let _ = std::fs::remove_dir(self.workspace.join(dir));
        }
        // T-0464: only record the restore as complete when every created
        // file was actually removed. A leftover means the workspace is NOT at
        // the snapshot state — fail honestly (naming the files, matching the
        // T-0434 conflict-error shape) and do NOT advance the last-restore
        // marker, so a retry is possible after the workspace is writable.
        if !failed_removals.is_empty() {
            bail!(
                "restore incomplete: could not remove files created after the snapshot: {}.                  The workspace is only partially restored; re-check permissions and retry.",
                failed_removals.join(", ")
            );
        }
        // Record the state this restore left the workspace in, so the NEXT
        // restore can detect external edits made after it (T-0346).
        self.run_git(&["update-ref", LAST_RESTORE_REF, full])
            .wrap_err("failed to record last-restore marker")?;
        Ok(())
    }

    /// T-0346 follow-up: refuse to overwrite files the user edited after the
    /// previous restore left them in a known state. `LAST_RESTORE_REF` points
    /// at the commit the last restore checked out; for every path this
    /// restore would change (target `full` vs the just-taken pre-restore
    /// `current`), the current worktree bytes must still match that known
    /// state — otherwise the content is foreign (typed after the undo) and
    /// overwriting it would silently destroy the user's edit. No prior
    /// restore means no such window, so the first undo is unguarded.
    fn refuse_overwrite_of_later_edits(&self, full: &str, current: &SnapshotId) -> Result<()> {
        let prev = self
            .run_git(&["rev-parse", "--verify", "--quiet", LAST_RESTORE_REF])
            .unwrap_or_default()
            .trim()
            .to_string();
        if prev.is_empty() {
            return Ok(());
        }
        // Paths this restore would change.
        let hidden = self.hidden_inside();
        let changed =
            self.run_git_without(&["diff", "--name-only", "-z", full, &current.0], &hidden)?;
        let mut conflicts: Vec<String> = Vec::new();
        for rel in changed.split('\0').filter(|p| !p.is_empty()) {
            let path = Path::new(rel);
            if path.is_absolute()
                || path
                    .components()
                    .any(|c| !matches!(c, Component::Normal(_)))
            {
                continue;
            }
            let abs = self.workspace.join(path);
            let current_blob = if abs.is_file() {
                self.run_git(&["hash-object", "--", rel])?
                    .trim()
                    .to_string()
            } else {
                String::new()
            };
            let known_blob = self
                .run_git(&["rev-parse", &format!("{prev}:{rel}")])
                .unwrap_or_default()
                .trim()
                .to_string();
            if current_blob != known_blob {
                conflicts.push(rel.to_string());
            }
        }
        if !conflicts.is_empty() {
            return Err(SnapshotEditConflict { paths: conflicts }.into());
        }
        Ok(())
    }

    /// List retained snapshots, newest first.
    pub fn list_snapshots(&self) -> Result<Vec<SnapshotInfo>> {
        if !self.git_dir.join("HEAD").exists() {
            return Ok(Vec::new());
        }
        let out = self.run_git(&[
            "for-each-ref",
            "--sort=-refname",
            "--format=%(objectname)%00%(creatordate:unix)%00%(subject)",
            SNAPSHOT_REF_PREFIX,
        ])?;
        let mut snapshots = Vec::new();
        for line in out.lines() {
            let mut parts = line.splitn(3, '\0');
            let (Some(id), Some(ts), Some(label)) = (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            if id.is_empty() {
                continue;
            }
            snapshots.push(SnapshotInfo {
                id: SnapshotId(id.to_string()),
                label: label.to_string(),
                timestamp_unix: ts.trim().parse().unwrap_or(0),
            });
        }
        Ok(snapshots)
    }

    /// UPCR-2026-R9F618644 (T-0988): delete exactly the planned snapshot
    /// refs — each removal names the ref AND the expected object id, so a
    /// ref that moved since the preview is left alone (fail-closed). The
    /// restore pin namespace is outside `SNAPSHOT_REF_PREFIX` and stays
    /// untouched. Unreachable objects keep a 7-day grace before `gc` may
    /// reclaim them, so a cleanup never makes an in-flight restore fail.
    /// Returns the ids actually removed.
    pub fn delete_snapshots(&self, ids: &[SnapshotId]) -> Result<Vec<SnapshotId>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        self.with_workspace_lock(|| {
            let out = self.run_git(&[
                "for-each-ref",
                "--format=%(refname)%00%(objectname)",
                SNAPSHOT_REF_PREFIX,
            ])?;
            let mut removed = Vec::new();
            for id in ids {
                let Some(ref_name) = out.lines().find_map(|line| {
                    let (ref_name, object) = line.split_once('\0')?;
                    (object == id.as_str()).then_some(ref_name.to_string())
                }) else {
                    continue;
                };
                self.run_git(&["update-ref", "-d", &ref_name, id.as_str()])?;
                removed.push(id.clone());
            }
            if !removed.is_empty() {
                self.run_git(&["reflog", "expire", "--expire=now", "--all"])?;
                self.run_git(&["gc", "--prune=7.days.ago", "--quiet"])?;
            }
            Ok(removed)
        })
    }

    // ------------------------------------------------------------------
    // internals
    // ------------------------------------------------------------------

    /// Base git invocation: explicit `--git-dir`/`--work-tree`, cwd at the
    /// workspace root, `GIT_*` redirection env scrubbed, global/system
    /// config neutralised, deterministic identity, hooks disabled.
    fn git_command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(&self.git);
        cmd.arg("--git-dir")
            .arg(&self.git_dir)
            .arg("--work-tree")
            .arg(&self.workspace)
            .args(["-c", "user.name=octos-snapshot"])
            .args(["-c", "user.email=snapshot@octos.invalid"])
            .args(["-c", "commit.gpgsign=false"])
            .args(["-c", "core.autocrlf=false"])
            .args(["-c", "gc.auto=0"])
            .arg("-c")
            .arg(format!(
                "core.hooksPath={}",
                self.git_dir.join("_no_hooks").display()
            ))
            .arg("-c")
            .arg(format!("core.excludesFile={}", null_device()))
            .args(args)
            .current_dir(&self.workspace)
            .env("GIT_CONFIG_GLOBAL", null_device())
            .env("GIT_CONFIG_SYSTEM", null_device())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("LC_ALL", "C");
        for var in SCRUBBED_GIT_ENV {
            cmd.env_remove(var);
        }
        cmd
    }

    /// Run git, returning stdout on success and a stderr-carrying error on
    /// failure.
    fn run_git(&self, args: &[&str]) -> Result<String> {
        self.run_git_cancellable(args, None, None, false)
    }

    fn run_git_cancellable(
        &self,
        args: &[&str],
        stdin_bytes: Option<&[u8]>,
        cancel: Option<&AtomicBool>,
        enforce_disk_cap: bool,
    ) -> Result<String> {
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err(SnapshotCancelled.into());
        }
        let mut cmd = self.git_command(args);
        cmd.stdin(if stdin_bytes.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        let mut child = cmd
            .spawn()
            .wrap_err_with(|| format!("failed to spawn git {:?}", args.first().unwrap_or(&"")))?;

        let stdin_handle = stdin_bytes.map(|bytes| {
            let owned = bytes.to_vec();
            let mut pipe = child.stdin.take();
            std::thread::spawn(move || {
                if let Some(ref mut w) = pipe {
                    let _ = w.write_all(&owned);
                }
            })
        });
        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();
        let stdout_handle = std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut r) = stdout_pipe {
                let _ = r.read_to_end(&mut buf);
            }
            buf
        });
        let stderr_handle = std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(r) = stderr_pipe {
                let _ = r.take(64 * 1024).read_to_end(&mut buf);
            }
            buf
        });

        let mut last_disk_check = Instant::now();
        let abort_child = |child: &mut std::process::Child| {
            let _ = child.kill();
            let _ = child.wait();
            self.cleanup_temp_files();
        };
        let status = loop {
            if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                abort_child(&mut child);
                if let Some(h) = stdin_handle {
                    let _ = h.join();
                }
                let _ = stdout_handle.join();
                let _ = stderr_handle.join();
                return Err(SnapshotCancelled.into());
            }
            if enforce_disk_cap && last_disk_check.elapsed() >= Duration::from_millis(200) {
                last_disk_check = Instant::now();
                let used = dir_disk_bytes(&self.git_dir);
                if used > self.max_bytes {
                    abort_child(&mut child);
                    if let Some(h) = stdin_handle {
                        let _ = h.join();
                    }
                    let _ = stdout_handle.join();
                    let _ = stderr_handle.join();
                    return Err(SnapshotLimitExceeded {
                        actual_bytes: used,
                        max_bytes: self.max_bytes,
                    }
                    .into());
                }
            }
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => std::thread::sleep(Duration::from_millis(25)),
                Err(err) => {
                    abort_child(&mut child);
                    return Err(err).wrap_err("failed waiting on snapshot git process");
                }
            }
        };

        if let Some(h) = stdin_handle {
            let _ = h.join();
        }
        let stdout = stdout_handle.join().unwrap_or_default();
        let stderr = stderr_handle.join().unwrap_or_default();
        if !status.success() {
            bail!(
                "git {} failed ({}): {}",
                args.first().unwrap_or(&""),
                status,
                String::from_utf8_lossy(&stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&stdout).into_owned())
    }

    /// Remove transient git staging/pack/lock files inside `self.git_dir` after
    /// a failed, cancelled, or over-budget snapshot so temp packs cannot leak.
    fn cleanup_temp_files(&self) {
        if !self.git_dir.exists() {
            return;
        }
        let _ = std::fs::remove_file(self.git_dir.join("index.lock"));
        let mut stack = vec![self.git_dir.join("objects")];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let p = entry.path();
                let Ok(meta) = std::fs::symlink_metadata(&p) else {
                    continue;
                };
                if meta.is_dir() {
                    stack.push(p);
                } else if meta.is_file()
                    && entry.file_name().to_str().is_some_and(|n| {
                        n.starts_with("tmp_obj")
                            || n.starts_with("tmp_pack")
                            || n.starts_with("tmp_idx")
                    })
                {
                    let _ = std::fs::remove_file(p);
                }
            }
        }
    }

    /// Read-only list of tracked paths from the user's own Git index (if any),
    /// filtered to safe relative non-sensitive paths outside hidden folders.
    /// Never invokes repo-local hooks, fsmonitor, or filters.
    fn tracked_user_repo_paths(&self, hidden: &[String]) -> Vec<String> {
        if !self.workspace.join(".git").exists() {
            return Vec::new();
        }
        let mut cmd = Command::new(&self.git);
        let hooks = format!("core.hooksPath={}", null_device());
        cmd.args(["--no-pager", "--no-optional-locks", "-C"])
            .arg(&self.workspace)
            .args([
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.quotepath=false",
                "-c",
                "gc.auto=0",
                "-c",
                "maintenance.auto=false",
                "-c",
                &hooks,
                "ls-files",
                "-z",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .envs([
                ("GIT_OPTIONAL_LOCKS", "0"),
                ("GIT_TERMINAL_PROMPT", "0"),
                ("GIT_CONFIG_GLOBAL", null_device()),
                ("GIT_CONFIG_SYSTEM", null_device()),
                ("GIT_CONFIG_NOSYSTEM", "1"),
            ]);
        octos_runtime_support::sanitize_git_command_env(&mut cmd);
        let Ok(mut child) = cmd.spawn() else {
            return Vec::new();
        };
        let stdout_pipe = child.stdout.take();
        let reader = std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(r) = stdout_pipe {
                let _ = r.take(TRACKED_LS_MAX_BYTES as u64).read_to_end(&mut buf);
            }
            buf
        });
        let deadline = Instant::now() + TRACKED_LS_TIMEOUT;
        let ok = loop {
            match child.try_wait() {
                Ok(Some(st)) => break st.success(),
                Ok(None) if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break false;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(15)),
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break false;
                }
            }
        };
        let bytes = reader.join().unwrap_or_default();
        if !ok {
            return Vec::new();
        }
        bytes
            .split(|b| *b == 0)
            .filter_map(|raw| std::str::from_utf8(raw).ok())
            .filter(|rel| {
                is_safe_rel(rel)
                    && !in_any(hidden, rel)
                    && !is_sensitive_rel(rel)
                    && self.workspace.join(rel).symlink_metadata().is_ok()
            })
            .map(str::to_owned)
            .collect()
    }

    /// Force-stage non-sensitive tracked-but-ignored files from the user's Git
    /// repo that `git add -A` skipped so `snapshot/restore` restores them faithfully.
    fn stage_tracked_ignored_files(
        &self,
        hidden: &[String],
        cancel: Option<&AtomicBool>,
    ) -> Result<()> {
        let tracked = self.tracked_user_repo_paths(hidden);
        if tracked.is_empty() {
            return Ok(());
        }
        let staged_raw = self.run_git_cancellable(&["ls-files", "-z"], None, cancel, false)?;
        let staged: HashSet<&str> = staged_raw.split('\0').filter(|s| !s.is_empty()).collect();
        let mut missing_nul = Vec::new();
        for rel in &tracked {
            if !staged.contains(rel.as_str()) {
                missing_nul.extend_from_slice(rel.as_bytes());
                missing_nul.push(0);
            }
        }
        if missing_nul.is_empty() {
            return Ok(());
        }
        self.run_git_cancellable(
            &["add", "-f", "--pathspec-from-file=-", "--pathspec-file-nul"],
            Some(&missing_nul),
            cancel,
            true,
        )
        .wrap_err("failed to stage tracked-but-ignored files for snapshot")?;
        Ok(())
    }

    /// Initialise the snapshot repo on first use and keep the snapshot
    /// storage itself out of snapshots when it lives inside the
    /// workspace.
    fn ensure_repo(&self) -> Result<()> {
        if !self.git_dir.join("HEAD").exists() {
            std::fs::create_dir_all(&self.git_dir).wrap_err_with(|| {
                format!("failed to create snapshot dir {}", self.git_dir.display())
            })?;
            self.run_git(&["init", "--quiet"])
                .wrap_err("failed to initialise snapshot repository")?;
        }
        self.write_excludes()?;
        self.restrict_permissions();
        Ok(())
    }

    /// Compose the snapshot repo's `info/exclude` (T-0793 N12 P1): the
    /// workspace's own `.git/info/exclude` rules (READ-only), then the
    /// self-exclude when the snapshots root lives inside the workspace,
    /// then the credential-shaped patterns LAST — gitignore's last match
    /// wins, so a user `!` negation can never re-include a credential
    /// (BH3GEI r4). The file is rewritten whole on every capture: no
    /// unbounded growth, and a write failure ABORTS the snapshot (alan0x
    /// r3) instead of capturing without the privacy rules.
    fn write_excludes(&self) -> Result<()> {
        const SENSITIVE: &[&str] = &[
            "**/.env",
            "**/.env.*",
            "**/credentials.env",
            "**/id_rsa",
            "**/id_rsa.*",
            "**/id_ed25519",
            "**/id_ed25519.*",
            "**/*.pem",
            "**/*.key",
        ];
        let mut lines: Vec<String> = Vec::new();
        if let Ok(user_rules) = std::fs::read_to_string(self.workspace.join(".git/info/exclude")) {
            lines.extend(
                user_rules
                    .lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty() && !line.starts_with('#'))
                    .map(str::to_owned),
            );
        }
        let root = self
            .snapshots_root
            .canonicalize()
            .unwrap_or_else(|_| self.snapshots_root.clone());
        if let Ok(rel) = root.strip_prefix(&self.workspace) {
            if rel.as_os_str().is_empty() {
                tracing::warn!(
                    workspace = %self.workspace.display(),
                    "snapshots root equals the workspace; snapshots of it are skipped"
                );
            } else {
                let pattern: String = rel
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");
                lines.push(format!("/{pattern}/"));
            }
        }
        lines.extend(SENSITIVE.iter().map(|p| p.to_string()));
        let exclude_dir = self.git_dir.join("info");
        std::fs::create_dir_all(&exclude_dir)
            .and_then(|_| {
                let mut content = lines.join("\n");
                content.push('\n');
                // BH3GEI r4: a user negation must not re-include a credential.
                std::fs::write(exclude_dir.join("exclude"), content)
            })
            .wrap_err("failed to write snapshot excludes; refusing to capture")
    }

    /// T-0793 (N12 P1): the snapshot store must not inherit the process
    /// umask (observed 0775 dirs / 0444 objects holding private content).
    /// Force 0700 dirs / 0600 files after every repo mutation.
    #[cfg(unix)]
    fn restrict_permissions(&self) {
        use std::os::unix::fs::PermissionsExt;
        let root_mode = 0o700;
        if let Ok(meta) = std::fs::symlink_metadata(&self.git_dir)
            && meta.permissions().mode() & 0o777 != root_mode
        {
            let _ =
                std::fs::set_permissions(&self.git_dir, std::fs::Permissions::from_mode(root_mode));
        }
        let mut stack = vec![self.git_dir.clone()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(meta) = std::fs::symlink_metadata(&path) else {
                    continue;
                };
                if meta.is_dir() {
                    stack.push(path.clone());
                }
                let mode = if meta.is_dir() { 0o700 } else { 0o600 };
                if meta.permissions().mode() & 0o777 != mode {
                    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode));
                }
            }
        }
    }

    #[cfg(not(unix))]
    fn restrict_permissions(&self) {}

    /// Newest snapshot ref's commit hash, if any snapshot exists.
    fn newest_snapshot_commit(&self) -> Result<Option<String>> {
        let out = self.run_git(&[
            "for-each-ref",
            "--count=1",
            "--sort=-refname",
            "--format=%(objectname)",
            SNAPSHOT_REF_PREFIX,
        ])?;
        let trimmed = out.trim();
        if trimmed.is_empty() {
            Ok(None)
        } else {
            Ok(Some(trimmed.to_string()))
        }
    }

    /// Delete refs beyond the newest `keep_last` and reclaim their
    /// objects (best effort). Snapshots pinned by an in-flight
    /// [`Self::restore`] are spared: deleting the restore target's ref
    /// (and reclaiming its commit) mid-restore would destroy the very
    /// state being restored.
    fn prune(&self) -> Result<usize> {
        let out = self.run_git(&[
            "for-each-ref",
            "--sort=-refname",
            "--format=%(refname)%00%(objectname)%00%(subject)",
            SNAPSHOT_REF_PREFIX,
        ])?;
        let refs: Vec<(&str, &str, &str)> = out
            .lines()
            .filter_map(|line| {
                let mut parts = line.splitn(3, '\0');
                Some((parts.next()?, parts.next()?, parts.next().unwrap_or("")))
            })
            .collect();
        if refs.len() <= self.keep_last {
            return Ok(0);
        }
        let pinned = self.pinned_commits()?;
        // Prefer pruning older non-`pre-turn ` snapshots (e.g. `pre-tool:` bursts)
        // before evicting `pre-turn ` undo points (T-0744 #4).
        let excess = refs.len() - self.keep_last;
        let mut candidates: Vec<(&str, &str)> = refs
            .iter()
            .rev()
            .filter(|(_, _, subj)| !subj.starts_with("pre-turn "))
            .map(|(r, c, _)| (*r, *c))
            .collect();
        candidates.extend(
            refs.iter()
                .rev()
                .filter(|(_, _, subj)| subj.starts_with("pre-turn "))
                .map(|(r, c, _)| (*r, *c)),
        );
        let mut deleted = 0usize;
        for (stale_ref, commit) in candidates {
            if deleted >= excess {
                break;
            }
            if pinned.contains(commit) {
                continue;
            }
            self.run_git(&["update-ref", "-d", stale_ref])?;
            deleted += 1;
        }
        // Reclaim the now-unreachable objects so storage is actually
        // bounded, not just hidden behind deleted refs. Best effort — a
        // failed reclaim leaves stale objects, never corruption. Objects
        // referenced by the snapshot index (staged current state) or a
        // restore pin are reachability roots for `git prune` and survive.
        // The expiry grace (see [`DEFAULT_PRUNE_EXPIRE`]) spares objects a
        // concurrent process has written but not yet ref'd.
        if let Err(err) = self.run_git(&["prune", &format!("--expire={}", self.prune_expire)]) {
            tracing::debug!(error = %err, "git prune failed; objects reclaimed on a later prune");
        }
        Ok(deleted)
    }

    /// Commits currently pinned by an in-flight restore (usually empty).
    fn pinned_commits(&self) -> Result<std::collections::HashSet<String>> {
        let out = self.run_git(&[
            "for-each-ref",
            "--format=%(objectname)",
            RESTORE_PIN_REF_PREFIX,
        ])?;
        Ok(out
            .lines()
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect())
    }

    /// Single printable line, capped at [`MAX_LABEL_BYTES`], never empty.
    fn sanitize_label(label: &str) -> String {
        let cleaned: String = label
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        let cleaned = cleaned.trim();
        if cleaned.is_empty() {
            return "snapshot".to_string();
        }
        octos_core::truncated_utf8(cleaned, MAX_LABEL_BYTES, "…")
    }
}

//! Sandboxing for shell command execution.
//!
//! Provides platform-specific isolation: bubblewrap or Landlock/seccomp on Linux,
//! sandbox-exec on macOS, AppContainer on Windows, or no sandbox (pass-through).

mod bwrap;
mod docker;
#[cfg(target_os = "linux")]
mod landlock;
mod macos;
#[cfg(windows)]
mod windows;

pub use bwrap::BwrapSandbox;
pub use docker::DockerSandbox;
#[cfg(target_os = "linux")]
pub use landlock::LinuxContainerSandbox;
pub use macos::MacosSandbox;
#[cfg(windows)]
pub use windows::AppContainerSandbox;

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tokio::process::Command;

/// Environment variables blocked inside sandboxes (code injection vectors).
///
/// Shared between sandbox backends and MCP server spawning. The canonical list
/// lives in [`octos_core::env_hygiene`] (the bottom crate) so octos-core's own
/// controller-side git ops sanitize against the SAME set; re-exported here so
/// every existing `octos_agent::sandbox::BLOCKED_ENV_VARS` reference is unchanged.
pub use octos_core::env_hygiene::BLOCKED_ENV_VARS;

/// Sandbox configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SandboxConfig {
    /// Whether sandboxing is enabled (default: true).
    #[serde(default = "default_enabled")]
    pub enabled: bool,

    /// Sandbox mode (auto-detect by default).
    #[serde(default)]
    pub mode: SandboxMode,

    /// Fail closed when `mode = "auto"` resolves to NO backend (default:
    /// `false`).
    ///
    /// `Auto` means "best available", so by default a host with no backend
    /// degrades to unconfined execution — loudly (warned once per process),
    /// never silently. Operators who would rather have every command REFUSE
    /// to run than ever run unconfined set this to `true` and get a typed
    /// [`SandboxUnavailable`] refusal instead. The explicit opt-outs
    /// (`enabled = false`, `mode = "none"`) still win over this knob.
    /// Explicit backend modes are unaffected: an explicit mode that cannot
    /// be honored on this host ALWAYS refuses, knob or no knob.
    #[serde(default)]
    pub fail_closed: bool,

    /// Allow network access inside the sandbox.
    #[serde(default)]
    pub allow_network: bool,

    /// Whether shell/exec commands may write to the workspace cwd
    /// (default: true).
    ///
    /// When `false`, the workspace is mounted/bound read-only for the
    /// shell sandbox: macOS omits the `file-write*` grant for the cwd,
    /// bwrap `--ro-bind`s it, and Docker mounts it `ro`. This is what a
    /// read-only permission profile sets so `--sandbox read-only` stops
    /// shell writes (`touch newfile`), not just the native file tools.
    /// The `default_enabled` (true) default preserves backward-compatible
    /// writable behaviour for configs that never set this field.
    #[serde(default = "default_enabled")]
    pub workspace_write: bool,

    /// Additionally grant the shell WRITE to a repository's `.git` common dir,
    /// beyond the cwd (default: `None`). `Some(<repo>/.git)` is set from a fleet
    /// worker's `FsGrant::Host` — the OPERATOR's explicit trust decision: a
    /// Host-granted worktree worker's `git commit` must reach `<repo>/.git`
    /// (objects/refs/worktree-admin), which lives OUTSIDE its checkout cwd. It is
    /// a TARGETED bind, NOT full-`/`: bwrap adds `--bind <repo>/.git <repo>/.git`
    /// (rw) on top of the usual system-ro / tmpfs / cwd binds — so NO host
    /// AF_UNIX socket (`SSH_AUTH_SOCK`, `/var/run/docker.sock`) is ever exposed —
    /// and macOS emits `(allow file-write* (subpath "<repo>/.git"))` alongside the
    /// cwd grant, plus the matching `file-read*` rule when its reads are
    /// restricted (git must also READ `<repo>/.git`; only that directory is
    /// opened, not the checkout beside it). Docker, Landlock, and AppContainer
    /// ignore it (the fleet worktree flow is gated to bwrap / macOS). The default
    /// (`None`) preserves today's cwd-only-writable behaviour for every config
    /// that never sets it.
    #[serde(default)]
    pub repo_git_write: Option<PathBuf>,

    /// Build-cache pool slot this session's shell may WRITE, beyond the cwd
    /// (default: `None`). Outer-loop #4 (docs/build-cache-pool.md §7.2):
    /// a peer's `CARGO_TARGET_DIR` lives in the pool
    /// (`<data_dir>/build-cache/<repo-key>/slot-N/target`), which is OUTSIDE
    /// the peer's clone cwd — without this grant `(deny default)` denies
    /// every cargo write. The grant is INDEPENDENT of `workspace_write`,
    /// `write_allow_globs`, and the toolchain grants on purpose: those
    /// express "what may change inside the workspace" and are suppressed by
    /// deny-wins fences, while the slot is harness-allocated infrastructure
    /// OUTSIDE the workspace (the same reasoning as the external tmp write
    /// rule). Only the peer's OWN slot is ever granted (I4: other slots and
    /// other repositories' pools stay default-denied).
    ///
    /// Backend cover: macOS emits `(allow file-read*|file-write* (subpath
    /// "<slot>"))`. bwrap/docker/landlock cannot add a writable bind for an
    /// arbitrary out-of-workspace dir in this cut — known degradation (a
    /// slot-pointing build fails there until a bind follow-up lands).
    #[serde(default)]
    pub build_cache_slot: Option<PathBuf>,

    /// Docker-specific settings (used when mode = "docker").
    #[serde(default)]
    pub docker: DockerConfig,

    /// Restrict file reads to these paths (plus the workspace cwd).
    /// Empty = allow all reads (default, backward compatible).
    /// Non-empty = only allow reads from cwd + these paths (kernel-enforced on macOS/Linux).
    #[serde(default)]
    pub read_allow_paths: Vec<String>,

    /// Do not append the broad compatibility read paths on macOS. Used by a
    /// private embedding host whose workspace can sit beneath a temp root.
    /// An empty strict allowlist still grants only the workspace and metadata.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub strict_read_paths: bool,

    /// #1976 — per-path WRITE fence for the shell: workspace-relative globs
    /// (`*` / `?` within one segment — the same v1 syntax as
    /// `WorkerGrant::write_paths`, whose grant this projects) naming the ONLY
    /// paths shell commands may write inside the workspace. `None` (default,
    /// every pre-#1976 config) = `workspace_write` alone governs writes.
    ///
    /// Backend coverage (deny-wins everywhere — no backend widens the fence):
    /// - **macOS (sandbox-exec)** expresses it exactly: one
    ///   `(allow file-write* (regex ...))` per glob replaces the broad cwd
    ///   subpath grant; TMPDIR moves outside the workspace like the
    ///   read-only profile. The OS cannot distinguish create-vs-overwrite,
    ///   so `create_only`'s no-overwrite half stays TOOL-layer enforced.
    /// - **bwrap / Landlock / AppContainer** cannot bind/grant a glob (or a
    ///   create-target that does not exist yet): the workspace degrades to
    ///   READ-ONLY for the shell (fail closed; granted paths stay writable
    ///   via the fenced file tools), warned at sandbox construction.
    /// - **Docker** mounts the workspace `:ro` under a fence (same honest
    ///   degradation).
    /// - **NoSandbox** enforces nothing — construction warns that the shell
    ///   fence is UNENFORCED (tool-layer enforcement still applies).
    #[serde(default)]
    pub write_allow_globs: Option<Vec<String>>,
    /// Host-created per-spawn deliverable directory. This is runtime wiring,
    /// not an operator-facing config field: only the spawn that owns the
    /// directory sets it, after seeding the directory, so read-only backends
    /// can grant exactly this root without widening the workspace.
    /// Only bwrap/macOS currently express the exception; other backends keep
    /// the root read-only (fail closed) rather than widening their mounts.
    #[serde(default, skip)]
    pub deliverable_root: Option<PathBuf>,

    /// Profile name for sandbox isolation (used as AppContainer profile ID on Windows).
    #[serde(default)]
    pub profile_name: Option<String>,

    /// Grant the shell WRITE to the handful of paths a language toolchain
    /// must touch to function at all (default: `true`).
    ///
    /// The motivating failure: with writes confined to the cwd, `cargo build`
    /// dies before compiling anything — rustup's cargo shim takes a write
    /// lock on `~/.rustup/settings.toml` ("could not read settings file:
    /// Operation not permitted"), and cargo itself must populate
    /// `~/.cargo/registry`. A coding agent that cannot compile writes broken
    /// code with no feedback loop, so the pragmatic default is on.
    ///
    /// The grant is PRECISE, not a blanket toolchain-home write:
    /// `~/.cargo/bin` (on PATH — a writable shim there is persistence) and
    /// `~/.rustup/toolchains` (writable compiler binaries) are deliberately
    /// NOT granted. Deny-wins: a read-only workspace
    /// (`workspace_write: false`) or a #1976 write fence suppresses these
    /// grants entirely — a profile that says "this shell writes nothing /
    /// only these globs" must not quietly regain toolchain caches.
    #[serde(default = "default_enabled")]
    pub allow_toolchains: bool,

    /// UPCR-2026-034 `read_parent`: a request context's READ-ONLY view of
    /// its app peer's folder, minus the other contexts' folders. Set by the
    /// kernel for such a context's session, never from configuration.
    ///
    /// - macOS: `(allow file-read* (subpath <root>))`, then
    ///   `(deny file-read* (subpath <excluded>))` for each excluded folder,
    ///   then the cwd read is granted again (the last matching SBPL rule
    ///   wins). No write rule is added: writes stay the cwd's.
    /// - bwrap: `--ro-bind <root> <root>`, then `--tmpfs <excluded>` for each
    ///   excluded folder, both before the cwd bind (which lands on top).
    /// - Landlock, Docker, AppContainer: cannot hide a folder inside a
    ///   granted one, so they add nothing (fail closed: the shell does not
    ///   see the peer's folder; the file tools still do).
    #[serde(skip)]
    pub read_only_view: Option<Box<SandboxReadOnlyView>>,

    /// UPCR-2026-R1EFC56A3: folders the shell never sees, even inside its
    /// cwd (every profile's chats folder, for a session that is not a chat).
    /// The list is live: a profile that starts later is hidden from
    /// sandboxes already built. Set by the kernel, never from configuration.
    ///
    /// - bwrap: an empty `--tmpfs` over each one inside a bound folder, after
    ///   the binds so it lands on top. The folders between a writable cwd and
    ///   a hidden one are bound over themselves first, so the shell cannot
    ///   rename one (a mount point) to move the hidden folder away.
    /// - macOS: `(deny file-read* file-write* (subpath <folder>))` for each,
    ///   last, so it wins over every grant, and `(deny file-write* (literal
    ///   <parent>))` for each folder between the cwd and it.
    /// - Docker: mounts only the workspace, extra binds and the build-cache
    ///   slot, so a hidden folder outside every mount is absent from the
    ///   container; one inside a mount is covered by an empty `--tmpfs`
    ///   (bwrap parity, T-0681).
    /// - Landlock and AppContainer cannot hide a folder inside one they
    ///   grant: a command whose cwd or a configured read path holds one
    ///   refuses to run.
    /// - No sandbox grants every path for the command's whole run: every
    ///   command refuses while any folder is hidden, empty or not.
    #[serde(skip)]
    pub hidden_folders: Option<octos_core::HiddenFolders>,
}

/// See [`SandboxConfig::read_only_view`]. `root` and `excluded` are
/// absolute; each excluded folder is strictly inside `root`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxReadOnlyView {
    pub root: PathBuf,
    pub excluded: Vec<PathBuf>,
}

/// Default system paths that must be readable for shell commands to work.
/// Public so a profile runtime can grant them EXPLICITLY when its derived
/// shared grants come up empty — the difference between a restricted policy
/// and the legacy global `(allow file-read*)` fallback (T-0698).
pub const DEFAULT_READ_ALLOW_PATHS: &[&str] = &[
    "/usr",
    "/bin",
    "/sbin",
    "/lib",
    "/lib64",
    "/opt/homebrew", // macOS Homebrew
    "/Library",      // macOS system libraries
    "/System",       // macOS system
    "/Applications", // macOS apps (for tool binaries)
    "/private/tmp",
    "/private/var/folders",
    "/private/var/select", // macOS shell init (e.g. /private/var/select/sh)
    "/tmp",
    "/var/tmp",
    "/etc", // system config (needed for DNS resolution, etc.)
    // macOS `/etc` is a symlink to `/private/etc`, and SBPL subpath rules match
    // the CANONICAL path — so the `/etc` entry above never covers a real read of
    // `/private/etc/...`. Without this, TLS clients that resolve via the symlink
    // (system `curl`/LibreSSL reading `/etc/ssl/openssl.cnf` + `cert.pem`) fail at
    // init with a confusing "Operation not permitted" — very visible now that
    // network is allowed by default. Mirrors the `/tmp` + `/private/tmp` pairing.
    "/private/etc",
    "/dev/null",
    "/dev/urandom",
    "/dev/random",
];

/// The write grants a detected toolchain needs — split by SBPL rule kind:
/// `literals` are single files, `subpaths` are directory trees.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct ToolchainWriteGrants {
    pub(crate) literals: Vec<String>,
    pub(crate) subpaths: Vec<String>,
}

/// The PRECISE write set a Rust build needs inside the sandbox.
///
/// Reads of `~/.cargo` and `~/.rustup` are globally allowed, so cached
/// dependencies, the registry index, and the installed toolchain are all
/// usable WITHOUT any write grant. The only default write is:
/// - `<cargo>/.package-cache` — cargo's advisory build lock, opened
///   write-intent on every invocation (an EPERM here fails the build).
///
/// When `allow_network` is set (the operator's explicit trust decision,
/// which is also what makes fresh fetches possible), the DOWNLOAD-write
/// set is added: `<cargo>/registry/{index,cache,src}` and `<cargo>/git`.
/// These hold code cargo executes, so they are writable ONLY under
/// network-on; the default keeps them read-only to prevent cross-workspace
/// poisoning.
///
/// Nothing under `~/.rustup` is ever granted (a plain build only reads it),
/// and `<cargo>/bin` / `<rustup>/toolchains` are never writable
/// (persistence vectors). The sandbox supports BUILDING with cached
/// dependencies by default; fresh downloads need `allow_network` (see
/// also the proxy-isolated-fetch follow-up).
pub(crate) fn toolchain_write_grants(allow_network: bool) -> ToolchainWriteGrants {
    let mut grants = ToolchainWriteGrants::default();
    let home = std::env::var("HOME").ok();
    let resolve = |env_name: &str, conventional: &str| -> Option<PathBuf> {
        let path = std::env::var(env_name)
            .ok()
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|h| Path::new(h).join(conventional)))?;
        if !path.is_dir() {
            return None;
        }
        // #2136 review: seatbelt matches the SYMLINK-RESOLVED path (macos.rs
        // canonicalizes cwd/git for the same reason). A symlinked HOME or
        // CARGO_HOME (e.g. /tmp -> /private/tmp) would otherwise emit a rule
        // that never matches and the write stays denied — fail-closed and
        // silent. Canonicalize the (existing) home dir; leaf names append
        // cleanly onto the resolved path.
        Some(std::fs::canonicalize(&path).unwrap_or(path))
    };
    // Cargo, default (network OFF): ONLY the advisory build lock. Reads of
    // the whole cargo home are globally allowed, so a cached/offline build
    // reads its deps and index without any write — the reviewer confirmed
    // a live cached build with the index entirely READ-ONLY. registry
    // index/cache/src and git stay read-only so nothing can corrupt
    // dependency resolution or overwrite a crate across workspaces
    // (#2136 review round 3, P1).
    if let Some(cargo) = resolve("CARGO_HOME", ".cargo") {
        push_cargo_grants(&mut grants, &cargo, allow_network);
    }

    // NO rustup grants (#2136 review round 3, P1): a plain build via the
    // rustup proxy only READS ~/.rustup (default-toolchain lookup), which
    // is globally allowed; it does not write settings.toml or the toolchain
    // dirs. Granting settings.toml write let a sandboxed command
    // persistently change the user's default toolchain/overrides — removed.
    // (rustup's original "could not READ settings" symptom was an
    // octoscode read-restriction, not an octos one.)
    grants
}

/// Pure grant-builder for a KNOWN cargo home (no filesystem probe) — the
/// testable core of [`toolchain_write_grants`]. Default: just the advisory
/// build lock. With `allow_network`, the download-write set
/// (registry/{index,cache,src} + git) is added. Never the persistence
/// vectors (bin, toolchains).
fn push_cargo_grants(grants: &mut ToolchainWriteGrants, cargo: &Path, allow_network: bool) {
    grants
        .literals
        .push(cargo.join(".package-cache").to_string_lossy().into_owned());
    if allow_network {
        for dir in ["registry/index", "registry/cache", "registry/src", "git"] {
            grants
                .subpaths
                .push(cargo.join(dir).to_string_lossy().into_owned());
        }
    }
}

/// The grants a config asks for: the detected set when `allow_toolchains`
/// is on, nothing otherwise.
fn configured_toolchain_grants(config: &SandboxConfig) -> ToolchainWriteGrants {
    if config.allow_toolchains {
        toolchain_write_grants(config.allow_network)
    } else {
        ToolchainWriteGrants::default()
    }
}

/// The kernel phrasings a sandbox denial surfaces as, per backend: macOS
/// seatbelt returns EPERM ("Operation not permitted"), Landlock returns
/// EACCES ("Permission denied"), bwrap ro-binds and Docker `:ro` mounts
/// return EROFS ("Read-only file system").
const DENIAL_PHRASES: &[&str] = &[
    "Operation not permitted",
    "Permission denied",
    "Read-only file system",
];

/// Explain a sandbox denial the kernel reports as a bare errno string.
///
/// Inside the sandbox, a denied access surfaces as the failing program's
/// own confused error ("could not read settings file: Operation not
/// permitted"), which reads as a bug in the command — the one party that
/// knows the sandbox denied it is the harness, so the harness must say so.
/// Observed cost of not saying so: a coding session whose every `cargo`
/// invocation died on the rustup settings lock, with the model (and user)
/// left debugging cargo instead of the sandbox.
///
/// Returns a hint ONLY when the command FAILED under a real sandbox and
/// `scan_text` carries one of the kernel's denial phrases — a successful
/// command that merely logged the phrase is not a denial. Callers scan the
/// PRE-truncation text (the denial line may be exactly what truncation
/// cuts) and append the hint AFTER truncating, so the hint itself survives.
///
/// The toolchain-cache pointer is macOS-only on purpose: `allow_toolchains`
/// grants are implemented in the seatbelt backend today, and advertising
/// the lever on a backend that ignores it would misstate what is writable.
pub(crate) fn sandbox_denial_hint(
    sandboxed: bool,
    success: bool,
    scan_text: &str,
) -> Option<&'static str> {
    if success || !sandboxed {
        return None;
    }
    if !DENIAL_PHRASES
        .iter()
        .any(|phrase| scan_text.contains(phrase))
    {
        return None;
    }
    if cfg!(target_os = "macos") {
        Some(
            "\n[sandbox] This denial usually means the OS sandbox blocked a file access \
             outside the workspace — not a bug in the command. With \
             `sandbox.allow_toolchains` on (the default), builds with CACHED \
             dependencies work; fetching NEW crates is denied unless \
             `sandbox.allow_network` is also enabled. Other paths need an \
             explicit allowance in the sandbox config.",
        )
    } else {
        Some(
            "\n[sandbox] This denial usually means the OS sandbox blocked a file access \
             outside the workspace — not a bug in the command. Grant the path in the \
             sandbox config, or run under a less restrictive sandbox mode.",
        )
    }
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            mode: SandboxMode::Auto,
            fail_closed: false,
            allow_network: false,
            workspace_write: true,
            repo_git_write: None,
            build_cache_slot: None,
            docker: DockerConfig::default(),
            read_allow_paths: Vec::new(),
            strict_read_paths: false,
            write_allow_globs: None,
            deliverable_root: None,
            profile_name: None,
            allow_toolchains: true,
            read_only_view: None,
            hidden_folders: None,
        }
    }
}

/// Docker sandbox configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DockerConfig {
    /// Docker image to use (default: "ubuntu:24.04").
    #[serde(default = "default_docker_image")]
    pub image: String,

    /// CPU limit (e.g. "1.0").
    #[serde(default)]
    pub cpu_limit: Option<String>,

    /// Memory limit (e.g. "512m").
    #[serde(default)]
    pub memory_limit: Option<String>,

    /// Maximum number of processes.
    #[serde(default)]
    pub pids_limit: Option<u32>,

    /// Workspace mount mode.
    #[serde(default)]
    pub mount_mode: MountMode,

    /// Additional bind mounts (host:container or host:container:ro).
    #[serde(default)]
    pub extra_binds: Vec<String>,
}

impl Default for DockerConfig {
    fn default() -> Self {
        Self {
            image: default_docker_image(),
            cpu_limit: None,
            memory_limit: None,
            pids_limit: None,
            mount_mode: MountMode::ReadWrite,
            extra_binds: Vec::new(),
        }
    }
}

fn default_enabled() -> bool {
    true
}

fn default_docker_image() -> String {
    "ubuntu:24.04".to_string()
}

/// Workspace mount mode for Docker sandbox.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MountMode {
    /// No workspace mount.
    None,
    /// Read-only mount.
    #[serde(rename = "ro")]
    ReadOnly,
    /// Read-write mount (default).
    #[default]
    #[serde(rename = "rw")]
    ReadWrite,
}

/// Which sandbox backend to use.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SandboxMode {
    /// Auto-detect: bwrap on Linux, sandbox-exec on macOS, AppContainer on Windows.
    #[default]
    Auto,
    /// Linux bubblewrap.
    Bwrap,
    /// Linux container sandbox using Landlock filesystem rules plus seccomp.
    Landlock,
    /// macOS sandbox-exec.
    Macos,
    /// Docker container isolation.
    Docker,
    /// Windows AppContainer isolation.
    #[serde(rename = "appcontainer")]
    AppContainer,
    /// No sandboxing (pass-through).
    None,
}

/// Trait for wrapping shell commands in a sandbox.
pub trait Sandbox: Send + Sync {
    /// Wrap a shell command string into a sandboxed `Command`.
    fn wrap_command(&self, shell_command: &str, cwd: &Path) -> Command;

    /// Wrap a shell call with its current harness-held build-cache slot.
    /// Backends without a contextual slot grant keep their existing behavior.
    /// A supporting backend treats this option as authoritative, including
    /// None, without changing the shared sandbox or legacy wrap_command config.
    fn wrap_command_with_build_cache_slot(
        &self,
        shell_command: &str,
        cwd: &Path,
        _slot: Option<&Path>,
    ) -> Command {
        self.wrap_command(shell_command, cwd)
    }

    /// Whether this sandbox provides no confinement (runs commands directly).
    /// Lets callers that require confinement (e.g. the `mcp-serve` server path)
    /// fail closed when `SandboxMode::Auto` resolves to no backend. Real
    /// backends inherit the default `false`.
    fn is_noop(&self) -> bool {
        false
    }

    /// Whether an unmanaged process has exactly this sandbox's authority.
    /// Wrappers may impose live restrictions even when their inner sandbox
    /// reports `is_noop()`, so only the bare no-sandbox implementation opts in.
    fn permits_unconfined_dispatch(&self) -> bool {
        false
    }

    /// Stable backend identifier for read-only execution-environment reports.
    /// Production backends override this; custom/third-party implementations
    /// remain source-compatible and report `unknown` until they identify themselves.
    fn backend_name(&self) -> &'static str {
        "unknown"
    }

    /// The actual image used for Docker commands, never a profile permission label.
    fn docker_image(&self) -> Option<&str> {
        None
    }

    /// Typed refusal carried by a fail-closed resolution ([`RefusingSandbox`]):
    /// `Some` means EVERY command must refuse to run — the operator requested
    /// confinement that cannot be honored on this host. Exec-shaped tools
    /// short-circuit on this and return the remediation text instead of
    /// spawning; fail-closed gates (mcp-serve sessions, the fleet pool and
    /// worker) treat it like a missing backend. Real backends and
    /// [`NoSandbox`] inherit `None`.
    fn refusal(&self) -> Option<&SandboxUnavailable> {
        None
    }

    /// Whether this backend is the Docker container sandbox.
    ///
    /// #1607 (codex-review follow-up): Docker bind-mounts the workspace at a
    /// fixed in-container path (`/workspace`), but `Command` validators
    /// interpolate absolute *host* paths (e.g. `${output.patch_path}` ->
    /// `/host/ws/.../foo.patch`) which don't exist inside the container, so a
    /// previously-passing required validator would start failing. Before
    /// #1607, command validators ran on the host and worked. `ValidatorRunner`
    /// uses this to keep Docker-mode command validators on the pre-#1607 direct
    /// (host) path rather than silently breaking them. Full in-container path
    /// translation is a known follow-up. Non-Docker backends inherit `false`.
    fn is_docker(&self) -> bool {
        false
    }

    /// Whether this backend can grant WRITE to a repo's `.git` common dir
    /// ([`SandboxConfig::repo_git_write`]) TOGETHER WITH the reads git also needs
    /// — the capability the fleet worktree flow probes at serve boot. bwrap can
    /// (a targeted `--bind <repo>/.git <repo>/.git` plus its read binds); macOS
    /// can (a write rule for `<repo>/.git`, and under a restricted-read profile
    /// the matching read rule); Docker, Landlock, AppContainer, and [`NoSandbox`]
    /// cannot, so the pool falls back to a scratch workspace (no worktree, no
    /// lost deliverable). The pool gate ANDs this with `FsGrant::Host` and a git
    /// controller root. This is the surviving kernel of the parked
    /// `honors_write_allow_paths`.
    fn supports_repo_git_write(&self) -> bool {
        false
    }

    /// Whether [`Self::wrap_command`] runs the shell string under a POSIX `sh`
    /// — the capability the fleet worktree flow needs ON TOP of
    /// [`Self::supports_repo_git_write`]: its worker-side commands
    /// (`worktree_populate_command` / `deliverable_commit_command`, octos-core
    /// `git_worktree`) are POSIX `sh` strings, and a full-FS backend that wraps
    /// them with a non-POSIX shell would degrade every worktree attempt into
    /// empty-branch rejections (the commit string fails to parse; the
    /// branch-advance check downgrades the attempt). bwrap, Landlock, Docker
    /// (in-container `sh -c`), and macOS wrap POSIX `sh`; [`NoSandbox`] is
    /// platform-dependent (`sh -c` off Windows, `cmd /C` on it); AppContainer
    /// cannot, so it inherits `false`.
    fn runs_posix_sh(&self) -> bool {
        false
    }
}

/// No-op sandbox: executes commands directly.
pub struct NoSandbox;

impl Sandbox for NoSandbox {
    fn backend_name(&self) -> &'static str {
        "none"
    }

    fn permits_unconfined_dispatch(&self) -> bool {
        true
    }

    fn is_noop(&self) -> bool {
        true
    }

    fn runs_posix_sh(&self) -> bool {
        // `sh -c` off Windows, `cmd /C` on it (see `wrap_command`).
        !cfg!(windows)
    }

    fn wrap_command(&self, shell_command: &str, cwd: &Path) -> Command {
        #[cfg(windows)]
        {
            let mut cmd = Command::new("cmd");
            cmd.arg("/C").arg(shell_command).current_dir(cwd);
            cmd
        }
        #[cfg(not(windows))]
        {
            let mut cmd = Command::new("sh");
            cmd.arg("-c").arg(shell_command).current_dir(cwd);
            cmd
        }
    }
}

// ---------------------------------------------------------------------------
// Sandbox resolution — the OS-agnostic decision layer.
//
// `create_sandbox` used to interleave `cfg!`-gated probing with construction,
// which made the resolution matrix untestable off-host and let two explicit
// modes silently degrade to no confinement. The decision is now a pure
// function over (config, host OS, backend availability): every platform's
// matrix is exercised from any host, and construction is a thin projection.
// ---------------------------------------------------------------------------

/// The operating system a resolution runs on — data, not `cfg!`, so the FULL
/// platform matrix is testable from any host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostOs {
    /// Linux (bwrap and the Landlock/seccomp helper are candidates).
    Linux,
    /// macOS (sandbox-exec is a candidate).
    Macos,
    /// Windows (the AppContainer helper is a candidate).
    Windows,
    /// Any other OS: Docker is the only candidate backend.
    Other,
}

impl HostOs {
    /// The OS this binary was built for.
    pub fn current() -> Self {
        if cfg!(target_os = "linux") {
            HostOs::Linux
        } else if cfg!(target_os = "macos") {
            HostOs::Macos
        } else if cfg!(windows) {
            HostOs::Windows
        } else {
            HostOs::Other
        }
    }

    /// Human-readable name for refusal messages.
    fn label(self) -> &'static str {
        match self {
            HostOs::Linux => "Linux",
            HostOs::Macos => "macOS",
            HostOs::Windows => "Windows",
            HostOs::Other => "this OS",
        }
    }
}

/// Host backend availability, probed LAZILY: [`decide_sandbox`] calls each
/// method only when the mode/OS combination actually considers that backend,
/// preserving the probe order (and probe count) `SandboxMode::Auto` always
/// had. Tests substitute a fixed table to exercise every platform's matrix.
pub trait HostBackendProbe {
    /// macOS `sandbox-exec` is on PATH.
    fn sandbox_exec(&self) -> bool;
    /// Linux bubblewrap WORKS (the probe actually runs `bwrap`, not a PATH scan).
    fn bwrap(&self) -> bool;
    /// The `octos-sandbox` Landlock/seccomp helper answers `--probe-linux`.
    fn linux_container_helper(&self) -> bool;
    /// The `octos-sandbox.exe` AppContainer helper is present.
    fn windows_container_helper(&self) -> bool;
    /// `docker` is on PATH.
    fn docker(&self) -> bool;
    /// The Docker daemon answers `docker info` and runs LINUX containers
    /// (OSType == "linux"). A Docker Desktop daemon in Windows containers
    /// mode — or an unreachable daemon — answers false. The probe never
    /// pulls an image, switches the daemon, or touches host configuration.
    fn docker_linux_containers(&self) -> bool;
}

/// The production probe: real host checks; `false` for backends whose probe
/// helpers the build target does not even compile.
struct RealHostProbe;

/// `docker info` answers quickly on a healthy daemon; a stalled daemon or a
/// remote context must not block serve startup or session creation, so the
/// probe is bounded (seconds).
const DOCKER_INFO_PROBE_TIMEOUT_SECS: u64 = 3;

/// Probe the daemon's container OS through `docker info --format {{.OSType}}`,
/// bounded by `timeout`: the child is polled, killed and reaped on expiry, and
/// every failure shape (spawn error, nonzero exit, timeout, wrong OSType)
/// answers `false` — the resolution then fails closed for an explicit Docker
/// mode or degrades for Auto. Factored so tests can drive a stand-in CLI.
fn probe_docker_linux_containers(docker: &str, timeout: std::time::Duration) -> bool {
    // The answer goes to a temp file, not a pipe: a pipe held open by a
    // grandchild of the (already exited) CLI would block the post-exit read
    // with no bound of its own. A NamedTempFile is collision-proof and
    // private, and never truncates a pre-existing target.
    let Ok(out) = tempfile::Builder::new()
        .prefix("octos-docker-info-")
        .tempfile()
    else {
        return false;
    };
    let out_file = out.reopen();
    let mut child = match std::process::Command::new(docker)
        .args(["info", "--format", "{{.OSType}}"])
        .stdout(match out_file {
            Ok(file) => std::process::Stdio::from(file),
            Err(_) => return false,
        })
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return false,
    };
    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            // Timeout or wait error: kill and reap so no zombie or runaway
            // probe survives, and answer unavailable.
            Ok(None) | Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let Some(status) = status else {
        return false;
    };
    if !status.success() {
        return false;
    }
    // NamedTempFile removes itself on drop.
    out.reopen()
        .ok()
        .and_then(|mut f| {
            let mut text = String::new();
            use std::io::Read;
            f.read_to_string(&mut text).ok().map(|_| text)
        })
        .is_some_and(|text| text == "linux\n")
}

impl HostBackendProbe for RealHostProbe {
    fn sandbox_exec(&self) -> bool {
        which_exists("sandbox-exec")
    }

    fn bwrap(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            bwrap_works()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    fn linux_container_helper(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            linux_container_sandbox_available()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    fn windows_container_helper(&self) -> bool {
        #[cfg(windows)]
        {
            has_sandbox_helper()
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    fn docker(&self) -> bool {
        which_exists("docker")
    }

    fn docker_linux_containers(&self) -> bool {
        // Read-only daemon probe: no pull, no daemon switch, no host change.
        // Any failure (daemon down, pipe missing) answers false — fail closed.
        probe_docker_linux_containers(
            "docker",
            std::time::Duration::from_secs(DOCKER_INFO_PROBE_TIMEOUT_SECS),
        )
    }
}

/// Which concrete backend a resolution selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxBackendChoice {
    /// macOS Seatbelt via `sandbox-exec`.
    Macos,
    /// Linux bubblewrap.
    Bwrap,
    /// Linux Landlock/seccomp via the `octos-sandbox` helper.
    Landlock,
    /// Windows AppContainer via the `octos-sandbox.exe` helper.
    AppContainer,
    /// Docker container isolation (any OS).
    Docker,
}

impl SandboxBackendChoice {
    /// Stable human-readable label (`octos doctor`'s sandbox row).
    fn label(self) -> &'static str {
        match self {
            SandboxBackendChoice::Macos => "macOS Seatbelt (sandbox-exec)",
            SandboxBackendChoice::Bwrap => "bubblewrap (bwrap)",
            SandboxBackendChoice::Landlock => "Linux container helper (Landlock/seccomp)",
            SandboxBackendChoice::AppContainer => "Windows AppContainer",
            SandboxBackendChoice::Docker => "Docker",
        }
    }
}

/// Why a resolution yielded NO confinement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnconfinedReason {
    /// `sandbox.enabled = false` — the operator's explicit opt-out
    /// (`--danger-full-access` sets this). Beats `fail_closed`.
    Disabled,
    /// `sandbox.mode = "none"` — the equally explicit opt-out. Beats
    /// `fail_closed`.
    ExplicitNone,
    /// `SandboxMode::Auto` ("best available" by contract) found no backend
    /// and `sandbox.fail_closed` is unset: the one LEGAL degradation —
    /// warned once per process, never silent.
    AutoNoBackend,
}

/// Typed refusal: the configured sandbox cannot be honored on this host, and
/// the resolution refuses to run commands unconfined instead of degrading.
///
/// Two audiences, deliberately split (#2196 review MUST-FIX):
/// - `Display` is the MODEL-FACING text — it flows verbatim into refused
///   tool results, wrap-time stderr, mcp-serve session errors, and fleet
///   termination reasons. It names the mismatch and points at the operator,
///   and it deliberately does NOT name the config keys that remove
///   confinement (`enabled=false` / `mode="none"` / danger-full-access):
///   advice that teaches a confined model the exact keys that disable its
///   sandbox is itself an escape vector, because config files stay editable
///   through the (unaffected) file tools even while the shell refuses.
/// - [`Self::remediation`] is the OPERATOR-FACING text (concrete per-OS
///   installs plus the explicit opt-outs). It is surfaced only via the
///   creation-time `tracing::error!` and doctor-adjacent surfaces — never
///   through `Display`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxUnavailable {
    /// The requested mode, in config spelling (e.g. `"bwrap"`, `"auto"`).
    pub requested: String,
    /// Why it cannot be honored on this host.
    pub reason: String,
    /// OPERATOR-facing remediation for this OS (installs + explicit
    /// opt-outs). Excluded from `Display` on purpose — see the struct docs.
    pub remediation: String,
}

impl std::fmt::Display for SandboxUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "sandbox unavailable (mode \"{}\"): {}. Refusing to run commands unconfined. \
             This cannot be fixed from inside the session: an operator must repair the \
             sandbox configuration or install a sandbox backend on this host (`octos \
             doctor` shows host-specific remediation). Shell/exec commands will keep \
             refusing until then.",
            self.requested, self.reason
        )
    }
}

impl std::error::Error for SandboxUnavailable {}

impl SandboxUnavailable {
    /// One-line rendering for [`refusing_command`].
    fn stderr_line(&self) -> String {
        format!(
            "sandbox unavailable, mode {}: {} Refusing to run the command unconfined. \
             Fix the sandbox config or run octos doctor.",
            self.requested, self.reason
        )
    }
}

/// The outcome of resolving a [`SandboxConfig`] against a host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SandboxDecision {
    /// Confine with this backend.
    Confine(SandboxBackendChoice),
    /// Run without confinement, for this reason (always logged, never silent).
    Unconfined(UnconfinedReason),
    /// Fail closed: every command must refuse to run.
    Refuse(SandboxUnavailable),
}

/// The per-OS remediation block every refusal carries.
fn remediation_for(os: HostOs) -> String {
    let install = match os {
        HostOs::Linux => {
            "Install bubblewrap (e.g. `apt install bubblewrap`) or the octos-sandbox \
             Landlock helper, or install Docker."
        }
        HostOs::Macos => "sandbox-exec ships with macOS — restore it on PATH, or install Docker.",
        HostOs::Windows => {
            "Install the octos-sandbox.exe AppContainer helper next to the octos binary, \
             or install Docker Desktop (a native no-helper Windows runner is tracked in \
             octos-org/octos issue 2195)."
        }
        HostOs::Other => "Install Docker (the only supported backend on this OS).",
    };
    format!(
        "{install} To accept running UNCONFINED instead, set sandbox.enabled=false or \
         sandbox.mode=\"none\" (the explicit opt-outs)."
    )
}

/// Refusal for an explicit mode that requires a different OS.
fn refuse_wrong_os(requested: &str, needs: &str, os: HostOs) -> SandboxDecision {
    SandboxDecision::Refuse(SandboxUnavailable {
        requested: requested.to_string(),
        reason: format!(
            "sandbox.mode=\"{requested}\" requires {needs}; this host is {}",
            os.label()
        ),
        remediation: remediation_for(os),
    })
}

/// Refusal for an explicit mode whose backend is missing/broken on this host.
fn refuse_missing(requested: &str, missing: &str, os: HostOs) -> SandboxDecision {
    refuse_with(
        requested,
        &format!("sandbox.mode=\"{requested}\" is set but {missing}"),
        &remediation_for(os),
    )
}

/// A typed explicit-mode refusal with a caller-chosen remediation.
fn refuse_with(requested: &str, reason: &str, remediation: &str) -> SandboxDecision {
    SandboxDecision::Refuse(SandboxUnavailable {
        requested: requested.to_string(),
        reason: reason.to_string(),
        remediation: remediation.to_string(),
    })
}

/// Resolve a [`SandboxConfig`] against a host: which backend to use, whether
/// to run unconfined, or whether to refuse. Pure — all host facts arrive as
/// arguments — so every OS's matrix is tested from any development host.
///
/// The contract:
/// - `enabled = false` and `mode = "none"` are explicit opt-outs: unconfined,
///   and they beat `fail_closed`.
/// - An EXPLICIT backend mode that cannot be honored on this host (wrong OS,
///   or the backend is missing/broken) REFUSES — it never silently degrades
///   to no confinement, and never constructs a backend whose every spawn
///   would fail with a bare ENOENT.
/// - `Auto` picks the best available backend (native first, then Docker).
///   With none available it degrades to unconfined — warned, never silent —
///   unless `fail_closed` is set, which turns the degradation into a refusal.
pub fn decide_sandbox(
    config: &SandboxConfig,
    os: HostOs,
    probe: &dyn HostBackendProbe,
) -> SandboxDecision {
    if !config.enabled {
        return SandboxDecision::Unconfined(UnconfinedReason::Disabled);
    }
    match &config.mode {
        SandboxMode::None => SandboxDecision::Unconfined(UnconfinedReason::ExplicitNone),
        SandboxMode::Bwrap => {
            if os != HostOs::Linux {
                refuse_wrong_os("bwrap", "Linux", os)
            } else if !probe.bwrap() {
                refuse_missing(
                    "bwrap",
                    "the bubblewrap availability probe failed on this host (bwrap is \
                     missing or cannot create namespaces here)",
                    os,
                )
            } else {
                SandboxDecision::Confine(SandboxBackendChoice::Bwrap)
            }
        }
        SandboxMode::Landlock => {
            if os != HostOs::Linux {
                refuse_wrong_os("landlock", "Linux", os)
            } else if !probe.linux_container_helper() {
                refuse_missing(
                    "landlock",
                    "the octos-sandbox Landlock/seccomp helper is not available",
                    os,
                )
            } else {
                SandboxDecision::Confine(SandboxBackendChoice::Landlock)
            }
        }
        SandboxMode::Macos => {
            if os != HostOs::Macos {
                refuse_wrong_os("macos", "macOS (sandbox-exec)", os)
            } else if !probe.sandbox_exec() {
                refuse_missing("macos", "sandbox-exec was not found on PATH", os)
            } else {
                SandboxDecision::Confine(SandboxBackendChoice::Macos)
            }
        }
        SandboxMode::Docker => {
            if !probe.docker() {
                refuse_missing("docker", "docker was not found on PATH", os)
            } else if !probe.docker_linux_containers() {
                // Windows-containers-mode daemons (or an unreachable daemon)
                // cannot run the Linux images the Docker backend assumes —
                // refuse with a typed, machine-detectable reason instead of
                // failing later at `docker run` with a manifest error.
                refuse_with(
                    "docker",
                    "sandbox.mode=\"docker\" is set but the Docker daemon does not run \
                     Linux containers (daemon unreachable or in Windows containers mode)",
                    "switch Docker Desktop to Linux containers (tray icon → \
                     'Switch to Linux containers'), or choose another sandbox.mode",
                )
            } else {
                SandboxDecision::Confine(SandboxBackendChoice::Docker)
            }
        }
        SandboxMode::AppContainer => {
            if os != HostOs::Windows {
                refuse_wrong_os("appcontainer", "Windows", os)
            } else if !probe.windows_container_helper() {
                refuse_missing(
                    "appcontainer",
                    "the octos-sandbox.exe AppContainer helper was not found next to \
                     the octos binary or on PATH",
                    os,
                )
            } else {
                SandboxDecision::Confine(SandboxBackendChoice::AppContainer)
            }
        }
        SandboxMode::Auto => {
            let native = match os {
                HostOs::Macos if probe.sandbox_exec() => Some(SandboxBackendChoice::Macos),
                HostOs::Linux if probe.bwrap() => Some(SandboxBackendChoice::Bwrap),
                HostOs::Linux if probe.linux_container_helper() => {
                    Some(SandboxBackendChoice::Landlock)
                }
                HostOs::Windows if probe.windows_container_helper() => {
                    Some(SandboxBackendChoice::AppContainer)
                }
                _ => None,
            };
            match native.or_else(|| {
                (probe.docker() && probe.docker_linux_containers())
                    .then_some(SandboxBackendChoice::Docker)
            }) {
                Some(choice) => SandboxDecision::Confine(choice),
                None if config.fail_closed => SandboxDecision::Refuse(SandboxUnavailable {
                    requested: "auto".to_string(),
                    reason: "sandbox.fail_closed=true and mode \"auto\" found no sandbox \
                             backend on this host"
                        .to_string(),
                    remediation: remediation_for(os),
                }),
                None => SandboxDecision::Unconfined(UnconfinedReason::AutoNoBackend),
            }
        }
    }
}

/// Fail-closed sandbox: [`Sandbox::wrap_command`] NEVER runs the requested
/// command — it substitutes one that prints the refusal to stderr and exits 1
/// (mirroring the Landlock backend's helper-missing refusal). Exec-shaped
/// tools short-circuit even earlier via [`Sandbox::refusal`] and return the
/// model-facing refusal text (`Display` — operator remediation stays in the
/// logs) without spawning anything.
pub struct RefusingSandbox {
    /// Why the configured sandbox cannot be honored on this host.
    pub error: SandboxUnavailable,
}

impl Sandbox for RefusingSandbox {
    fn backend_name(&self) -> &'static str {
        "unavailable"
    }

    fn refusal(&self) -> Option<&SandboxUnavailable> {
        Some(&self.error)
    }

    fn wrap_command(&self, _shell_command: &str, cwd: &Path) -> Command {
        refusing_command(&self.error.stderr_line(), cwd)
    }
}

/// A command that runs nothing but prints `line` to stderr and exits 1. Only
/// shell-inert characters of `line` survive, so no quoting bug can ever turn
/// the refusal back into command execution.
fn refusing_command(line: &str, cwd: &Path) -> Command {
    let line: String = line
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || " ./:_=,-".contains(c) {
                c
            } else {
                ' '
            }
        })
        .collect();
    #[cfg(windows)]
    {
        // Space-free tokens are passed UNQUOTED by std's command-line
        // builder, so cmd.exe sees the redirect/&/exit metacharacters
        // unquoted and honors them. The original command is never passed
        // at all, so no quoting subtlety can resurrect it.
        let mut cmd = Command::new("cmd");
        cmd.arg("/C").arg("echo");
        for token in line.split_whitespace() {
            cmd.arg(token);
        }
        cmd.arg("1>&2").arg("&").arg("exit").arg("/b").arg("1");
        cmd.current_dir(cwd);
        cmd
    }
    #[cfg(not(windows))]
    {
        // `line` has no quotes or metacharacters left, so the
        // single-quoted embed below cannot be escaped from.
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(format!("echo '{line}' >&2; exit 1"))
            .current_dir(cwd);
        cmd
    }
}

/// #1976 — the effective `workspace_write` for a backend that CANNOT express
/// a per-path write fence (bwrap/Landlock/AppContainer binds and grants are
/// concrete paths; a glob — or a create-target that does not exist yet —
/// cannot be bound). Deny-wins: under a fence the workspace degrades to
/// READ-ONLY for the shell (granted paths stay writable via the fenced file
/// tools), warned once per sandbox construction (≈ once per spawned attempt).
fn fence_degraded_workspace_write(config: &SandboxConfig, backend: &str) -> bool {
    if config.write_allow_globs.is_some() {
        tracing::warn!(
            backend,
            "per-path write grant: {backend} cannot express per-path shell writes; \
             the workspace is READ-ONLY for the shell on this backend (granted paths \
             remain writable via the fenced file tools only)",
        );
        return false;
    }
    config.workspace_write
}

/// #1976 — Docker's projection of the same degradation: a fenced workspace
/// mounts `:ro` (mount targets are concrete paths, same limitation as bwrap).
fn fence_degraded_docker(config: &SandboxConfig) -> DockerConfig {
    let mut docker = config.docker.clone();
    if config.write_allow_globs.is_some() && docker.mount_mode == MountMode::ReadWrite {
        tracing::warn!(
            "per-path write grant: docker cannot express per-path shell writes; \
             the workspace mounts READ-ONLY (granted paths remain writable via the \
             fenced file tools only)",
        );
        docker.mount_mode = MountMode::ReadOnly;
    }
    docker
}

/// #1976 — a fenced config resolving to NO sandbox leaves the shell fence
/// unenforced entirely; never let that pass silently.
fn warn_fence_unenforced(config: &SandboxConfig) {
    if config.write_allow_globs.is_some() {
        tracing::warn!(
            "per-path write grant: no sandbox backend — the SHELL write fence is \
             UNENFORCED (file-tool enforcement still applies)",
        );
    }
}

/// Create a sandbox from config.
///
/// Resolution is [`decide_sandbox`] over the real host; this projects the
/// decision into a backend:
/// - `Confine` constructs the chosen backend.
/// - `Unconfined` yields [`NoSandbox`] — logged per reason (the Auto
///   degradation warns once per process; the explicit opt-outs stay quiet).
/// - `Refuse` yields [`RefusingSandbox`]: the signature stays infallible for
///   the many construction sites, but every command run under the result
///   refuses with the typed [`SandboxUnavailable`] instead of running
///   unconfined (fail closed).
pub fn create_sandbox(config: &SandboxConfig) -> Box<dyn Sandbox> {
    let (sandbox, hides_folders) = match decide_sandbox(config, HostOs::current(), &RealHostProbe) {
        SandboxDecision::Confine(choice) => (
            build_backend(choice, config),
            matches!(
                choice,
                SandboxBackendChoice::Bwrap
                    | SandboxBackendChoice::Macos
                    | SandboxBackendChoice::Docker
            ),
        ),
        SandboxDecision::Unconfined(reason) => {
            match reason {
                UnconfinedReason::Disabled => {
                    tracing::info!("sandbox disabled, shell commands run without isolation");
                }
                UnconfinedReason::ExplicitNone => {}
                UnconfinedReason::AutoNoBackend => warn_auto_unconfined_once(),
            }
            warn_fence_unenforced(config);
            (Box::new(NoSandbox) as Box<dyn Sandbox>, false)
        }
        SandboxDecision::Refuse(error) => {
            // The OPERATOR-facing remediation is logged here (and only here /
            // doctor): `Display` is model-facing and deliberately omits it.
            tracing::error!(
                %error,
                remediation = %error.remediation,
                "sandbox unavailable; failing closed — commands will refuse to run"
            );
            return Box::new(RefusingSandbox { error });
        }
    };
    match &config.hidden_folders {
        Some(hidden) if !hides_folders => Box::new(HiddenFolderGuard {
            inner: sandbox,
            hidden: hidden.clone(),
            read_allow_paths: config.read_allow_paths.clone(),
        }),
        _ => sandbox,
    }
}

/// A backend that cannot hide a folder inside one it grants
/// ([`SandboxConfig::hidden_folders`]): a command whose cwd or a configured
/// read path holds a hidden folder, or lies in one, refuses to run. No
/// sandbox grants every path the server can read for as long as a command
/// runs, so under it every command refuses while any folder is hidden (a
/// chat could be made in it before the command ends). Any other runs as the
/// backend runs it.
struct HiddenFolderGuard {
    inner: Box<dyn Sandbox>,
    hidden: octos_core::HiddenFolders,
    read_allow_paths: Vec<String>,
}

/// Why a non-hiding backend refuses a command: the wording differs per
/// cause, so a read-path overlap never blames the working folder (T-0681).
enum HiddenConflict {
    /// A registered folder failed validation or is missing and unaccountable.
    Unaccountable,
    /// The working folder holds a hidden folder, or lies inside one.
    Workspace,
    /// A configured read path holds a hidden folder.
    ReadPath { read: PathBuf, folder: PathBuf },
}

impl HiddenFolderGuard {
    fn hidden_conflict(&self, cwd: &Path) -> Option<HiddenConflict> {
        // A command outlives this check: one that starts while no chat
        // exists yet could still be running when the first one is made.
        if self.inner.is_noop() {
            return (!self.hidden.folders().is_empty()).then_some(HiddenConflict::Unaccountable);
        }
        let canonical = |path: &Path| std::fs::canonicalize(path).ok();
        let cwd = canonical(cwd);
        let read: Vec<PathBuf> = self
            .read_allow_paths
            .iter()
            .filter_map(|path| canonical(Path::new(path)))
            .collect();
        let command_roots: Vec<PathBuf> = cwd.clone().into_iter().chain(read.clone()).collect();
        let hidden = self.hidden.folders();
        let mut resolved = Vec::with_capacity(hidden.len());
        for registered in hidden {
            match std::fs::canonicalize(&registered) {
                Ok(folder) => {
                    if self
                        .hidden
                        .resolve_existing_folder(&registered, &folder)
                        .is_err()
                    {
                        return Some(HiddenConflict::Unaccountable);
                    }
                    resolved.push(folder);
                }
                Err(_) => match self
                    .hidden
                    .resolve_missing_folder(&registered, &command_roots)
                {
                    Ok(true) => match std::fs::canonicalize(&registered) {
                        Ok(folder) => {
                            if self
                                .hidden
                                .resolve_existing_folder(&registered, &folder)
                                .is_err()
                            {
                                return Some(HiddenConflict::Unaccountable);
                            }
                            resolved.push(folder);
                        }
                        Err(_) => return Some(HiddenConflict::Unaccountable),
                    },
                    Ok(false) => {}
                    Err(_) => return Some(HiddenConflict::Unaccountable),
                },
            }
        }
        resolved.iter().find_map(|folder| {
            if cwd
                .as_ref()
                .is_some_and(|cwd| folder.starts_with(cwd) || cwd.starts_with(folder))
            {
                Some(HiddenConflict::Workspace)
            } else {
                read.iter()
                    .find(|path| folder.starts_with(path))
                    .map(|path| HiddenConflict::ReadPath {
                        read: path.clone(),
                        folder: folder.clone(),
                    })
            }
        })
    }

    fn refuse(&self, cwd: &Path, conflict: &HiddenConflict) -> Command {
        let backend = self.inner.backend_name();
        let line = if self.inner.is_noop() {
            "sandbox none: commands run without a sandbox here, which cannot hide chat folders \
             from the shell while this server can make chats. Refusing to run the command. \
             Install a sandbox backend; octos doctor shows which."
                .to_string()
        } else {
            match conflict {
                HiddenConflict::Workspace => format!(
                    "sandbox {backend}: this folder holds chat folders, or lies inside one, \
                     which this sandbox cannot hide from the shell. Refusing to run the \
                     command. Work in a folder that does not hold the octos data directory."
                ),
                HiddenConflict::ReadPath { read, folder } => format!(
                    "sandbox {backend}: the read path {} holds chat folders ({}), which this \
                     sandbox cannot hide from the shell. Refusing to run the command. Narrow \
                     sandbox.read_allow_paths so no entry holds a chat folder.",
                    read.display(),
                    folder.display()
                ),
                HiddenConflict::Unaccountable => format!(
                    "sandbox {backend}: a registered chat folder cannot be accounted for, so \
                     overlaps cannot be checked. Refusing to run the command. Restore the \
                     folder or restart the server."
                ),
            }
        };
        refusing_command(&line, cwd)
    }
}

impl Sandbox for HiddenFolderGuard {
    fn wrap_command(&self, shell_command: &str, cwd: &Path) -> Command {
        if let Some(conflict) = self.hidden_conflict(cwd) {
            return self.refuse(cwd, &conflict);
        }
        self.inner.wrap_command(shell_command, cwd)
    }

    fn wrap_command_with_build_cache_slot(
        &self,
        shell_command: &str,
        cwd: &Path,
        slot: Option<&Path>,
    ) -> Command {
        if let Some(conflict) = self.hidden_conflict(cwd) {
            return self.refuse(cwd, &conflict);
        }
        self.inner
            .wrap_command_with_build_cache_slot(shell_command, cwd, slot)
    }

    fn is_noop(&self) -> bool {
        self.inner.is_noop()
    }

    fn backend_name(&self) -> &'static str {
        self.inner.backend_name()
    }

    fn docker_image(&self) -> Option<&str> {
        self.inner.docker_image()
    }

    fn refusal(&self) -> Option<&SandboxUnavailable> {
        self.inner.refusal()
    }

    fn is_docker(&self) -> bool {
        self.inner.is_docker()
    }

    fn supports_repo_git_write(&self) -> bool {
        self.inner.supports_repo_git_write()
    }

    fn runs_posix_sh(&self) -> bool {
        self.inner.runs_posix_sh()
    }
}

/// `Auto` degraded to no confinement: warn ONCE per process. Every sandbox
/// construction on this host repeats the same fact, and constructions happen
/// per session/registry — the old per-construction warning was log spam in
/// multi-session gateways, which is exactly how it came to be tuned out.
/// Never silent: `octos doctor` reports the same resolution on demand
/// ([`auto_sandbox_kind`]), and `sandbox.fail_closed` upgrades this
/// degradation to a refusal.
fn warn_auto_unconfined_once() {
    static WARNED: std::sync::Once = std::sync::Once::new();
    WARNED.call_once(|| {
        tracing::warn!(
            "no sandbox backend found (bwrap, Landlock/seccomp helper, sandbox-exec, \
             AppContainer helper, or docker): shell commands run WITHOUT isolation. \
             Install a backend (Linux: bubblewrap · macOS: sandbox-exec · Windows: the \
             octos-sandbox helper · any OS: Docker), set sandbox.fail_closed=true to \
             refuse instead of degrading, or set sandbox.enabled=false to accept \
             unconfined runs. Warned once per process; `octos doctor` shows the \
             resolved backend."
        );
    });
}

/// Which backend [`SandboxMode::Auto`] would select on this host — a stable
/// human-readable label plus whether that selection actually sandboxes
/// (`false` = [`NoSandbox`]). Runs the SAME resolution as [`create_sandbox`]
/// over a default config (on Linux the bwrap probe actually runs
/// `bwrap --version`), reported instead of instantiated. Used by
/// `octos doctor` so its sandbox row reflects the real runtime selection
/// rather than a PATH existence guess; the boolean keeps callers from
/// sniffing the label text for status.
pub fn auto_sandbox_kind() -> (&'static str, bool) {
    match decide_sandbox(&SandboxConfig::default(), HostOs::current(), &RealHostProbe) {
        SandboxDecision::Confine(choice) => (choice.label(), true),
        SandboxDecision::Unconfined(_) | SandboxDecision::Refuse(_) => {
            ("none — shell commands would run UNSANDBOXED", false)
        }
    }
}

/// Construct the decided backend. The Landlock/AppContainer types only exist
/// on their build targets; [`decide_sandbox`] never selects them off-target,
/// and the defensive off-target arms fail closed rather than panic if that
/// invariant is ever broken.
fn build_backend(choice: SandboxBackendChoice, config: &SandboxConfig) -> Box<dyn Sandbox> {
    match choice {
        SandboxBackendChoice::Macos => Box::new(MacosSandbox {
            read_only_view: config.read_only_view.clone(),
            hidden_folders: config.hidden_folders.clone(),
            allow_network: config.allow_network,
            read_allow_paths: config.read_allow_paths.clone(),
            strict_read_paths: config.strict_read_paths,
            workspace_write: config.workspace_write,
            repo_git_write: config.repo_git_write.clone(),
            // Outer-loop #4 (docs/build-cache-pool.md §7.2): the build-cache
            // slot rides its OWN grant on macOS, independent of the
            // workspace/fence/toolchain arms.
            build_cache_slot: config.build_cache_slot.clone(),
            // #1976: macOS EXPRESSES the fence (per-glob SBPL regex rules).
            write_allow_globs: config.write_allow_globs.clone(),
            deliverable_root: config.deliverable_root.clone(),
            toolchain_write_grants: configured_toolchain_grants(config),
        }),
        SandboxBackendChoice::Bwrap => Box::new(BwrapSandbox {
            read_only_view: config.read_only_view.clone(),
            hidden_folders: config.hidden_folders.clone(),
            allow_network: config.allow_network,
            workspace_write: fence_degraded_workspace_write(config, "bwrap"),
            deliverable_root: config.deliverable_root.clone(),
            repo_git_write: config.repo_git_write.clone(),
            // TODO(outer-loop #4 §7.2, known degradation): bwrap cannot yet
            // add a writable bind for an out-of-workspace slot dir, so
            // `build_cache_slot` is IGNORED here — a slot-pointing cargo
            // build fails under bwrap until a bind follow-up lands.
        }),
        SandboxBackendChoice::Docker => Box::new(DockerSandbox {
            config: fence_degraded_docker(config),
            allow_network: config.allow_network,
            // Docker masks hidden folders under its mounts with an empty
            // tmpfs; folders outside every mount never reach the container.
            hidden_folders: config.hidden_folders.clone(),
            // Per-call cache target mounts are supplied by the shell tool.
        }),
        SandboxBackendChoice::Landlock => {
            #[cfg(target_os = "linux")]
            {
                Box::new(LinuxContainerSandbox {
                    allow_network: config.allow_network,
                    read_allow_paths: config.read_allow_paths.clone(),
                    profile_name: config.profile_name.clone(),
                    workspace_write: fence_degraded_workspace_write(config, "landlock"),
                    // TODO(outer-loop #4 §7.2, known degradation):
                    // `build_cache_slot` is IGNORED here until the Landlock
                    // ruleset gains a per-path writable-access entry for the
                    // slot dir; a slot-pointing cargo build fails meanwhile.
                })
            }
            #[cfg(not(target_os = "linux"))]
            {
                build_backend_unbuildable("landlock")
            }
        }
        SandboxBackendChoice::AppContainer => {
            #[cfg(windows)]
            {
                Box::new(AppContainerSandbox {
                    allow_network: config.allow_network,
                    read_allow_paths: config.read_allow_paths.clone(),
                    profile_name: config.profile_name.clone(),
                    workspace_write: fence_degraded_workspace_write(config, "appcontainer"),
                })
            }
            #[cfg(not(windows))]
            {
                build_backend_unbuildable("appcontainer")
            }
        }
    }
}

/// Defensive fail-closed for a backend this build target cannot construct
/// (unreachable while [`decide_sandbox`] holds its OS invariants).
fn build_backend_unbuildable(requested: &str) -> Box<dyn Sandbox> {
    let error = SandboxUnavailable {
        requested: requested.to_string(),
        reason: format!("internal: the {requested} backend is not compiled into this build"),
        remediation: remediation_for(HostOs::current()),
    };
    tracing::error!(%error, "sandbox resolution invariant broken; failing closed");
    Box::new(RefusingSandbox { error })
}

#[cfg(target_os = "linux")]
fn bwrap_works() -> bool {
    if !which_exists("bwrap") {
        return false;
    }

    let mut cmd = std::process::Command::new("bwrap");
    for dir in ["/usr", "/lib", "/lib64", "/bin", "/sbin", "/etc"] {
        if Path::new(dir).exists() {
            cmd.arg("--ro-bind").arg(dir).arg(dir);
        }
    }
    cmd.arg("--dev")
        .arg("/dev")
        .arg("--proc")
        .arg("/proc")
        .arg("--tmpfs")
        .arg("/tmp")
        .arg("--die-with-parent")
        .arg("--")
        .arg(if Path::new("/bin/true").exists() {
            "/bin/true"
        } else {
            "/usr/bin/true"
        })
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

#[cfg(target_os = "linux")]
fn linux_container_sandbox_available() -> bool {
    find_sandbox_helper_path()
        .and_then(|helper| {
            std::process::Command::new(helper)
                .arg("--probe-linux")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .ok()
        })
        .map(|status| status.success())
        .unwrap_or(false)
}

/// Check if the octos-sandbox helper binary is available.
#[cfg(windows)]
fn has_sandbox_helper() -> bool {
    find_sandbox_helper_path().is_some()
}

#[cfg(any(windows, target_os = "linux"))]
fn find_sandbox_helper_path() -> Option<String> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let helper = if cfg!(windows) {
                dir.join("octos-sandbox.exe")
            } else {
                dir.join("octos-sandbox")
            };
            if helper.exists() {
                return Some(helper.to_string_lossy().into_owned());
            }
        }
    }
    if which_exists("octos-sandbox") {
        Some("octos-sandbox".to_string())
    } else {
        None
    }
}

/// Check if a binary exists on PATH.
fn which_exists(bin: &str) -> bool {
    #[cfg(windows)]
    let prog = "where";
    #[cfg(not(windows))]
    let prog = "which";

    std::process::Command::new(prog)
        .arg(bin)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    /// T-0709 review: the daemon probe is bounded — a stand-in CLI that
    /// never answers must be killed and read as unavailable, not block
    /// session creation.
    #[cfg(unix)]
    #[test]
    fn should_treat_a_stalled_docker_probe_as_unavailable() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let stall = dir.path().join("docker");
        std::fs::write(&stall, "#!/bin/sh\nsleep 30\n").unwrap();
        std::fs::set_permissions(&stall, std::fs::Permissions::from_mode(0o755)).unwrap();
        let started = std::time::Instant::now();
        assert!(!super::probe_docker_linux_containers(
            stall.to_str().unwrap(),
            std::time::Duration::from_millis(150)
        ));
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "a stalled probe must return promptly"
        );

        for (body, expected) in [
            ("#!/bin/sh\necho linux\n", true),
            ("#!/bin/sh\necho windows\n", false),
            ("#!/bin/sh\nexit 1\n", false),
        ] {
            let docker = dir.path().join("docker");
            std::fs::write(&docker, body).unwrap();
            std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(
                super::probe_docker_linux_containers(
                    docker.to_str().unwrap(),
                    std::time::Duration::from_secs(5)
                ),
                expected,
                "{body}"
            );
        }
        assert!(!super::probe_docker_linux_containers(
            "/nonexistent/docker",
            std::time::Duration::from_secs(5)
        ));
    }

    use super::*;

    // -----------------------------------------------------------------------
    // Sandbox resolution decision matrix (pure — every OS tested from any
    // host). These lock the fail-closed contract: explicit modes never
    // silently degrade, Auto degrades loudly unless `fail_closed` refuses.
    // -----------------------------------------------------------------------

    /// A fixed backend-availability table standing in for the host probes.
    #[derive(Debug, Clone, Copy, Default)]
    struct FakeProbe {
        sandbox_exec: bool,
        bwrap: bool,
        linux_helper: bool,
        windows_helper: bool,
        docker: bool,
        docker_linux: bool,
    }

    impl HostBackendProbe for FakeProbe {
        fn sandbox_exec(&self) -> bool {
            self.sandbox_exec
        }
        fn bwrap(&self) -> bool {
            self.bwrap
        }
        fn linux_container_helper(&self) -> bool {
            self.linux_helper
        }
        fn windows_container_helper(&self) -> bool {
            self.windows_helper
        }
        fn docker(&self) -> bool {
            self.docker
        }
        fn docker_linux_containers(&self) -> bool {
            self.docker_linux
        }
    }

    const NO_BACKENDS: FakeProbe = FakeProbe {
        sandbox_exec: false,
        bwrap: false,
        linux_helper: false,
        windows_helper: false,
        docker: false,
        docker_linux: false,
    };

    const ALL_OSES: [HostOs; 4] = [HostOs::Linux, HostOs::Macos, HostOs::Windows, HostOs::Other];

    fn auto_config() -> SandboxConfig {
        SandboxConfig::default()
    }

    #[test]
    fn should_degrade_loudly_not_refuse_when_auto_finds_no_backend() {
        // The compat constraint: a default config (Auto, fail_closed unset) on
        // a backend-less host — Windows without the AppContainer helper or
        // Docker being the canonical case — keeps WORKING unconfined. The
        // degradation is a warned Unconfined resolution, never a refusal.
        for os in ALL_OSES {
            assert_eq!(
                decide_sandbox(&auto_config(), os, &NO_BACKENDS),
                SandboxDecision::Unconfined(UnconfinedReason::AutoNoBackend),
                "default config on a backend-less {os:?} host must stay unconfined"
            );
        }
    }

    /// T-0709: a Docker Desktop daemon in WINDOWS containers mode cannot run
    /// the Linux images the Docker backend assumes. The probe must see the
    /// daemon's container OS, not just the CLI/daemon's presence.
    const DOCKER_WINDOWS_MODE: FakeProbe = FakeProbe {
        docker: true,
        docker_linux: false,
        ..NO_BACKENDS
    };
    const DOCKER_LINUX_MODE: FakeProbe = FakeProbe {
        docker: true,
        docker_linux: true,
        ..NO_BACKENDS
    };

    fn docker_mode() -> SandboxConfig {
        SandboxConfig {
            mode: SandboxMode::Docker,
            ..Default::default()
        }
    }

    #[test]
    fn should_refuse_explicit_docker_when_the_daemon_runs_windows_containers() {
        for os in ALL_OSES {
            let decision = decide_sandbox(&docker_mode(), os, &DOCKER_WINDOWS_MODE);
            let SandboxDecision::Refuse(unavailable) = decision else {
                panic!("explicit docker on a Windows-mode daemon must refuse ({os:?})");
            };
            assert_eq!(unavailable.requested, "docker");
            assert!(unavailable.reason.contains("Linux containers"), "{os:?}");
            assert!(
                unavailable
                    .remediation
                    .contains("Switch to Linux containers"),
                "{os:?}"
            );
        }
        // A Linux-containers daemon stays the supported path.
        for os in ALL_OSES {
            assert_eq!(
                decide_sandbox(&docker_mode(), os, &DOCKER_LINUX_MODE),
                SandboxDecision::Confine(SandboxBackendChoice::Docker),
                "explicit docker on a Linux-mode daemon must confine ({os:?})"
            );
        }
    }

    #[test]
    fn should_not_pick_a_windows_mode_daemon_in_auto() {
        for os in ALL_OSES {
            assert_eq!(
                decide_sandbox(&auto_config(), os, &DOCKER_WINDOWS_MODE),
                SandboxDecision::Unconfined(UnconfinedReason::AutoNoBackend),
                "auto must not select a Windows-mode daemon ({os:?})"
            );
            assert_eq!(
                decide_sandbox(&auto_config(), os, &DOCKER_LINUX_MODE),
                SandboxDecision::Confine(SandboxBackendChoice::Docker),
                "auto keeps picking a Linux-mode daemon ({os:?})"
            );
        }
        // fail_closed is NOT relaxed by the probe: no capable backend stays
        // a refusal even when a Windows-mode daemon is present.
        let fail_closed = SandboxConfig {
            fail_closed: true,
            ..Default::default()
        };
        for os in ALL_OSES {
            assert!(matches!(
                decide_sandbox(&fail_closed, os, &DOCKER_WINDOWS_MODE),
                SandboxDecision::Refuse(_)
            ));
        }
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn refusing_sandbox_command_refuses_and_never_runs_the_original() {
        // The wrap-level fail-closed guarantee for consumers that do not check
        // `refusal()`: the produced command exits non-zero, prints the refusal
        // to stderr, and never contains (or executes) the original command.
        let sb = RefusingSandbox {
            error: SandboxUnavailable {
                requested: "bwrap".to_string(),
                reason: "sandbox.mode=\"bwrap\" requires Linux; this host is macOS".to_string(),
                remediation: remediation_for(HostOs::Macos),
            },
        };
        let marker = "echo sandbox-escape-proof-marker";
        let mut cmd = sb.wrap_command(marker, &std::env::temp_dir());
        let args: Vec<String> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(
            args.iter().all(|arg| !arg.contains("escape-proof-marker")),
            "the original command must never be passed through: {args:?}"
        );
        let output = cmd.output().await.expect("refusal command spawns");
        assert!(
            !output.status.success(),
            "refusal command must exit non-zero"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("sandbox unavailable"),
            "refusal reaches stderr: {stderr}"
        );
        assert!(
            !stderr.contains("sandbox-escape-proof-marker"),
            "the original command must not run: {stderr}"
        );
    }

    #[test]
    fn should_never_refuse_a_default_config_on_any_host() {
        // Byte-identical compat for default configs: whatever backend (or
        // NoSandbox degradation) Auto resolves to on the running host, it is
        // never a refusal with fail_closed unset.
        let sb = create_sandbox(&SandboxConfig::default());
        assert!(
            sb.refusal().is_none(),
            "a default config must never fail closed"
        );
    }

    #[test]
    #[cfg(not(windows))]
    fn deliverable_root_is_the_only_bwrap_and_macos_write_exception() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("runtime/deliverables/subagent-1");
        let sibling = temp.path().join("workspace");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir(&sibling).unwrap();
        let config = SandboxConfig {
            workspace_write: false,
            deliverable_root: Some(root.clone()),
            ..SandboxConfig::default()
        };

        let bwrap = build_backend(SandboxBackendChoice::Bwrap, &config);
        let args: Vec<String> = bwrap
            .wrap_command("true", &root)
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let root_arg = root.to_string_lossy().into_owned();
        let ro = args
            .windows(3)
            .position(|args| args[0] == "--ro-bind" && args[1] == root_arg && args[2] == root_arg)
            .unwrap();
        let rw = args
            .windows(3)
            .position(|args| args[0] == "--bind" && args[1] == root_arg && args[2] == root_arg)
            .unwrap();
        assert!(
            ro < rw,
            "deliverable rw bind must override its ro cwd bind: {args:?}"
        );
        assert!(!args.iter().any(|arg| arg == &sibling.to_string_lossy()));

        // Profile construction is cross-platform; only security's macOS lane
        // executes sandbox-exec. No broad write grant may appear for a sibling.
        let macos = build_backend(SandboxBackendChoice::Macos, &config);
        let args: Vec<String> = macos
            .wrap_command("true", &root)
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let profile = &args[1];
        let real = std::fs::canonicalize(&root).unwrap();
        let expected = format!("(allow file-write* (subpath \"{}\"))", real.display());
        assert!(profile.contains(&expected), "{profile}");
        assert!(!profile.contains("(allow file-write*)\n"));
        assert!(!profile.contains(&sibling.to_string_lossy().to_string()));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn real_bwrap_deliverable_grant_keeps_failure_and_cancellation_boundaries() {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().join("read-only-parent");
        let root = parent.join("deliverable");
        let workspace = temp.path().join("workspace");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir(&workspace).unwrap();
        let sandbox = create_sandbox(&SandboxConfig {
            mode: SandboxMode::Bwrap,
            fail_closed: true,
            workspace_write: false,
            deliverable_root: Some(root.clone()),
            ..SandboxConfig::default()
        });
        if sandbox.is_noop() || sandbox.refusal().is_some() {
            assert!(
                std::env::var_os("OCTOS_REQUIRE_REAL_DELIVERABLE_SANDBOX").is_none(),
                "CI requires real bwrap, got: {:?}",
                sandbox.refusal()
            );
            eprintln!("SKIP: real bwrap unavailable: {:?}", sandbox.refusal());
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        struct RestorePermissions(PathBuf);
        impl Drop for RestorePermissions {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
            }
        }
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o555)).unwrap();
        let _restore = RestorePermissions(parent.clone());
        let script = format!(
            "printf ok > '{}/artifact' && cat /etc/passwd >/dev/null && \
             ! printf escape > '{}/escape'",
            root.display(),
            workspace.display()
        );
        let output = sandbox.wrap_command(&script, &root).output().await.unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!workspace.join("escape").exists());

        // A failed boundary write stays red; it must not be rewritten into a
        // successful delivery merely because the writable root worked above.
        let failed = sandbox
            .wrap_command(
                &format!("printf escape > '{}/escape'", workspace.display()),
                &root,
            )
            .output()
            .await
            .unwrap();
        assert!(!failed.status.success());

        // Dropping a timed-out command kills bwrap; --die-with-parent prevents
        // its delayed descendant from writing after cancellation.
        let mut cancellable = sandbox.wrap_command(
            &format!(
                "(sleep 0.4; printf late > '{}/late') & sleep 5",
                root.display()
            ),
            &root,
        );
        cancellable.kill_on_drop(true);
        let timed_out =
            tokio::time::timeout(std::time::Duration::from_millis(100), cancellable.output()).await;
        assert!(timed_out.is_err(), "long-running command must time out");
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
        assert!(
            !root.join("late").exists(),
            "cancelled child wrote after timeout"
        );
    }

    #[test]
    fn unsafe_macos_deliverable_root_fails_closed_without_running_the_command() {
        let config = SandboxConfig {
            deliverable_root: Some(PathBuf::from("/tmp/bad\"root")),
            ..SandboxConfig::default()
        };
        let sandbox = build_backend(SandboxBackendChoice::Macos, &config);
        let command = sandbox.wrap_command("echo must-not-run", Path::new("/tmp"));
        assert_ne!(command.as_std().get_program(), "sandbox-exec");
        assert!(
            command
                .as_std()
                .get_args()
                .all(|arg| arg != "echo must-not-run")
        );
    }

    #[test]
    fn confining_backends_never_report_noop_or_refusal() {
        // #2196 review MUST-FIX invariant: `is_noop()` is a CONSTRUCTION-TIME
        // property. A backend built from a `Confine` decision must never
        // (dynamically or otherwise) report no-op — `is_noop() == true` is
        // the exact transition validators.rs / tools/check.rs use to run
        // argv DIRECTLY on the host, so a confining backend that flips to
        // no-op converts fail-closed paths into raw host execution. (The
        // Windows AppContainer half of this — whose old override re-probed
        // the helper per call — is cfg(windows) and asserted in
        // sandbox/windows.rs; this locks the buildable-anywhere backends.)
        let config = SandboxConfig::default();
        for choice in [
            SandboxBackendChoice::Macos,
            SandboxBackendChoice::Bwrap,
            SandboxBackendChoice::Docker,
        ] {
            let sb = build_backend(choice, &config);
            assert!(
                !sb.is_noop(),
                "confining backend {choice:?} must never report no-op"
            );
            assert!(
                sb.refusal().is_none(),
                "confining backend {choice:?} must not carry a refusal"
            );
        }
        // The inverse stays true: NoSandbox is the one honest no-op.
        assert!(NoSandbox.is_noop());
    }

    fn bwrap_guard(hidden: octos_core::HiddenFolders, read: Vec<String>) -> HiddenFolderGuard {
        HiddenFolderGuard {
            inner: Box::new(bwrap::BwrapSandbox {
                allow_network: false,
                workspace_write: true,
                deliverable_root: None,
                repo_git_write: None,
                read_only_view: None,
                hidden_folders: None,
            }),
            hidden,
            read_allow_paths: read,
        }
    }

    #[tokio::test]
    async fn should_refuse_when_a_non_hiding_backend_cannot_resolve_hidden_folder() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().join("cwd");
        let hidden_path = temp.path().join("hidden");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&hidden_path).unwrap();
        std::fs::rename(&hidden_path, temp.path().join("renamed")).unwrap();
        let hidden = octos_core::HiddenFolders::default();
        hidden.add(hidden_path).unwrap();
        let output = bwrap_guard(hidden, Vec::new())
            .wrap_command("echo must-not-run", &cwd)
            .output()
            .await
            .expect("refusal command runs");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success());
        assert!(stderr.contains("cannot be accounted for"), "{stderr}");
        assert!(!stderr.contains("must-not-run"), "{stderr}");
    }

    #[tokio::test]
    async fn should_refuse_when_an_existing_hidden_folder_fails_owner_validation() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().join("cwd");
        let hidden_path = temp.path().join("hidden");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&hidden_path).unwrap();
        let hidden = octos_core::HiddenFolders::default();
        hidden.add(hidden_path.clone()).unwrap();
        hidden.on_existing_folder(std::sync::Arc::new(move |folder, _resolved| {
            assert_eq!(folder, hidden_path);
            Err("owner rejected the replacement".to_owned())
        }));
        let output = bwrap_guard(hidden, Vec::new())
            .wrap_command("echo must-not-run", &cwd)
            .output()
            .await
            .expect("refusal command runs");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success());
        assert!(stderr.contains("cannot be accounted for"), "{stderr}");
        assert!(!stderr.contains("must-not-run"), "{stderr}");
    }

    /// T-0681: a read path holding a chat folder refuses with a message that
    /// names the read path, not the innocent working folder.
    #[tokio::test]
    async fn should_name_the_read_path_when_it_holds_a_hidden_folder() {
        let temp = tempfile::tempdir().unwrap();
        let (home, cwd) = (temp.path().join("home"), temp.path().join("work"));
        std::fs::create_dir_all(home.join("chats")).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        let hidden = octos_core::HiddenFolders::default();
        hidden.add(home.join("chats")).unwrap();
        let read = vec![home.to_string_lossy().into_owned()];
        let out = bwrap_guard(hidden, read)
            .wrap_command("echo x", &cwd)
            .output()
            .await
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success());
        assert!(
            stderr.contains("read path") && stderr.contains("holds chat folders"),
            "{stderr}"
        );
        assert!(!stderr.contains("this folder"), "{stderr}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn should_heal_when_a_non_hiding_backend_owner_unregisters_missing_folder() {
        struct DirectShell;
        impl Sandbox for DirectShell {
            fn backend_name(&self) -> &'static str {
                "direct-test"
            }

            fn wrap_command(&self, shell_command: &str, cwd: &Path) -> Command {
                let mut command = Command::new("sh");
                command.arg("-c").arg(shell_command).current_dir(cwd);
                command
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().join("cwd");
        let hidden_path = temp.path().join("hidden");
        std::fs::create_dir_all(&cwd).unwrap();
        let hidden = octos_core::HiddenFolders::default();
        hidden.add(hidden_path.clone()).unwrap();
        let healing = hidden.clone();
        hidden.on_missing_folder(std::sync::Arc::new(move |folder, _roots| {
            assert_eq!(folder, hidden_path);
            healing.remove(folder);
            Ok(false)
        }));
        let guard = HiddenFolderGuard {
            inner: Box::new(DirectShell),
            hidden,
            read_allow_paths: Vec::new(),
        };
        let output = guard
            .wrap_command("printf healed > healed.txt", &cwd)
            .output()
            .await
            .expect("healed command runs");
        assert!(output.status.success());
        assert_eq!(
            std::fs::read_to_string(cwd.join("healed.txt")).unwrap(),
            "healed"
        );
    }
}

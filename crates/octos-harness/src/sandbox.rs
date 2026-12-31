//! Cross-platform command sandbox for `exec_command`:
//! - Linux: prefers `bwrap` (bubblewrap) mount/namespace isolation (RO system dirs, RW workspace
//!   root, tmpfs `/tmp`). When `bwrap` is unavailable (e.g., restricted user namespaces), falls
//!   back to a single-binary self-reexec Landlock (`ABI::V6` with best-effort signal/abstract-socket
//!   scoping) + seccomp-bpf helper invoked through [`maybe_run_sandbox_helper`]. Fails closed by default if both are unavailable;
//!   degrades to an unsandboxed host shell only when `OCTOS_SANDBOX_STRICT=0` is explicitly set.
//! - macOS: `/usr/bin/sandbox-exec` (Seatbelt SBPL, `(deny default)`) confining writes to workspace + a
//!   validated scoped temp dir, blocking network and cross-process signals, and denying read/write access
//!   to sensitive credential directories (`~/.octos`, `~/.ssh`, `~/.aws`, `~/.gnupg`, etc.).
//! - Windows: single-binary self-reexec AppContainer helper (`rappct`) granting read/write/execute
//!   ACLs only to the workspace root and a dedicated scratch directory, blocking network by default,
//!   and attaching a kill-on-close Job Object.
//! - `sandbox = false`: direct pass-through with zero sandbox overhead (for SWE-bench / `--dangerously-bypass-*`).

#[cfg(any(target_os = "linux", target_os = "windows"))]
use std::process::Command as StdCommand;
#[cfg(any(target_os = "linux", target_os = "windows"))]
use std::sync::OnceLock;
use std::{
    collections::hash_map::RandomState,
    ffi::OsString,
    hash::{BuildHasher, Hasher},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

/// Removes a per-invocation sandbox scratch directory when the owning child process exits.
pub(crate) struct ScratchDirGuard(PathBuf);

impl Drop for ScratchDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static SCRATCH_SEQ: AtomicU64 = AtomicU64::new(1);

fn unique_scratch_dirname(pid: u32) -> String {
    let seq = SCRATCH_SEQ.fetch_add(1, Ordering::Relaxed);
    let rand_bits = RandomState::new().build_hasher().finish();
    format!("octos-sb-{pid}-{seq}-{rand_bits:016x}")
}

use eyre::{Result, bail, ensure};
use tokio::process::Command;

/// Hidden internal argv[1] sentinel used for single-binary self-reexec sandboxing
/// on Linux (Landlock + seccomp) and Windows (AppContainer).
pub const SANDBOX_HELPER_ARG: &str = "__octos-sandbox-exec";

/// Octos-owned and LLM provider credential keys stripped even in explicit CLI
/// unrestricted bypass mode (`--dangerously-bypass-approvals-and-sandbox`), while
/// preserving container/application environment variables (`DATABASE_URL`, `PGPASSWORD`,
/// `VNC_PASSWORD`, `WORKSTATION_ACCESS_TOKEN`, `BASH_ENV`, etc.).
const UNRESTRICTED_STRIPPED_ENV_KEYS: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "OPENAI_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "OASP_API_KEY",
    "GAAC_API_KEY",
    "NODECODE_API_KEY",
    "HOPSCOTCH_API_KEY",
    "MARTLLM_API_KEY",
    "TRUSTEDROUTER_API_KEY",
    "SCROKROAD_API_KEY",
    "AIAPI_NETWORK_API_KEY",
    "DEEPSEEK_API_KEY",
    "OPENROUTER_API_KEY",
    "GROQ_API_KEY",
    "MISTRAL_API_KEY",
    "XAI_API_KEY",
    "COHERE_API_KEY",
    "TOGETHER_API_KEY",
    "FIREWORKS_API_KEY",
    "PERPLEXITY_API_KEY",
    "AZURE_OPENAI_API_KEY",
    "VOYAGE_API_KEY",
    "BEDROCK_API_KEY",
    "OCTOS_API_KEY",
    "OCTOS_ADMIN_TOKEN",
    "OCTOS_MASTER_KEY",
    "OCTOS_SIGNING_SECRET",
    "OCTOS_DB_KEY",
];

/// Secret environment variables always stripped from confined and server agent shells.
pub const STRIPPED_ENV_KEYS: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "OPENAI_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "OASP_API_KEY",
    "GAAC_API_KEY",
    "NODECODE_API_KEY",
    "HOPSCOTCH_API_KEY",
    "MARTLLM_API_KEY",
    "TRUSTEDROUTER_API_KEY",
    "SCROKROAD_API_KEY",
    "AIAPI_NETWORK_API_KEY",
    "OCTOS_API_KEY",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "DATABASE_URL",
    "GITHUB_TOKEN",
    "GH_TOKEN",
];

/// Runtime library/package path and option variables stripped under `sandbox = true`
/// and MCP stdio, but preserved when `sandbox = false` (bypass mode for SWE-bench /
/// FeatureBench / conda / Docker environments that rely on them).
pub const RUNTIME_PATH_ENV_VARS: &[&str] = &[
    "LD_LIBRARY_PATH",
    "PYTHONPATH",
    "RUBYLIB",
    "NODE_OPTIONS",
    "JAVA_TOOL_OPTIONS",
];

/// Code-injection environment variables stripped from confined shells and MCP stdio servers.
pub const BLOCKED_ENV_VARS: &[&str] = &[
    // Linux shared library injection
    "LD_PRELOAD",
    "LD_LIBRARY_PATH",
    "LD_AUDIT",
    // macOS dylib/framework injection
    "DYLD_INSERT_LIBRARIES",
    "DYLD_LIBRARY_PATH",
    "DYLD_FRAMEWORK_PATH",
    "DYLD_FALLBACK_LIBRARY_PATH",
    "DYLD_VERSIONED_LIBRARY_PATH",
    // Runtime code injection
    "NODE_OPTIONS",
    "PYTHONSTARTUP",
    "PYTHONPATH",
    "PERL5OPT",
    "RUBYOPT",
    "RUBYLIB",
    "JAVA_TOOL_OPTIONS",
    // Shell startup / word-splitting injection
    "BASH_ENV",
    "ENV",
    "ZDOTDIR",
    "IFS",
    // Git command / config injection
    "GIT_SSH_COMMAND",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
];

/// Substrings in upper-cased env variable names indicating a secret value.
const SECRET_ENV_SUBSTRINGS: &[&str] = &[
    "TOKEN",
    "SECRET",
    "PASSWORD",
    "PASSWD",
    "API_KEY",
    "PRIVATE_KEY",
    "CREDENTIAL",
];

/// Sensitive home subdirectories denied under macOS Seatbelt.
const SENSITIVE_HOME_SUBPATHS: &[&str] = &[
    ".octos",
    ".ssh",
    ".aws",
    ".gnupg",
    ".kube",
    ".docker",
    ".cargo/credentials",
    ".cargo/credentials.toml",
    ".git-credentials",
    ".config/gh",
    ".config/gcloud",
    ".azure",
    ".netrc",
    ".npmrc",
    ".pypirc",
    "Library/Keychains",
];

/// Read-only system directories allowed under macOS Seatbelt `(deny default)`.
const MACOS_RO_SYSTEM_PATHS: &[&str] = &[
    "/usr",
    "/bin",
    "/sbin",
    "/lib",
    "/lib64",
    "/opt/homebrew",
    "/Library",
    "/System",
    "/Applications",
    "/etc",
    "/private/etc",
    "/private/var/select",
    "/private/var/db",
    "/dev",
];

/// Read-only host directories bound into Linux `bwrap` sandboxes when present.
const LINUX_RO_BINDS: &[&str] = &[
    "/usr",
    "/bin",
    "/sbin",
    "/lib",
    "/lib64",
    "/etc/ld.so.cache",
    "/etc/resolv.conf",
    "/etc/ssl",
    "/etc/ca-certificates",
    "/etc/alternatives",
];

/// Read-only system trees granted Read+Execute under Linux Landlock when present.
/// `$HOME` and `/proc` are intentionally omitted so `~/.ssh`, `~/.aws`, `~/.octos`,
/// `~/.gnupg`, and `/proc/$PPID/environ` remain inaccessible.
#[cfg(any(target_os = "linux", test))]
const LINUX_LANDLOCK_RO_PATHS: &[&str] = &[
    "/usr", "/bin", "/sbin", "/lib", "/lib64", "/lib32", "/etc", "/dev", "/opt", "/nix",
];

/// Character device files granted read/write access under Linux Landlock when present.
/// `/dev/tty` is intentionally omitted (matching `bwrap --new-session`) to harden against
/// controlling-TTY keystroke injection (`TIOCSTI`).
#[cfg(any(target_os = "linux", test))]
const LINUX_LANDLOCK_RW_DEVICES: &[&str] = &["/dev/null", "/dev/zero"];

/// Entropy character device files explicitly granted read access under Linux Landlock when present.
#[cfg(any(target_os = "linux", test))]
const LINUX_LANDLOCK_RO_DEVICES: &[&str] = &["/dev/urandom", "/dev/random"];

/// Candidate temp roots for creating a dedicated Linux Landlock scratch directory.
#[cfg(any(target_os = "linux", test))]
const LINUX_SCRATCH_ROOTS: &[&str] = &["/tmp", "/var/tmp"];

/// Active command execution strategy selected for a shell invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxMode {
    Bypass,
    LinuxBwrap,
    LinuxLandlock,
    MacosSeatbelt,
    WindowsAppContainer,
    FallbackHost,
    Unavailable,
}

/// Entrypoint for single-binary self-reexec sandbox execution.
///
/// Must be called as the very first statement in `main()` BEFORE Tokio runtime startup
/// or CLI argument parsing so that Landlock (`restrict_self`), seccomp (`apply_filter`),
/// and `CommandExt::exec` run in a clean single-threaded process.
///
/// Returns `None` for normal invocations (when `argv[1] != SANDBOX_HELPER_ARG`).
/// Returns `Some(exit_code)` when invoked as the internal sandbox helper.
pub fn maybe_run_sandbox_helper() -> Option<i32> {
    let mut args = std::env::args_os();
    let _prog = args.next()?;
    if args.next().as_deref() != Some(std::ffi::OsStr::new(SANDBOX_HELPER_ARG)) {
        return None;
    }

    let request = match parse_helper_args(args) {
        Ok(req) => req,
        Err(err) => {
            eprintln!("octos sandbox helper: {err}");
            return Some(2);
        }
    };

    Some(run_helper_request(request))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum HelperRequest {
    ProbeLinux,
    ProbeWindows,
    Exec(HelperExecRequest),
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(
    not(any(target_os = "linux", target_os = "windows", test)),
    allow(dead_code)
)]
struct HelperExecRequest {
    workspace: PathBuf,
    cwd: PathBuf,
    scratch: Option<PathBuf>,
    shell: Option<PathBuf>,
    allow_network: bool,
    command: String,
}

fn parse_helper_args(args: impl IntoIterator<Item = OsString>) -> Result<HelperRequest> {
    let mut iter = args.into_iter();
    let mut probe_linux = false;
    let mut probe_windows = false;
    let mut workspace: Option<PathBuf> = None;
    let mut cwd: Option<PathBuf> = None;
    let mut scratch: Option<PathBuf> = None;
    let mut shell: Option<PathBuf> = None;
    let mut allow_network = false;
    let mut command_args: Option<Vec<OsString>> = None;

    while let Some(arg) = iter.next() {
        if arg == "--" {
            command_args = Some(iter.collect());
            break;
        }
        let flag = arg
            .to_str()
            .ok_or_else(|| eyre::eyre!("sandbox helper flag must be valid UTF-8"))?;
        match flag {
            "--probe-linux" => probe_linux = true,
            "--probe-windows" => probe_windows = true,
            "--allow-network" => allow_network = true,
            "--workspace" => {
                let val = iter
                    .next()
                    .ok_or_else(|| eyre::eyre!("missing value for --workspace"))?;
                workspace = Some(PathBuf::from(val));
            }
            "--cwd" => {
                let val = iter
                    .next()
                    .ok_or_else(|| eyre::eyre!("missing value for --cwd"))?;
                cwd = Some(PathBuf::from(val));
            }
            "--scratch" => {
                let val = iter
                    .next()
                    .ok_or_else(|| eyre::eyre!("missing value for --scratch"))?;
                scratch = Some(PathBuf::from(val));
            }
            "--shell" => {
                let val = iter
                    .next()
                    .ok_or_else(|| eyre::eyre!("missing value for --shell"))?;
                shell = Some(PathBuf::from(val));
            }
            other => bail!("unknown sandbox helper flag: {other}"),
        }
    }

    ensure!(
        !(probe_linux && probe_windows),
        "--probe-linux and --probe-windows are mutually exclusive"
    );
    if probe_linux {
        ensure!(
            workspace.is_none()
                && cwd.is_none()
                && scratch.is_none()
                && shell.is_none()
                && !allow_network
                && command_args.is_none(),
            "--probe-linux does not accept execution flags"
        );
        return Ok(HelperRequest::ProbeLinux);
    }
    if probe_windows {
        ensure!(
            workspace.is_none()
                && cwd.is_none()
                && scratch.is_none()
                && shell.is_none()
                && !allow_network
                && command_args.is_none(),
            "--probe-windows does not accept execution flags"
        );
        return Ok(HelperRequest::ProbeWindows);
    }

    let workspace = workspace.ok_or_else(|| eyre::eyre!("missing required --workspace"))?;
    let cwd = cwd.ok_or_else(|| eyre::eyre!("missing required --cwd"))?;
    ensure!(
        !workspace.as_os_str().is_empty(),
        "--workspace must not be empty"
    );
    ensure!(!cwd.as_os_str().is_empty(), "--cwd must not be empty");
    if let Some(ref s) = scratch {
        ensure!(!s.as_os_str().is_empty(), "--scratch must not be empty");
    }
    if let Some(ref sh) = shell {
        ensure!(!sh.as_os_str().is_empty(), "--shell must not be empty");
    }

    let trailing = command_args.ok_or_else(|| eyre::eyre!("missing `-- <command>` separator"))?;
    ensure!(
        trailing.len() == 1,
        "expected exactly one command string after `--`, got {}",
        trailing.len()
    );
    let command = trailing
        .into_iter()
        .next()
        .and_then(|s| s.into_string().ok())
        .ok_or_else(|| eyre::eyre!("sandbox command must be valid UTF-8"))?;

    Ok(HelperRequest::Exec(HelperExecRequest {
        workspace,
        cwd,
        scratch,
        shell,
        allow_network,
        command,
    }))
}

#[cfg(any(target_os = "linux", target_os = "windows", test))]
fn build_helper_exec_args(
    workspace: &Path,
    cwd: &Path,
    scratch: Option<&Path>,
    shell: Option<&Path>,
    allow_network: bool,
    command: &str,
) -> Result<Vec<OsString>> {
    ensure!(
        cwd.starts_with(workspace),
        "shell working directory is outside the workspace"
    );
    let _ = path_utf8(workspace)?;
    let _ = path_utf8(cwd)?;

    let mut args = vec![
        OsString::from(SANDBOX_HELPER_ARG),
        OsString::from("--workspace"),
        workspace.as_os_str().to_os_string(),
        OsString::from("--cwd"),
        cwd.as_os_str().to_os_string(),
    ];
    if let Some(tmp) = scratch {
        let _ = path_utf8(tmp)?;
        args.push(OsString::from("--scratch"));
        args.push(tmp.as_os_str().to_os_string());
    }
    if let Some(sh) = shell {
        let _ = path_utf8(sh)?;
        args.push(OsString::from("--shell"));
        args.push(sh.as_os_str().to_os_string());
    }
    if allow_network {
        args.push(OsString::from("--allow-network"));
    }
    args.push(OsString::from("--"));
    args.push(OsString::from(command));
    Ok(args)
}

fn run_helper_request(request: HelperRequest) -> i32 {
    match request {
        HelperRequest::ProbeLinux => {
            #[cfg(target_os = "linux")]
            {
                match probe_linux_self() {
                    Ok(()) => 0,
                    Err(err) => {
                        eprintln!("octos sandbox linux probe failed: {err:#}");
                        1
                    }
                }
            }
            #[cfg(not(target_os = "linux"))]
            {
                eprintln!("octos sandbox helper: --probe-linux is only supported on Linux");
                1
            }
        }
        HelperRequest::ProbeWindows => {
            #[cfg(target_os = "windows")]
            {
                match probe_windows_self() {
                    Ok(()) => 0,
                    Err(err) => {
                        eprintln!("octos sandbox windows probe failed: {err:#}");
                        1
                    }
                }
            }
            #[cfg(not(target_os = "windows"))]
            {
                eprintln!("octos sandbox helper: --probe-windows is only supported on Windows");
                1
            }
        }
        HelperRequest::Exec(req) => {
            #[cfg(target_os = "linux")]
            {
                match exec_linux_landlock(&req) {
                    Ok(()) => 0,
                    Err(err) => {
                        eprintln!("octos sandbox linux helper failed: {err:#}");
                        1
                    }
                }
            }
            #[cfg(target_os = "windows")]
            {
                match exec_windows_appcontainer(&req) {
                    Ok(code) => code,
                    Err(err) => {
                        eprintln!("octos sandbox windows helper failed: {err:#}");
                        1
                    }
                }
            }
            #[cfg(not(any(target_os = "linux", target_os = "windows")))]
            {
                let _ = req;
                eprintln!(
                    "octos sandbox helper: self-reexec execution is only supported on Linux and Windows"
                );
                1
            }
        }
    }
}

/// Build a `tokio::process::Command` for `script` under `root`/`cwd` (test helper).
#[cfg(test)]
fn build_command(script: &str, root: &Path, cwd: &Path, sandbox: bool) -> Result<Command> {
    let (cmd, _scratch) = build_command_inner(script, root, cwd, sandbox)?;
    Ok(cmd)
}

/// Build a `tokio::process::Command` together with a drop guard that cleans up the
/// per-invocation sandbox scratch directory after the spawned process exits.
///
/// `unrestricted_host` is ONLY honored when `sandbox == false` (explicit CLI
/// `--dangerously-bypass-approvals-and-sandbox`), preserving container/application env vars
/// while still stripping Octos/LLM provider credentials. Server `PermissionProfile::Full`,
/// `sandbox == true`, and `OCTOS_SANDBOX_STRICT=0` fallbacks always pass `false`.
pub(crate) fn build_command_with_policy(
    script: &str,
    root: &Path,
    cwd: &Path,
    sandbox: bool,
    unrestricted_host: bool,
) -> Result<(Command, Option<ScratchDirGuard>)> {
    if !sandbox && unrestricted_host {
        return Ok((direct_shell_unrestricted(script, cwd), None));
    }
    build_command_with_guard(script, root, cwd, sandbox)
}

/// Build a `tokio::process::Command` together with a drop guard that cleans up the
/// per-invocation sandbox scratch directory after the spawned process exits.
pub(crate) fn build_command_with_guard(
    script: &str,
    root: &Path,
    cwd: &Path,
    sandbox: bool,
) -> Result<(Command, Option<ScratchDirGuard>)> {
    let (cmd, scratch) = build_command_inner(script, root, cwd, sandbox)?;
    Ok((cmd, scratch.map(ScratchDirGuard)))
}

fn build_command_inner(
    script: &str,
    root: &Path,
    cwd: &Path,
    sandbox: bool,
) -> Result<(Command, Option<PathBuf>)> {
    if !sandbox {
        return Ok((direct_shell(script, cwd, false), None));
    }

    let canon_root = root.canonicalize()?;
    let canon_cwd = cwd.canonicalize()?;
    if !canon_cwd.starts_with(&canon_root) {
        bail!("shell working directory is outside the workspace");
    }

    let strict = is_strict_sandbox();

    #[cfg(target_os = "linux")]
    {
        if probe_bwrap_usable() {
            let args = build_bwrap_args(&canon_root, &canon_cwd, script)?;
            let mut cmd = Command::new("bwrap");
            cmd.env_clear()
                .env("PATH", "/usr/local/bin:/usr/bin:/bin")
                .args(args);
            return Ok((cmd, None));
        }
        if probe_landlock_usable()
            && let Ok(exe) = std::env::current_exe()
        {
            let home = std::env::var_os("HOME").map(PathBuf::from);
            let scratch = linux_scratch_dir(&canon_root, home.as_deref());
            let args = build_helper_exec_args(
                &canon_root,
                &canon_cwd,
                scratch.as_deref(),
                Some(Path::new(preferred_shell())),
                false,
                script,
            )?;
            let mut cmd = Command::new(exe);
            cmd.args(args).current_dir(&canon_cwd);
            strip_env(&mut cmd, true);
            if let Some(ref tmp) = scratch {
                cmd.env("TMPDIR", tmp).env("TEMP", tmp).env("TMP", tmp);
            }
            return Ok((cmd, scratch));
        }
        ensure_sandbox_fallback_allowed(
            strict,
            "working bubblewrap (`bwrap`) or Linux Landlock+seccomp helper",
        )?;
        Ok((direct_shell(script, &canon_cwd, true), None))
    }

    #[cfg(target_os = "macos")]
    {
        if Path::new("/usr/bin/sandbox-exec").is_file() {
            let home = std::env::var_os("HOME").map(PathBuf::from);
            let scratch = macos_scratch_dir(&canon_root, home.as_deref());
            let profile = generate_macos_sbpl(&canon_root, home.as_deref(), scratch.as_deref())?;
            let mut cmd = Command::new("/usr/bin/sandbox-exec");
            cmd.args(["-p", &profile, "--", "/bin/sh", "-c", script])
                .current_dir(&canon_cwd);
            strip_env(&mut cmd, true);
            if let Some(ref tmp) = scratch {
                cmd.env("TMPDIR", tmp).env("TEMP", tmp).env("TMP", tmp);
            }
            return Ok((cmd, scratch));
        }
        ensure_sandbox_fallback_allowed(strict, "/usr/bin/sandbox-exec on macOS")?;
        Ok((direct_shell(script, &canon_cwd, true), None))
    }

    #[cfg(target_os = "windows")]
    {
        let ws_dir = strip_windows_verbatim_prefix(&canon_root);
        let cwd_dir = strip_windows_verbatim_prefix(&canon_cwd);
        if probe_windows_appcontainer_usable()
            && let Ok(exe) = std::env::current_exe()
        {
            let scratch = windows_scratch_dir(&ws_dir);
            let args =
                build_helper_exec_args(&ws_dir, &cwd_dir, scratch.as_deref(), None, false, script)?;
            let mut cmd = Command::new(exe);
            cmd.args(args).current_dir(&cwd_dir);
            strip_env(&mut cmd, true);
            if let Some(ref tmp) = scratch {
                cmd.env("TMPDIR", tmp).env("TEMP", tmp).env("TMP", tmp);
            }
            return Ok((cmd, scratch));
        }
        ensure_sandbox_fallback_allowed(strict, "Windows AppContainer sandbox helper")?;
        Ok((direct_shell(script, &cwd_dir, true), None))
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        ensure_sandbox_fallback_allowed(strict, "a supported OS sandbox backend on this platform")?;
        Ok((direct_shell(script, &canon_cwd, true), None))
    }
}

/// Inspect which sandbox mode will be used on the current host when `sandbox` is requested.
pub fn active_mode(sandbox: bool) -> SandboxMode {
    if !sandbox {
        return SandboxMode::Bypass;
    }
    let strict = is_strict_sandbox();
    #[cfg(target_os = "linux")]
    {
        resolve_linux_mode(probe_bwrap_usable(), probe_landlock_usable(), strict)
    }
    #[cfg(target_os = "macos")]
    {
        if Path::new("/usr/bin/sandbox-exec").is_file() {
            SandboxMode::MacosSeatbelt
        } else if strict {
            SandboxMode::Unavailable
        } else {
            SandboxMode::FallbackHost
        }
    }
    #[cfg(target_os = "windows")]
    {
        resolve_windows_mode(probe_windows_appcontainer_usable(), strict)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        if strict {
            SandboxMode::Unavailable
        } else {
            SandboxMode::FallbackHost
        }
    }
}

#[cfg(any(target_os = "linux", test))]
fn resolve_linux_mode(bwrap_ok: bool, landlock_ok: bool, strict: bool) -> SandboxMode {
    if bwrap_ok {
        SandboxMode::LinuxBwrap
    } else if landlock_ok {
        SandboxMode::LinuxLandlock
    } else if strict {
        SandboxMode::Unavailable
    } else {
        SandboxMode::FallbackHost
    }
}

#[cfg(any(target_os = "windows", test))]
fn resolve_windows_mode(appcontainer_ok: bool, strict: bool) -> SandboxMode {
    if appcontainer_ok {
        SandboxMode::WindowsAppContainer
    } else if strict {
        SandboxMode::Unavailable
    } else {
        SandboxMode::FallbackHost
    }
}

/// Construct `bwrap` CLI arguments confining writes to `root` with RO system mounts.
pub fn build_bwrap_args(root: &Path, cwd: &Path, script: &str) -> Result<Vec<String>> {
    ensure!(
        cwd.starts_with(root),
        "shell working directory is outside the workspace"
    );
    let root_str = path_utf8(root)?;
    let cwd_str = path_utf8(cwd)?;

    let mut args: Vec<String> = vec![
        "--unshare-all".into(),
        "--die-with-parent".into(),
        "--new-session".into(),
        "--dev".into(),
        "/dev".into(),
        "--proc".into(),
        "/proc".into(),
        "--tmpfs".into(),
        "/tmp".into(),
        "--setenv".into(),
        "HOME".into(),
        "/tmp".into(),
        "--setenv".into(),
        "PATH".into(),
        "/usr/local/bin:/usr/bin:/bin".into(),
    ];

    for sys_path in LINUX_RO_BINDS {
        if Path::new(sys_path).exists() {
            args.push("--ro-bind".into());
            args.push((*sys_path).into());
            args.push((*sys_path).into());
        }
    }

    // Bind workspace root writable at its real path (after `/tmp` tmpfs so workspaces
    // located under `/tmp` stay visible and absolute paths remain intact).
    args.extend([
        "--bind".into(),
        root_str.to_string(),
        root_str.to_string(),
        "--chdir".into(),
        cwd_str.to_string(),
        "--".into(),
        preferred_shell().into(),
        "-c".into(),
        script.to_string(),
    ]);
    Ok(args)
}

/// Generate a macOS Seatbelt (SBPL) `(deny default)` profile allowing minimal process/system
/// read access and confining writes strictly to `workspace_root` (plus a validated scoped temp
/// dir if provided), while blocking network, cross-process signals, and sensitive `$HOME` dirs.
pub fn generate_macos_sbpl(
    workspace_root: &Path,
    home_dir: Option<&Path>,
    extra_temp: Option<&Path>,
) -> Result<String> {
    let ws_lit = sbpl_literal(workspace_root)?;
    let canon_ws = canonicalize_lexical(workspace_root);
    let canon_ws_lit = sbpl_literal(&canon_ws)?;

    let mut profile = String::from(
        "(version 1)\n\
         (deny default)\n\
         (allow process-exec)\n\
         (allow process-fork)\n\
         (allow process-info* (target same-sandbox))\n\
         (allow sysctl-read)\n\
         (allow mach-lookup\n\
           (global-name \"com.apple.system.logger\")\n\
           (global-name \"com.apple.system.opendirectoryd.libinfo\")\n\
           (global-name \"com.apple.bsd.dirhelper\")\n\
           (global-name \"com.apple.diagnosticd\")\n\
           (global-name \"com.apple.cfprefsd.daemon\")\n\
           (global-name \"com.apple.cfprefsd.agent\"))\n\
         (allow signal (target self))\n\
         (allow file-ioctl)\n\
         (deny network*)\n\
         (allow file-read* (literal \"/\"))\n\
         (allow file-read-metadata)\n",
    );

    // Read-only system libraries, tools, and device nodes.
    profile.push_str("(allow file-read*\n");
    for sys_path in MACOS_RO_SYSTEM_PATHS {
        profile.push_str(&format!("  (subpath \"{sys_path}\")\n"));
    }
    // Read-only toolchain & git configuration under $HOME (if provided).
    if let Some(home) = home_dir
        && home.is_absolute()
    {
        let _ = path_utf8(home)?;
        let canon_home = canonicalize_lexical(home);
        for rel in [".cargo", ".rustup", ".config/git"] {
            let lit = sbpl_literal(&canon_home.join(rel))?;
            profile.push_str(&format!("  (subpath {lit})\n"));
        }
        let gitconfig_lit = sbpl_literal(&canon_home.join(".gitconfig"))?;
        profile.push_str(&format!("  (literal {gitconfig_lit})\n"));
    }
    profile.push_str(&format!("  (subpath {ws_lit})\n"));
    if canon_ws != workspace_root {
        profile.push_str(&format!("  (subpath {canon_ws_lit})\n"));
    }
    profile.push_str(")\n");

    // Allow writes strictly inside workspace root and standard character devices.
    profile.push_str(&format!(
        "(allow file-write*\n\
           (subpath {ws_lit})\n"
    ));
    if canon_ws != workspace_root {
        profile.push_str(&format!("  (subpath {canon_ws_lit})\n"));
    }
    profile.push_str(
        "  (literal \"/dev/null\")\n\
           (literal \"/dev/dtracehelper\"))\n",
    );

    // Only allow a validated scoped temp directory (never global /tmp, /var/folders,
    // relative paths, or arbitrary directories such as $HOME or /etc).
    if let Some(tmp) = extra_temp {
        let _ = path_utf8(tmp)?;
        if let Some(safe_tmp) = validated_extra_temp(tmp, &canon_ws, home_dir) {
            let tmp_lit = sbpl_literal(&safe_tmp)?;
            profile.push_str(&format!(
                "(allow file-read* file-write* (subpath {tmp_lit}))\n"
            ));
        }
    }

    // Explicit last-match-wins denies for controlling TTY devices (closes CVE-2017-5226 TIOCSTI
    // keystroke injection), system keychains, and sensitive credential stores under $HOME
    // (emitting both raw and canonicalized paths to close symlink bypasses).
    profile.push_str(
        "(deny file-read* file-write* file-ioctl (literal \"/dev/tty\"))\n\
         (deny file-read* file-write* file-ioctl (regex #\"^/dev/tty[a-z0-9]+$\"))\n\
         (deny file-read* file-write* (subpath \"/Library/Keychains\"))\n",
    );
    if let Some(home) = home_dir
        && home.is_absolute()
    {
        let _ = path_utf8(home)?;
        let canon_home = canonicalize_lexical(home);
        for rel in SENSITIVE_HOME_SUBPATHS {
            let raw = home.join(rel);
            let raw_lit = sbpl_literal(&raw)?;
            profile.push_str(&format!(
                "(deny file-read* file-write* (subpath {raw_lit}))\n"
            ));

            let canon_via_home = canon_home.join(rel);
            if canon_via_home != raw {
                let lit = sbpl_literal(&canon_via_home)?;
                profile.push_str(&format!("(deny file-read* file-write* (subpath {lit}))\n"));
            }

            let canon_target = canonicalize_lexical(&raw);
            if canon_target != raw && canon_target != canon_via_home {
                let lit = sbpl_literal(&canon_target)?;
                profile.push_str(&format!("(deny file-read* file-write* (subpath {lit}))\n"));
            }
        }
    }

    Ok(profile)
}

/// Whether `name` is a known code-injection environment variable.
pub fn is_code_injection_env(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    BLOCKED_ENV_VARS.contains(&upper.as_str())
        || upper.starts_with("GIT_CONFIG_KEY_")
        || upper.starts_with("GIT_CONFIG_VALUE_")
}

/// Whether `name` looks like an environment variable holding a secret or credential.
pub(crate) fn is_secret_env(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    STRIPPED_ENV_KEYS.contains(&upper.as_str())
        || SECRET_ENV_SUBSTRINGS
            .iter()
            .any(|needle| upper.contains(needle))
}

/// Whether `name` is a runtime library/package path variable preserved when `sandbox = false`.
pub(crate) fn is_runtime_path_env(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    RUNTIME_PATH_ENV_VARS.contains(&upper.as_str())
}

/// Whether `name` should be stripped in explicit CLI `--dangerously-bypass-approvals-and-sandbox`
/// mode (`unrestricted_host = true`). Strips only Octos-owned and LLM provider secrets while
/// preserving container/application env vars (`DATABASE_URL`, `PGPASSWORD`, `MYSQL_PASSWORD`,
/// `WORKSTATION_ACCESS_TOKEN`, `VNC_PASSWORD`, `TOKENIZERS_PARALLELISM`, `BASH_ENV`, etc.).
pub(crate) fn should_strip_env_unrestricted(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    if UNRESTRICTED_STRIPPED_ENV_KEYS.contains(&upper.as_str()) {
        return true;
    }
    upper.starts_with("OCTOS_")
        && SECRET_ENV_SUBSTRINGS
            .iter()
            .any(|needle| upper.contains(needle))
}

/// Whether `name` should be stripped from a spawned agent shell.
///
/// When `confined` is `true` (`sandbox = true`), all `BLOCKED_ENV_VARS` and secrets are
/// stripped. When `confined` is `false` (`sandbox = false`), secrets and explicit code-injection
/// variables (`LD_PRELOAD`, `DYLD_INSERT_LIBRARIES`, `BASH_ENV`, `IFS`, `GIT_SSH_COMMAND`, etc.)
/// are still stripped, while `RUNTIME_PATH_ENV_VARS` are preserved for benchmark/conda/Docker
/// test environments.
pub(crate) fn should_strip_env_for_mode(name: &str, confined: bool) -> bool {
    if is_secret_env(name) {
        return true;
    }
    if !is_code_injection_env(name) {
        return false;
    }
    confined || !is_runtime_path_env(name)
}

/// Whether `name` should be stripped from confined agent shells.
#[cfg(test)]
pub(crate) fn should_strip_env(name: &str) -> bool {
    should_strip_env_for_mode(name, true)
}

fn select_shell(bash_exists: bool) -> &'static str {
    if bash_exists { "/bin/bash" } else { "/bin/sh" }
}

fn preferred_shell() -> &'static str {
    select_shell(Path::new("/bin/bash").is_file())
}

/// Shell executable actually used by `exec_command` for the given `sandbox` setting.
pub(crate) fn effective_shell_name(sandbox: bool) -> &'static str {
    #[cfg(windows)]
    {
        let _ = sandbox;
        "cmd"
    }
    #[cfg(target_os = "macos")]
    {
        if sandbox && Path::new("/usr/bin/sandbox-exec").is_file() {
            "/bin/sh"
        } else {
            preferred_shell()
        }
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = sandbox;
        preferred_shell()
    }
}

fn ensure_sandbox_fallback_allowed(strict: bool, requirement: &str) -> Result<()> {
    if strict {
        bail!(
            "sandbox=true requires {requirement} (set OCTOS_SANDBOX_STRICT=0 or --dangerously-bypass-approvals-and-sandbox to fall back)"
        );
    }
    eprintln!(
        "warning: sandbox=true requested but {requirement} is unavailable; running unsandboxed because OCTOS_SANDBOX_STRICT=0 is set"
    );
    Ok(())
}

fn direct_shell_unrestricted(script: &str, cwd: &Path) -> Command {
    #[cfg(windows)]
    let mut command = {
        let mut cmd = Command::new("cmd");
        cmd.arg("/C").arg(script);
        cmd
    };
    #[cfg(not(windows))]
    let mut command = {
        let mut cmd = Command::new(preferred_shell());
        cmd.arg("-c").arg(script);
        cmd
    };
    command.current_dir(cwd);
    for key in UNRESTRICTED_STRIPPED_ENV_KEYS {
        command.env_remove(key);
    }
    for (key, _) in std::env::vars_os() {
        if let Some(name) = key.to_str()
            && should_strip_env_unrestricted(name)
        {
            command.env_remove(&key);
        }
    }
    command
}

fn direct_shell(script: &str, cwd: &Path, confined: bool) -> Command {
    #[cfg(windows)]
    let mut command = {
        let mut cmd = Command::new("cmd");
        cmd.arg("/C").arg(script);
        cmd
    };
    #[cfg(not(windows))]
    let mut command = {
        let mut cmd = Command::new(preferred_shell());
        cmd.arg("-c").arg(script);
        cmd
    };
    command.current_dir(cwd);
    strip_env(&mut command, confined);
    command
}

fn strip_env(command: &mut Command, confined: bool) {
    strip_env_from(command, std::env::vars_os().map(|(key, _)| key), confined);
}

#[cfg(target_os = "linux")]
fn strip_env_std(command: &mut StdCommand, confined: bool) {
    for key in STRIPPED_ENV_KEYS.iter().chain(BLOCKED_ENV_VARS.iter()) {
        if should_strip_env_for_mode(key, confined) {
            command.env_remove(key);
        }
    }
    for (key, _) in std::env::vars_os() {
        if let Some(name) = key.to_str()
            && should_strip_env_for_mode(name, confined)
        {
            command.env_remove(&key);
        }
    }
}

fn strip_env_from(
    command: &mut Command,
    env_keys: impl IntoIterator<Item = OsString>,
    confined: bool,
) {
    for key in STRIPPED_ENV_KEYS.iter().chain(BLOCKED_ENV_VARS.iter()) {
        if should_strip_env_for_mode(key, confined) {
            command.env_remove(key);
        }
    }
    for key in env_keys {
        if let Some(name) = key.to_str()
            && should_strip_env_for_mode(name, confined)
        {
            command.env_remove(&key);
        }
    }
}

/// Canonicalize `path` as far as it exists, re-attaching any non-existent tail.
fn canonicalize_lexical(path: &Path) -> PathBuf {
    let mut ancestor = path;
    let mut peeled = Vec::new();
    loop {
        if let Ok(mut real) = std::fs::canonicalize(ancestor) {
            for name in peeled.iter().rev() {
                real.push(name);
            }
            return real;
        }
        match ancestor.parent() {
            Some(parent) if parent != ancestor => {
                if let Some(name) = ancestor.file_name() {
                    peeled.push(name.to_os_string());
                }
                ancestor = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

fn normal_depth_under(path: &Path, root: &Path) -> Option<usize> {
    let tail = path.strip_prefix(root).ok()?;
    let mut depth = 0usize;
    for comp in tail.components() {
        match comp {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            _ => return None,
        }
    }
    Some(depth)
}

fn validated_extra_temp(
    candidate: &Path,
    canon_ws: &Path,
    home_dir: Option<&Path>,
) -> Option<PathBuf> {
    if !candidate.is_absolute()
        || candidate
            .components()
            .any(|c| matches!(c, Component::ParentDir))
    {
        return None;
    }
    let resolved = canonicalize_lexical(candidate);
    if resolved
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return None;
    }
    // Never grant write access inside $HOME unless strictly inside workspace_root.
    if let Some(home) = home_dir
        && home.is_absolute()
    {
        let canon_home = canonicalize_lexical(home);
        if (resolved.starts_with(home) || resolved.starts_with(&canon_home))
            && !resolved.starts_with(canon_ws)
        {
            return None;
        }
    }
    // Accept a scoped per-user Darwin temp dir (/private/var/folders/<x>/<y>/<z>...)
    // or a dedicated subdirectory under /private/tmp (<sub...>) or inside workspace_root.
    let in_darwin_tmp = normal_depth_under(&resolved, Path::new("/private/var/folders"))
        .or_else(|| normal_depth_under(&resolved, Path::new("/var/folders")))
        .is_some_and(|depth| depth >= 3);
    let in_scoped_tmp = normal_depth_under(&resolved, Path::new("/private/tmp"))
        .or_else(|| normal_depth_under(&resolved, Path::new("/tmp")))
        .is_some_and(|depth| depth >= 1);
    let in_workspace = resolved.starts_with(canon_ws);
    if in_darwin_tmp || in_scoped_tmp || in_workspace {
        Some(resolved)
    } else {
        None
    }
}

#[cfg(target_os = "macos")]
fn macos_scratch_dir(canon_ws: &Path, home_dir: Option<&Path>) -> Option<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;

    let base = std::env::var_os("TMPDIR")
        .map(PathBuf::from)
        .and_then(|tmp| validated_extra_temp(&tmp, canon_ws, home_dir))
        .filter(|resolved| !resolved.starts_with(canon_ws))
        .unwrap_or_else(|| PathBuf::from("/private/tmp"));
    for _ in 0..8 {
        let dir = base.join(unique_scratch_dirname(std::process::id()));
        if canonicalize_lexical(&dir).starts_with(canon_ws) {
            return None;
        }
        let mut builder = std::fs::DirBuilder::new();
        builder.mode(0o700);
        match builder.create(&dir) {
            Ok(()) => {
                let meta = std::fs::symlink_metadata(&dir).ok()?;
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return None;
                }
                let canon = dir.canonicalize().ok()?;
                if canon.starts_with(canon_ws) {
                    let _ = std::fs::remove_dir_all(&dir);
                    return None;
                }
                return validated_extra_temp(&canon, canon_ws, home_dir);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        }
    }
    None
}

#[cfg(target_os = "windows")]
fn is_env_truthy(key: &str) -> bool {
    matches!(
        std::env::var(key).as_deref(),
        Ok("1" | "true" | "TRUE" | "yes")
    )
}

fn parse_strict_sandbox(raw: Option<&str>) -> bool {
    let Some(val) = raw.map(str::trim) else {
        return true;
    };
    !matches!(
        val.to_ascii_lowercase().as_str(),
        "0" | "false" | "no" | "off"
    )
}

fn is_strict_sandbox() -> bool {
    parse_strict_sandbox(std::env::var("OCTOS_SANDBOX_STRICT").ok().as_deref())
}

#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct LandlockPlan {
    ro_paths: Vec<PathBuf>,
    rw_device_paths: Vec<PathBuf>,
    ro_device_paths: Vec<PathBuf>,
    rw_workspace: PathBuf,
    rw_scratch: Option<PathBuf>,
}

/// Validate that a Linux Landlock scratch directory is a scoped subdirectory under `/tmp`
/// or `/var/tmp`, outside `$HOME`, and disjoint from `workspace` in canonical space.
#[cfg(any(target_os = "linux", test))]
fn validate_linux_scratch_path(
    candidate: &Path,
    workspace: &Path,
    home_dir: Option<&Path>,
) -> Option<PathBuf> {
    if !candidate.is_absolute()
        || candidate
            .components()
            .any(|c| matches!(c, Component::ParentDir))
    {
        return None;
    }
    let resolved = canonicalize_lexical(candidate);
    if resolved
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return None;
    }
    for forbidden in [
        Path::new("/"),
        Path::new("/tmp"),
        Path::new("/var/tmp"),
        Path::new("/private/tmp"),
    ] {
        if resolved == forbidden || resolved == canonicalize_lexical(forbidden) {
            return None;
        }
    }
    let canon_ws = canonicalize_lexical(workspace);
    // Reject overlap with workspace in BOTH directions:
    // - candidate inside workspace would redirect temp writes into the workspace;
    // - candidate an ancestor of workspace (e.g. broad `/tmp` for `/tmp/ws`) would grant
    //   writes to siblings outside workspace.
    if resolved.starts_with(&canon_ws) || canon_ws.starts_with(&resolved) {
        return None;
    }
    // Never grant scratch writes inside `$HOME`.
    if let Some(home) = home_dir
        && home.is_absolute()
    {
        let canon_home = canonicalize_lexical(home);
        if resolved.starts_with(home) || resolved.starts_with(&canon_home) {
            return None;
        }
    }
    let in_tmp = normal_depth_under(&resolved, &canonicalize_lexical(Path::new("/tmp")))
        .or_else(|| normal_depth_under(&resolved, Path::new("/tmp")))
        .is_some_and(|depth| depth >= 1);
    let in_var_tmp = normal_depth_under(&resolved, &canonicalize_lexical(Path::new("/var/tmp")))
        .or_else(|| normal_depth_under(&resolved, Path::new("/var/tmp")))
        .is_some_and(|depth| depth >= 1);
    if in_tmp || in_var_tmp {
        Some(resolved)
    } else {
        None
    }
}

/// Choose a dedicated per-invocation Linux scratch directory candidate outside `workspace`
/// and `$HOME`, handling `/tmp` and `/var/tmp` symlink overlap in canonical space.
#[cfg(any(target_os = "linux", test))]
fn plan_linux_scratch_candidate(
    workspace: &Path,
    env_tmpdir: Option<&Path>,
    home_dir: Option<&Path>,
    pid: u32,
) -> Option<PathBuf> {
    let unique = unique_scratch_dirname(pid);
    let mut bases: Vec<PathBuf> = Vec::with_capacity(LINUX_SCRATCH_ROOTS.len() + 1);
    if let Some(tmp) = env_tmpdir
        && tmp.is_absolute()
        && !tmp.components().any(|c| matches!(c, Component::ParentDir))
    {
        bases.push(tmp.to_path_buf());
    }
    bases.extend(LINUX_SCRATCH_ROOTS.iter().map(PathBuf::from));

    bases
        .into_iter()
        .map(|base| base.join(&unique))
        .find_map(|candidate| validate_linux_scratch_path(&candidate, workspace, home_dir))
}

/// Plan the Landlock filesystem path grants for a Linux workspace command.
#[cfg(any(target_os = "linux", test))]
fn plan_landlock_paths(
    workspace: &Path,
    scratch: Option<&Path>,
    home_dir: Option<&Path>,
) -> LandlockPlan {
    let rw_workspace = canonicalize_lexical(workspace);
    let rw_scratch =
        scratch.and_then(|cand| validate_linux_scratch_path(cand, &rw_workspace, home_dir));
    LandlockPlan {
        ro_paths: LINUX_LANDLOCK_RO_PATHS.iter().map(PathBuf::from).collect(),
        rw_device_paths: LINUX_LANDLOCK_RW_DEVICES
            .iter()
            .map(PathBuf::from)
            .collect(),
        ro_device_paths: LINUX_LANDLOCK_RO_DEVICES
            .iter()
            .map(PathBuf::from)
            .collect(),
        rw_workspace,
        rw_scratch,
    }
}

#[cfg(target_os = "linux")]
fn linux_scratch_dir(canon_ws: &Path, home_dir: Option<&Path>) -> Option<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;

    let env_tmp = std::env::var_os("TMPDIR").map(PathBuf::from);
    for _ in 0..8 {
        let candidate = plan_linux_scratch_candidate(
            canon_ws,
            env_tmp.as_deref(),
            home_dir,
            std::process::id(),
        )?;
        let mut builder = std::fs::DirBuilder::new();
        builder.mode(0o700);
        match builder.create(&candidate) {
            Ok(()) => {
                let meta = std::fs::symlink_metadata(&candidate).ok()?;
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return None;
                }
                let canon = candidate.canonicalize().ok()?;
                return validate_linux_scratch_path(&canon, canon_ws, home_dir);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn probe_bwrap_usable() -> bool {
    static USABLE: OnceLock<bool> = OnceLock::new();
    *USABLE.get_or_init(|| {
        StdCommand::new("bwrap")
            .args(["--unshare-all", "--ro-bind", "/", "/", "--", "/bin/true"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

/// Probe whether the current executable supports single-binary Landlock+seccomp
/// self-reexec and the running Linux kernel enforces both.
///
/// Note: during `cargo test`, `current_exe()` is the Rust test runner binary rather
/// than `octos`, so it does not dispatch `SANDBOX_HELPER_ARG` and
/// this probe returns `false` cleanly (letting unit tests fall back without error).
#[cfg(target_os = "linux")]
fn probe_landlock_usable() -> bool {
    static USABLE: OnceLock<bool> = OnceLock::new();
    *USABLE.get_or_init(|| {
        let Ok(exe) = std::env::current_exe() else {
            return false;
        };
        StdCommand::new(exe)
            .args([SANDBOX_HELPER_ARG, "--probe-linux"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

#[cfg(target_os = "linux")]
fn probe_linux_self() -> Result<()> {
    let cwd = std::env::current_dir()?;
    let v6_scoped = apply_linux_landlock(&cwd, None)?;
    apply_linux_seccomp(false, v6_scoped, false, None)?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn exec_linux_landlock(req: &HelperExecRequest) -> Result<()> {
    use eyre::WrapErr;
    use std::os::unix::process::CommandExt;

    let canon_ws = req.workspace.canonicalize().wrap_err_with(|| {
        format!(
            "failed to canonicalize workspace {}",
            req.workspace.display()
        )
    })?;
    let canon_cwd = req
        .cwd
        .canonicalize()
        .wrap_err_with(|| format!("failed to canonicalize cwd {}", req.cwd.display()))?;
    ensure!(
        canon_cwd.starts_with(&canon_ws),
        "shell working directory is outside the workspace"
    );

    let home = std::env::var_os("HOME").map(PathBuf::from);
    let verified_scratch = if let Some(ref raw_scratch) = req.scratch {
        let meta = std::fs::symlink_metadata(raw_scratch)
            .wrap_err_with(|| format!("failed to inspect scratch dir {}", raw_scratch.display()))?;
        ensure!(
            !meta.file_type().is_symlink() && meta.is_dir(),
            "sandbox scratch dir must be a real directory"
        );
        let canon_scratch = raw_scratch.canonicalize().wrap_err_with(|| {
            format!(
                "failed to canonicalize scratch dir {}",
                raw_scratch.display()
            )
        })?;
        validate_linux_scratch_path(&canon_scratch, &canon_ws, home.as_deref())
    } else {
        None
    };

    let shell = req
        .shell
        .clone()
        .unwrap_or_else(|| PathBuf::from(preferred_shell()));

    let self_pid = std::process::id();
    // Ensure we occupy our own dedicated process group (`pgid == self_pid`) before installing
    // seccomp. When spawned directly without `exec.rs`'s `process_group(0)`, prefer `setsid()`
    // (fresh isolated session + PGID == self_pid) and fall back to `setpgid(0, 0)`.
    let mut pgid_isolated = rustix::process::getpgrp().as_raw_nonzero().get() as u32 == self_pid;
    if !pgid_isolated {
        if rustix::process::setsid().is_ok() {
            pgid_isolated = true;
        } else if rustix::process::setpgid(None, None).is_ok() {
            pgid_isolated = rustix::process::getpgrp().as_raw_nonzero().get() as u32 == self_pid;
        }
    }
    let v6_scoped = apply_linux_landlock(&canon_ws, verified_scratch.as_deref())
        .wrap_err("failed to apply Linux Landlock ruleset")?;
    apply_linux_seccomp(req.allow_network, v6_scoped, pgid_isolated, Some(self_pid))
        .wrap_err("failed to apply Linux seccomp filter")?;

    std::env::set_current_dir(&canon_cwd)
        .wrap_err_with(|| format!("failed to chdir to {}", canon_cwd.display()))?;

    let mut cmd = StdCommand::new(&shell);
    cmd.arg("-c").arg(&req.command);
    strip_env_std(&mut cmd, true);
    if let Some(ref tmp) = verified_scratch {
        cmd.env("TMPDIR", tmp).env("TEMP", tmp).env("TMP", tmp);
    }

    let err = cmd.exec();
    Err(eyre::eyre!("failed to exec {}: {err}", shell.display()))
}

/// Apply Landlock filesystem & ABI::V6 scope rules.
///
/// Returns `Ok(true)` when the kernel fully enforced `ABI::V6` (including `Scope::Signal` and
/// `Scope::AbstractUnixSocket`, Linux >= 6.12), or `Ok(false)` on older kernels where Landlock
/// filesystem rules are active but V6 scopes were silently dropped by best-effort compatibility.
#[cfg(target_os = "linux")]
fn apply_linux_landlock(workspace: &Path, scratch: Option<&Path>) -> Result<bool> {
    use landlock::{
        ABI, Access, AccessFs, CompatLevel, Compatible, PathBeneath, PathFd, Ruleset, RulesetAttr,
        RulesetCreatedAttr, RulesetStatus, Scope, path_beneath_rules,
    };

    let home = std::env::var_os("HOME").map(PathBuf::from);
    let plan = plan_landlock_paths(workspace, scratch, home.as_deref());

    let abi = ABI::V6;
    let ro_exec_access = AccessFs::from_read(abi);
    let rw_exec_access = AccessFs::from_all(abi);
    let rw_device_access = rw_exec_access & !(AccessFs::Execute | AccessFs::IoctlDev);

    let mut created = Ruleset::default()
        .set_compatibility(CompatLevel::BestEffort)
        .handle_access(AccessFs::from_all(abi))?
        .scope(Scope::AbstractUnixSocket | Scope::Signal)?
        .create()?
        .add_rules(path_beneath_rules(
            plan.ro_paths.iter().map(PathBuf::as_path),
            ro_exec_access,
        ))?
        .add_rules(path_beneath_rules(
            plan.rw_device_paths.iter().map(PathBuf::as_path),
            rw_device_access,
        ))?
        .add_rules(path_beneath_rules(
            plan.ro_device_paths.iter().map(PathBuf::as_path),
            AccessFs::ReadFile,
        ))?
        .add_rule(PathBeneath::new(
            PathFd::new(&plan.rw_workspace)?,
            rw_exec_access,
        ))?;

    if let Some(ref scratch_dir) = plan.rw_scratch {
        created = created.add_rule(PathBeneath::new(PathFd::new(scratch_dir)?, rw_exec_access))?;
    }

    let status = created.restrict_self()?;
    if status.ruleset == RulesetStatus::NotEnforced {
        bail!("Landlock ruleset was not enforced: {:?}", status.ruleset);
    }
    Ok(status.ruleset == RulesetStatus::FullyEnforced)
}

#[cfg(target_os = "linux")]
fn blocked_syscalls() -> Vec<i64> {
    vec![
        libc::SYS_add_key,
        libc::SYS_bpf,
        libc::SYS_delete_module,
        libc::SYS_finit_module,
        libc::SYS_init_module,
        libc::SYS_io_uring_setup,
        libc::SYS_kexec_load,
        libc::SYS_keyctl,
        libc::SYS_mount,
        libc::SYS_open_by_handle_at,
        libc::SYS_perf_event_open,
        libc::SYS_pidfd_open,
        libc::SYS_pidfd_send_signal,
        libc::SYS_pivot_root,
        libc::SYS_process_vm_readv,
        libc::SYS_process_vm_writev,
        libc::SYS_ptrace,
        libc::SYS_reboot,
        libc::SYS_request_key,
        libc::SYS_rt_sigqueueinfo,
        libc::SYS_rt_tgsigqueueinfo,
        libc::SYS_setns,
        libc::SYS_tkill,
        libc::SYS_umount2,
        libc::SYS_unshare,
        libc::SYS_userfaultfd,
    ]
}

#[cfg(target_os = "linux")]
fn build_linux_seccomp_filter(
    allow_network: bool,
    landlock_v6_scoped: bool,
    pgid_isolated: bool,
    self_pid: Option<u32>,
) -> Result<seccompiler::BpfProgram> {
    use seccompiler::{
        BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
        SeccompRule,
    };
    use std::collections::BTreeMap;

    let mut rules: BTreeMap<i64, Vec<SeccompRule>> = blocked_syscalls()
        .into_iter()
        .map(|syscall| (syscall, Vec::new()))
        .collect();

    if landlock_v6_scoped {
        // Linux >= 6.12: Landlock ABI::V6 `Scope::Signal` natively isolates ALL cross-domain
        // signals (including `kill`, `tgkill`, and `setpgid + kill(0)`) while allowing sandboxed
        // child processes to call `raise()` / `abort()` natively. Keep minimal defense-in-depth
        // `SYS_kill` blocks on broadcast `-1` and PID `1`.
        rules.insert(
            libc::SYS_kill,
            vec![
                SeccompRule::new(vec![SeccompCondition::new(
                    0,
                    SeccompCmpArgLen::Dword,
                    SeccompCmpOp::Eq,
                    u32::MAX as u64,
                )?])?,
                SeccompRule::new(vec![SeccompCondition::new(
                    0,
                    SeccompCmpArgLen::Dword,
                    SeccompCmpOp::Eq,
                    1,
                )?])?,
            ],
        );
    } else {
        // Linux < 6.12 (no Landlock `Scope::Signal` / `Scope::AbstractUnixSocket`):
        // 1. Block `SYS_setpgid` unconditionally so the sandbox cannot migrate into PID 1's or a
        //    sibling's process group within the same Linux session.
        rules.insert(libc::SYS_setpgid, Vec::new());

        // 2. Enforce a strict `SYS_kill` allowlist permitting ONLY `self_pid` (and `-self_pid`
        //    strictly when `pgid_isolated` was verified before seccomp). `0` is NEVER allowed.
        if let Some(pid) = self_pid.filter(|&p| p > 1) {
            let mut kill_conds = vec![SeccompCondition::new(
                0,
                SeccompCmpArgLen::Dword,
                SeccompCmpOp::Ne,
                pid as u64,
            )?];
            if pgid_isolated {
                let neg_self = (-(pid as i32)) as u32;
                kill_conds.push(SeccompCondition::new(
                    0,
                    SeccompCmpArgLen::Dword,
                    SeccompCmpOp::Ne,
                    neg_self as u64,
                )?);
            }
            rules.insert(libc::SYS_kill, vec![SeccompRule::new(kill_conds)?]);
            // Block cross-process `tgkill` against PID 1, `$PPID`, and sibling same-UID processes.
            rules.insert(
                libc::SYS_tgkill,
                vec![SeccompRule::new(vec![SeccompCondition::new(
                    0,
                    SeccompCmpArgLen::Dword,
                    SeccompCmpOp::Ne,
                    pid as u64,
                )?])?],
            );
        } else {
            rules.insert(libc::SYS_kill, Vec::new());
            rules.insert(libc::SYS_tgkill, Vec::new());
        }
    }

    // Block cross-session async-I/O signal delivery (`F_SETOWN`, `F_SETOWN_EX`, `F_SETSIG`,
    // `F_SETFL | O_ASYNC`) across all Linux kernels (closes `< 6.12` `send_sigio()` signal escape).
    // Linux UAPI `<asm-generic/fcntl.h>` constants not exposed by `libc`:
    const LINUX_F_SETSIG: u64 = 10;
    const LINUX_F_SETOWN_EX: u64 = 15;
    rules.insert(
        libc::SYS_fcntl,
        vec![
            SeccompRule::new(vec![SeccompCondition::new(
                1,
                SeccompCmpArgLen::Dword,
                SeccompCmpOp::Eq,
                libc::F_SETOWN as u32 as u64,
            )?])?,
            SeccompRule::new(vec![SeccompCondition::new(
                1,
                SeccompCmpArgLen::Dword,
                SeccompCmpOp::Eq,
                LINUX_F_SETOWN_EX,
            )?])?,
            SeccompRule::new(vec![SeccompCondition::new(
                1,
                SeccompCmpArgLen::Dword,
                SeccompCmpOp::Eq,
                LINUX_F_SETSIG,
            )?])?,
            SeccompRule::new(vec![
                SeccompCondition::new(
                    1,
                    SeccompCmpArgLen::Dword,
                    SeccompCmpOp::Eq,
                    libc::F_SETFL as u32 as u64,
                )?,
                SeccompCondition::new(
                    2,
                    SeccompCmpArgLen::Dword,
                    SeccompCmpOp::MaskedEq(libc::O_ASYNC as u32 as u64),
                    libc::O_ASYNC as u32 as u64,
                )?,
            ])?,
        ],
    );

    // Block controlling-TTY keystroke injection (`TIOCSTI`, `TIOCLINUX` — CVE-2017-5226) and
    // ioctl async-I/O signal targeting (`FIOSETOWN`, `SIOCSPGRP`, `FIOASYNC`) across all kernels.
    // Linux UAPI `<asm-generic/sockios.h>` constants not exposed by `libc`:
    const LINUX_FIOSETOWN: u64 = 0x8901;
    const LINUX_SIOCSPGRP: u64 = 0x8902;
    let mut ioctl_rules = Vec::new();
    for req in [
        libc::TIOCSTI as u32 as u64,
        libc::TIOCLINUX as u32 as u64,
        LINUX_FIOSETOWN,
        LINUX_SIOCSPGRP,
        libc::FIOASYNC as u32 as u64,
    ] {
        ioctl_rules.push(SeccompRule::new(vec![SeccompCondition::new(
            1,
            SeccompCmpArgLen::Dword,
            SeccompCmpOp::Eq,
            req,
        )?])?);
    }
    rules.insert(libc::SYS_ioctl, ioctl_rules);

    // Enforce a strict `SYS_socket` address-family allowlist (eliminating blacklist bypasses such
    // as `AF_SMC` transparent TCP fallback, `AF_TIPC`, `AF_PACKET`, `AF_VSOCK`, `AF_NETLINK`, etc.).
    let mut allowed_families: Vec<u64> = Vec::new();
    if landlock_v6_scoped {
        // Linux >= 6.12 natively isolates abstract Unix sockets via `Scope::AbstractUnixSocket`.
        allowed_families.push(libc::AF_UNIX as u64);
    }
    if allow_network {
        allowed_families.push(libc::AF_INET as u64);
        allowed_families.push(libc::AF_INET6 as u64);
    }
    if allowed_families.is_empty() {
        rules.insert(libc::SYS_socket, Vec::new());
    } else {
        let mut conds = Vec::with_capacity(allowed_families.len());
        for fam in allowed_families {
            conds.push(SeccompCondition::new(
                0,
                SeccompCmpArgLen::Dword,
                SeccompCmpOp::Ne,
                fam,
            )?);
        }
        rules.insert(libc::SYS_socket, vec![SeccompRule::new(conds)?]);
    }

    // Restrict `SYS_socketpair` to `AF_UNIX` on all kernels (blocking `AF_TIPC` etc.), and on
    // Linux < 6.12 also reject every non-`SOCK_STREAM` type (`SOCK_DGRAM`, `SOCK_SEQPACKET`, ...)
    // so the sandbox cannot sendto/connect/bind host abstract Unix sockets `\0...`.
    let mut socketpair_rules = vec![SeccompRule::new(vec![SeccompCondition::new(
        0,
        SeccompCmpArgLen::Dword,
        SeccompCmpOp::Ne,
        libc::AF_UNIX as u64,
    )?])?];
    if !landlock_v6_scoped {
        for sock_type in 0u64..=15 {
            if sock_type == libc::SOCK_STREAM as u64 {
                continue;
            }
            socketpair_rules.push(SeccompRule::new(vec![
                SeccompCondition::new(
                    0,
                    SeccompCmpArgLen::Dword,
                    SeccompCmpOp::Eq,
                    libc::AF_UNIX as u64,
                )?,
                SeccompCondition::new(
                    1,
                    SeccompCmpArgLen::Dword,
                    SeccompCmpOp::MaskedEq(0xF),
                    sock_type,
                )?,
            ])?);
        }
        if !allow_network {
            rules.insert(libc::SYS_bind, Vec::new());
        }
    }
    rules.insert(libc::SYS_socketpair, socketpair_rules);

    let filter: BpfProgram = SeccompFilter::new(
        rules,
        SeccompAction::Allow,
        SeccompAction::Errno(libc::EPERM as u32),
        std::env::consts::ARCH.try_into()?,
    )?
    .try_into()?;
    Ok(filter)
}

/// Deny Linux x32 ABI syscalls (`nr >= __X32_SYSCALL_BIT = 0x4000_0000`) on `x86_64` with `EPERM`
/// so a default-allow native-x86_64 seccomp filter cannot be bypassed on `CONFIG_X86_X32_ABI=y` kernels.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn build_linux_x32_deny_filter() -> seccompiler::BpfProgram {
    const BPF_LD_W_ABS: u16 = 0x20;
    const BPF_JMP_JGE_K: u16 = 0x35;
    const BPF_RET_K: u16 = 0x06;
    const X32_SYSCALL_BIT: u32 = 0x4000_0000;
    const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
    const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;

    vec![
        // A = seccomp_data.nr (byte offset 0)
        seccompiler::sock_filter {
            code: BPF_LD_W_ABS,
            jt: 0,
            jf: 0,
            k: 0,
        },
        // if A >= 0x4000_0000 { goto ERRNO } else { goto ALLOW }
        seccompiler::sock_filter {
            code: BPF_JMP_JGE_K,
            jt: 0,
            jf: 1,
            k: X32_SYSCALL_BIT,
        },
        seccompiler::sock_filter {
            code: BPF_RET_K,
            jt: 0,
            jf: 0,
            k: SECCOMP_RET_ERRNO | (libc::EPERM as u32),
        },
        seccompiler::sock_filter {
            code: BPF_RET_K,
            jt: 0,
            jf: 0,
            k: SECCOMP_RET_ALLOW,
        },
    ]
}

#[cfg(target_os = "linux")]
fn apply_linux_seccomp(
    allow_network: bool,
    landlock_v6_scoped: bool,
    pgid_isolated: bool,
    self_pid: Option<u32>,
) -> Result<()> {
    use eyre::WrapErr;

    #[cfg(target_arch = "x86_64")]
    {
        let x32_deny = build_linux_x32_deny_filter();
        seccompiler::apply_filter(&x32_deny).wrap_err("x32 seccomp filter installation failed")?;
    }

    let filter =
        build_linux_seccomp_filter(allow_network, landlock_v6_scoped, pgid_isolated, self_pid)?;
    seccompiler::apply_filter(&filter).wrap_err("seccomp filter installation failed")?;
    Ok(())
}

/// Strip Windows extended-length verbatim path prefix (`\\?\C:\...` -> `C:\...`,
/// `\\?\UNC\server\share` -> `\\server\share`) so `cmd.exe` and Win32 ACL helpers
/// receive a clean canonical path.
#[cfg(any(target_os = "windows", test))]
fn strip_windows_verbatim_prefix(path: &Path) -> PathBuf {
    let Some(raw) = path.to_str() else {
        return path.to_path_buf();
    };
    if let Some(unc_tail) = raw.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{unc_tail}"));
    }
    if let Some(drive_tail) = raw.strip_prefix(r"\\?\")
        && drive_tail.as_bytes().get(1) == Some(&b':')
    {
        return PathBuf::from(drive_tail);
    }
    path.to_path_buf()
}

/// Compute a deterministic workspace-scoped Windows AppContainer profile moniker
/// (`octos.ws.<slug>.<32-hex>`, always <= 54 chars and well within Windows' 64-char limit).
#[cfg(any(target_os = "windows", test))]
fn windows_appcontainer_profile_name(workspace: &Path) -> String {
    let clean = strip_windows_verbatim_prefix(workspace);
    let normalized = clean
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase();
    let trimmed = normalized.trim_end_matches('/');

    let slug_src = trimmed.rsplit('/').next().unwrap_or("");
    let slug: String = slug_src
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(12)
        .collect();
    let slug = if slug.is_empty() { "dir" } else { &slug };

    // Two independent 64-bit FNV-1a passes (forward + reverse with length) derive a stable
    // 128-bit profile identifier without cryptographic hashing crates.
    let bytes = trimmed.as_bytes();
    let mut hi: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hi ^= u64::from(b);
        hi = hi.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let mut lo: u64 = 0x8422_2325_cbf2_9ce4 ^ (bytes.len() as u64);
    for &b in bytes.iter().rev() {
        lo ^= u64::from(b);
        lo = lo.wrapping_mul(0x0000_0100_0000_01b3);
    }

    format!("octos.ws.{slug}.{hi:016x}{lo:016x}")
}

/// Build a scrubbed, case-insensitively sorted Windows environment block for AppContainer launch,
/// redirecting `TEMP`/`TMP`/`TMPDIR` to `scratch` when provided.
#[cfg(any(target_os = "windows", test))]
fn build_windows_container_env_from(
    vars: impl IntoIterator<Item = (OsString, OsString)>,
    scratch: Option<&Path>,
) -> Vec<(OsString, OsString)> {
    let mut env: Vec<(OsString, OsString)> = vars
        .into_iter()
        .filter(|(k, _)| {
            let Some(name) = k.to_str() else {
                return true;
            };
            if should_strip_env_for_mode(name, true) {
                return false;
            }
            if scratch.is_some()
                && (name.eq_ignore_ascii_case("TEMP")
                    || name.eq_ignore_ascii_case("TMP")
                    || name.eq_ignore_ascii_case("TMPDIR"))
            {
                return false;
            }
            true
        })
        .collect();

    if let Some(tmp) = scratch {
        let val = tmp.as_os_str().to_os_string();
        env.push((OsString::from("TEMP"), val.clone()));
        env.push((OsString::from("TMP"), val.clone()));
        env.push((OsString::from("TMPDIR"), val));
    }

    env.sort_by(|a, b| {
        a.0.to_string_lossy()
            .to_ascii_lowercase()
            .cmp(&b.0.to_string_lossy().to_ascii_lowercase())
    });
    env
}

/// Validate that a Windows AppContainer scratch directory is a dedicated subdirectory
/// beneath `temp_root` (never `temp_root` itself, drive root, or `%USERPROFILE%`) and
/// disjoint from `ws_dir` (case-insensitively).
#[cfg(any(target_os = "windows", test))]
fn validate_windows_scratch_path(
    candidate: &Path,
    ws_dir: &Path,
    temp_root: &Path,
) -> Option<PathBuf> {
    if candidate
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return None;
    }
    let clean_cand = strip_windows_verbatim_prefix(&canonicalize_lexical(candidate));
    let clean_ws = strip_windows_verbatim_prefix(&canonicalize_lexical(ws_dir));
    let clean_tmp = strip_windows_verbatim_prefix(&canonicalize_lexical(temp_root));

    let norm = |p: &Path| {
        p.to_string_lossy()
            .replace('\\', "/")
            .trim_end_matches('/')
            .to_ascii_lowercase()
    };
    let cand_norm = norm(&clean_cand);
    let ws_norm = norm(&clean_ws);
    let tmp_norm = norm(&clean_tmp);

    if cand_norm.is_empty() || tmp_norm.is_empty() {
        return None;
    }
    // Must be strictly beneath temp_root (not equal to temp_root itself).
    let rel_under_tmp = cand_norm.strip_prefix(&format!("{tmp_norm}/"))?;
    if rel_under_tmp.is_empty() || rel_under_tmp.split('/').any(|seg| seg == "..") {
        return None;
    }
    // Must be disjoint from workspace in both directions.
    let overlaps_ws = cand_norm == ws_norm
        || cand_norm.starts_with(&format!("{ws_norm}/"))
        || ws_norm.starts_with(&format!("{cand_norm}/"));
    if overlaps_ws {
        return None;
    }
    Some(clean_cand)
}

#[cfg(target_os = "windows")]
fn windows_scratch_dir(ws_dir: &Path) -> Option<PathBuf> {
    let base = std::env::temp_dir();
    for _ in 0..8 {
        let dir = base.join(unique_scratch_dirname(std::process::id()));
        match std::fs::create_dir(&dir) {
            Ok(()) => {
                let meta = std::fs::symlink_metadata(&dir).ok()?;
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return None;
                }
                let canon = strip_windows_verbatim_prefix(&dir.canonicalize().ok()?);
                return validate_windows_scratch_path(&canon, ws_dir, &base);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        }
    }
    None
}

#[cfg(target_os = "windows")]
fn probe_windows_appcontainer_usable() -> bool {
    if is_env_truthy("OCTOS_SANDBOX_DISABLE_APPCONTAINER") {
        return false;
    }
    static USABLE: OnceLock<bool> = OnceLock::new();
    *USABLE.get_or_init(|| {
        let Ok(exe) = std::env::current_exe() else {
            return false;
        };
        StdCommand::new(exe)
            .args([SANDBOX_HELPER_ARG, "--probe-windows"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

#[cfg(target_os = "windows")]
fn probe_windows_self() -> Result<()> {
    use eyre::WrapErr;

    let _profile = rappct::AppContainerProfile::ensure(
        "octos.probe",
        "octos-sandbox-probe",
        Some("octos Windows AppContainer capability probe"),
    )
    .wrap_err("failed to ensure Windows AppContainer probe profile")?;
    Ok(())
}

#[cfg(target_os = "windows")]
fn exec_windows_appcontainer(req: &HelperExecRequest) -> Result<i32> {
    use eyre::WrapErr;
    use rappct::acl::{self, AccessMask, ResourcePath};
    use rappct::launch::{JobLimits, LaunchOptions, StdioConfig, launch_in_container_with_io};
    use rappct::{AppContainerProfile, KnownCapability, SecurityCapabilitiesBuilder};

    let canon_ws = req.workspace.canonicalize().wrap_err_with(|| {
        format!(
            "failed to canonicalize workspace {}",
            req.workspace.display()
        )
    })?;
    let canon_cwd = req
        .cwd
        .canonicalize()
        .wrap_err_with(|| format!("failed to canonicalize cwd {}", req.cwd.display()))?;
    ensure!(
        canon_cwd.starts_with(&canon_ws),
        "shell working directory is outside the workspace"
    );

    let ws_dir = strip_windows_verbatim_prefix(&canon_ws);
    let cwd_dir = strip_windows_verbatim_prefix(&canon_cwd);

    let scratch_dir = if let Some(ref raw_scratch) = req.scratch {
        let meta = std::fs::symlink_metadata(raw_scratch)
            .wrap_err_with(|| format!("failed to inspect scratch dir {}", raw_scratch.display()))?;
        ensure!(
            !meta.file_type().is_symlink() && meta.is_dir(),
            "sandbox scratch dir must be a real directory"
        );
        let canon_scratch =
            strip_windows_verbatim_prefix(&raw_scratch.canonicalize().wrap_err_with(|| {
                format!(
                    "failed to canonicalize scratch dir {}",
                    raw_scratch.display()
                )
            })?);
        let temp_root = std::env::temp_dir();
        validate_windows_scratch_path(&canon_scratch, &ws_dir, &temp_root)
    } else {
        None
    };

    let profile_name = windows_appcontainer_profile_name(&ws_dir);
    let profile = AppContainerProfile::ensure(
        &profile_name,
        &format!("octos-sandbox-{profile_name}"),
        Some("octos workspace command sandbox"),
    )
    .wrap_err("failed to ensure Windows AppContainer profile")?;

    // Grant NTFS Modify rights (READ | WRITE | EXECUTE | DELETE | FILE_DELETE_CHILD)
    // without WRITE_DAC or WRITE_OWNER, strictly scoped to workspace and scratch.
    let rw_modify = AccessMask(
        AccessMask::FILE_GENERIC_READ.0 | AccessMask::FILE_GENERIC_WRITE.0 | 0x0001_0060,
    );
    acl::grant_to_package(
        ResourcePath::Directory(ws_dir.clone()),
        &profile.sid,
        rw_modify,
    )
    .wrap_err_with(|| format!("failed to grant AppContainer ACL on {}", ws_dir.display()))?;
    if let Some(ref scratch) = scratch_dir {
        acl::grant_to_package(
            ResourcePath::Directory(scratch.clone()),
            &profile.sid,
            rw_modify,
        )
        .wrap_err_with(|| format!("failed to grant AppContainer ACL on {}", scratch.display()))?;
    }

    let mut caps_builder = SecurityCapabilitiesBuilder::new(&profile.sid);
    if req.allow_network {
        caps_builder = caps_builder.with_known(&[KnownCapability::InternetClient]);
    }
    let caps = caps_builder
        .build()
        .wrap_err("failed to build Windows AppContainer security capabilities")?;

    let cmd_exe = req
        .shell
        .clone()
        .or_else(|| {
            std::env::var_os("ComSpec")
                .map(PathBuf::from)
                .filter(|p| p.is_file())
        })
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows\System32\cmd.exe"));

    let env = build_windows_container_env_from(std::env::vars_os(), scratch_dir.as_deref());
    let opts = LaunchOptions {
        exe: cmd_exe,
        cmdline: Some(format!("cmd.exe /C {}", req.command)),
        cwd: Some(cwd_dir),
        env: Some(env),
        stdio: StdioConfig::Pipe,
        join_job: Some(JobLimits {
            memory_bytes: None,
            cpu_rate_percent: None,
            kill_on_job_close: true,
        }),
        ..Default::default()
    };

    let mut child = launch_in_container_with_io(&caps, &opts)
        .wrap_err("failed to launch process in Windows AppContainer")?;

    if let Some(mut child_in) = child.stdin.take() {
        std::thread::spawn(move || {
            let mut stdin = std::io::stdin().lock();
            let _ = std::io::copy(&mut stdin, &mut child_in);
        });
    }
    let stdout_thread = child.stdout.take().map(|mut child_out| {
        std::thread::spawn(move || {
            let mut stdout = std::io::stdout().lock();
            let _ = std::io::copy(&mut child_out, &mut stdout);
            let _ = std::io::Write::flush(&mut stdout);
        })
    });
    let stderr_thread = child.stderr.take().map(|mut child_err| {
        std::thread::spawn(move || {
            let mut stderr = std::io::stderr().lock();
            let _ = std::io::copy(&mut child_err, &mut stderr);
            let _ = std::io::Write::flush(&mut stderr);
        })
    });

    let exit_code = child
        .wait(None)
        .wrap_err("failed to wait for Windows AppContainer child")?;

    if let Some(handle) = stdout_thread {
        let _ = handle.join();
    }
    if let Some(handle) = stderr_thread {
        let _ = handle.join();
    }

    Ok(exit_code as i32)
}

fn path_utf8(path: &Path) -> Result<&str> {
    let raw = path
        .to_str()
        .ok_or_else(|| eyre::eyre!("sandbox path must be valid UTF-8"))?;
    ensure!(
        !raw.chars().any(char::is_control),
        "sandbox path contains control characters"
    );
    Ok(raw)
}

fn sbpl_literal(path: &Path) -> Result<String> {
    let raw = path_utf8(path)?;
    Ok(format!(
        "\"{}\"",
        raw.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macos_sbpl_confines_writes_and_blocks_sensitive_dirs() {
        let ws = Path::new("/Users/dev/project \"one\"");
        let home = Path::new("/Users/dev");
        let tmp = Path::new("/var/folders/ab/cd/T");
        let sbpl = generate_macos_sbpl(ws, Some(home), Some(tmp)).unwrap();

        assert!(sbpl.contains("(version 1)"));
        assert!(sbpl.contains("(deny default)"));
        assert!(!sbpl.contains("(allow default)"));
        assert!(sbpl.contains("(deny network*)"));
        assert!(sbpl.contains("(allow signal (target self))"));
        assert!(!sbpl.contains("(allow mach-register)"));
        assert!(!sbpl.contains("(allow ipc-posix*)"));
        assert!(!sbpl.contains("(allow mach-lookup)\n"));
        assert!(sbpl.contains("(global-name \"com.apple.system.logger\")"));
        assert!(!sbpl.contains("pasteboard"));
        assert!(!sbpl.contains("(subpath \"/tmp\")"));
        assert!(!sbpl.contains("(subpath \"/private/tmp\")"));
        assert!(!sbpl.contains("(subpath \"/var/folders\")"));
        assert!(!sbpl.contains("(subpath \"/private/var/folders\")"));
        assert!(sbpl.contains("(subpath \"/Users/dev/project \\\"one\\\"\")"));
        assert!(sbpl.contains("/var/folders/ab/cd/T\""));
        assert!(sbpl.contains("(deny file-read* file-write* file-ioctl (literal \"/dev/tty\"))"));
        assert!(
            sbpl.contains(
                "(deny file-read* file-write* file-ioctl (regex #\"^/dev/tty[a-z0-9]+$\"))"
            )
        );
        assert!(!sbpl.contains("(allow file-write*\n  (subpath \"/Users/dev/project \\\"one\\\"\")\n  (literal \"/dev/null\")\n  (literal \"/dev/tty\")"));
        for rel in [
            ".octos",
            ".ssh",
            ".aws",
            ".gnupg",
            ".kube",
            ".docker",
            ".config/gh",
            ".config/gcloud",
            ".azure",
            "Library/Keychains",
        ] {
            assert!(
                sbpl.contains(&format!(
                    "(deny file-read* file-write* (subpath \"/Users/dev/{rel}\"))"
                )),
                "missing deny rule for {rel} in:\n{sbpl}"
            );
        }
    }

    #[test]
    fn macos_sbpl_rejects_untrusted_extra_temp_and_denies_canonicalized_sensitive_paths() {
        let ws = Path::new("/Users/dev/project");
        let home = Path::new("/Users/dev");
        for bad_tmp in [
            "/tmp",
            "/private/tmp",
            "/var/folders",
            "/private/var/folders",
            "/etc",
            "/",
            "/Users/dev",
            "/Users/dev/.ssh",
            "relative/tmp",
        ] {
            let sbpl = generate_macos_sbpl(ws, Some(home), Some(Path::new(bad_tmp))).unwrap();
            assert!(
                !sbpl.contains(&format!(
                    "(allow file-read* file-write* (subpath \"{bad_tmp}\"))"
                )),
                "untrusted extra_temp {bad_tmp} must not be granted:\n{sbpl}"
            );
        }

        // Symlinked $HOME and symlinked ~/.octos deny both raw and canonical paths.
        #[cfg(unix)]
        {
            let dir = tempfile::tempdir().unwrap();
            let real_home = dir.path().join("real-home");
            let secret_target = dir.path().join("real-octos-secret");
            let link_home = dir.path().join("link-home");
            std::fs::create_dir_all(&real_home).unwrap();
            std::fs::create_dir_all(&secret_target).unwrap();
            std::os::unix::fs::symlink(&real_home, &link_home).unwrap();
            std::os::unix::fs::symlink(&secret_target, real_home.join(".octos")).unwrap();

            let ws_dir = dir.path().join("ws");
            std::fs::create_dir_all(&ws_dir).unwrap();
            let sbpl = generate_macos_sbpl(&ws_dir, Some(&link_home), None).unwrap();
            let raw_lit = sbpl_literal(&link_home.join(".octos")).unwrap();
            let canon_lit = sbpl_literal(&secret_target.canonicalize().unwrap()).unwrap();
            assert!(sbpl.contains(&format!(
                "(deny file-read* file-write* (subpath {raw_lit}))"
            )));
            assert!(sbpl.contains(&format!(
                "(deny file-read* file-write* (subpath {canon_lit}))"
            )));
        }
    }

    #[test]
    fn sbpl_rejects_control_characters_in_paths() {
        let bad = Path::new("/tmp/ws\n(allow file-write*)");
        assert!(generate_macos_sbpl(bad, None, None).is_err());
    }

    #[test]
    fn env_scrubbing_strips_code_injection_and_heuristic_secrets() {
        for key in [
            "LD_PRELOAD",
            "LD_LIBRARY_PATH",
            "DYLD_INSERT_LIBRARIES",
            "DYLD_LIBRARY_PATH",
            "DYLD_FRAMEWORK_PATH",
            "NODE_OPTIONS",
            "PYTHONSTARTUP",
            "PYTHONPATH",
            "PERL5OPT",
            "RUBYOPT",
            "BASH_ENV",
            "ENV",
            "ZDOTDIR",
            "IFS",
            "GIT_SSH_COMMAND",
            "GIT_CONFIG_PARAMETERS",
            "GIT_CONFIG_COUNT",
            "GIT_CONFIG_KEY_0",
            "GIT_CONFIG_VALUE_0",
            "DEEPSEEK_API_KEY",
            "DATABASE_URL",
            "AWS_ACCESS_KEY_ID",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_SESSION_TOKEN",
            "CUSTOM_TOKEN",
            "APP_SECRET",
            "DB_PASSWORD",
            "PGPASSWD",
            "SSH_PRIVATE_KEY",
            "GCP_CREDENTIAL",
        ] {
            assert!(should_strip_env(key), "expected {key} to be stripped");
        }
        for safe in ["PATH", "HOME", "TERM", "LANG", "CARGO_HOME", "RUSTUP_HOME"] {
            assert!(!should_strip_env(safe), "expected {safe} to be preserved");
        }

        let mut cmd = Command::new("/bin/sh");
        strip_env_from(
            &mut cmd,
            [
                OsString::from("LD_PRELOAD"),
                OsString::from("LD_LIBRARY_PATH"),
                OsString::from("PYTHONPATH"),
                OsString::from("DEEPSEEK_API_KEY"),
                OsString::from("GIT_CONFIG_KEY_0"),
                OsString::from("PATH"),
            ],
            true,
        );
        let removed: Vec<String> = cmd
            .as_std()
            .get_envs()
            .filter(|(_, v)| v.is_none())
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        assert!(removed.contains(&"LD_PRELOAD".to_string()));
        assert!(removed.contains(&"LD_LIBRARY_PATH".to_string()));
        assert!(removed.contains(&"PYTHONPATH".to_string()));
        assert!(removed.contains(&"DEEPSEEK_API_KEY".to_string()));
        assert!(removed.contains(&"GIT_CONFIG_KEY_0".to_string()));
        assert!(!removed.contains(&"PATH".to_string()));
    }

    #[test]
    fn bypass_mode_preserves_runtime_path_vars_while_stripping_injection_and_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let cmd = build_command("echo ok", dir.path(), dir.path(), false).unwrap();
        let removed: Vec<String> = cmd
            .as_std()
            .get_envs()
            .filter(|(_, v)| v.is_none())
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();

        // Runtime library/package paths remain available in sandbox=false bypass mode.
        for preserved in [
            "LD_LIBRARY_PATH",
            "PYTHONPATH",
            "RUBYLIB",
            "NODE_OPTIONS",
            "JAVA_TOOL_OPTIONS",
        ] {
            assert!(
                !should_strip_env_for_mode(preserved, false),
                "expected {preserved} to be preserved when sandbox=false"
            );
            assert!(
                !removed.contains(&preserved.to_string()),
                "bypass direct_shell must not remove {preserved}"
            );
            assert!(
                should_strip_env_for_mode(preserved, true),
                "expected {preserved} to still be stripped when sandbox=true"
            );
            assert!(
                is_code_injection_env(preserved),
                "expected {preserved} to still be blocked for MCP stdio"
            );
        }

        // Explicit code-injection vars and secrets are still stripped even in sandbox=false.
        for always_stripped in [
            "LD_PRELOAD",
            "DYLD_INSERT_LIBRARIES",
            "BASH_ENV",
            "ENV",
            "IFS",
            "ZDOTDIR",
            "PYTHONSTARTUP",
            "GIT_SSH_COMMAND",
            "GIT_CONFIG_PARAMETERS",
            "GIT_CONFIG_COUNT",
            "OPENAI_API_KEY",
            "DATABASE_URL",
        ] {
            assert!(
                should_strip_env_for_mode(always_stripped, false),
                "expected {always_stripped} to be stripped when sandbox=false"
            );
            assert!(
                removed.contains(&always_stripped.to_string()),
                "bypass direct_shell must still remove {always_stripped}"
            );
        }
        assert!(should_strip_env_for_mode("DEEPSEEK_API_KEY", false));
        assert!(should_strip_env_for_mode("GIT_CONFIG_KEY_0", false));
        assert!(should_strip_env_for_mode("GIT_CONFIG_VALUE_0", false));

        // Explicit CLI unrestricted bypass (`sandbox=false, unrestricted_host=true`) preserves
        // container/application env vars while still stripping Octos & LLM credentials.
        for preserved in [
            "DATABASE_URL",
            "PGPASSWORD",
            "MYSQL_PASSWORD",
            "VNC_PASSWORD",
            "WORKSTATION_ACCESS_TOKEN",
            "TOKENIZERS_PARALLELISM",
            "BASH_ENV",
            "LD_LIBRARY_PATH",
        ] {
            assert!(
                !should_strip_env_unrestricted(preserved),
                "unrestricted CLI bypass must preserve {preserved}"
            );
        }
        for stripped in [
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            "DEEPSEEK_API_KEY",
            "OPENROUTER_API_KEY",
            "GEMINI_API_KEY",
            "GOOGLE_API_KEY",
            "OASP_API_KEY",
            "GAAC_API_KEY",
            "NODECODE_API_KEY",
            "HOPSCOTCH_API_KEY",
            "MARTLLM_API_KEY",
            "TRUSTEDROUTER_API_KEY",
            "SCROKROAD_API_KEY",
            "AIAPI_NETWORK_API_KEY",
            "OCTOS_API_KEY",
            "OCTOS_ADMIN_TOKEN",
            "OCTOS_MASTER_KEY",
            "OCTOS_CUSTOM_SECRET",
        ] {
            assert!(
                should_strip_env_unrestricted(stripped),
                "unrestricted CLI bypass must still strip {stripped}"
            );
        }
        let (unrestricted_cmd, _) =
            build_command_with_policy("echo ok", dir.path(), dir.path(), false, true).unwrap();
        let unrestricted_removed: Vec<String> = unrestricted_cmd
            .as_std()
            .get_envs()
            .filter(|(_, v)| v.is_none())
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        assert!(!unrestricted_removed.contains(&"DATABASE_URL".to_string()));
        assert!(!unrestricted_removed.contains(&"BASH_ENV".to_string()));
        assert!(unrestricted_removed.contains(&"ANTHROPIC_API_KEY".to_string()));
        assert!(unrestricted_removed.contains(&"OCTOS_ADMIN_TOKEN".to_string()));
    }

    #[test]
    fn shell_selection_falls_back_to_sh_when_bash_absent() {
        assert_eq!(select_shell(true), "/bin/bash");
        assert_eq!(select_shell(false), "/bin/sh");
    }

    #[test]
    fn bwrap_args_bind_workspace_rw_and_reject_outside_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        std::fs::create_dir_all(&sub).unwrap();

        let args = build_bwrap_args(dir.path(), &sub, "echo hi").unwrap();
        assert!(args.contains(&"--unshare-all".to_string()));
        assert!(args.contains(&"--die-with-parent".to_string()));
        assert!(args.contains(&"--bind".to_string()));
        assert!(args.contains(&dir.path().to_string_lossy().to_string()));
        assert!(args.contains(&sub.to_string_lossy().to_string()));
        assert!(args.ends_with(&[
            "--".into(),
            preferred_shell().into(),
            "-c".into(),
            "echo hi".into()
        ]));

        // Outside cwd rejected
        let other = tempfile::tempdir().unwrap();
        assert!(build_bwrap_args(dir.path(), other.path(), "echo hi").is_err());
    }

    #[test]
    fn bypass_mode_passes_through_without_sandbox_wrapper() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(active_mode(false), SandboxMode::Bypass);
        let cmd = build_command("echo ok", dir.path(), dir.path(), false).unwrap();
        let prog = cmd.as_std().get_program().to_string_lossy().to_string();
        #[cfg(windows)]
        {
            assert!(
                prog.eq_ignore_ascii_case("cmd") || prog.eq_ignore_ascii_case("cmd.exe"),
                "unexpected windows bypass shell: {prog}"
            );
            let args: Vec<String> = cmd
                .as_std()
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            assert_eq!(args, vec!["/C", "echo ok"]);
        }
        #[cfg(not(windows))]
        {
            assert!(prog.ends_with("bash") || prog.ends_with("sh"));
        }
    }

    #[test]
    fn helper_args_roundtrip_and_reject_invalid_invocations() {
        // Probe flags
        assert_eq!(
            parse_helper_args([OsString::from("--probe-linux")]).unwrap(),
            HelperRequest::ProbeLinux
        );
        assert_eq!(
            parse_helper_args([OsString::from("--probe-windows")]).unwrap(),
            HelperRequest::ProbeWindows
        );
        assert!(
            parse_helper_args([
                OsString::from("--probe-linux"),
                OsString::from("--probe-windows"),
            ])
            .is_err()
        );
        assert!(
            parse_helper_args([
                OsString::from("--probe-linux"),
                OsString::from("--workspace"),
                OsString::from("/tmp/ws"),
            ])
            .is_err()
        );

        // Full exec args roundtrip
        let ws = Path::new("/work/repo");
        let cwd = Path::new("/work/repo/sub");
        let scratch = Path::new("/tmp/octos-sandbox-42");
        let shell = Path::new("/bin/bash");
        let built = build_helper_exec_args(
            ws,
            cwd,
            Some(scratch),
            Some(shell),
            true,
            "echo 'hello --world'",
        )
        .unwrap();
        assert_eq!(built[0], OsString::from(SANDBOX_HELPER_ARG));

        let parsed = parse_helper_args(built.into_iter().skip(1)).unwrap();
        assert_eq!(
            parsed,
            HelperRequest::Exec(HelperExecRequest {
                workspace: ws.to_path_buf(),
                cwd: cwd.to_path_buf(),
                scratch: Some(scratch.to_path_buf()),
                shell: Some(shell.to_path_buf()),
                allow_network: true,
                command: "echo 'hello --world'".to_string(),
            })
        );

        // Reject outside cwd in build_helper_exec_args
        assert!(
            build_helper_exec_args(
                Path::new("/work/repo"),
                Path::new("/work/other"),
                None,
                None,
                false,
                "echo hi",
            )
            .is_err()
        );
        // Reject control characters in paths
        assert!(
            build_helper_exec_args(
                Path::new("/work/repo\n"),
                Path::new("/work/repo\n"),
                None,
                None,
                false,
                "echo hi",
            )
            .is_err()
        );

        // Reject malformed helper argv
        for bad in [
            vec!["--workspace", "/w", "--", "echo hi"], // missing --cwd
            vec!["--cwd", "/w", "--", "echo hi"],       // missing --workspace
            vec!["--workspace", "/w", "--cwd", "/w"],   // missing --
            vec!["--workspace", "/w", "--cwd", "/w", "--"], // missing command
            vec!["--workspace", "/w", "--cwd", "/w", "--", "a", "b"], // extra trailing args
            vec!["--unknown", "--workspace", "/w", "--cwd", "/w", "--", "a"],
            vec!["--workspace"],
        ] {
            assert!(
                parse_helper_args(bad.iter().map(OsString::from)).is_err(),
                "expected error for malformed helper args: {bad:?}"
            );
        }
    }

    #[test]
    fn landlock_plan_excludes_home_and_handles_tmp_overlap() {
        let home = Path::new("/home/dev");
        let ws = Path::new("/home/dev/project");
        let scratch = Path::new("/tmp/octos-sandbox-999");

        let plan = plan_landlock_paths(ws, Some(scratch), Some(home));
        assert!(plan.ro_paths.contains(&PathBuf::from("/usr")));
        assert!(plan.ro_paths.contains(&PathBuf::from("/bin")));
        assert!(plan.ro_paths.contains(&PathBuf::from("/etc")));
        assert!(!plan.ro_paths.contains(&PathBuf::from("/proc")));
        assert!(plan.ro_paths.contains(&PathBuf::from("/dev")));
        assert!(plan.ro_paths.contains(&PathBuf::from("/opt")));
        assert!(plan.ro_paths.contains(&PathBuf::from("/nix")));
        assert!(!plan.ro_paths.contains(&PathBuf::from("/home")));
        assert!(!plan.ro_paths.contains(&home.to_path_buf()));
        assert!(!plan.ro_paths.contains(&PathBuf::from("/tmp")));
        assert!(!plan.ro_paths.contains(&PathBuf::from("/var/tmp")));
        assert!(plan.rw_device_paths.contains(&PathBuf::from("/dev/null")));
        assert!(plan.rw_device_paths.contains(&PathBuf::from("/dev/zero")));
        assert!(!plan.rw_device_paths.contains(&PathBuf::from("/dev/tty")));
        assert!(
            plan.ro_device_paths
                .contains(&PathBuf::from("/dev/urandom"))
        );
        assert!(plan.ro_device_paths.contains(&PathBuf::from("/dev/random")));
        assert_eq!(plan.rw_workspace, canonicalize_lexical(ws));
        assert_eq!(plan.rw_scratch, Some(canonicalize_lexical(scratch)));

        // Workspace inside /tmp: dedicated sibling scratch under /tmp is allowed,
        // while broad /tmp itself is rejected.
        let tmp_ws = Path::new("/tmp/octos-ws-test");
        let tmp_plan = plan_landlock_paths(tmp_ws, Some(scratch), Some(home));
        assert_eq!(tmp_plan.rw_scratch, Some(canonicalize_lexical(scratch)));
        assert_eq!(
            plan_landlock_paths(tmp_ws, Some(Path::new("/tmp")), Some(home)).rw_scratch,
            None
        );

        // Untrusted scratch paths are rejected.
        for bad in [
            "/",
            "/tmp",
            "/var/tmp",
            "/etc",
            "/home/dev",
            "/home/dev/.ssh",
            "/home/dev/project",
            "/home/dev/project/sub",
            "relative/scratch",
            "/tmp/../etc/evil",
        ] {
            assert_eq!(
                validate_linux_scratch_path(Path::new(bad), ws, Some(home)),
                None,
                "expected bad scratch path {bad} to be rejected"
            );
        }

        // TMPDIR inside $HOME is ignored in favor of a randomized per-invocation scratch dir under /tmp.
        let chosen_a =
            plan_linux_scratch_candidate(ws, Some(Path::new("/home/dev/tmp")), Some(home), 77)
                .unwrap();
        let chosen_b =
            plan_linux_scratch_candidate(ws, Some(Path::new("/home/dev/tmp")), Some(home), 77)
                .unwrap();
        assert!(!chosen_a.starts_with(home));
        assert!(
            chosen_a
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("octos-sb-77-"))
        );
        assert_ne!(chosen_a, chosen_b);

        // When workspace IS /tmp, candidate under /tmp is rejected because it overlaps workspace.
        let ws_is_tmp = Path::new("/tmp");
        let chosen_for_tmp =
            plan_linux_scratch_candidate(ws_is_tmp, Some(Path::new("/tmp")), Some(home), 88);
        if let Some(ref c) = chosen_for_tmp {
            let canon_tmp = canonicalize_lexical(ws_is_tmp);
            assert!(!c.starts_with(&canon_tmp) && !canon_tmp.starts_with(c));
        }
    }

    #[test]
    fn sandbox_mode_resolution_precedence_and_fallback() {
        // Linux: bwrap -> landlock -> fail-closed by default (Unavailable), FallbackHost only if !strict
        assert_eq!(
            resolve_linux_mode(true, true, true),
            SandboxMode::LinuxBwrap
        );
        assert_eq!(
            resolve_linux_mode(true, false, true),
            SandboxMode::LinuxBwrap
        );
        assert_eq!(
            resolve_linux_mode(false, true, true),
            SandboxMode::LinuxLandlock
        );
        assert_eq!(
            resolve_linux_mode(false, false, true),
            SandboxMode::Unavailable
        );
        assert_eq!(
            resolve_linux_mode(false, false, false),
            SandboxMode::FallbackHost
        );

        // Windows: AppContainer -> Unavailable (strict) or FallbackHost (!strict)
        assert_eq!(
            resolve_windows_mode(true, true),
            SandboxMode::WindowsAppContainer
        );
        assert_eq!(resolve_windows_mode(false, true), SandboxMode::Unavailable);
        assert_eq!(
            resolve_windows_mode(false, false),
            SandboxMode::FallbackHost
        );

        // Strict sandbox defaults to fail-closed unless explicitly opted out.
        assert!(parse_strict_sandbox(None));
        assert!(parse_strict_sandbox(Some("")));
        assert!(parse_strict_sandbox(Some("1")));
        assert!(parse_strict_sandbox(Some("true")));
        assert!(parse_strict_sandbox(Some("unexpected")));
        assert!(!parse_strict_sandbox(Some("0")));
        assert!(!parse_strict_sandbox(Some("false")));
        assert!(!parse_strict_sandbox(Some("FALSE")));
        assert!(!parse_strict_sandbox(Some(" no ")));
        assert!(!parse_strict_sandbox(Some("off")));

        assert!(ensure_sandbox_fallback_allowed(true, "bwrap or landlock").is_err());
        assert!(ensure_sandbox_fallback_allowed(false, "bwrap or landlock").is_ok());
    }

    #[test]
    fn windows_appcontainer_helpers_name_paths_and_env_cleanly() {
        // Verbatim prefix stripping
        assert_eq!(
            strip_windows_verbatim_prefix(Path::new(r"\\?\C:\Users\dev\repo")),
            PathBuf::from(r"C:\Users\dev\repo")
        );
        assert_eq!(
            strip_windows_verbatim_prefix(Path::new(r"\\?\UNC\server\share\repo")),
            PathBuf::from(r"\\server\share\repo")
        );
        assert_eq!(
            strip_windows_verbatim_prefix(Path::new(r"C:\work\repo")),
            PathBuf::from(r"C:\work\repo")
        );

        // Deterministic, case-insensitive, <= 64-char AppContainer profile names
        let p1 = windows_appcontainer_profile_name(Path::new(r"\\?\C:\Users\Dev\My-Repo\"));
        let p2 = windows_appcontainer_profile_name(Path::new(r"c:/users/dev/my-repo"));
        assert_eq!(p1, p2);
        assert!(p1.starts_with("octos.ws.myrepo."));
        assert!(p1.len() <= 64, "profile name too long: {p1}");
        assert!(
            p1.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.'),
            "invalid chars in profile name: {p1}"
        );

        // Distinct workspaces sharing a long prefix get distinct <= 64-char profile names
        let long_a = format!(r"C:\{}\repo-a", "very-long-segment/".repeat(12));
        let long_b = format!(r"C:\{}\repo-b", "very-long-segment/".repeat(12));
        let pa = windows_appcontainer_profile_name(Path::new(&long_a));
        let pb = windows_appcontainer_profile_name(Path::new(&long_b));
        assert_ne!(pa, pb);
        assert!(pa.len() <= 64);
        assert!(pb.len() <= 64);

        // Scratch validation
        let temp_root = Path::new(r"C:\Users\dev\AppData\Local\Temp");
        let ws = Path::new(r"C:\Users\dev\repo");
        assert!(
            validate_windows_scratch_path(
                Path::new(r"C:\Users\dev\AppData\Local\Temp\octos-sandbox-123"),
                ws,
                temp_root
            )
            .is_some()
        );
        for bad in [
            r"C:\Users\dev\AppData\Local\Temp",
            r"C:\Users\dev",
            r"C:\Users\dev\repo",
            r"C:\Windows",
            r"C:\",
        ] {
            assert_eq!(
                validate_windows_scratch_path(Path::new(bad), ws, temp_root),
                None,
                "expected bad windows scratch path {bad} to be rejected"
            );
        }

        // Container env scrubbing, TEMP/TMP/TMPDIR redirection, and case-insensitive sorting
        let env = build_windows_container_env_from(
            [
                (
                    OsString::from("OPENAI_API_KEY"),
                    OsString::from("sk-secret"),
                ),
                (OsString::from("LD_PRELOAD"), OsString::from("evil.so")),
                (
                    OsString::from("NODE_OPTIONS"),
                    OsString::from("--require x"),
                ),
                (OsString::from("Temp"), OsString::from(r"C:\old\temp")),
                (OsString::from("SystemRoot"), OsString::from(r"C:\Windows")),
                (
                    OsString::from("PATH"),
                    OsString::from(r"C:\Windows\System32"),
                ),
            ],
            Some(Path::new(r"C:\Temp\octos-sandbox-9")),
        );
        let keys: Vec<String> = env
            .iter()
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        assert!(!keys.iter().any(|k| k == "OPENAI_API_KEY"));
        assert!(!keys.iter().any(|k| k == "LD_PRELOAD"));
        assert!(!keys.iter().any(|k| k == "NODE_OPTIONS"));
        assert_eq!(
            keys.iter()
                .filter(|k| k.eq_ignore_ascii_case("TEMP"))
                .count(),
            1
        );
        assert!(
            env.iter()
                .any(|(k, v)| { k == "TEMP" && v == &OsString::from(r"C:\Temp\octos-sandbox-9") })
        );
        assert!(
            env.iter()
                .any(|(k, v)| { k == "TMP" && v == &OsString::from(r"C:\Temp\octos-sandbox-9") })
        );
        assert!(
            env.iter().any(|(k, v)| {
                k == "TMPDIR" && v == &OsString::from(r"C:\Temp\octos-sandbox-9")
            })
        );
        assert!(keys.contains(&"SystemRoot".to_string()));
        assert!(keys.contains(&"PATH".to_string()));
        // Verify case-insensitive sorted order required by Win32 CREATE_UNICODE_ENVIRONMENT.
        let lowered: Vec<String> = keys.iter().map(|k| k.to_ascii_lowercase()).collect();
        let mut sorted = lowered.clone();
        sorted.sort();
        assert_eq!(lowered, sorted);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_seccomp_filter_compiles_with_hardened_syscalls_and_socket_blocking() {
        let blocked = blocked_syscalls();
        for sc in [
            libc::SYS_add_key,
            libc::SYS_bpf,
            libc::SYS_delete_module,
            libc::SYS_finit_module,
            libc::SYS_init_module,
            libc::SYS_io_uring_setup,
            libc::SYS_kexec_load,
            libc::SYS_keyctl,
            libc::SYS_mount,
            libc::SYS_open_by_handle_at,
            libc::SYS_perf_event_open,
            libc::SYS_pidfd_open,
            libc::SYS_pidfd_send_signal,
            libc::SYS_pivot_root,
            libc::SYS_process_vm_readv,
            libc::SYS_process_vm_writev,
            libc::SYS_ptrace,
            libc::SYS_reboot,
            libc::SYS_request_key,
            libc::SYS_rt_sigqueueinfo,
            libc::SYS_rt_tgsigqueueinfo,
            libc::SYS_setns,
            libc::SYS_tkill,
            libc::SYS_umount2,
            libc::SYS_unshare,
            libc::SYS_userfaultfd,
        ] {
            assert!(
                blocked.contains(&sc),
                "blocked_syscalls missing hardened syscall {sc}"
            );
        }
        let no_net_pre612 = build_linux_seccomp_filter(false, false, true, Some(5678))
            .expect("seccomp BPF (<6.12 no-net) must compile");
        let with_net_pre612 = build_linux_seccomp_filter(true, false, true, Some(5678))
            .expect("seccomp BPF (<6.12 net) must compile");
        let no_net_pre612_unisolated = build_linux_seccomp_filter(false, false, false, Some(5678))
            .expect("seccomp BPF (<6.12 unisolated) must compile");
        let no_net_v6 = build_linux_seccomp_filter(false, true, true, Some(5678))
            .expect("seccomp BPF (>=6.12 no-net) must compile");
        let with_net_v6 = build_linux_seccomp_filter(true, true, true, Some(5678))
            .expect("seccomp BPF (>=6.12 net) must compile");
        assert!(!no_net_pre612.is_empty());
        assert!(!with_net_pre612.is_empty());
        assert!(!no_net_pre612_unisolated.is_empty());
        assert!(!no_net_v6.is_empty());
        assert!(!with_net_v6.is_empty());
    }

    #[tokio::test]
    async fn sandboxed_command_runs_inside_workspace_on_current_host() {
        let dir = tempfile::tempdir().unwrap();
        match active_mode(true) {
            SandboxMode::Unavailable => {
                let err = build_command("echo hello-sandbox", dir.path(), dir.path(), true)
                    .expect_err("strict sandbox must fail closed when no backend is available");
                assert!(err.to_string().contains("OCTOS_SANDBOX_STRICT=0"), "{err}");
            }
            _ => {
                let mut cmd =
                    build_command("echo hello-sandbox", dir.path(), dir.path(), true).unwrap();
                let out = cmd.output().await.unwrap();
                assert!(
                    out.status.success(),
                    "stderr: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "hello-sandbox");
            }
        }
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn macos_sandbox_blocks_octos_read_outside_writes_and_network() {
        let ws = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let fake_home = tempfile::tempdir().unwrap();
        let octos_dir = fake_home.path().join(".octos");
        std::fs::create_dir_all(&octos_dir).unwrap();
        let secret_file = octos_dir.join("secret.txt");
        std::fs::write(&secret_file, "top-secret").unwrap();

        // 1. Standard workspace commands (`sh`, `ls`, `cat`, `git`) succeed inside workspace.
        let mut ok_cmd = build_command(
            "echo ok > inside.txt && cat inside.txt && ls inside.txt >/dev/null && git init -q && git status -s",
            ws.path(),
            ws.path(),
            true,
        )
        .unwrap();
        let ok_out = ok_cmd.output().await.unwrap();
        assert!(
            ok_out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&ok_out.stderr)
        );
        let stdout = String::from_utf8_lossy(&ok_out.stdout);
        assert!(stdout.contains("ok"), "{stdout}");
        assert!(stdout.contains("inside.txt"), "{stdout}");

        // 2. Writing outside workspace (both /tmp and sibling tempdir) is denied.
        let escape_sibling = outside.path().join("escape.txt");
        let mut write_sibling = build_command(
            &format!("touch '{}'", escape_sibling.display()),
            ws.path(),
            ws.path(),
            true,
        )
        .unwrap();
        assert!(!write_sibling.output().await.unwrap().status.success());
        assert!(!escape_sibling.exists());

        let mut write_tmp = build_command(
            &format!("touch '/tmp/octos-sbpl-escape-{}'", std::process::id()),
            ws.path(),
            ws.path(),
            true,
        )
        .unwrap();
        assert!(!write_tmp.output().await.unwrap().status.success());

        // 3. Reading ~/.octos is denied (both via explicit profile and real HOME if present).
        let profile = generate_macos_sbpl(
            &ws.path().canonicalize().unwrap(),
            Some(fake_home.path()),
            None,
        )
        .unwrap();
        let read_octos = Command::new("/usr/bin/sandbox-exec")
            .args([
                "-p",
                &profile,
                "--",
                "/bin/sh",
                "-c",
                &format!("cat '{}'", secret_file.display()),
            ])
            .current_dir(ws.path())
            .output()
            .await
            .unwrap();
        assert!(!read_octos.status.success());
        assert!(!String::from_utf8_lossy(&read_octos.stdout).contains("top-secret"));

        if let Some(real_home) = std::env::var_os("HOME").map(PathBuf::from)
            && real_home.join(".octos").exists()
        {
            let mut real_octos = build_command(
                &format!("ls '{}'", real_home.join(".octos").display()),
                ws.path(),
                ws.path(),
                true,
            )
            .unwrap();
            assert!(!real_octos.output().await.unwrap().status.success());
        }

        // 4. Outbound network is denied (test against local TCP listener for determinism).
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut net_cmd = build_command(
            &format!("/usr/bin/nc -z -w 2 127.0.0.1 {port}"),
            ws.path(),
            ws.path(),
            true,
        )
        .unwrap();
        let net_out = net_cmd.output().await.unwrap();
        assert!(
            !net_out.status.success(),
            "expected sandbox to block network connection to 127.0.0.1:{port}"
        );
    }
}

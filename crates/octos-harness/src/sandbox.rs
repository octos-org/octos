//! Cross-platform command sandbox for `exec_command`:
//! - Linux: `bwrap` (bubblewrap) mount/namespace isolation (RO system dirs, RW workspace root, tmpfs `/tmp`).
//!   Probes unprivileged `bwrap` usability once; degrades cleanly if unavailable unless `OCTOS_SANDBOX_STRICT=1`.
//! - macOS: `/usr/bin/sandbox-exec` (Seatbelt SBPL, `(deny default)`) confining writes to workspace + a
//!   validated scoped temp dir, blocking network and cross-process signals, and denying read/write access
//!   to sensitive credential directories (`~/.octos`, `~/.ssh`, `~/.aws`, `~/.gnupg`, etc.).
//! - `sandbox = false`: direct pass-through with zero sandbox overhead (for SWE-bench / `--dangerously-bypass-*`).

#[cfg(target_os = "linux")]
use std::process::Command as StdCommand;
#[cfg(target_os = "linux")]
use std::sync::OnceLock;
use std::{
    ffi::OsString,
    path::{Component, Path, PathBuf},
};

use eyre::{Result, bail, ensure};
use tokio::process::Command;

/// Secret environment variables always stripped from spawned agent shells.
pub const STRIPPED_ENV_KEYS: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "OPENAI_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "OASP_API_KEY",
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

/// Active command execution strategy selected for a shell invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxMode {
    Bypass,
    LinuxBwrap,
    MacosSeatbelt,
    FallbackHost,
}

/// Build a `tokio::process::Command` for `script` under `root`/`cwd`.
pub fn build_command(script: &str, root: &Path, cwd: &Path, sandbox: bool) -> Result<Command> {
    if !sandbox {
        return Ok(direct_shell(script, cwd, false));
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
            return Ok(cmd);
        }
        if strict {
            bail!(
                "sandbox=true requires working bubblewrap (`bwrap`) with unprivileged user namespaces (set OCTOS_SANDBOX_STRICT=0 or --dangerously-bypass-approvals-and-sandbox to fall back)"
            );
        }
        warn_sandbox_fallback(
            "bubblewrap (`bwrap`) is unavailable or lacks unprivileged user namespaces",
        );
        Ok(direct_shell(script, &canon_cwd, true))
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
            return Ok(cmd);
        }
        if strict {
            bail!("sandbox=true requires /usr/bin/sandbox-exec on macOS");
        }
        warn_sandbox_fallback("/usr/bin/sandbox-exec is unavailable on macOS");
        Ok(direct_shell(script, &canon_cwd, true))
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        if strict {
            bail!("command sandboxing is not supported on this platform");
        }
        warn_sandbox_fallback("command sandboxing is not supported on this platform");
        Ok(direct_shell(script, &canon_cwd, true))
    }
}

/// Inspect which sandbox mode will be used on the current host when `sandbox` is requested.
pub fn active_mode(sandbox: bool) -> SandboxMode {
    if !sandbox {
        return SandboxMode::Bypass;
    }
    #[cfg(target_os = "linux")]
    {
        if probe_bwrap_usable() {
            SandboxMode::LinuxBwrap
        } else {
            SandboxMode::FallbackHost
        }
    }
    #[cfg(target_os = "macos")]
    {
        if Path::new("/usr/bin/sandbox-exec").is_file() {
            SandboxMode::MacosSeatbelt
        } else {
            SandboxMode::FallbackHost
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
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
         (allow process-info*)\n\
         (allow sysctl-read)\n\
         (allow mach-lookup)\n\
         (allow mach-register)\n\
         (allow ipc-posix*)\n\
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
           (literal \"/dev/tty\")\n\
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

    // Explicit last-match-wins denies for system keychains and sensitive credential stores
    // under $HOME (emitting both raw and canonicalized paths to close symlink bypasses).
    profile.push_str("(deny file-read* file-write* (subpath \"/Library/Keychains\"))\n");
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
pub(crate) fn is_code_injection_env(name: &str) -> bool {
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

fn warn_sandbox_fallback(reason: &str) {
    eprintln!(
        "warning: sandbox=true requested but {reason}; falling back to unsandboxed shell (set OCTOS_SANDBOX_STRICT=1 to fail closed)"
    );
}

fn direct_shell(script: &str, cwd: &Path, confined: bool) -> Command {
    let shell_bin = if cfg!(unix) { preferred_shell() } else { "sh" };
    let mut command = Command::new(shell_bin);
    command.arg("-c").arg(script).current_dir(cwd);
    strip_env(&mut command, confined);
    command
}

fn strip_env(command: &mut Command, confined: bool) {
    strip_env_from(command, std::env::vars_os().map(|(key, _)| key), confined);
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
    let dir = base.join(format!("octos-sandbox-{}", std::process::id()));
    if canonicalize_lexical(&dir).starts_with(canon_ws) {
        return None;
    }
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    builder.create(&dir).ok()?;
    let meta = std::fs::symlink_metadata(&dir).ok()?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return None;
    }
    let canon = dir.canonicalize().ok()?;
    if canon.starts_with(canon_ws) {
        return None;
    }
    validated_extra_temp(&canon, canon_ws, home_dir)
}

fn is_strict_sandbox() -> bool {
    matches!(
        std::env::var("OCTOS_SANDBOX_STRICT").as_deref(),
        Ok("1" | "true" | "TRUE" | "yes")
    )
}

#[cfg(target_os = "linux")]
fn probe_bwrap_usable() -> bool {
    static USABLE: OnceLock<bool> = OnceLock::new();
    *USABLE.get_or_init(|| {
        StdCommand::new("bwrap")
            .args(["--unshare-all", "--ro-bind", "/", "/", "--", "/bin/true"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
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
        assert!(!sbpl.contains("(subpath \"/tmp\")"));
        assert!(!sbpl.contains("(subpath \"/private/tmp\")"));
        assert!(!sbpl.contains("(subpath \"/var/folders\")"));
        assert!(!sbpl.contains("(subpath \"/private/var/folders\")"));
        assert!(sbpl.contains("(subpath \"/Users/dev/project \\\"one\\\"\")"));
        assert!(sbpl.contains("/var/folders/ab/cd/T\""));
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
        assert!(prog.ends_with("bash") || prog.ends_with("sh"));
    }

    #[tokio::test]
    async fn sandboxed_command_runs_inside_workspace_on_current_host() {
        let dir = tempfile::tempdir().unwrap();
        let mut cmd = build_command("echo hello-sandbox", dir.path(), dir.path(), true).unwrap();
        let out = cmd.output().await.unwrap();
        assert!(
            out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "hello-sandbox");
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

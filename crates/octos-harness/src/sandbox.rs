//! Cross-platform command sandbox for `exec_command`:
//! - Linux: `bwrap` (bubblewrap) mount/namespace isolation (RO system dirs, RW workspace root, tmpfs `/tmp`).
//!   Probes unprivileged `bwrap` usability once; degrades cleanly if unavailable unless `OCTOS_SANDBOX_STRICT=1`.
//! - macOS: `/usr/bin/sandbox-exec` (Seatbelt SBPL) confining writes to workspace + temp dirs and
//!   denying read/write access to sensitive credential directories (`~/.ssh`, `~/.aws`, `~/.gnupg`, etc.).
//! - `sandbox = false`: direct pass-through with zero sandbox overhead (for SWE-bench / `--dangerously-bypass-*`).

use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::process::Command as StdCommand;
#[cfg(target_os = "linux")]
use std::sync::OnceLock;

use eyre::{Result, bail, ensure};
use tokio::process::Command;

/// Secret environment variables stripped from spawned agent shells.
pub const STRIPPED_ENV_KEYS: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "OPENAI_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "OASP_API_KEY",
    "OCTOS_API_KEY",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "GITHUB_TOKEN",
    "GH_TOKEN",
];

/// Sensitive home subdirectories denied under macOS Seatbelt.
const SENSITIVE_HOME_SUBPATHS: &[&str] = &[
    ".ssh",
    ".aws",
    ".gnupg",
    ".kube",
    ".docker",
    ".config/gh",
    ".netrc",
    ".npmrc",
    ".pypirc",
    "Library/Keychains",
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
        return Ok(direct_shell(script, cwd));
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
        Ok(direct_shell(script, &canon_cwd))
    }

    #[cfg(target_os = "macos")]
    {
        if Path::new("/usr/bin/sandbox-exec").is_file() {
            let home = std::env::var_os("HOME").map(PathBuf::from);
            let tmpdir = std::env::var_os("TMPDIR").map(PathBuf::from);
            let profile = generate_macos_sbpl(&canon_root, home.as_deref(), tmpdir.as_deref())?;
            let mut cmd = Command::new("/usr/bin/sandbox-exec");
            cmd.args(["-p", &profile, "--", "/bin/sh", "-c", script])
                .current_dir(&canon_cwd);
            strip_secrets(&mut cmd);
            return Ok(cmd);
        }
        if strict {
            bail!("sandbox=true requires /usr/bin/sandbox-exec on macOS");
        }
        Ok(direct_shell(script, &canon_cwd))
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        if strict {
            bail!("command sandboxing is not supported on this platform");
        }
        Ok(direct_shell(script, &canon_cwd))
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
        "/bin/bash".into(),
        "-c".into(),
        script.to_string(),
    ]);
    Ok(args)
}

/// Generate a macOS Seatbelt (SBPL) profile allowing writes only inside `workspace_root`
/// and standard temp locations, while denying read/write access to sensitive credential dirs.
pub fn generate_macos_sbpl(
    workspace_root: &Path,
    home_dir: Option<&Path>,
    extra_temp: Option<&Path>,
) -> Result<String> {
    let ws_lit = sbpl_literal(workspace_root)?;
    let mut profile = String::from(
        "(version 1)\n\
         (allow default)\n\
         (deny file-write*)\n",
    );

    // Allow writes strictly inside workspace root and system temp/null devices.
    profile.push_str(&format!(
        "(allow file-write*\n\
           (subpath {ws_lit})\n\
           (subpath \"/tmp\")\n\
           (subpath \"/private/tmp\")\n\
           (subpath \"/var/folders\")\n\
           (subpath \"/private/var/folders\")\n\
           (literal \"/dev/null\")\n\
           (literal \"/dev/tty\")\n\
           (literal \"/dev/dtracehelper\"))\n"
    ));

    if let Some(tmp) = extra_temp
        && tmp.is_absolute()
    {
        let tmp_lit = sbpl_literal(tmp)?;
        profile.push_str(&format!("(allow file-write* (subpath {tmp_lit}))\n"));
    }

    // Deny both reading and writing sensitive credential stores under $HOME.
    if let Some(home) = home_dir
        && home.is_absolute()
    {
        for rel in SENSITIVE_HOME_SUBPATHS {
            let sensitive: PathBuf = home.join(rel);
            let lit = sbpl_literal(&sensitive)?;
            profile.push_str(&format!("(deny file-read* file-write* (subpath {lit}))\n"));
        }
    }

    Ok(profile)
}

fn direct_shell(script: &str, cwd: &Path) -> Command {
    let shell_bin = if cfg!(target_os = "linux") {
        "/bin/bash"
    } else {
        "sh"
    };
    let mut command = Command::new(shell_bin);
    command.arg("-c").arg(script).current_dir(cwd);
    strip_secrets(&mut command);
    command
}

fn strip_secrets(command: &mut Command) {
    for key in STRIPPED_ENV_KEYS {
        command.env_remove(key);
    }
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
        assert!(sbpl.contains("(deny file-write*)"));
        assert!(sbpl.contains("(subpath \"/Users/dev/project \\\"one\\\"\")"));
        assert!(sbpl.contains("(subpath \"/var/folders/ab/cd/T\")"));
        assert!(sbpl.contains("(deny file-read* file-write* (subpath \"/Users/dev/.ssh\"))"));
        assert!(sbpl.contains("(deny file-read* file-write* (subpath \"/Users/dev/.aws\"))"));
        assert!(sbpl.contains("(deny file-read* file-write* (subpath \"/Users/dev/.gnupg\"))"));
    }

    #[test]
    fn sbpl_rejects_control_characters_in_paths() {
        let bad = Path::new("/tmp/ws\n(allow file-write*)");
        assert!(generate_macos_sbpl(bad, None, None).is_err());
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
            "/bin/bash".into(),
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
        assert!(prog.ends_with("bash") || prog == "sh");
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
}

//! Docker container sandbox.

use std::path::Path;

use tokio::process::Command;

use super::{BLOCKED_ENV_VARS, DockerConfig, MountMode, Sandbox};

/// Bind mount sources that could lead to container escape or host compromise.
const BLOCKED_DOCKER_BIND_SOURCES: &[&str] = &[
    "/var/run/docker.sock",
    "/var/run",
    "docker.sock",
    "/etc",
    "/proc",
    "/sys",
    "/dev",
];

/// Default container resource limits applied when `DockerConfig` leaves them unset.
const DEFAULT_DOCKER_MEMORY_LIMIT: &str = "2g";
const DEFAULT_DOCKER_PIDS_LIMIT: u32 = 256;

/// A UNC tail (`server\share[\…]`) with both components present.
fn valid_unc(unc: &str) -> bool {
    let mut parts = unc.split('\\');
    matches!(
        (parts.next(), parts.next()),
        (Some(server), Some(share)) if !server.is_empty() && !share.is_empty()
    )
}

/// Normalize a mount source for Docker (T-0701). Windows `canonicalize` can
/// produce VERBATIM paths, which Docker Desktop does not accept as bind
/// sources — strip the prefix: `\\?\C:\foo` → `C:\foo`,
/// `\\?\UNC\server\share\x` → `\\server\share\x`. Ordinary
/// drive/UNC/Unix forms pass through unchanged. Fail-closed (`None`): `\\.\`
/// device paths, verbatim paths that are not absolute drive/UNC forms
/// (bare `\\?\C:foo`), and UNC paths missing server or share.
fn normalize_mount_source(source: &str) -> Option<std::borrow::Cow<'_, str>> {
    if source.starts_with("\\\\.\\") {
        return None;
    }
    if let Some(rest) = source.strip_prefix("\\\\?\\") {
        if let Some(unc) = rest.strip_prefix("UNC\\") {
            return valid_unc(unc).then(|| std::borrow::Cow::Owned(format!("\\\\{unc}")));
        }
        let bytes = rest.as_bytes();
        if bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'\\' || bytes[2] == b'/')
        {
            return Some(std::borrow::Cow::Borrowed(rest));
        }
        return None;
    }
    if let Some(unc) = source.strip_prefix("\\\\") {
        return valid_unc(unc).then_some(std::borrow::Cow::Borrowed(source));
    }
    Some(std::borrow::Cow::Borrowed(source))
}

/// Strip a legitimate Windows drive-letter prefix (`C:\…` or `C:/…`): its
/// colon is the drive's, not the mount spec's `source:dest` separator. Bare
/// `C:foo` is a drive-RELATIVE path (per-drive cwd), not an absolute one, so
/// it is not stripped and stays refused like every other colon path. UNC
/// paths (`\\server\share`) carry no drive colon and pass through whole.
fn strip_windows_drive(source: &str) -> &str {
    let bytes = source.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        return &source[2..];
    }
    source
}

/// True when `source` cannot be a Docker mount source: not normalizable
/// (device path, malformed verbatim/UNC), control characters, or any `:`
/// left after a legitimate Windows drive prefix (it would split the `-v
/// source:dest` spec — T-0696). This is NOT "allow all colons": a second
/// colon, a bare `C:foo`, or any Unix colon still fails closed.
fn mount_source_has_injection(source: &str) -> bool {
    let Some(normalized) = normalize_mount_source(source) else {
        return true;
    };
    normalized.contains(['\0', '\n', '\r']) || strip_windows_drive(&normalized).contains(':')
}

/// Split an extra bind into its NORMALIZED source and the untouched suffix
/// (`:dest[:mode]`). Only the host source is normalized for Docker (a
/// verbatim `\\?\C:\foo` becomes `C:\foo`); the destination and the mode
/// reach Docker exactly as configured — rebuilding the spec from parts would
/// drop `:ro` and turn a read-only bind writable. The destination never
/// contains a colon on either host, so a second separator in the suffix
/// starts the mode. `None` when the source cannot be normalized.
fn split_bind_spec(bind: &str) -> Option<(String, String)> {
    let normalized = normalize_mount_source(bind)?;
    let skipped = normalized.len() - strip_windows_drive(&normalized).len();
    let tail = normalized[skipped..].split(':').next().unwrap_or_default();
    let source = normalized[..skipped + tail.len()].to_owned();
    let suffix = normalized[skipped + tail.len()..].to_owned();
    Some((source, suffix))
}

/// The bind destination for hidden-folder mask computation: the suffix's
/// first field, or the source when the bind has no explicit destination.
fn bind_dest<'a>(source: &'a str, suffix: &'a str) -> &'a str {
    suffix
        .strip_prefix(':')
        .and_then(|rest| rest.split(':').next())
        .filter(|dest| !dest.is_empty())
        .unwrap_or(source)
}

fn normalize_lexical_posix_path(raw: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    let is_abs = raw.starts_with('/');
    for seg in raw.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if !parts.is_empty() && parts.last() != Some(&"..") {
                    parts.pop();
                } else if !is_abs {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    if is_abs {
        if parts.is_empty() {
            "/".to_string()
        } else {
            format!("/{}", parts.join("/"))
        }
    } else {
        parts.join("/")
    }
}

fn normalized_bind_is_blocked(normalized: &str) -> bool {
    if normalized == "/" || normalized == "/run" {
        return true;
    }
    BLOCKED_DOCKER_BIND_SOURCES.iter().any(|blocked| {
        normalized == *blocked
            || normalized.ends_with("/docker.sock")
            || (normalized.starts_with(blocked)
                && normalized.as_bytes().get(blocked.len()) == Some(&b'/'))
    })
}

/// Check if a bind mount source is dangerous (including `/`, `/var/run`,
/// lexical `..` traversals, and existing host symlinks to blocked trees).
pub(crate) fn is_blocked_bind_source(source: &str) -> bool {
    let lexical = normalize_lexical_posix_path(source);
    if normalized_bind_is_blocked(&lexical) {
        return true;
    }
    if let Ok(canon) = std::fs::canonicalize(source) {
        let canon_str = normalize_lexical_posix_path(&canon.to_string_lossy());
        if normalized_bind_is_blocked(&canon_str) {
            return true;
        }
    }
    false
}

/// Resolve a safe non-root `uid:gid` for `--user` on Unix (preferring the
/// workspace owner when non-root so mounted workspace writes keep host
/// ownership, falling back to `65534:65534` `nobody`).
///
/// For a root-owned non-world-writable workspace mounted `ReadWrite` (e.g. a
/// `0755` root-owned CI checkout), returns `None` so writes into `/workspace`
/// do not fail with `EACCES` (capabilities remain dropped via `--cap-drop ALL`
/// and `--security-opt no-new-privileges`).
fn container_non_root_user(cwd: &Path, mount_mode: &MountMode) -> Option<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let Ok(meta) = std::fs::metadata(cwd) {
            let uid = meta.uid();
            let gid = meta.gid();
            if uid != 0 {
                return Some(format!("{uid}:{gid}"));
            }
            if *mount_mode == MountMode::ReadWrite && (meta.mode() & 0o002) == 0 {
                return None;
            }
        }
    }
    let _ = (cwd, mount_mode);
    Some("65534:65534".to_string())
}

/// Docker container sandbox.
pub struct DockerSandbox {
    pub(crate) config: DockerConfig,
    pub(crate) allow_network: bool,
    /// UPCR-2026-R1EFC56A3 (see `SandboxConfig::hidden_folders`). Docker mounts
    /// only the workspace, the extra binds and the build-cache slot, so a
    /// hidden folder outside every mount is absent from the container; one
    /// inside a mount is masked with an empty `--tmpfs` (bwrap parity,
    /// T-0681). A mask mounts over the folder, so a shell cannot rename the
    /// mount point away, and renaming an ancestor carries the mask along.
    /// The reverse containment — a mount source inside a hidden folder —
    /// cannot be masked (a bind over the destination would shadow the tmpfs),
    /// so the command refuses, as on the non-hiding backends.
    pub(crate) hidden_folders: Option<octos_runtime_support::HiddenFolders>,
}

/// Resolve each registered hidden folder and return the container paths to
/// mask with an empty tmpfs. Resolution mirrors bwrap: a folder that fails
/// validation or cannot be accounted for is an error, so the wrap fails
/// closed instead of running the command.
fn hidden_masks(
    hidden: &octos_runtime_support::HiddenFolders,
    mounts: &[(std::path::PathBuf, String)],
    command_roots: &[std::path::PathBuf],
) -> std::io::Result<Vec<String>> {
    let mut masks = std::collections::BTreeSet::new();
    for registered in hidden.folders() {
        let folder = match std::fs::canonicalize(&registered) {
            Ok(folder) => {
                hidden
                    .resolve_existing_folder(&registered, &folder)
                    .map_err(|reason| {
                        std::io::Error::other(format!(
                            "hidden folder {} failed ownership validation: {reason}",
                            registered.display()
                        ))
                    })?;
                folder
            }
            Err(error) => match hidden.resolve_missing_folder(&registered, command_roots) {
                Ok(true) => {
                    let folder = std::fs::canonicalize(&registered).map_err(|error| {
                        std::io::Error::new(
                            error.kind(),
                            format!(
                                "hidden folder {} was restored but still cannot resolve: {error}",
                                registered.display()
                            ),
                        )
                    })?;
                    hidden
                        .resolve_existing_folder(&registered, &folder)
                        .map_err(|reason| {
                            std::io::Error::other(format!(
                                "hidden folder {} failed ownership validation after restore: {reason}",
                                registered.display()
                            ))
                        })?;
                    folder
                }
                Ok(false) => continue,
                Err(reason) => {
                    return Err(std::io::Error::other(format!(
                        "cannot resolve hidden folder {}: {error}; {reason}",
                        registered.display()
                    )));
                }
            },
        };
        for (source, dest) in mounts {
            let real = std::fs::canonicalize(source).unwrap_or_else(|_| source.clone());
            let dest = dest.trim_end_matches('/');
            if real == folder || real.starts_with(&folder) {
                // The mount source IS the hidden folder or lies inside it: a
                // tmpfs at the destination would be shadowed by the bind
                // itself, so masking cannot work — fail closed like the
                // non-hiding backends instead of exposing the protected
                // subtree.
                return Err(std::io::Error::other(format!(
                    "mount source {} lies inside hidden folder {}",
                    source.display(),
                    folder.display()
                )));
            }
            if let Ok(below) = folder.strip_prefix(&real) {
                // The hidden folder is strictly inside this mount: mask it
                // where it lands.
                masks.insert(format!("{dest}/{}", below.display()));
            }
        }
    }
    Ok(masks.into_iter().collect())
}

impl Sandbox for DockerSandbox {
    fn backend_name(&self) -> &'static str {
        "docker"
    }

    fn docker_image(&self) -> Option<&str> {
        Some(self.config.image.as_str())
    }

    fn is_docker(&self) -> bool {
        true
    }

    fn runs_posix_sh(&self) -> bool {
        // `wrap_command` terminates in an in-container `sh -c` (Linux image),
        // regardless of the host OS.
        true
    }

    fn wrap_command(&self, shell_command: &str, cwd: &Path) -> Command {
        self.wrap_with_slot(shell_command, cwd, None)
    }

    fn wrap_command_with_build_cache_slot(
        &self,
        shell_command: &str,
        cwd: &Path,
        slot: Option<&Path>,
    ) -> Command {
        self.wrap_with_slot(shell_command, cwd, slot)
    }
}

/// Whether the workspace is ALSO bound at its host path inside the container.
/// The model's prompt names the host workspace path (the UI context knows no
/// container), so a shell-only `/workspace` mount made the model's first
/// `ls <host path>` fail with ENOENT (burn-in r8 R8-F01). Aliasing the same
/// source at its own path adds no new content — both mounts expose the same
/// directory — but an alias that lands exactly on a container system
/// directory (e.g. cwd = `/tmp`) would shadow it, so those stay unmounted.
fn may_alias_host_path(cwd: &Path) -> bool {
    // Aliasing shadows the destination inside the container, so a workspace
    // path that IS a container system directory (or `/`) must never alias;
    // anything deeper (e.g. `/home/me/project`) only shadows itself.
    const SHADOWED: &str = "/ /usr /usr/local /bin /sbin /lib /lib64 /etc /var /opt /root /tmp /proc /sys /dev /run /boot /mnt /media /srv /home /workspace";
    if !cwd.is_absolute() {
        return false;
    }
    let trimmed = cwd.to_string_lossy().trim_end_matches('/').to_owned();
    let normalized = if trimmed.is_empty() {
        "/".to_owned()
    } else {
        trimmed
    };
    !SHADOWED.split(' ').any(|dir| dir == normalized)
}

/// Git `safe.directory` grants for the workspace's container paths, passed
/// through the environment so no config file is written anywhere (T-0686):
/// the container's user (image default, e.g. root in node:22-bookworm) does
/// not own the host bind mount, so git refused with "detected dubious
/// ownership" and `git diff -- a b` silently degraded to a two-file
/// `--no-index` comparison. Scoped to the exact mount destinations — never a
/// wildcard, never a host-side write.
fn add_git_safe_directory_env(cmd: &mut Command, dests: &[String]) {
    if dests.is_empty() {
        return;
    }
    cmd.arg("--env")
        .arg(format!("GIT_CONFIG_COUNT={}", dests.len()));
    for (i, dest) in dests.iter().enumerate() {
        cmd.arg("--env")
            .arg(format!("GIT_CONFIG_KEY_{i}=safe.directory"));
        cmd.arg("--env").arg(format!("GIT_CONFIG_VALUE_{i}={dest}"));
    }
}

impl DockerSandbox {
    fn wrap_with_slot(&self, shell_command: &str, cwd: &Path, slot: Option<&Path>) -> Command {
        let mut cmd = Command::new("docker");
        let mut hidden_mounts: Vec<(std::path::PathBuf, String)> = Vec::new();
        cmd.arg("run").arg("--rm");

        // Resource limits (enforce sensible defaults when unset)
        if let Some(ref cpu) = self.config.cpu_limit {
            cmd.arg("--cpus").arg(cpu);
        }
        let mem = self
            .config
            .memory_limit
            .as_deref()
            .unwrap_or(DEFAULT_DOCKER_MEMORY_LIMIT);
        cmd.arg("--memory").arg(mem);
        let pids = self.config.pids_limit.unwrap_or(DEFAULT_DOCKER_PIDS_LIMIT);
        cmd.arg("--pids-limit").arg(pids.to_string());

        // Network
        if !self.allow_network {
            cmd.arg("--network").arg("none");
        }

        // Security hardening: read-only rootfs (with writable /tmp tmpfs),
        // non-root user, no-new-privileges, and all capabilities dropped.
        cmd.arg("--read-only");
        cmd.arg("--tmpfs").arg("/tmp:rw,nosuid,nodev");
        if let Some(user) = container_non_root_user(cwd, &self.config.mount_mode) {
            cmd.arg("--user").arg(user);
        }
        cmd.arg("--security-opt").arg("no-new-privileges");
        cmd.arg("--cap-drop").arg("ALL");

        // Clear dangerous environment variables (code injection vectors)
        for var in BLOCKED_ENV_VARS {
            cmd.arg("--env").arg(format!("{var}="));
        }

        // Workspace mount -- validate path to prevent volume mount injection
        // via ':' (a Windows drive-letter colon is not the separator), and
        // normalize a verbatim (`\\?\C:\…`) cwd into the form Docker
        // Desktop accepts (T-0701). hidden_mounts keeps the original host
        // path for containment checks.
        let raw_cwd = cwd.to_string_lossy();
        let Some(cwd_str) = normalize_mount_source(&raw_cwd) else {
            tracing::error!(
                cwd = %raw_cwd,
                "cwd cannot be normalized for a Docker mount, refusing to execute"
            );
            let mut fail = Command::new("sh");
            fail.arg("-c")
                .arg("echo 'sandbox error: cwd contains invalid characters' >&2; exit 1");
            return fail;
        };
        if mount_source_has_injection(&cwd_str) {
            tracing::error!(
                "cwd contains invalid characters for Docker mount, refusing to execute"
            );
            let mut fail = Command::new("sh");
            fail.arg("-c")
                .arg("echo 'sandbox error: cwd contains invalid characters' >&2; exit 1");
            return fail;
        }
        // Validate cwd against dangerous mount sources
        if is_blocked_bind_source(&cwd_str) {
            tracing::error!(
                cwd = %cwd_str,
                "cwd is a blocked bind mount source, refusing to execute"
            );
            let mut fail = Command::new("sh");
            fail.arg("-c")
                .arg("echo 'sandbox error: dangerous bind mount source blocked' >&2; exit 1");
            return fail;
        }

        let mut workspace_dests: Vec<String> = Vec::new();
        match self.config.mount_mode {
            MountMode::ReadWrite | MountMode::ReadOnly => {
                let ro = if self.config.mount_mode == MountMode::ReadOnly {
                    ":ro"
                } else {
                    ""
                };
                cmd.arg("-v").arg(format!("{cwd_str}:/workspace{ro}"));
                cmd.arg("-w").arg("/workspace");
                hidden_mounts.push((cwd.to_path_buf(), "/workspace".to_owned()));
                workspace_dests.push("/workspace".to_owned());
                if may_alias_host_path(cwd) {
                    cmd.arg("-v").arg(format!("{cwd_str}:{cwd_str}{ro}"));
                    hidden_mounts.push((cwd.to_path_buf(), cwd_str.clone().into_owned()));
                    workspace_dests.push(cwd_str.clone().into_owned());
                }
            }
            MountMode::None => {
                cmd.arg("-w").arg("/tmp");
            }
        }
        add_git_safe_directory_env(&mut cmd, &workspace_dests);

        // Extra bind mounts (validated against dangerous sources)
        for bind in &self.config.extra_binds {
            let Some((source, suffix)) = split_bind_spec(bind) else {
                tracing::warn!(
                    bind = %bind,
                    "skipping bind mount whose source cannot be normalized for Docker"
                );
                continue;
            };
            if is_blocked_bind_source(&source) {
                tracing::warn!(
                    bind = %bind,
                    "skipping dangerous bind mount source"
                );
                continue;
            }
            let dest = bind_dest(&source, &suffix).to_owned();
            hidden_mounts.push((std::path::PathBuf::from(&source), dest));
            cmd.arg("-v").arg(format!("{source}{suffix}"));
        }

        if let Some(slot) = slot {
            let target = std::fs::canonicalize(slot.join("target"));
            let target = match target {
                Ok(target) if target.is_dir() => target,
                _ => return cache_mount_refusal(),
            };
            let raw_source = target.to_string_lossy();
            let Some(source) = normalize_mount_source(&raw_source) else {
                return cache_mount_refusal();
            };
            if mount_source_has_injection(&source) || is_blocked_bind_source(&source) {
                return cache_mount_refusal();
            }
            // Only artifacts are writable; the claim's control files stay on the host.
            hidden_mounts.push((target.clone(), "/octos-build-cache/target".to_owned()));
            cmd.arg("-v")
                .arg(format!("{source}:/octos-build-cache/target"));
            cmd.arg("--env")
                .arg("CARGO_TARGET_DIR=/octos-build-cache/target");
            cmd.arg("--env").arg("CARGO_INCREMENTAL=0");
        }

        // Mask hidden folders that fall inside a mount with an empty tmpfs.
        // A resolution failure keeps the command fail-closed, as on bwrap.
        if let Some(hidden) = &self.hidden_folders {
            let command_roots = vec![cwd.to_path_buf()];
            match hidden_masks(hidden, &hidden_mounts, &command_roots) {
                Ok(masks) => {
                    for mask in masks {
                        cmd.arg("--tmpfs").arg(mask);
                    }
                }
                Err(error) => {
                    return super::refusing_command(
                        &format!(
                            "sandbox docker: a hidden folder cannot be covered for this command ({error}). Refusing to run the command."
                        ),
                        cwd,
                    );
                }
            }
        }

        cmd.arg(&self.config.image);
        cmd.arg("sh").arg("-c").arg(shell_command);
        cmd
    }
}

fn cache_mount_refusal() -> Command {
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg("echo 'sandbox error: build-cache target cannot be mounted' >&2; exit 1");
    cmd
}

#[cfg(test)]
mod t13_docker_tests {
    use super::*;

    #[test]
    fn t13_docker_blocks_root_var_run_traversal_and_sets_hardening_flags() {
        assert!(is_blocked_bind_source("/"), "root '/' must be blocked");
        assert!(is_blocked_bind_source("///"), "root '///' must be blocked");
        assert!(
            is_blocked_bind_source("/var/run"),
            "'/var/run' must be blocked"
        );
        assert!(
            is_blocked_bind_source("/tmp/.."),
            "traversal '/tmp/..' resolving to '/' must be blocked"
        );
        assert!(
            is_blocked_bind_source("/tmp/../etc"),
            "traversal '/tmp/../etc' resolving to '/etc' must be blocked"
        );
        #[cfg(unix)]
        {
            let dir = tempfile::tempdir().unwrap();
            let link = dir.path().join("etc-link");
            std::os::unix::fs::symlink("/etc", &link).unwrap();
            assert!(
                is_blocked_bind_source(&link.to_string_lossy()),
                "symlink pointing to /etc must be blocked"
            );
        }

        let dir = tempfile::tempdir().unwrap();
        let sb = DockerSandbox {
            config: DockerConfig::default(),
            allow_network: false,
            hidden_folders: None,
        };
        let cmd = sb.wrap_command("true", dir.path());
        let args: Vec<String> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(
            args.iter().any(|a| a == "--read-only"),
            "missing --read-only: {args:?}"
        );
        assert!(
            args.iter().any(|a| a == "--user"),
            "missing --user: {args:?}"
        );
        assert!(
            args.iter().any(|a| a == "--pids-limit"),
            "missing default --pids-limit: {args:?}"
        );
        assert!(
            args.iter().any(|a| a == "--memory"),
            "missing default --memory: {args:?}"
        );
    }
}

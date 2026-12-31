//! Optional isolated git worktree management for Task Peers (`worktree: true`).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Result of creating an isolated git worktree for a peer.
#[derive(Debug, Clone)]
pub struct CreatedWorktree {
    pub worktree_path: PathBuf,
    pub branch: String,
    pub parent_repo_root: PathBuf,
}

/// Build a hardened host `git` invocation with a stripped environment and
/// hook / fsmonitor / filter / external-command execution disabled.
fn hardened_git_command(cwd: &Path, ceiling: Option<&Path>) -> Command {
    let mut cmd = Command::new("git");
    cmd.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        cmd.env("PATH", path);
    } else {
        #[cfg(not(windows))]
        cmd.env("PATH", "/usr/local/bin:/usr/bin:/bin");
    }
    #[cfg(windows)]
    for key in ["SYSTEMROOT", "WINDIR"] {
        if let Some(val) = std::env::var_os(key) {
            cmd.env(key, val);
        }
    }
    let null_dev = if cfg!(windows) { "NUL" } else { "/dev/null" };
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", null_dev)
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0");
    if let Some(dir) = ceiling {
        cmd.env("GIT_CEILING_DIRECTORIES", dir);
    }
    let hooks_cfg = format!("core.hooksPath={null_dev}");
    cmd.stdin(Stdio::null()).arg("-C").arg(cwd).args([
        "-c",
        &hooks_cfg,
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.sshCommand=false",
        "-c",
        "core.askPass=",
        "-c",
        "core.pager=cat",
        "-c",
        "core.editor=true",
        "-c",
        "core.symlinks=false",
        "-c",
        "diff.external=",
        "-c",
        "credential.helper=",
        "-c",
        "protocol.ext.allow=never",
        "-c",
        "submodule.recurse=false",
    ]);
    cmd
}

fn is_unsafe_repo_config_key(key: &str) -> bool {
    let lower = key.trim().to_ascii_lowercase();
    const FORBIDDEN_PREFIXES: &[&str] = &[
        "include.",
        "includeif.",
        "filter.",
        "credential.",
        "diff.",
        "merge.",
        "submodule.",
        "protocol.",
        "alias.",
        "uploadpack.",
        "receivepack.",
    ];
    if FORBIDDEN_PREFIXES.iter().any(|p| lower.starts_with(p)) {
        return true;
    }
    matches!(
        lower.as_str(),
        "core.hookspath"
            | "core.fsmonitor"
            | "core.sshcommand"
            | "core.askpass"
            | "core.pager"
            | "core.editor"
            | "core.gitproxy"
            | "core.worktree"
    )
}

/// Verify that `repo_root`'s git metadata resides strictly inside `repo_root`
/// and that its local `.git/config` does not declare command-executing keys
/// (filters, includes, hooks, fsmonitor, etc.) that could execute on the host.
fn validate_git_repo_safe(repo_root: &Path) -> Result<(), String> {
    let canon_root = std::fs::canonicalize(repo_root)
        .map_err(|e| format!("failed to canonicalize git repo root: {e}"))?;
    let common_out = hardened_git_command(&canon_root, canon_root.parent())
        .args(["rev-parse", "--git-common-dir"])
        .output()
        .map_err(|e| format!("failed to inspect git common dir: {e}"))?;
    if !common_out.status.success() {
        return Err("failed to resolve git common dir for worktree".into());
    }
    let raw_common = String::from_utf8_lossy(&common_out.stdout)
        .trim()
        .to_string();
    if raw_common.is_empty() {
        return Err("empty git common dir".into());
    }
    let common_path = {
        let p = PathBuf::from(&raw_common);
        if p.is_absolute() {
            p
        } else {
            canon_root.join(p)
        }
    };
    let canon_git = std::fs::canonicalize(&common_path)
        .map_err(|e| format!("failed to canonicalize git common dir: {e}"))?;
    if !canon_git.starts_with(&canon_root) {
        return Err("forbidden: git metadata directory escapes repository root".into());
    }

    let config_path = canon_git.join("config");
    if std::fs::symlink_metadata(&config_path).is_ok() {
        let canon_cfg = std::fs::canonicalize(&config_path)
            .map_err(|e| format!("failed to inspect git config: {e}"))?;
        if !canon_cfg.starts_with(&canon_git) {
            return Err("forbidden: git config symlink escapes repository metadata".into());
        }
        let list_out = hardened_git_command(&canon_root, canon_root.parent())
            .arg("config")
            .arg("--file")
            .arg(&canon_cfg)
            .args(["--no-includes", "--name-only", "--list"])
            .output()
            .map_err(|e| format!("failed to audit git config: {e}"))?;
        if !list_out.status.success() {
            return Err("forbidden: unreadable or malformed local git config".into());
        }
        for line in String::from_utf8_lossy(&list_out.stdout).lines() {
            if is_unsafe_repo_config_key(line) {
                return Err(format!(
                    "forbidden: untrusted git config key `{}` is not permitted for host worktree creation",
                    line.trim()
                ));
            }
        }
    }
    Ok(())
}

/// Detect whether `workspace` is inside a git repository and return its top-level root,
/// optionally stopping upward discovery at `ceiling`.
pub fn git_repo_root_within(workspace: &Path, ceiling: Option<&Path>) -> Option<PathBuf> {
    let canon_ws = std::fs::canonicalize(workspace).ok()?;
    let canon_ceiling = ceiling.and_then(|c| std::fs::canonicalize(c).ok());
    let effective_ceiling = canon_ceiling
        .as_deref()
        .filter(|c| canon_ws.starts_with(c) && canon_ws != *c);
    let output = hardened_git_command(&canon_ws, effective_ceiling)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let raw = String::from_utf8(output.stdout).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let root = std::fs::canonicalize(trimmed).ok()?;
    if let Some(c) = effective_ceiling
        && !root.starts_with(c)
    {
        return None;
    }
    Some(root)
}

/// Detect whether `workspace` is inside a git repository and return its top-level root.
#[cfg(test)]
pub fn git_repo_root(workspace: &Path) -> Option<PathBuf> {
    git_repo_root_within(workspace, None)
}

/// Create an isolated git worktree at `<data_dir>/peer-worktrees/<slug>` on branch `peer/<slug>`.
pub fn create_peer_worktree(
    data_dir: &Path,
    source_workspace: &Path,
    slug: &str,
) -> Result<CreatedWorktree, String> {
    let slug = super::validate_peer_slug(slug)?;
    let repo_root = git_repo_root_within(source_workspace, Some(data_dir)).ok_or_else(|| {
        format!(
            "cannot create git worktree: {} is not inside a git repository",
            source_workspace.display()
        )
    })?;
    validate_git_repo_safe(&repo_root)?;

    let base = data_dir.join("peer-worktrees");
    std::fs::create_dir_all(&base)
        .map_err(|e| format!("failed to create peer-worktrees dir: {e}"))?;
    let worktree_path = base.join(&slug);
    let branch = format!("peer/{slug}");

    if worktree_path.exists() {
        let canon = std::fs::canonicalize(&worktree_path)
            .map_err(|e| format!("failed to inspect existing worktree: {e}"))?;
        return Ok(CreatedWorktree {
            worktree_path: canon,
            branch,
            parent_repo_root: repo_root,
        });
    }

    // Check if the branch already exists; if so attach to it, otherwise create from HEAD.
    let branch_exists = hardened_git_command(&repo_root, repo_root.parent())
        .args([
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ])
        .status()
        .is_ok_and(|s| s.success());

    let mut cmd = hardened_git_command(&repo_root, repo_root.parent());
    cmd.args(["worktree", "add"]);
    if branch_exists {
        cmd.arg(&worktree_path).arg(&branch);
    } else {
        cmd.args(["-b", &branch]).arg(&worktree_path).arg("HEAD");
    }
    let output = cmd
        .output()
        .map_err(|e| format!("failed to spawn git worktree add: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git worktree add failed: {}", stderr.trim()));
    }
    let canon = std::fs::canonicalize(&worktree_path)
        .map_err(|e| format!("failed to canonicalize created worktree: {e}"))?;
    Ok(CreatedWorktree {
        worktree_path: canon,
        branch,
        parent_repo_root: repo_root,
    })
}

/// Remove a peer's git worktree and prune stale worktree metadata on close/purge.
pub fn remove_peer_worktree(parent_repo_root: &Path, worktree_path: &Path) {
    if validate_git_repo_safe(parent_repo_root).is_ok() {
        let _ = hardened_git_command(parent_repo_root, parent_repo_root.parent())
            .args(["worktree", "remove", "--force"])
            .arg(worktree_path)
            .output();
        let _ = hardened_git_command(parent_repo_root, parent_repo_root.parent())
            .args(["worktree", "prune"])
            .output();
    }
    if worktree_path.exists() {
        let _ = std::fs::remove_dir_all(worktree_path);
    }
}

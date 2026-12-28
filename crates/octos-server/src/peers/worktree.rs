//! Optional isolated git worktree management for Task Peers (`worktree: true`).

use std::path::{Path, PathBuf};
use std::process::Command;

/// Result of creating an isolated git worktree for a peer.
#[derive(Debug, Clone)]
pub struct CreatedWorktree {
    pub worktree_path: PathBuf,
    pub branch: String,
    pub parent_repo_root: PathBuf,
}

/// Detect whether `workspace` is inside a git repository and return its top-level root.
pub fn git_repo_root(workspace: &Path) -> Option<PathBuf> {
    let output = Command::new("git")
        .arg("-C")
        .arg(workspace)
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
    std::fs::canonicalize(trimmed).ok()
}

/// Create an isolated git worktree at `<data_dir>/peer-worktrees/<slug>` on branch `peer/<slug>`.
pub fn create_peer_worktree(
    data_dir: &Path,
    source_workspace: &Path,
    slug: &str,
) -> Result<CreatedWorktree, String> {
    let repo_root = git_repo_root(source_workspace).ok_or_else(|| {
        format!(
            "cannot create git worktree: {} is not inside a git repository",
            source_workspace.display()
        )
    })?;
    let base = data_dir.join("peer-worktrees");
    std::fs::create_dir_all(&base)
        .map_err(|e| format!("failed to create peer-worktrees dir: {e}"))?;
    let worktree_path = base.join(slug);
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
    let branch_exists = Command::new("git")
        .arg("-C")
        .arg(&repo_root)
        .args([
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ])
        .status()
        .is_ok_and(|s| s.success());

    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(&repo_root).args(["worktree", "add"]);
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
    let _ = Command::new("git")
        .arg("-C")
        .arg(parent_repo_root)
        .args(["worktree", "remove", "--force"])
        .arg(worktree_path)
        .output();
    let _ = Command::new("git")
        .arg("-C")
        .arg(parent_repo_root)
        .args(["worktree", "prune"])
        .output();
    if worktree_path.exists() {
        let _ = std::fs::remove_dir_all(worktree_path);
    }
}

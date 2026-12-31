//! Optional isolated git worktree management for Task Peers (`worktree: true`).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const MAX_GIT_CONFIG_BYTES: u64 = 1024 * 1024;
const MAX_GIT_DIR_INSPECT_ENTRIES: usize = 50_000;
const MAX_GIT_DIR_INSPECT_DEPTH: usize = 64;

/// Result of creating an isolated git worktree for a peer.
#[derive(Debug, Clone)]
pub struct CreatedWorktree {
    pub worktree_path: PathBuf,
    pub branch: String,
    pub parent_repo_root: PathBuf,
}

/// Build a hardened host `git` invocation with a stripped environment and
/// hook / fsmonitor / filter / protocol / external-command execution disabled.
fn hardened_git_command(cwd: Option<&Path>, ceiling: Option<&Path>) -> Command {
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
    cmd.stdin(Stdio::null());
    if let Some(dir) = cwd {
        cmd.arg("-C").arg(dir);
    }
    cmd.args([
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
        "core.alternateRefsCommand=false",
        "-c",
        "core.attributesFile=",
        "-c",
        "core.excludesFile=",
        "-c",
        "diff.external=",
        "-c",
        "credential.helper=",
        "-c",
        "protocol.allow=never",
        "-c",
        "protocol.ext.allow=never",
        "-c",
        "submodule.recurse=false",
        "-c",
        "gc.auto=0",
        "-c",
        "maintenance.auto=false",
    ]);
    cmd
}

/// Strict allowlist for local `.git/config` key/value pairs permitted when the host
/// operates on an untrusted repository. Everything not explicitly allowed (including all
/// `extensions.*`, `filter.*`, `include*`, `remote.*.uploadpack/promisor/vcs/proxy`,
/// `http.*`, `url.*`, `credential.*`, `diff.*`, `merge.*`, `submodule.*`, `protocol.*`,
/// `alias.*`, `gc.*`, `maintenance.*`, `gpg.*`, `pager.*`, `fsmonitor.*`, `ssh.*`,
/// `tar.*`, `init.templatedir`, `core.hookspath/fsmonitor/worktree/alternaterefscommand/...`)
/// is rejected.
fn is_allowed_repo_config_entry(key: &str, value: Option<&str>) -> bool {
    let lower = key.trim().to_ascii_lowercase();
    let val_trim = value.map(str::trim).unwrap_or("");

    if lower == "core.repositoryformatversion" {
        return val_trim == "0";
    }
    if lower == "core.bare" {
        return val_trim.eq_ignore_ascii_case("false") || val_trim == "0";
    }

    if let Some(leaf) = lower.strip_prefix("core.") {
        return matches!(
            leaf,
            "filemode"
                | "logallrefupdates"
                | "ignorecase"
                | "precomposeunicode"
                | "autocrlf"
                | "eol"
                | "safecrlf"
                | "quotepath"
                | "longpaths"
                | "fscache"
                | "preloadindex"
                | "untrackedcache"
                | "commitgraph"
                | "splitindex"
                | "trustctime"
                | "checkstat"
                | "symlinks"
                | "compression"
                | "loosecompression"
                | "bigfilethreshold"
                | "packedgitlimit"
                | "packedgitwindowsize"
        );
    }

    if let Some(rest) = lower.strip_prefix("remote.") {
        let Some((_, leaf)) = rest.rsplit_once('.') else {
            return false;
        };
        if matches!(leaf, "url" | "pushurl") {
            let v_lc = val_trim.to_ascii_lowercase();
            if v_lc.starts_with("ext::") || v_lc.starts_with("fd::") {
                return false;
            }
            return true;
        }
        return matches!(leaf, "fetch" | "tagopt" | "prune" | "prunetags" | "mirror");
    }

    if let Some(rest) = lower.strip_prefix("branch.") {
        let Some((_, leaf)) = rest.rsplit_once('.') else {
            return false;
        };
        return matches!(
            leaf,
            "remote"
                | "merge"
                | "rebase"
                | "description"
                | "pushremote"
                | "autosetuprebase"
                | "autosetupmerge"
        );
    }

    if lower.starts_with("user.")
        || lower.starts_with("color.")
        || lower.starts_with("status.")
        || lower.starts_with("log.")
        || lower.starts_with("advice.")
        || lower.starts_with("pack.")
        || lower.starts_with("pull.")
        || lower.starts_with("push.")
    {
        return true;
    }

    matches!(
        lower.as_str(),
        "init.defaultbranch"
            | "checkout.defaultremote"
            | "fetch.prune"
            | "fetch.prunetags"
            | "fetch.all"
            | "fetch.parallel"
            | "fetch.showforcedupdates"
            | "fetch.writecommitgraph"
            | "commit.verbose"
            | "commit.status"
            | "commit.cleanup"
            | "tag.sort"
    )
}

/// Inspect `<repo_root>/.git` purely in Rust before invoking any `git` binary:
/// - `.git` itself must be a real directory (not a symlink or gitdir pointer file).
/// - No symlink or special file (FIFO/socket/device) may exist anywhere inside `.git/`.
/// - `config.worktree`, `worktrees/*/config.worktree`, `objects/info/alternates`, and
///   `objects/info/http-alternates` are forbidden.
/// - If `.git/config` exists, it must be a regular file `<= 1 MiB` and every entry parsed
///   with `git config --file <cfg> --no-includes --null --list` (without `-C <repo>`)
///   must pass [`is_allowed_repo_config_entry`].
fn validate_git_repo_safe(repo_root: &Path) -> Result<(), String> {
    let canon_root = std::fs::canonicalize(repo_root)
        .map_err(|e| format!("failed to canonicalize git repo root: {e}"))?;
    let dot_git = canon_root.join(".git");
    let dot_git_meta = std::fs::symlink_metadata(&dot_git)
        .map_err(|_| "forbidden: repository is missing a real .git directory".to_string())?;
    if dot_git_meta.file_type().is_symlink() || !dot_git_meta.file_type().is_dir() {
        return Err("forbidden: .git must be a real directory (symlinks and gitdir pointer files are not permitted)".into());
    }

    // Bounded iterative walk of `.git/` rejecting any symlink or special file.
    let mut stack: Vec<(PathBuf, usize)> = vec![(dot_git.clone(), 0)];
    let mut seen: usize = 0;
    while let Some((dir, depth)) = stack.pop() {
        if depth > MAX_GIT_DIR_INSPECT_DEPTH {
            return Err("forbidden: .git metadata directory exceeds maximum nesting depth".into());
        }
        let entries = std::fs::read_dir(&dir)
            .map_err(|e| format!("failed to inspect .git directory: {e}"))?;
        for entry_res in entries {
            seen += 1;
            if seen > MAX_GIT_DIR_INSPECT_ENTRIES {
                return Err("forbidden: .git metadata tree exceeds safe inspection limit".into());
            }
            let entry =
                entry_res.map_err(|e| format!("failed to read .git directory entry: {e}"))?;
            let ft = entry
                .file_type()
                .map_err(|e| format!("failed to stat .git entry: {e}"))?;
            if ft.is_symlink() {
                return Err(
                    "forbidden: symlinks inside .git metadata are not permitted for worktrees"
                        .into(),
                );
            }
            let path = entry.path();
            if ft.is_dir() {
                stack.push((path, depth + 1));
            } else if !ft.is_file() {
                return Err(
                    "forbidden: special files inside .git metadata are not permitted for worktrees"
                        .into(),
                );
            }
        }
    }

    for forbidden_rel in [
        "config.worktree",
        "objects/info/alternates",
        "objects/info/http-alternates",
    ] {
        if std::fs::symlink_metadata(dot_git.join(forbidden_rel)).is_ok() {
            return Err(format!(
                "forbidden: `.git/{forbidden_rel}` is not permitted for host worktree creation"
            ));
        }
    }
    let worktrees_meta_dir = dot_git.join("worktrees");
    if worktrees_meta_dir.is_dir()
        && let Ok(entries) = std::fs::read_dir(&worktrees_meta_dir)
    {
        for entry in entries.flatten() {
            if std::fs::symlink_metadata(entry.path().join("config.worktree")).is_ok() {
                return Err(
                    "forbidden: per-worktree `config.worktree` is not permitted for host worktree operations"
                        .into(),
                );
            }
        }
    }

    let config_path = dot_git.join("config");
    if let Ok(cfg_meta) = std::fs::symlink_metadata(&config_path) {
        if cfg_meta.file_type().is_symlink() || !cfg_meta.file_type().is_file() {
            return Err("forbidden: .git/config must be a regular file".into());
        }
        if cfg_meta.len() > MAX_GIT_CONFIG_BYTES {
            return Err("forbidden: .git/config exceeds maximum allowed size".into());
        }
        // Audit `.git/config` directly WITHOUT `-C <untrusted_repo>` and with `--null`
        // so embedded newlines in subsection names cannot spoof config entries.
        let list_out = hardened_git_command(None, None)
            .arg("config")
            .arg("--file")
            .arg(&config_path)
            .args(["--no-includes", "--null", "--list"])
            .output()
            .map_err(|e| format!("failed to audit git config: {e}"))?;
        if !list_out.status.success() {
            return Err("forbidden: unreadable or malformed local git config".into());
        }
        for raw_entry in list_out.stdout.split(|&b| b == 0) {
            if raw_entry.is_empty() {
                continue;
            }
            let entry = std::str::from_utf8(raw_entry)
                .map_err(|_| "forbidden: non-UTF-8 entry in local git config".to_string())?;
            let (key, val) = match entry.split_once('\n') {
                Some((k, v)) => (k, Some(v)),
                None => (entry, None),
            };
            if !is_allowed_repo_config_entry(key, val) {
                return Err(format!(
                    "forbidden: untrusted git config key `{}` is not permitted for host worktree creation",
                    key.trim()
                ));
            }
        }
    }
    Ok(())
}

/// Pure-Rust upward discovery of a real `.git` directory containing `workspace`,
/// strictly bounded by `ceiling` (when `Some`, `workspace` must reside inside `ceiling`
/// and ancestors above `ceiling` are never inspected). Never executes `git`.
pub fn git_repo_root_within(workspace: &Path, ceiling: Option<&Path>) -> Option<PathBuf> {
    let canon_ws = std::fs::canonicalize(workspace).ok()?;
    if !canon_ws.is_dir() {
        return None;
    }
    let canon_ceiling = match ceiling {
        Some(c) => {
            let cc = std::fs::canonicalize(c).ok()?;
            if !canon_ws.starts_with(&cc) {
                return None;
            }
            Some(cc)
        }
        None => None,
    };

    let mut cur: Option<&Path> = Some(canon_ws.as_path());
    while let Some(dir) = cur {
        if let Some(ref c) = canon_ceiling
            && !dir.starts_with(c)
        {
            break;
        }
        let dot_git = dir.join(".git");
        if let Ok(meta) = std::fs::symlink_metadata(&dot_git) {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                // Stop on a hostile `.git` symlink or gitdir pointer file rather than
                // walking past it into an outer host repository.
                return None;
            }
            return Some(dir.to_path_buf());
        }
        if canon_ceiling.as_deref() == Some(dir) {
            break;
        }
        cur = dir.parent();
    }
    None
}

/// Detect whether `workspace` is inside a git repository and return its top-level root.
#[cfg(test)]
pub fn git_repo_root(workspace: &Path) -> Option<PathBuf> {
    git_repo_root_within(workspace, None)
}

fn verify_confined_worktree_path(data_dir: &Path, worktree_path: &Path) -> Result<PathBuf, String> {
    let base = data_dir.join("peer-worktrees");
    let canon_base = std::fs::canonicalize(&base)
        .map_err(|e| format!("failed to canonicalize peer-worktrees base: {e}"))?;
    if let Ok(meta) = std::fs::symlink_metadata(worktree_path) {
        if meta.file_type().is_symlink() {
            return Err("forbidden: peer worktree path must not be a symlink".into());
        }
        let canon = std::fs::canonicalize(worktree_path)
            .map_err(|e| format!("failed to canonicalize peer worktree path: {e}"))?;
        if !canon.starts_with(&canon_base) || canon == canon_base {
            return Err("forbidden: peer worktree path escapes peer-worktrees directory".into());
        }
        return Ok(canon);
    }
    if !worktree_path.starts_with(&canon_base) || worktree_path == canon_base {
        return Err("forbidden: peer worktree path escapes peer-worktrees directory".into());
    }
    Ok(worktree_path.to_path_buf())
}

/// Create an isolated git worktree at `<data_dir>/peer-worktrees/<slug>` on branch `peer/<slug>`.
///
/// When `repo_ceiling` is `Some`, repository discovery cannot ascend above that directory.
pub fn create_peer_worktree(
    data_dir: &Path,
    source_workspace: &Path,
    repo_ceiling: Option<&Path>,
    slug: &str,
) -> Result<CreatedWorktree, String> {
    let slug = super::validate_peer_slug(slug)?;
    let repo_root = git_repo_root_within(source_workspace, repo_ceiling).ok_or_else(|| {
        format!(
            "cannot create git worktree: {} is not inside an authorized git repository",
            source_workspace.display()
        )
    })?;
    validate_git_repo_safe(&repo_root)?;

    let base = data_dir.join("peer-worktrees");
    std::fs::create_dir_all(&base)
        .map_err(|e| format!("failed to create peer-worktrees dir: {e}"))?;
    let canon_base = std::fs::canonicalize(&base)
        .map_err(|e| format!("failed to canonicalize peer-worktrees dir: {e}"))?;
    let worktree_path = canon_base.join(&slug);
    let branch = format!("peer/{slug}");

    if std::fs::symlink_metadata(&worktree_path).is_ok() {
        let canon = verify_confined_worktree_path(data_dir, &worktree_path)?;
        return Ok(CreatedWorktree {
            worktree_path: canon,
            branch,
            parent_repo_root: repo_root,
        });
    }

    // Check if the branch already exists; if so attach to it, otherwise create from HEAD.
    let branch_exists = hardened_git_command(Some(&repo_root), repo_root.parent())
        .args([
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ])
        .status()
        .is_ok_and(|s| s.success());

    let mut cmd = hardened_git_command(Some(&repo_root), repo_root.parent());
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
    let canon = verify_confined_worktree_path(data_dir, &worktree_path)?;
    Ok(CreatedWorktree {
        worktree_path: canon,
        branch,
        parent_repo_root: repo_root,
    })
}

/// Remove a peer's git worktree and prune stale worktree metadata on close/purge.
pub fn remove_peer_worktree(data_dir: &Path, parent_repo_root: &Path, worktree_path: &Path) {
    let Ok(confined_wt) = verify_confined_worktree_path(data_dir, worktree_path) else {
        return;
    };
    if validate_git_repo_safe(parent_repo_root).is_ok() {
        let _ = hardened_git_command(Some(parent_repo_root), parent_repo_root.parent())
            .args(["worktree", "remove", "--force"])
            .arg(&confined_wt)
            .output();
        let _ = hardened_git_command(Some(parent_repo_root), parent_repo_root.parent())
            .args(["worktree", "prune"])
            .output();
    }
    if std::fs::symlink_metadata(&confined_wt).is_ok_and(|m| !m.file_type().is_symlink()) {
        let _ = std::fs::remove_dir_all(&confined_wt);
    }
}

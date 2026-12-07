//! Durable storage for optional per-session isolated Git worktrees (`UPCR-2026-R7B3E41C2`).

use octos_core::SessionKey;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const WORKTREES_DIR: &str = "session-worktrees";
const META_FILE: &str = "meta.json";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct WorktreeRecord {
    pub session_id: String,
    pub parent_root: PathBuf,
    pub parent_repo_root: PathBuf,
    pub subdir_prefix: String,
    pub worktree_path: PathBuf,
    pub branch: String,
    pub base_branch: Option<String>,
    pub base_commit: String,
    pub state: String,
    pub created_at_ms: i64,
    pub handed_back_mode: Option<String>,
    pub last_handoff_commit: Option<String>,
}

impl WorktreeRecord {
    pub fn is_active(&self) -> bool {
        self.state != "cleaned" && self.worktree_path.is_dir()
    }
    pub fn effective_cwd(&self) -> PathBuf {
        let p = self.subdir_prefix.trim().trim_matches('/');
        if p.is_empty() {
            self.worktree_path.clone()
        } else {
            self.worktree_path.join(p)
        }
    }
}

fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325u64, |a, b| {
        (a ^ u64::from(*b)).wrapping_mul(0x100000001b3)
    })
}

pub fn storage_dir(data: &Path, parent: &Path, key: &SessionKey) -> PathBuf {
    let r = dunce::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
    let dir = format!(
        "{:016x}-{:016x}",
        fnv1a(r.as_os_str().as_encoded_bytes()),
        fnv1a(key.0.as_bytes())
    );
    data.join(WORKTREES_DIR).join(dir)
}

pub fn read_record(data: &Path, parent: &Path, key: &SessionKey) -> Option<WorktreeRecord> {
    let raw = std::fs::read_to_string(storage_dir(data, parent, key).join(META_FILE)).ok()?;
    serde_json::from_str(&raw).ok()
}

#[cfg(feature = "api")]
pub fn write_record(
    data: &Path,
    parent: &Path,
    key: &SessionKey,
    rec: &WorktreeRecord,
) -> std::io::Result<()> {
    let dir = storage_dir(data, parent, key);
    std::fs::create_dir_all(&dir)?;
    let tmp = dir.join(format!("{META_FILE}.tmp.{}", uuid::Uuid::new_v4().simple()));
    std::fs::write(
        &tmp,
        serde_json::to_vec_pretty(rec).map_err(std::io::Error::other)?,
    )?;
    std::fs::rename(tmp, dir.join(META_FILE))
}

pub fn active_execution_root(data: &Path, parent: &Path, key: &SessionKey) -> Option<PathBuf> {
    let cwd = read_record(data, parent, key)
        .filter(WorktreeRecord::is_active)?
        .effective_cwd();
    cwd.is_dir().then_some(cwd)
}

#[cfg(feature = "api")]
pub fn lookup_parent_by_session(data: &Path, key: &SessionKey) -> Option<PathBuf> {
    std::fs::read_dir(data.join(WORKTREES_DIR))
        .ok()?
        .flatten()
        .filter_map(|e| std::fs::read_to_string(e.path().join(META_FILE)).ok())
        .filter_map(|raw| serde_json::from_str::<WorktreeRecord>(&raw).ok())
        .find(|r| r.session_id == key.0 && r.is_active() && r.parent_root.is_dir())
        .map(|r| r.parent_root)
}

#[cfg(feature = "api")]
pub fn branch_claimed_by_other(
    data: &Path,
    parent_repo_root: &Path,
    branch: &str,
    self_session: &str,
) -> bool {
    let target =
        dunce::canonicalize(parent_repo_root).unwrap_or_else(|_| parent_repo_root.to_path_buf());
    let Ok(entries) = std::fs::read_dir(data.join(WORKTREES_DIR)) else {
        return false;
    };
    entries
        .flatten()
        .filter_map(|e| std::fs::read_to_string(e.path().join(META_FILE)).ok())
        .filter_map(|raw| serde_json::from_str::<WorktreeRecord>(&raw).ok())
        .any(|r| {
            r.is_active()
                && r.branch == branch
                && r.session_id != self_session
                && dunce::canonicalize(&r.parent_repo_root).unwrap_or(r.parent_repo_root) == target
        })
}

//! Lightweight local workspace state snapshots, diffs, restores, and forks.
//!
//! Provides the `WorkspaceState` abstraction for FS-as-State checkpoints without
//! mutating the user's `.git` index or history.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use eyre::{Result, bail, eyre};
use serde::{Deserialize, Serialize};

/// Default per-snapshot byte ceiling (256 MiB).
pub const DEFAULT_MAX_SNAPSHOT_BYTES: u64 = 256 * 1024 * 1024;

static NEXT_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

/// Opaque identifier for an immutable workspace filesystem snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FsStateId(pub String);

impl FsStateId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for FsStateId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Structural diff between a snapshot and the current workspace state.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceDiff {
    pub added: Vec<PathBuf>,
    pub modified: Vec<PathBuf>,
    pub removed: Vec<PathBuf>,
}

impl WorkspaceDiff {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.modified.is_empty() && self.removed.is_empty()
    }

    pub fn changed_count(&self) -> usize {
        self.added.len() + self.modified.len() + self.removed.len()
    }
}

/// Configuration for [`LocalWorkspaceState`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceStateConfig {
    /// Directory names excluded from snapshots, diffs, restores, and forks.
    pub excluded_dirs: Vec<String>,
    /// Maximum total bytes allowed in a single snapshot.
    pub max_snapshot_bytes: u64,
}

impl Default for WorkspaceStateConfig {
    fn default() -> Self {
        Self {
            excluded_dirs: vec![
                ".git".into(),
                "target".into(),
                "node_modules".into(),
                "__pycache__".into(),
            ],
            max_snapshot_bytes: DEFAULT_MAX_SNAPSHOT_BYTES,
        }
    }
}

/// FS-as-State abstraction supporting immutable snapshots, atomic restores,
/// structural diffs, and isolated workspace forks.
pub trait WorkspaceState: Send + Sync {
    fn root(&self) -> &Path;
    fn snapshot(&self) -> Result<FsStateId>;
    fn restore(&self, id: &FsStateId) -> Result<()>;
    fn diff(&self, from: &FsStateId) -> Result<WorkspaceDiff>;
    fn fork(&self, id: &FsStateId) -> Result<Box<dyn WorkspaceState>>;
    fn drop_snapshot(&self, id: &FsStateId) -> Result<()>;
}

/// Local filesystem implementation of [`WorkspaceState`].
///
/// Snapshots are stored in a private temporary directory outside the workspace
/// root so the user's `.git` index and working tree metadata are never touched.
/// Forked instances own their temporary root directory and remove it on `Drop`.
pub struct LocalWorkspaceState {
    root: PathBuf,
    owned_root: bool,
    store_dir: PathBuf,
    config: WorkspaceStateConfig,
    excluded: HashSet<String>,
    next_id: AtomicU64,
    snapshots: Mutex<BTreeMap<String, PathBuf>>,
}

impl LocalWorkspaceState {
    pub fn new(root: impl AsRef<Path>) -> Result<Self> {
        Self::with_config(root, WorkspaceStateConfig::default())
    }

    pub fn with_config(root: impl AsRef<Path>, config: WorkspaceStateConfig) -> Result<Self> {
        let root = fs::canonicalize(root.as_ref())?;
        if !root.is_dir() {
            bail!("workspace root is not a directory: {}", root.display());
        }
        Self::from_canonical_root(root, false, config)
    }

    fn from_canonical_root(
        root: PathBuf,
        owned_root: bool,
        config: WorkspaceStateConfig,
    ) -> Result<Self> {
        let store_dir = create_private_temp_dir("octos-ws-state")?;
        let excluded = config.excluded_dirs.iter().cloned().collect();
        Ok(Self {
            root,
            owned_root,
            store_dir,
            config,
            excluded,
            next_id: AtomicU64::new(1),
            snapshots: Mutex::new(BTreeMap::new()),
        })
    }

    fn snapshot_dir(&self, id: &FsStateId) -> Result<PathBuf> {
        let guard = self
            .snapshots
            .lock()
            .map_err(|_| eyre!("workspace snapshot lock poisoned"))?;
        guard
            .get(id.as_str())
            .cloned()
            .ok_or_else(|| eyre!("unknown workspace snapshot: {id}"))
    }

    fn collect_files(&self, base: &Path) -> Result<BTreeMap<PathBuf, u64>> {
        let mut files = BTreeMap::new();
        self.walk_dir(base, Path::new(""), &mut files)?;
        Ok(files)
    }

    fn walk_dir(&self, base: &Path, rel: &Path, files: &mut BTreeMap<PathBuf, u64>) -> Result<()> {
        let dir = if rel.as_os_str().is_empty() {
            base.to_path_buf()
        } else {
            base.join(rel)
        };
        let mut entries: Vec<_> = fs::read_dir(&dir)?.collect::<io::Result<Vec<_>>>()?;
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let name = entry.file_name();
            let meta = fs::symlink_metadata(entry.path())?;
            let file_type = meta.file_type();
            if file_type.is_symlink() {
                // Never follow symlinks outside or inside the workspace root.
                continue;
            }
            let child_rel = if rel.as_os_str().is_empty() {
                PathBuf::from(&name)
            } else {
                rel.join(&name)
            };
            if file_type.is_dir() {
                if let Some(s) = name.to_str()
                    && self.excluded.contains(s)
                {
                    continue;
                }
                self.walk_dir(base, &child_rel, files)?;
            } else if file_type.is_file() {
                files.insert(child_rel, meta.len());
            }
        }
        Ok(())
    }

    fn prune_empty_dirs(&self, dir: &Path, is_root: bool) -> Result<bool> {
        let mut empty = true;
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)?;
            let ft = meta.file_type();
            if ft.is_dir() {
                if let Some(s) = entry.file_name().to_str()
                    && self.excluded.contains(s)
                {
                    empty = false;
                    continue;
                }
                if !self.prune_empty_dirs(&path, false)? {
                    empty = false;
                }
            } else {
                empty = false;
            }
        }
        if empty && !is_root {
            fs::remove_dir(dir)?;
        }
        Ok(empty)
    }
}

impl WorkspaceState for LocalWorkspaceState {
    fn root(&self) -> &Path {
        &self.root
    }

    fn snapshot(&self) -> Result<FsStateId> {
        let seq = self.next_id.fetch_add(1, Ordering::Relaxed);
        let id = format!("snap-{seq:06}");
        let snap_dir = self.store_dir.join(&id);
        fs::create_dir_all(&snap_dir)?;

        let result: Result<()> = (|| {
            let files = self.collect_files(&self.root)?;
            let mut total_bytes: u64 = 0;
            for (rel, len) in files {
                total_bytes = total_bytes.saturating_add(len);
                if total_bytes > self.config.max_snapshot_bytes {
                    bail!(
                        "workspace snapshot exceeds max_snapshot_bytes ({} > {})",
                        total_bytes,
                        self.config.max_snapshot_bytes
                    );
                }
                let src = self.root.join(&rel);
                let dst = snap_dir.join(&rel);
                if let Some(parent) = dst.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::copy(&src, &dst)?;
            }
            Ok(())
        })();

        if let Err(err) = result {
            let _ = fs::remove_dir_all(&snap_dir);
            return Err(err);
        }

        let mut guard = self
            .snapshots
            .lock()
            .map_err(|_| eyre!("workspace snapshot lock poisoned"))?;
        guard.insert(id.clone(), snap_dir);
        Ok(FsStateId(id))
    }

    fn restore(&self, id: &FsStateId) -> Result<()> {
        let snap_dir = self.snapshot_dir(id)?;
        let snap_files = self.collect_files(&snap_dir)?;
        let current_files = self.collect_files(&self.root)?;

        // Remove files added since the snapshot.
        for rel in current_files.keys() {
            if !snap_files.contains_key(rel) {
                let target = safe_join(&self.root, rel)?;
                if let Ok(meta) = fs::symlink_metadata(&target)
                    && meta.file_type().is_file()
                {
                    fs::remove_file(&target)?;
                }
            }
        }
        let _ = self.prune_empty_dirs(&self.root, true);

        // Restore all files from the snapshot without following symlinks.
        for rel in snap_files.keys() {
            let src = snap_dir.join(rel);
            let dst = safe_join(&self.root, rel)?;
            ensure_no_symlink_ancestors(&self.root, rel)?;
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent)?;
            }
            if let Ok(meta) = fs::symlink_metadata(&dst)
                && meta.file_type().is_symlink()
            {
                fs::remove_file(&dst)?;
            }
            fs::copy(&src, &dst)?;
        }
        Ok(())
    }

    fn diff(&self, from: &FsStateId) -> Result<WorkspaceDiff> {
        let snap_dir = self.snapshot_dir(from)?;
        let snap_files = self.collect_files(&snap_dir)?;
        let current_files = self.collect_files(&self.root)?;

        let mut diff = WorkspaceDiff::default();
        for (rel, &cur_len) in &current_files {
            match snap_files.get(rel) {
                None => diff.added.push(rel.clone()),
                Some(&snap_len) => {
                    if cur_len != snap_len
                        || !files_equal(&self.root.join(rel), &snap_dir.join(rel))?
                    {
                        diff.modified.push(rel.clone());
                    }
                }
            }
        }
        for rel in snap_files.keys() {
            if !current_files.contains_key(rel) {
                diff.removed.push(rel.clone());
            }
        }
        Ok(diff)
    }

    fn fork(&self, id: &FsStateId) -> Result<Box<dyn WorkspaceState>> {
        let snap_dir = self.snapshot_dir(id)?;
        let fork_root = create_private_temp_dir("octos-ws-fork")?;
        let copy_res: Result<()> = (|| {
            let snap_files = self.collect_files(&snap_dir)?;
            for rel in snap_files.keys() {
                let src = snap_dir.join(rel);
                let dst = safe_join(&fork_root, rel)?;
                if let Some(parent) = dst.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::copy(&src, &dst)?;
            }
            Ok(())
        })();
        if let Err(err) = copy_res {
            let _ = fs::remove_dir_all(&fork_root);
            return Err(err);
        }
        let canonical_fork = fs::canonicalize(&fork_root)?;
        let state = Self::from_canonical_root(canonical_fork, true, self.config.clone())?;
        Ok(Box::new(state))
    }

    fn drop_snapshot(&self, id: &FsStateId) -> Result<()> {
        let snap_dir = {
            let mut guard = self
                .snapshots
                .lock()
                .map_err(|_| eyre!("workspace snapshot lock poisoned"))?;
            guard
                .remove(id.as_str())
                .ok_or_else(|| eyre!("unknown workspace snapshot: {id}"))?
        };
        if snap_dir.exists() {
            fs::remove_dir_all(&snap_dir)?;
        }
        Ok(())
    }
}

impl Drop for LocalWorkspaceState {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.store_dir);
        if self.owned_root {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
}

fn create_private_temp_dir(prefix: &str) -> Result<PathBuf> {
    let base = std::env::temp_dir();
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = NEXT_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = base.join(format!("{prefix}-{pid}-{seq}"));
        match fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
    bail!("failed to allocate temporary directory for {prefix}");
}

fn safe_join(root: &Path, rel: &Path) -> Result<PathBuf> {
    for comp in rel.components() {
        match comp {
            Component::Normal(_) => {}
            _ => {
                return Err(eyre!(
                    "unsafe relative path in workspace state: {}",
                    rel.display()
                ));
            }
        }
    }
    Ok(root.join(rel))
}

fn ensure_no_symlink_ancestors(root: &Path, rel: &Path) -> Result<()> {
    let mut cur = root.to_path_buf();
    if let Some(parent) = rel.parent() {
        for comp in parent.components() {
            cur.push(comp);
            if let Ok(meta) = fs::symlink_metadata(&cur)
                && meta.file_type().is_symlink()
            {
                bail!(
                    "refusing to traverse symlink inside workspace: {}",
                    cur.display()
                );
            }
        }
    }
    Ok(())
}

fn files_equal(a: &Path, b: &Path) -> Result<bool> {
    Ok(fs::read(a)? == fs::read(b)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_diff_and_restore_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("keep.txt"), "v1").unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(dir.path().join("src/main.rs"), "fn main() {}\n").unwrap();

        let ws = LocalWorkspaceState::new(dir.path()).unwrap();
        let snap = ws.snapshot().unwrap();
        assert!(snap.as_str().starts_with("snap-"));

        // Mutate: modify, add, remove.
        fs::write(dir.path().join("keep.txt"), "v2").unwrap();
        fs::write(dir.path().join("new.txt"), "added").unwrap();
        fs::remove_file(dir.path().join("src/main.rs")).unwrap();

        let diff = ws.diff(&snap).unwrap();
        assert!(!diff.is_empty());
        assert_eq!(diff.changed_count(), 3);
        assert_eq!(diff.added, vec![PathBuf::from("new.txt")]);
        assert_eq!(diff.modified, vec![PathBuf::from("keep.txt")]);
        assert_eq!(diff.removed, vec![PathBuf::from("src/main.rs")]);

        // Restore and verify clean state.
        ws.restore(&snap).unwrap();
        let after = ws.diff(&snap).unwrap();
        assert!(after.is_empty());
        assert_eq!(after.changed_count(), 0);
        assert_eq!(
            fs::read_to_string(dir.path().join("keep.txt")).unwrap(),
            "v1"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("src/main.rs")).unwrap(),
            "fn main() {}\n"
        );
        assert!(!dir.path().join("new.txt").exists());
    }

    #[test]
    fn excluded_dirs_are_preserved_across_snapshot_and_restore() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join(".git")).unwrap();
        fs::write(dir.path().join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::create_dir_all(dir.path().join("target")).unwrap();
        fs::write(dir.path().join("target/out.bin"), "build").unwrap();
        fs::write(dir.path().join("lib.rs"), "pub fn a() {}").unwrap();

        let ws = LocalWorkspaceState::new(dir.path()).unwrap();
        let snap = ws.snapshot().unwrap();

        fs::write(dir.path().join("target/extra.bin"), "new-build").unwrap();
        fs::write(dir.path().join("lib.rs"), "pub fn b() {}").unwrap();

        let diff = ws.diff(&snap).unwrap();
        assert_eq!(diff.modified, vec![PathBuf::from("lib.rs")]);
        assert!(diff.added.is_empty());

        ws.restore(&snap).unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("lib.rs")).unwrap(),
            "pub fn a() {}"
        );
        assert!(dir.path().join(".git/HEAD").exists());
        assert!(dir.path().join("target/extra.bin").exists());
    }

    #[test]
    fn max_snapshot_bytes_enforced_and_cleans_up_partial_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("big.bin"), vec![b'x'; 1024]).unwrap();

        let ws = LocalWorkspaceState::with_config(
            dir.path(),
            WorkspaceStateConfig {
                max_snapshot_bytes: 512,
                ..WorkspaceStateConfig::default()
            },
        )
        .unwrap();
        let err = ws.snapshot().unwrap_err();
        assert!(err.to_string().contains("max_snapshot_bytes"));
        assert_eq!(fs::read_dir(&ws.store_dir).unwrap().count(), 0);
    }

    #[test]
    fn fork_creates_isolated_workspace_and_cleans_up_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("app.txt"), "base").unwrap();

        let ws = LocalWorkspaceState::new(dir.path()).unwrap();
        let snap = ws.snapshot().unwrap();
        let forked = ws.fork(&snap).unwrap();
        let fork_root = forked.root().to_path_buf();
        assert_ne!(fork_root, ws.root());
        assert_eq!(
            fs::read_to_string(fork_root.join("app.txt")).unwrap(),
            "base"
        );

        // Mutating fork must not affect main workspace.
        fs::write(fork_root.join("app.txt"), "forked").unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("app.txt")).unwrap(),
            "base"
        );

        drop(forked);
        assert!(!fork_root.exists());
    }

    #[test]
    fn drop_snapshot_removes_state_and_rejects_reuse() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), "1").unwrap();

        let ws = LocalWorkspaceState::new(dir.path()).unwrap();
        let snap = ws.snapshot().unwrap();
        ws.drop_snapshot(&snap).unwrap();
        assert!(ws.restore(&snap).is_err());
        assert!(ws.diff(&snap).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn symlink_outside_root_is_not_followed_or_overwritten() {
        use std::os::unix::fs::symlink;

        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret.txt");
        fs::write(&secret, "untouched").unwrap();

        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("ok.txt"), "v1").unwrap();
        symlink(&secret, dir.path().join("escape.txt")).unwrap();

        let ws = LocalWorkspaceState::new(dir.path()).unwrap();
        let snap = ws.snapshot().unwrap();
        fs::write(dir.path().join("ok.txt"), "v2").unwrap();
        ws.restore(&snap).unwrap();

        assert_eq!(fs::read_to_string(&secret).unwrap(), "untouched");
        assert_eq!(fs::read_to_string(dir.path().join("ok.txt")).unwrap(), "v1");
    }

    #[test]
    fn fs_state_id_and_diff_serde_roundtrip() {
        let id = FsStateId("snap-000001".into());
        let json_id = serde_json::to_string(&id).unwrap();
        assert_eq!(serde_json::from_str::<FsStateId>(&json_id).unwrap(), id);

        let diff = WorkspaceDiff {
            added: vec![PathBuf::from("a.rs")],
            modified: vec![PathBuf::from("b.rs")],
            removed: vec![],
        };
        let json_diff = serde_json::to_string(&diff).unwrap();
        assert_eq!(
            serde_json::from_str::<WorkspaceDiff>(&json_diff).unwrap(),
            diff
        );
    }
}

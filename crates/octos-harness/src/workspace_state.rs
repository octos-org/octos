//! Local, regular-file checkpoints. Callers must keep the source tree and its
//! ancestors stable during each operation. This is not a sandbox or a live
//! filesystem snapshot. Empty directories, timestamps, ACLs and ownership are
//! outside the diff contract. Symlinks and special files fail capture.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

use eyre::{Result, bail, eyre};
use serde::{Deserialize, Serialize};

/// Default per-snapshot byte ceiling (256 MiB).
pub const DEFAULT_MAX_SNAPSHOT_BYTES: u64 = 256 * 1024 * 1024;

/// Opaque identifier for an immutable workspace filesystem snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FsStateId(String);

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
    /// Directory basenames to omit. Git metadata (.git files or directories) is always excluded.
    pub excluded_dirs: Vec<String>,
    /// Maximum total bytes allowed in a single snapshot.
    pub max_snapshot_bytes: u64,
}

impl Default for WorkspaceStateConfig {
    fn default() -> Self {
        Self {
            excluded_dirs: vec![
                ".git".into(),
                ".octos".into(),
                "target".into(),
                "node_modules".into(),
                "__pycache__".into(),
            ],
            max_snapshot_bytes: DEFAULT_MAX_SNAPSHOT_BYTES,
        }
    }
}

/// Caller-quiesced local snapshots. Recover by forking to a new directory.
/// IDs belong to the creating instance and are invalidated by drop_snapshot.
/// In-flight readers retain their lease until completion.
pub trait WorkspaceState: Send + Sync {
    fn root(&self) -> &Path;
    fn snapshot(&self) -> Result<FsStateId>;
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
    _owned_root: Option<TempDir>,
    store_dir: TempDir,
    config: WorkspaceStateConfig,
    excluded: HashSet<String>,
    snapshots: Mutex<BTreeMap<String, Arc<TempDir>>>,
}

impl LocalWorkspaceState {
    pub fn new(root: impl AsRef<Path>) -> Result<Self> {
        Self::with_config(root, WorkspaceStateConfig::default())
    }

    /// Restore workspace regular files back to the exact state captured in `id`,
    /// removing files added after `id` and overwriting modified or deleted files.
    /// Returns the diff that was reverted.
    pub fn restore(&self, id: &FsStateId) -> Result<WorkspaceDiff> {
        let snap_dir = self.snapshot_dir(id)?;
        let diff = self.diff(id)?;
        for rel in diff.added.iter().rev() {
            let target = self.root.join(rel);
            if fs::symlink_metadata(&target)?.is_dir() {
                fs::remove_dir(&target)?;
            } else {
                fs::remove_file(&target)?;
            }
            prune_empty_parents(rel, &self.root, snap_dir.path());
        }
        for rel in diff.modified.iter().chain(diff.removed.iter()) {
            let src = snap_dir.path().join(rel);
            let dst = self.root.join(rel);
            if src.is_dir() {
                fs::create_dir_all(dst)?;
                continue;
            }
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(&src, &dst)?;
            if let Ok(meta) = fs::metadata(&src) {
                let _ = fs::set_permissions(&dst, meta.permissions());
            }
        }
        Ok(diff)
    }

    pub fn with_config(root: impl AsRef<Path>, config: WorkspaceStateConfig) -> Result<Self> {
        let root = fs::canonicalize(root.as_ref())?;
        if !root.is_dir() {
            bail!("workspace root is not a directory: {}", root.display());
        }
        Self::from_canonical_root(root, None, config)
    }

    fn from_canonical_root(
        root: PathBuf,
        owned_root: Option<TempDir>,
        config: WorkspaceStateConfig,
    ) -> Result<Self> {
        let store_dir = private_dir(&root, "octos-ws-state-", &std::env::temp_dir())?;
        let excluded = config.excluded_dirs.iter().cloned().collect();
        Ok(Self {
            root,
            _owned_root: owned_root,
            store_dir,
            config,
            excluded,
            snapshots: Mutex::new(BTreeMap::new()),
        })
    }

    fn snapshot_dir(&self, id: &FsStateId) -> Result<Arc<TempDir>> {
        let guard = self
            .snapshots
            .lock()
            .map_err(|_| eyre!("workspace snapshot lock poisoned"))?;
        guard
            .get(id.as_str())
            .cloned()
            .ok_or_else(|| eyre!("unknown workspace snapshot: {id}"))
    }

    fn collect_entries(&self, base: &Path) -> Result<BTreeMap<PathBuf, Option<u64>>> {
        if !fs::symlink_metadata(base)?.is_dir() || fs::canonicalize(base)? != base {
            bail!("workspace directory changed");
        }
        let mut files = BTreeMap::new();
        self.walk_dir(base, Path::new(""), &mut files)?;
        Ok(files)
    }

    fn walk_dir(
        &self,
        base: &Path,
        rel: &Path,
        files: &mut BTreeMap<PathBuf, Option<u64>>,
    ) -> Result<()> {
        let dir = if rel.as_os_str().is_empty() {
            base.to_path_buf()
        } else {
            base.join(rel)
        };
        let mut entries: Vec<_> = fs::read_dir(&dir)?.collect::<io::Result<Vec<_>>>()?;
        if entries.is_empty() && !rel.as_os_str().is_empty() {
            files.insert(rel.to_owned(), None);
        }
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let name = entry.file_name();
            let meta = fs::symlink_metadata(entry.path())?;
            let file_type = meta.file_type();
            if name == ".git" {
                continue;
            }
            if file_type.is_symlink() || !(file_type.is_file() || file_type.is_dir()) {
                bail!("unsupported workspace entry: {}", entry.path().display());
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
                files.insert(child_rel, Some(meta.len()));
            }
        }
        Ok(())
    }

    fn copy_tree(&self, source: &Path, dest: &Path) -> Result<()> {
        let mut remaining = self.config.max_snapshot_bytes;
        for (rel, len) in self.collect_entries(source)? {
            let Some(len) = len else {
                fs::create_dir_all(dest.join(rel))?;
                continue;
            };
            remaining = remaining
                .checked_sub(len)
                .ok_or_else(|| eyre!("workspace exceeds max_snapshot_bytes"))?;
            let target = dest.join(&rel);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            if fs::copy(source.join(rel), target)? != len {
                bail!("workspace changed during copy");
            }
        }
        Ok(())
    }
}

impl WorkspaceState for LocalWorkspaceState {
    fn root(&self) -> &Path {
        &self.root
    }

    fn snapshot(&self) -> Result<FsStateId> {
        let dir = private_dir(&self.root, "snap-", self.store_dir.path())?;
        self.copy_tree(&self.root, dir.path())?;
        let id = dir
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        self.snapshots
            .lock()
            .map_err(|_| eyre!("workspace snapshot lock poisoned"))?
            .insert(id.clone(), Arc::new(dir));
        Ok(FsStateId(id))
    }

    fn diff(&self, from: &FsStateId) -> Result<WorkspaceDiff> {
        let snap_dir = self.snapshot_dir(from)?;
        let snap_files = self.collect_entries(snap_dir.path())?;
        let current_files = self.collect_entries(&self.root)?;

        let mut diff = WorkspaceDiff::default();
        for (rel, &entry) in &current_files {
            let old = snap_dir.path().join(rel);
            match (entry, snap_files.get(rel).copied()) {
                (Some(len), Some(Some(prev))) => {
                    if len != prev || !files_equal(&self.root.join(rel), &old)? {
                        diff.modified.push(rel.clone());
                    }
                }
                (None, Some(None)) => {}
                (None, None) if old.is_dir() => {}
                (Some(_), None) if !old.is_dir() => diff.added.push(rel.clone()),
                (None, None) => diff.added.push(rel.clone()),
                _ => bail!("workspace entry changed type: {}", rel.display()),
            }
        }
        for (rel, entry) in &snap_files {
            if !current_files.contains_key(rel) {
                if self.root.join(rel).is_dir() {
                    if entry.is_some() {
                        bail!("workspace entry changed type: {}", rel.display());
                    }
                } else {
                    diff.removed.push(rel.clone());
                }
            }
        }
        Ok(diff)
    }

    fn fork(&self, id: &FsStateId) -> Result<Box<dyn WorkspaceState>> {
        let snap_dir = self.snapshot_dir(id)?;
        let dir = private_dir(&self.root, "octos-ws-fork-", &std::env::temp_dir())?;
        self.copy_tree(snap_dir.path(), dir.path())?;
        let root = fs::canonicalize(dir.path())?;
        Ok(Box::new(Self::from_canonical_root(
            root,
            Some(dir),
            self.config.clone(),
        )?))
    }

    fn drop_snapshot(&self, id: &FsStateId) -> Result<()> {
        let dir = self
            .snapshots
            .lock()
            .map_err(|_| eyre!("workspace snapshot lock poisoned"))?
            .remove(id.as_str())
            .ok_or_else(|| eyre!("unknown workspace snapshot: {id}"))?;
        if let Ok(dir) = Arc::try_unwrap(dir) {
            dir.close()?;
        }
        Ok(())
    }
}

fn private_dir(root: &Path, prefix: &str, parent: &Path) -> Result<TempDir> {
    let parent = fs::canonicalize(parent)?;
    if parent.starts_with(root) {
        bail!("temporary storage overlaps workspace");
    }
    let mut builder = tempfile::Builder::new();
    builder.prefix(prefix).rand_bytes(24);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    Ok(builder.tempdir_in(parent)?)
}

fn prune_empty_parents(path: &Path, root: &Path, snapshot: &Path) {
    for dir in path.ancestors().skip(1) {
        if snapshot.join(dir).is_dir() || fs::remove_dir(root.join(dir)).is_err() {
            break;
        }
    }
}

fn files_equal(a: &Path, b: &Path) -> Result<bool> {
    let mut a = fs::File::open(a)?;
    let mut b = fs::File::open(b)?;
    if a.metadata()?.permissions() != b.metadata()?.permissions() {
        return Ok(false);
    }
    let mut left = [0; 8192];
    let mut right = [0; 8192];
    loop {
        let n = a.read(&mut left)?;
        if n == 0 {
            return Ok(b.read(&mut right)? == 0);
        }
        b.read_exact(&mut right[..n])?;
        if left[..n] != right[..n] {
            return Ok(false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_reverts_added_modified_and_deleted_files() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(dir.path().join("src/a.txt"), "v1").unwrap();
        fs::write(dir.path().join("src/keep.txt"), "original").unwrap();

        let state = LocalWorkspaceState::new(dir.path()).unwrap();
        let snap = state.snapshot().unwrap();

        fs::write(dir.path().join("src/a.txt"), "v2-mutated").unwrap();
        fs::remove_file(dir.path().join("src/keep.txt")).unwrap();
        fs::create_dir_all(dir.path().join("extra")).unwrap();
        fs::write(dir.path().join("extra/new.txt"), "brand-new").unwrap();

        let reverted = state.restore(&snap).unwrap();
        assert_eq!(reverted.added, vec![PathBuf::from("extra/new.txt")]);
        assert_eq!(reverted.modified, vec![PathBuf::from("src/a.txt")]);
        assert_eq!(reverted.removed, vec![PathBuf::from("src/keep.txt")]);

        assert_eq!(
            fs::read_to_string(dir.path().join("src/a.txt")).unwrap(),
            "v1"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("src/keep.txt")).unwrap(),
            "original"
        );
        assert!(!dir.path().join("extra/new.txt").exists());
        assert!(state.diff(&snap).unwrap().is_empty());
    }

    #[test]
    fn preserve_empty_directories_during_fork_and_restore() {
        let dir = tempfile::tempdir().unwrap();
        let ws = LocalWorkspaceState::new(dir.path()).unwrap();
        fs::create_dir_all(dir.path().join("stage/pages")).unwrap();
        fs::create_dir(dir.path().join("output")).unwrap();
        let snap = ws.snapshot().unwrap();
        let child = ws.fork(&snap).unwrap();
        assert!(child.root().join("stage/pages").is_dir());
        fs::remove_dir(dir.path().join("stage/pages")).unwrap();
        fs::create_dir_all(dir.path().join("new/leaf")).unwrap();
        fs::write(dir.path().join("output/note"), "value").unwrap();
        let diff = ws.restore(&snap).unwrap();
        assert!(diff.removed.contains(&PathBuf::from("stage/pages")));
        assert!(!dir.path().join("new").exists());
        assert!(dir.path().join("output").is_dir());
        assert!(ws.diff(&snap).unwrap().is_empty());
    }

    #[test]
    fn snapshot_diff_and_fork_roundtrip() {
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

        let child = ws.fork(&snap).unwrap();
        ws.drop_snapshot(&snap).unwrap();
        drop(ws);
        assert_eq!(fs::read(child.root().join("keep.txt")).unwrap(), b"v1");
        assert_eq!(
            fs::read(child.root().join("src/main.rs")).unwrap(),
            b"fn main() {}\n"
        );
        assert!(!child.root().join("new.txt").exists());
        assert_eq!(fs::read(dir.path().join("keep.txt")).unwrap(), b"v2");
    }

    #[test]
    fn excluded_dirs_are_omitted_from_forks() {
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

        let child = ws.fork(&snap).unwrap();
        assert!(!child.root().join(".git").exists());
        assert!(!child.root().join("target").exists());
        assert!(dir.path().join(".git/HEAD").exists());
        assert!(dir.path().join("target/extra.bin").exists());
    }

    #[test]
    fn max_snapshot_bytes_enforced_and_cleans_up_partial_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), "first").unwrap();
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
        assert_eq!(fs::read_dir(ws.store_dir.path()).unwrap().count(), 0);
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
        assert!(ws.fork(&snap).is_err());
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
        assert!(ws.snapshot().is_err());
        fs::write(dir.path().join("ok.txt"), "v2").unwrap();
        assert!(private_dir(ws.root(), "test", ws.root()).is_err());

        assert_eq!(fs::read_to_string(&secret).unwrap(), "untouched");
        assert_eq!(fs::read_to_string(dir.path().join("ok.txt")).unwrap(), "v2");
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

#[cfg(test)]
mod ownership_tests {
    use super::*;

    #[test]
    fn reject_foreign_live_id_even_at_same_sequence() {
        let dir = tempfile::tempdir().unwrap();
        let a = LocalWorkspaceState::new(dir.path()).unwrap();
        let b = LocalWorkspaceState::new(dir.path()).unwrap();
        let x = a.snapshot().unwrap();
        let y = b.snapshot().unwrap();
        assert!(b.diff(&x).is_err());
        assert!(b.fork(&x).is_err());
        assert!(b.drop_snapshot(&x).is_err());
        assert!(b.diff(&y).unwrap().is_empty());
    }
    #[cfg(unix)]
    #[test]
    fn fork_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let ws = LocalWorkspaceState::new(dir.path()).unwrap();
        let child = ws.fork(&ws.snapshot().unwrap()).unwrap();
        assert_eq!(
            fs::metadata(child.root()).unwrap().permissions().mode() & 0o077,
            0
        );
    }

    #[test]
    fn removal_invalidates_id_but_preserves_active_reader() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("data"), "original").unwrap();
        let ws = LocalWorkspaceState::new(dir.path()).unwrap();
        let id = ws.snapshot().unwrap();
        let lease = ws.snapshot_dir(&id).unwrap();
        let path = lease.path().to_owned();
        ws.drop_snapshot(&id).unwrap();
        assert!(ws.fork(&id).is_err());
        assert_eq!(fs::read(path.join("data")).unwrap(), b"original");
        drop(lease);
        assert!(!path.exists());
    }

    #[test]
    fn fork_excludes_git_pointer_and_breaks_hard_links() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".git"), "gitdir: ../metadata").unwrap();
        fs::write(dir.path().join("data"), "original").unwrap();
        fs::hard_link(dir.path().join("data"), dir.path().join("alias")).unwrap();
        let ws = LocalWorkspaceState::new(dir.path()).unwrap();
        let id = ws.snapshot().unwrap();
        let child = ws.fork(&id).unwrap();
        assert!(!child.root().join(".git").exists());
        fs::write(child.root().join("alias"), "changed").unwrap();
        assert_eq!(fs::read(child.root().join("data")).unwrap(), b"original");
        assert!(ws.diff(&id).unwrap().is_empty());
    }
}

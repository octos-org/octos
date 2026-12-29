//! Disk-persistent per-session workspace filesystem checkpoints.
//!
//! Stores up to 20 pre-turn workspace regular-file snapshots per session under
//! `<data_dir>/checkpoints/<encoded_session_id>/` so checkpoints survive `octos serve`
//! restarts, safely skipping symlinks and build/VCS directories without touching `.git`.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::{DateTime, Utc};
use eyre::{Result, bail, eyre};
use octos_ui_protocol::{SessionCheckpointRestoreResult, WorkspaceCheckpointInfo};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const MAX_CHECKPOINTS_PER_SESSION: usize = 20;
const MAX_CHECKPOINT_BYTES: u64 = 256 * 1024 * 1024;
const EXCLUDED_DIRS: &[&str] = &[
    ".git",
    ".octos",
    "target",
    "node_modules",
    "__pycache__",
    ".venv",
    "venv",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CheckpointRecord {
    checkpoint_id: String,
    session_id: String,
    workspace_root: PathBuf,
    turn_id: String,
    label: String,
    created_at: DateTime<Utc>,
    #[serde(default)]
    finalized: bool,
    #[serde(default)]
    affected_paths: Vec<PathBuf>,
    #[serde(default)]
    skipped_paths: Vec<PathBuf>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct CheckpointIndex {
    entries: Vec<CheckpointRecord>,
}

pub struct CheckpointManager {
    base_dir: PathBuf,
    lock: Mutex<()>,
}

impl Default for CheckpointManager {
    fn default() -> Self {
        Self::new(std::env::temp_dir().join("octos-checkpoints-default"))
    }
}

impl CheckpointManager {
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            base_dir: data_dir.join("checkpoints"),
            lock: Mutex::new(()),
        }
    }

    fn session_dir(&self, session_id: &str) -> PathBuf {
        self.base_dir.join(encode_session_dir_name(session_id))
    }

    fn index_path(&self, session_id: &str) -> PathBuf {
        self.session_dir(session_id).join("index.json")
    }

    fn files_dir(&self, session_id: &str, checkpoint_id: &str) -> PathBuf {
        self.session_dir(session_id)
            .join(checkpoint_id)
            .join("files")
    }

    fn load_index(&self, session_id: &str) -> CheckpointIndex {
        let path = self.index_path(session_id);
        let Ok(raw) = fs::read_to_string(&path) else {
            return CheckpointIndex::default();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    fn save_index(&self, session_id: &str, index: &CheckpointIndex) -> Result<()> {
        let dir = self.session_dir(session_id);
        create_private_dir(&dir)?;
        let tmp = dir.join(format!("index.{}.tmp", Uuid::now_v7().simple()));
        let bytes = serde_json::to_vec_pretty(index)?;
        fs::write(&tmp, bytes)?;
        fs::rename(&tmp, self.index_path(session_id))?;
        Ok(())
    }

    /// Best-effort persistent pre-turn workspace snapshot. Returns `None` without failing
    /// the turn if the workspace exceeds byte limits or cannot be read.
    pub fn capture_before_turn(
        &self,
        session_id: &str,
        workspace_root: &Path,
        turn_id: &str,
        label: &str,
    ) -> Option<WorkspaceCheckpointInfo> {
        let canon = fs::canonicalize(workspace_root).ok()?;
        if !canon.is_dir() {
            return None;
        }
        let checkpoint_id = format!("chk_{}", Uuid::now_v7().simple());
        let snap_root = self.session_dir(session_id).join(&checkpoint_id);
        let files_root = snap_root.join("files");
        if create_private_dir(&files_root).is_err() {
            return None;
        }
        let mut skipped_paths = Vec::new();
        if let Err(err) = copy_workspace_tree(
            &canon,
            &files_root,
            MAX_CHECKPOINT_BYTES,
            &mut skipped_paths,
        ) {
            let _ = fs::remove_dir_all(&snap_root);
            tracing::debug!(session_id, turn_id, error = %err, "skipping pre-turn checkpoint");
            return None;
        }

        let created_at = Utc::now();
        let trimmed_label: String = label.trim().chars().take(120).collect();
        let evicted_dirs = {
            let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            let mut index = self.load_index(session_id);
            let mut evicted = Vec::new();
            while index.entries.len() >= MAX_CHECKPOINTS_PER_SESSION {
                let oldest = index.entries.remove(0);
                evicted.push(self.session_dir(session_id).join(&oldest.checkpoint_id));
            }
            index.entries.push(CheckpointRecord {
                checkpoint_id: checkpoint_id.clone(),
                session_id: session_id.to_string(),
                workspace_root: canon,
                turn_id: turn_id.to_string(),
                label: trimmed_label.clone(),
                created_at,
                finalized: false,
                affected_paths: Vec::new(),
                skipped_paths,
            });
            if let Err(err) = self.save_index(session_id, &index) {
                drop(_guard);
                let _ = fs::remove_dir_all(&snap_root);
                tracing::debug!(session_id, error = %err, "failed saving checkpoint index");
                return None;
            }
            evicted
        };
        for dir in evicted_dirs {
            let _ = fs::remove_dir_all(dir);
        }
        Some(WorkspaceCheckpointInfo {
            checkpoint_id,
            session_id: session_id.to_string(),
            turn_id: turn_id.to_string(),
            label: trimmed_label,
            changed_files: 0,
            created_at,
        })
    }

    /// Record the exact set of relative paths created, modified, or deleted during
    /// `turn_id` so subsequent rollback/restore operations only revert files actually
    /// affected by rolled-back turns and never delete external deliverables or outputs
    /// from unrelated sessions/turns.
    pub fn finalize_turn(&self, session_id: &str, turn_id: &str) {
        let pending = {
            let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            let index = self.load_index(session_id);
            index
                .entries
                .iter()
                .rev()
                .find(|e| e.turn_id == turn_id && !e.finalized)
                .map(|e| {
                    (
                        e.checkpoint_id.clone(),
                        e.workspace_root.clone(),
                        e.skipped_paths.clone(),
                    )
                })
        };
        let Some((checkpoint_id, workspace_root, skipped_paths)) = pending else {
            return;
        };
        let snap_files = self.files_dir(session_id, &checkpoint_id);
        if !snap_files.is_dir() || !workspace_root.is_dir() {
            return;
        }
        let skipped: HashSet<PathBuf> = skipped_paths.into_iter().collect();
        if let Ok((added, modified, removed)) = diff_trees(&snap_files, &workspace_root) {
            let mut affected: Vec<PathBuf> = added
                .into_iter()
                .filter(|p| !skipped.contains(p))
                .chain(modified)
                .chain(removed)
                .collect();
            affected.sort();
            affected.dedup();
            let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            let mut index = self.load_index(session_id);
            if let Some(rec) = index
                .entries
                .iter_mut()
                .rev()
                .find(|e| e.checkpoint_id == checkpoint_id && !e.finalized)
            {
                rec.affected_paths = affected;
                rec.finalized = true;
                let _ = self.save_index(session_id, &index);
            }
        }
    }

    pub fn list_checkpoints(&self, session_id: &str) -> Vec<WorkspaceCheckpointInfo> {
        let entries = {
            let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            self.load_index(session_id).entries
        };
        let len = entries.len();
        (0..len)
            .rev()
            .filter_map(|idx| {
                let rec = &entries[idx];
                let files_dir = self.files_dir(session_id, &rec.checkpoint_id);
                if !files_dir.is_dir() {
                    return None;
                }
                let changed_files = scoped_diff(rec, &files_dir)
                    .map(|(a, m, r)| a.len() + m.len() + r.len())
                    .unwrap_or(0);
                Some(WorkspaceCheckpointInfo {
                    checkpoint_id: rec.checkpoint_id.clone(),
                    session_id: rec.session_id.clone(),
                    turn_id: rec.turn_id.clone(),
                    label: rec.label.clone(),
                    changed_files,
                    created_at: rec.created_at,
                })
            })
            .collect()
    }

    pub fn restore_checkpoint(
        &self,
        session_id: &str,
        checkpoint_id: &str,
    ) -> Result<SessionCheckpointRestoreResult> {
        let _lock = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let index = self.load_index(session_id);
        let rec = index
            .entries
            .iter()
            .find(|e| e.checkpoint_id == checkpoint_id)
            .ok_or_else(|| {
                eyre!("checkpoint `{checkpoint_id}` not found for session `{session_id}`")
            })?;
        let dir = self.files_dir(session_id, checkpoint_id);
        if !dir.is_dir() {
            bail!("checkpoint snapshot files missing on disk for `{checkpoint_id}`");
        }
        let (added, modified, removed) = scoped_diff(rec, &dir)?;
        let paths = added
            .into_iter()
            .chain(modified)
            .chain(removed)
            .map(|rel| (rel, dir.as_path()))
            .collect();
        let mut edits = FileEdits::default();
        let result = edits.restore(rec, paths);
        edits.finish(result)
    }

    /// Restore just the turns pruned by the store. A later edit on a surviving
    /// branch owns its path, even if an older checkpoint changed the same file.
    pub(crate) fn rollback(
        &self,
        store: &octos_store::Store,
        session_id: &str,
        to_seq: i64,
    ) -> Result<(usize, Option<SessionCheckpointRestoreResult>)> {
        let _lock = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut edits = FileEdits::default();
        let mut restored = None;
        let result = store.rollback_session_with(session_id, to_seq, |removed, kept| {
            let index = self.load_index(session_id);
            let Some(first) = index
                .entries
                .iter()
                .position(|r| removed.contains(&r.turn_id))
            else {
                return Ok(());
            };
            let target = &index.entries[first];
            let mut protected = HashSet::new();
            let mut paths = BTreeMap::new();
            for rec in index.entries[first..].iter().rev() {
                let undo = removed.contains(&rec.turn_id);
                if !undo && !kept.contains(rec.turn_id.as_str()) {
                    continue;
                }
                if !rec.finalized || rec.workspace_root != target.workspace_root {
                    bail!(
                        "cannot determine file changes for checkpoint {}",
                        rec.checkpoint_id
                    );
                }
                if !undo {
                    protected.extend(rec.affected_paths.iter());
                    continue;
                }
                let dir = self.files_dir(session_id, &rec.checkpoint_id);
                if !dir.is_dir() {
                    bail!("missing files for checkpoint {}", rec.checkpoint_id);
                }
                for rel in &rec.affected_paths {
                    if !protected.contains(rel) {
                        paths.insert(rel.clone(), dir.clone());
                    }
                }
            }
            restored = Some(edits.restore(target, paths)?);
            Ok(())
        });
        edits.finish(result).map(|count| (count, restored))
    }

    /// Restore ONLY the exact pre-turn checkpoint for `turn_id`. Never falls back
    /// to an unrelated checkpoint (which could delete outputs from kept turns).
    pub fn restore_for_turn(
        &self,
        session_id: &str,
        turn_id: &str,
    ) -> Result<Option<SessionCheckpointRestoreResult>> {
        let target_id = {
            let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            let index = self.load_index(session_id);
            index
                .entries
                .iter()
                .rev()
                .find(|e| e.turn_id == turn_id)
                .map(|e| e.checkpoint_id.clone())
        };
        let Some(chk_id) = target_id else {
            return Ok(None);
        };
        self.restore_checkpoint(session_id, &chk_id).map(Some)
    }

    pub fn clear_session(&self, session_id: &str) {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let _ = fs::remove_dir_all(self.session_dir(session_id));
    }

    pub fn clear_all(&self) {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let _ = fs::remove_dir_all(&self.base_dir);
    }
}

fn encode_session_dir_name(session_id: &str) -> String {
    let mut out = String::with_capacity(session_id.len());
    for b in session_id.bytes() {
        if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' {
            out.push(b as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "~{b:02x}");
        }
    }
    if out.is_empty() { "_".into() } else { out }
}

fn create_private_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn excluded_set() -> HashSet<&'static str> {
    EXCLUDED_DIRS.iter().copied().collect()
}

fn collect_regular_files(root: &Path) -> Result<BTreeMap<PathBuf, u64>> {
    let excluded = excluded_set();
    let mut files = BTreeMap::new();
    walk_regular(root, Path::new(""), &excluded, &mut files)?;
    Ok(files)
}

fn walk_regular(
    root: &Path,
    rel: &Path,
    excluded: &HashSet<&str>,
    files: &mut BTreeMap<PathBuf, u64>,
) -> Result<()> {
    let dir = if rel.as_os_str().is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    };
    let mut entries: Vec<_> = fs::read_dir(&dir)?.collect::<io::Result<Vec<_>>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name();
        let Ok(meta) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        let ft = meta.file_type();
        // Safely skip symlinks and special files rather than failing the whole checkpoint.
        if ft.is_symlink() || !(ft.is_file() || ft.is_dir()) {
            continue;
        }
        let child_rel = if rel.as_os_str().is_empty() {
            PathBuf::from(&name)
        } else {
            rel.join(&name)
        };
        if ft.is_dir() {
            if name.to_str().is_some_and(|s| excluded.contains(s)) {
                continue;
            }
            walk_regular(root, &child_rel, excluded, files)?;
        } else if ft.is_file() {
            files.insert(child_rel, meta.len());
        }
    }
    Ok(())
}

fn copy_workspace_tree(
    source: &Path,
    dest: &Path,
    max_bytes: u64,
    skipped_paths: &mut Vec<PathBuf>,
) -> Result<()> {
    let mut remaining = max_bytes;
    let mut created_dirs = HashSet::new();
    created_dirs.insert(dest.to_path_buf());
    for (rel, len) in collect_regular_files(source)? {
        remaining = remaining
            .checked_sub(len)
            .ok_or_else(|| eyre!("workspace exceeds checkpoint size limit"))?;
        let target = dest.join(&rel);
        if let Some(parent) = target.parent()
            && created_dirs.insert(parent.to_path_buf())
        {
            fs::create_dir_all(parent)?;
        }
        if fs::copy(source.join(&rel), &target).is_err() {
            skipped_paths.push(rel);
        }
    }
    Ok(())
}

/// The undo files remain on the same volume until both the filesystem
/// changes and (for a rollback) the SQLite transaction have succeeded.
#[derive(Default)]
struct FileEdits {
    staging: Option<tempfile::TempDir>,
    applied: Vec<(PathBuf, Option<PathBuf>)>,
    created_dirs: Vec<PathBuf>,
}

impl FileEdits {
    fn restore(
        &mut self,
        rec: &CheckpointRecord,
        paths: BTreeMap<PathBuf, impl AsRef<Path>>,
    ) -> Result<SessionCheckpointRestoreResult> {
        let root = &rec.workspace_root;
        if fs::canonicalize(root)? != *root || !root.is_dir() {
            bail!("workspace moved since checkpoint");
        }
        let mut result = SessionCheckpointRestoreResult {
            session_id: rec.session_id.clone(),
            checkpoint_id: rec.checkpoint_id.clone(),
            removed_added_files: Vec::new(),
            restored_modified_files: Vec::new(),
            recreated_deleted_files: Vec::new(),
        };
        if paths.is_empty() {
            return Ok(result);
        }
        let temp = tempfile::Builder::new()
            .prefix(".octos-restore-")
            .tempdir_in(root)?;
        let staging = self.staging.insert(temp).path();
        let mut pending = Vec::new();
        for (i, (rel, snapshot)) in paths.into_iter().enumerate() {
            let dst = root.join(&rel);
            let src = snapshot.as_ref().join(&rel);
            // Refuse a file/directory conflict or a symlink anywhere in
            // the destination before touching the first workspace file.
            let mut parent = root.clone();
            for component in rel.components() {
                let std::path::Component::Normal(name) = component else {
                    bail!("invalid checkpoint path");
                };
                parent.push(name);
                if parent != dst {
                    match fs::symlink_metadata(&parent) {
                        Ok(m) if m.file_type().is_dir() => {}
                        Ok(_) => bail!("not a directory: {}", parent.display()),
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                        Err(e) => return Err(e.into()),
                    }
                }
            }
            let exists = regular_file(&dst)?;
            let restore = regular_file(&src)?;
            let name = rel.to_string_lossy().into_owned();
            match (exists, restore) {
                (true, true) if files_equal(&src, &dst)? => continue,
                (true, true) => result.restored_modified_files.push(name),
                (true, false) => result.removed_added_files.push(name),
                (false, true) => result.recreated_deleted_files.push(name),
                (false, false) => continue,
            }
            let staged = staging.join(format!("new-{i}"));
            if restore {
                fs::copy(src, &staged)?;
            }
            pending.push((
                dst,
                exists.then(|| staging.join(format!("old-{i}"))),
                restore.then_some(staged),
            ));
        }
        for (dst, backup, staged) in pending {
            if let Some(backup) = &backup {
                fs::rename(&dst, backup)?;
            } else if let Some(parent) = dst.parent() {
                let mut missing: Vec<_> = parent.ancestors().take_while(|d| !d.exists()).collect();
                while let Some(dir) = missing.pop() {
                    fs::create_dir(dir)?;
                    self.created_dirs.push(dir.to_owned());
                }
            }
            self.applied.push((dst.clone(), backup));
            if let Some(staged) = staged {
                fs::rename(staged, dst)?;
            }
        }
        Ok(result)
    }

    fn finish<T>(self, result: Result<T>) -> Result<T> {
        if let Err(err) = result {
            let mut failed = None;
            for (target, backup) in self.applied.iter().rev() {
                if let Err(e) = fs::remove_file(target)
                    && e.kind() != io::ErrorKind::NotFound
                {
                    failed = Some(e);
                    continue;
                }
                if let Some(old) = backup
                    && let Err(e) = fs::rename(old, target)
                {
                    failed = Some(e);
                }
            }
            for dir in self.created_dirs.iter().rev() {
                let _ = fs::remove_dir(dir);
            }
            if let Some(e) = failed
                && let Some(temp) = self.staging
            {
                bail!(
                    "{err}; undo failed ({e}), retained files at {}",
                    temp.keep().display()
                );
            }
            return Err(err);
        }
        result
    }
}

fn regular_file(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() => Ok(true),
        Ok(_) => bail!("cannot restore a file at {}", path.display()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn is_regular_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file())
}

/// An explicit checkpoint represents only that turn's recorded changes.
/// Older unfinished snapshots have no change list and require a full diff.
fn scoped_diff(
    rec: &CheckpointRecord,
    snap_dir: &Path,
) -> Result<(Vec<PathBuf>, Vec<PathBuf>, Vec<PathBuf>)> {
    if rec.finalized {
        let mut added = Vec::new();
        let mut modified = Vec::new();
        let mut removed = Vec::new();
        for rel in &rec.affected_paths {
            let snap_path = snap_dir.join(rel);
            let ws_path = rec.workspace_root.join(rel);
            let in_snap = is_regular_file(&snap_path);
            let in_ws = is_regular_file(&ws_path);
            match (in_ws, in_snap) {
                (true, false) => added.push(rel.clone()),
                (false, true) => removed.push(rel.clone()),
                (true, true) => {
                    if !files_equal(&ws_path, &snap_path)? {
                        modified.push(rel.clone());
                    }
                }
                (false, false) => {}
            }
        }
        return Ok((added, modified, removed));
    }
    let (mut added, modified, removed) = diff_trees(snap_dir, &rec.workspace_root)?;
    let skipped: HashSet<_> = rec.skipped_paths.iter().collect();
    added.retain(|p| !skipped.contains(p));
    Ok((added, modified, removed))
}

fn diff_trees(
    snap_dir: &Path,
    workspace_root: &Path,
) -> Result<(Vec<PathBuf>, Vec<PathBuf>, Vec<PathBuf>)> {
    let snap_files = collect_regular_files(snap_dir)?;
    let cur_files = collect_regular_files(workspace_root)?;
    let mut added = Vec::new();
    let mut modified = Vec::new();
    let mut removed = Vec::new();
    for (rel, &cur_len) in &cur_files {
        match snap_files.get(rel) {
            None => added.push(rel.clone()),
            Some(&snap_len) => {
                if cur_len != snap_len
                    || !files_equal(&workspace_root.join(rel), &snap_dir.join(rel))?
                {
                    modified.push(rel.clone());
                }
            }
        }
    }
    for rel in snap_files.keys() {
        if !cur_files.contains_key(rel) {
            removed.push(rel.clone());
        }
    }
    Ok((added, modified, removed))
}

fn files_equal(a: &Path, b: &Path) -> Result<bool> {
    let mut fa = fs::File::open(a)?;
    let mut fb = fs::File::open(b)?;
    if fa.metadata()?.len() != fb.metadata()?.len() {
        return Ok(false);
    }
    let mut buf_a = vec![0u8; 64 * 1024];
    let mut buf_b = vec![0u8; 64 * 1024];
    loop {
        let n = fa.read(&mut buf_a)?;
        if n == 0 {
            return Ok(fb.read(&mut buf_b)? == 0);
        }
        fb.read_exact(&mut buf_b[..n])?;
        if buf_a[..n] != buf_b[..n] {
            return Ok(false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkpoint_manager_persists_across_restarts_and_skips_symlinks() {
        let data = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let file = ws.path().join("notes.txt");
        fs::write(&file, "before turn 1").unwrap();
        #[cfg(unix)]
        let _ = std::os::unix::fs::symlink("/etc/hosts", ws.path().join("external_link"));

        let chk = {
            let mgr = CheckpointManager::new(data.path().to_path_buf());
            mgr.capture_before_turn("ses_persist", ws.path(), "trn_1", "Edit notes")
                .expect("capture persistent checkpoint")
        };

        fs::write(&file, "after turn 1").unwrap();
        fs::write(ws.path().join("extra.txt"), "new file").unwrap();

        // Simulate server restart with a brand new CheckpointManager on the same data_dir.
        let mgr2 = CheckpointManager::new(data.path().to_path_buf());
        let listed = mgr2.list_checkpoints("ses_persist");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].checkpoint_id, chk.checkpoint_id);
        assert_eq!(listed[0].changed_files, 2);

        let restored = mgr2
            .restore_checkpoint("ses_persist", &chk.checkpoint_id)
            .unwrap();
        assert_eq!(restored.removed_added_files, vec!["extra.txt".to_string()]);
        assert_eq!(
            restored.restored_modified_files,
            vec!["notes.txt".to_string()]
        );
        assert_eq!(fs::read_to_string(&file).unwrap(), "before turn 1");
        assert!(!ws.path().join("extra.txt").exists());
    }

    #[test]
    fn finalized_rollback_never_deletes_external_or_unmatched_turn_deliverables() {
        let data = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let mgr = CheckpointManager::new(data.path().to_path_buf());

        // Turn 1 generates `report.md`.
        let chk1 = mgr
            .capture_before_turn("ses_safe", ws.path(), "trn_1", "Generate report")
            .unwrap();
        fs::write(ws.path().join("report.md"), "# Final Report\n").unwrap();
        mgr.finalize_turn("ses_safe", "trn_1");

        // Turn 2 only edits `scratch.txt`.
        let chk2 = mgr
            .capture_before_turn("ses_safe", ws.path(), "trn_2", "Edit scratch")
            .unwrap();
        fs::write(ws.path().join("scratch.txt"), "temp").unwrap();
        mgr.finalize_turn("ses_safe", "trn_2");

        // External/user output written AFTER Turn 2 (not touched by Turn 2).
        fs::write(ws.path().join("user_deliverable.pdf"), "PDFDATA").unwrap();

        // Restoring Turn 2 must remove `scratch.txt`, preserve `report.md` AND `user_deliverable.pdf`!
        let restored = mgr
            .restore_checkpoint("ses_safe", &chk2.checkpoint_id)
            .unwrap();
        assert_eq!(
            restored.removed_added_files,
            vec!["scratch.txt".to_string()]
        );
        assert!(ws.path().join("report.md").exists());
        assert!(ws.path().join("user_deliverable.pdf").exists());
        assert!(!ws.path().join("scratch.txt").exists());

        // Exact lookup for a missing turn ID must NEVER fall back to chk1/chk2 and delete report.md!
        assert!(
            mgr.restore_for_turn("ses_safe", "trn_readonly_no_chk")
                .unwrap()
                .is_none()
        );
        assert!(ws.path().join("report.md").exists());
        assert!(ws.path().join("user_deliverable.pdf").exists());
        let _ = chk1;
    }

    #[test]
    fn finalized_list_checkpoints_counts_only_recorded_affected_paths() {
        let data = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        fs::write(ws.path().join("unchanged.txt"), "baseline").unwrap();
        let mgr = CheckpointManager::new(data.path().to_path_buf());

        // Turn 1 makes no file changes.
        let chk1 = mgr
            .capture_before_turn("ses_fast", ws.path(), "trn_1", "Read-only query")
            .unwrap();
        mgr.finalize_turn("ses_fast", "trn_1");

        // Turn 2 modifies `edited.txt` and creates `later.txt`.
        let chk2 = mgr
            .capture_before_turn("ses_fast", ws.path(), "trn_2", "Write file")
            .unwrap();
        fs::write(ws.path().join("edited.txt"), "v1").unwrap();
        mgr.finalize_turn("ses_fast", "trn_2");

        // Unrelated later file must not inflate Turn 1 or Turn 2 changed_files.
        fs::write(ws.path().join("external.txt"), "unrelated").unwrap();

        let listed = mgr.list_checkpoints("ses_fast");
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].checkpoint_id, chk2.checkpoint_id);
        assert_eq!(listed[0].changed_files, 1);
        assert_eq!(listed[1].checkpoint_id, chk1.checkpoint_id);
        assert_eq!(listed[1].changed_files, 0);
    }
}

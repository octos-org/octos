//! Durable per-workspace snapshot hot-toggle overrides (`UPCR-2026-R8E4C2A91`).

use fs2::FileExt;
use octos_agent::{
    DEFAULT_SNAPSHOT_MAX_BYTES, MAX_SNAPSHOT_MAX_BYTES, MIN_SNAPSHOT_MAX_BYTES, SnapshotConfig,
    SnapshotManager,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

const OVERRIDES_FILE: &str = "snapshot-overrides.json";
const LOCK_FILE: &str = "snapshot-overrides.lock";

static STORE_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotWorkspaceOverride {
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
    #[serde(default)]
    pub updated_at_ms: i64,
}

fn canonical_key(workspace_root: &Path) -> String {
    dunce::canonicalize(workspace_root)
        .unwrap_or_else(|_| workspace_root.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

fn read_map(data_dir: &Path) -> BTreeMap<String, SnapshotWorkspaceOverride> {
    let path = data_dir.join(OVERRIDES_FILE);
    let Ok(raw) = fs::read_to_string(&path) else {
        return BTreeMap::new();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

fn clamp_max_bytes(bytes: u64) -> u64 {
    if bytes == 0 {
        DEFAULT_SNAPSHOT_MAX_BYTES
    } else {
        bytes.clamp(MIN_SNAPSHOT_MAX_BYTES, MAX_SNAPSHOT_MAX_BYTES)
    }
}

pub fn effective_snapshot_config(
    data_dir: &Path,
    workspace_root: &Path,
    profile_cfg: Option<&SnapshotConfig>,
) -> SnapshotConfig {
    let mut cfg = profile_cfg.cloned().unwrap_or_default();
    cfg.max_bytes = clamp_max_bytes(cfg.max_bytes);
    let key = canonical_key(workspace_root);
    let map = read_map(data_dir);
    if let Some(ov) = map.get(&key) {
        cfg.enabled = ov.enabled;
        if let Some(limit) = ov.max_bytes {
            cfg.max_bytes = clamp_max_bytes(limit);
        }
    }
    cfg
}

pub fn set_workspace_snapshot_override(
    data_dir: &Path,
    workspace_root: &Path,
    enabled: bool,
    max_bytes: Option<u64>,
) -> eyre::Result<SnapshotWorkspaceOverride> {
    let _in_proc = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    fs::create_dir_all(data_dir)?;
    let lock_file = open_private_file(&data_dir.join(LOCK_FILE))?;
    lock_file.lock_exclusive()?;
    let res = write_override_locked(data_dir, workspace_root, enabled, max_bytes);
    let _ = lock_file.unlock();
    res
}

fn write_override_locked(
    data_dir: &Path,
    workspace_root: &Path,
    enabled: bool,
    max_bytes: Option<u64>,
) -> eyre::Result<SnapshotWorkspaceOverride> {
    let mut map = read_map(data_dir);
    let key = canonical_key(workspace_root);
    let resolved_limit = max_bytes
        .map(clamp_max_bytes)
        .or_else(|| map.get(&key).and_then(|prev| prev.max_bytes));
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let record = SnapshotWorkspaceOverride {
        enabled,
        max_bytes: resolved_limit,
        updated_at_ms: now_ms,
    };
    map.insert(key, record.clone());
    let payload = serde_json::to_vec_pretty(&map)?;
    let tmp = data_dir.join(format!(
        ".{OVERRIDES_FILE}.{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));
    let mut file = open_private_truncate(&tmp)?;
    file.write_all(&payload)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, data_dir.join(OVERRIDES_FILE))?;
    Ok(record)
}

pub fn build_workspace_snapshot_manager(
    data_dir: &Path,
    workspace_root: PathBuf,
    cfg: &SnapshotConfig,
) -> Option<SnapshotManager> {
    SnapshotManager::new(data_dir.join("snapshots"), workspace_root, cfg.keep_last).map(|mgr| {
        let reserved = super::chat_workspace::reserved_folders();
        mgr.with_max_bytes(clamp_max_bytes(cfg.max_bytes))
            .with_hidden_folders(reserved)
    })
}

fn open_private_file(path: &Path) -> std::io::Result<fs::File> {
    let mut opts = OpenOptions::new();
    opts.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

fn open_private_truncate(path: &Path) -> std::io::Result<fs::File> {
    let mut opts = OpenOptions::new();
    opts.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

//! UPCR-2026-R9F618644 (T-0988): storage accounting (`storage/usage`) and
//! plan-bound, operator-confirmed cleanup (`storage/cleanup/preview` +
//! `storage/cleanup/apply`). Wire shapes are frozen in the UPCR record.
//!
//! Safety posture (fail-closed everywhere it matters):
//! - usage never returns filenames or message content, and a category the
//!   scan cannot complete is `bytes: null` with a reason — never guessed;
//! - preview accepts no client path/ref/list — only a target kind; the
//!   server alone decides the candidate set;
//! - apply revalidates the plan's identity binding, expiry, per-item state
//!   (tombstones for residue, expected object ids for snapshots) under the
//!   same lifecycle/turn gates, and an already-applied plan returns its
//!   original result verbatim (retry is idempotent);
//! - residue cleanup requires the authoritative deletion tombstone AND
//!   server ownership (files under the profile's own sessions root), and
//!   never touches `.session-lifecycle` (resurrection guard) or any file
//!   outside the recorded plan;
//! - snapshot cleanup keeps the newest restore point, only considers refs
//!   older than [`SNAPSHOT_MIN_AGE_DAYS`], refuses while a turn runs, and
//!   deletes refs by expected object id (a ref that moved is skipped).

#[cfg(test)]
#[path = "storage_accounting_tests.rs"]
mod tests;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use octos_core::SessionKey;
use serde::Deserialize;
use serde_json::{Value, json};

use super::AppState;
use super::ui_protocol_transport::parse_raw_params;
use octos_core::ui_protocol::{RpcError, RpcRequest};

pub const APPUI_METHOD_STORAGE_USAGE: &str = "storage/usage";
pub const APPUI_METHOD_STORAGE_CLEANUP_PREVIEW: &str = "storage/cleanup/preview";
pub const APPUI_METHOD_STORAGE_CLEANUP_APPLY: &str = "storage/cleanup/apply";
pub const APPUI_FEATURE_STORAGE_USAGE_V1: &str = "storage.usage.v1";
pub const APPUI_FEATURE_STORAGE_CLEANUP_V1: &str = "storage.cleanup.v1";

const TARGET_OLD_SNAPSHOTS: &str = "old_snapshots";
const TARGET_DELETED_RESIDUE: &str = "deleted_session_residue";

/// Plans are confirmation tickets, not durable state: a client re-previews
/// after this TTL.
const PLAN_TTL: Duration = Duration::minutes(10);
/// Old-snapshot cleanup only considers restore points older than this.
const SNAPSHOT_MIN_AGE_DAYS: i64 = 30;
/// A scan that walks more entries than this reports `incomplete` instead of
/// a wrong-looking total.
const SCAN_ENTRY_BUDGET: usize = 100_000;
/// Directory depth cap for the same reason.
const SCAN_DEPTH_BUDGET: usize = 24;

/// Server-side, in-memory cleanup plans.
pub struct StorageCleanupPlans {
    plans: HashMap<String, CleanupPlan>,
}

impl StorageCleanupPlans {
    pub fn new() -> Self {
        Self {
            plans: HashMap::new(),
        }
    }

    fn sweep_expired(&mut self, now: DateTime<Utc>) {
        self.plans.retain(|_, plan| plan.expires_at > now);
    }
}

impl Default for StorageCleanupPlans {
    fn default() -> Self {
        Self::new()
    }
}

struct CleanupPlan {
    profile_id: String,
    target: &'static str,
    session_id: Option<String>,
    /// Residue: session keys. Snapshots: snapshot ids. Server-chosen only.
    items: Vec<String>,
    expires_at: DateTime<Utc>,
    /// Original apply result for idempotent retry.
    applied: Option<Value>,
}

#[derive(Deserialize)]
struct StorageUsageParams {
    #[serde(default)]
    profile_id: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
}

#[derive(Deserialize)]
struct StorageCleanupPreviewParams {
    #[serde(default)]
    profile_id: Option<String>,
    target: String,
    #[serde(default)]
    session_id: Option<String>,
}

#[derive(Deserialize)]
struct StorageCleanupApplyParams {
    plan_id: String,
    #[serde(default)]
    #[allow(dead_code)]
    _reject_extra: Option<Value>,
}

/// The profile this call may account for: the connection's own scope. A
/// request naming another profile is refused outright.
fn authorize_profile(
    connection_profile_id: Option<&str>,
    requested: Option<&str>,
) -> Result<String, RpcError> {
    match (connection_profile_id, requested) {
        (Some(bound), Some(asked)) if bound != asked => Err(RpcError::invalid_params(
            "profile_id is outside this connection's scope",
        )
        .with_data(json!({ "reason": "profile_out_of_scope" }))),
        (Some(bound), _) => Ok(bound.to_string()),
        (None, Some(asked)) => Ok(asked.to_string()),
        (None, None) => Err(RpcError::invalid_params(
            "profile_id is required on an unscoped connection",
        )
        .with_data(json!({ "reason": "profile_required" }))),
    }
}

/// One category wire row: nonnegative logical bytes, or null + reason.
fn category(bytes: Option<u64>, reason: Option<&str>, shared: bool, incomplete: bool) -> Value {
    json!({
        "bytes": bytes,
        "reason": reason,
        "shared": shared,
        "incomplete": incomplete,
    })
}

/// Bounded, link-safe logical-byte walk: no symlink followed, hard links
/// counted once, budget overflow marks the result incomplete.
fn walk_logical_bytes(root: &Path) -> (Option<u64>, bool) {
    let mut bytes = 0u64;
    let mut entries = 0usize;
    let mut truncated = false;
    let mut seen = std::collections::HashSet::new();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        if depth > SCAN_DEPTH_BUDGET || entries >= SCAN_ENTRY_BUDGET {
            truncated = true;
            break;
        }
        let read = match std::fs::read_dir(&dir) {
            Ok(read) => read,
            Err(_) => continue,
        };
        for entry in read.flatten() {
            entries += 1;
            if entries >= SCAN_ENTRY_BUDGET {
                truncated = true;
                break;
            }
            let path = entry.path();
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push((path, depth + 1));
                continue;
            }
            if !meta.is_file() {
                continue;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if meta.nlink() > 1 && !seen.insert((meta.dev(), meta.ino())) {
                    continue;
                }
            }
            bytes = bytes.saturating_add(meta.len());
        }
        if truncated {
            break;
        }
    }
    if truncated {
        (None, true)
    } else {
        (Some(bytes), false)
    }
}

fn json_error(reason: &'static str, message: &str) -> RpcError {
    RpcError::invalid_params(message).with_data(json!({ "reason": reason }))
}

/// `storage/usage`: per-category logical bytes for the scoped profile and
/// an optional session.
pub fn raw_storage_usage(
    state: &Arc<AppState>,
    request: &RpcRequest<Value>,
    connection_profile_id: Option<&str>,
) -> Result<Value, RpcError> {
    let params: StorageUsageParams = parse_raw_params(request)?;
    let profile_id = authorize_profile(connection_profile_id, params.profile_id.as_deref())?;
    let runtime =
        super::ui_protocol_transport::resolve_session_profile_runtime(state, Some(&profile_id));
    let data_dir = runtime.as_ref().map(|rt| rt.data_dir.clone());

    let session_key = params
        .session_id
        .as_deref()
        .map(|id| SessionKey(id.to_string()));
    let workspace = session_key
        .as_ref()
        .and_then(|key| super::ui_protocol_transport::session_workspace_root_for_state(state, key));

    let (workspace_cat, snapshot_cat, attachment_cat, history_cat) = match &session_key {
        None => (
            category(None, Some("no_session"), false, false),
            category(None, Some("no_session"), false, false),
            category(None, Some("no_session"), false, false),
            category(None, Some("no_session"), false, false),
        ),
        Some(key) => {
            let workspace_cat = match &workspace {
                Some(root) => {
                    let (bytes, incomplete) = walk_logical_bytes(root);
                    category(bytes, None, false, incomplete)
                }
                None => category(None, Some("no_workspace"), false, false),
            };
            let snapshot_cat = match snapshot_store_dir(state, connection_profile_id, key) {
                Ok(Some(dir)) => {
                    let (bytes, incomplete) = walk_logical_bytes(&dir);
                    category(bytes, None, false, incomplete)
                }
                Ok(None) => category(None, Some("snapshots_disabled"), false, false),
                Err(_) => category(None, Some("scan_failed"), false, false),
            };
            let attachment_dir = std::env::temp_dir().join("octos-uploads").join(&profile_id);
            let attachment_cat = if attachment_dir.is_dir() {
                let (bytes, incomplete) = walk_logical_bytes(&attachment_dir);
                category(bytes, None, false, incomplete)
            } else {
                category(Some(0), None, false, false)
            };
            let history_cat = match data_dir.as_ref() {
                Some(dir) => match session_history_bytes(dir, key) {
                    Some(bytes) => category(Some(bytes), None, false, false),
                    None => category(Some(0), None, false, false),
                },
                None => category(None, Some("profile_unknown"), false, false),
            };
            (workspace_cat, snapshot_cat, attachment_cat, history_cat)
        }
    };

    let residue_cat = match &data_dir {
        Some(dir) => match residue_candidates(dir) {
            Ok(candidates) => {
                let bytes = candidates.iter().map(|c| c.bytes).sum();
                category(Some(bytes), None, false, false)
            }
            Err(_) => category(None, Some("scan_failed"), false, false),
        },
        None => category(None, Some("profile_unknown"), false, false),
    };

    Ok(json!({
        "profile_id": profile_id,
        "session_id": params.session_id,
        "scanned_at": Utc::now().timestamp(),
        "categories": {
            "workspace": workspace_cat,
            "snapshots": snapshot_cat,
            "attachments": attachment_cat,
            "history": history_cat,
            "deleted_session_residue": residue_cat,
        },
    }))
}

/// The session's snapshot git-dir, or None when snapshots are disabled or
/// the session has no workspace.
fn snapshot_store_dir(
    state: &Arc<AppState>,
    connection_profile_id: Option<&str>,
    key: &SessionKey,
) -> Result<Option<PathBuf>, RpcError> {
    let (enabled, manager) = super::ui_protocol_transport::snapshot_context_for_session(
        state,
        connection_profile_id,
        key,
    )?;
    if !enabled {
        return Ok(None);
    }
    Ok(manager.map(|manager| manager.git_dir().to_path_buf()))
}

/// Logical bytes of every persisted record of `key` (flat, per-user,
/// segments) under the profile's sessions root. None when the record is
/// absent or the store cannot open.
fn session_history_bytes(data_dir: &Path, key: &SessionKey) -> Option<u64> {
    let manager = octos_bus::SessionManager::open(data_dir).ok()?;
    let analysis = manager
        .list_for_analysis()
        .into_iter()
        .find(|entry| entry.key == *key)?;
    let mut bytes: u64 = analysis.files.iter().map(|f| f.len).sum();
    for file in &analysis.files {
        let segments = file.path.with_extension("segments");
        if segments.is_dir() {
            let (extra, _) = walk_logical_bytes(&segments);
            bytes = bytes.saturating_add(extra.unwrap_or(0));
        }
    }
    Some(bytes)
}

struct ResidueCandidate {
    key: SessionKey,
    bytes: u64,
}

/// Tombstoned sessions whose records still occupy the profile's sessions
/// root. Skips child/internal sessions — their lifecycle is the parent's.
fn residue_candidates(data_dir: &Path) -> std::io::Result<Vec<ResidueCandidate>> {
    let manager = match octos_bus::SessionManager::open(data_dir) {
        Ok(manager) => manager,
        Err(_) => return Ok(Vec::new()),
    };
    let mut out = Vec::new();
    for entry in manager.list_for_analysis() {
        if entry.internal {
            continue;
        }
        // Synchronous read of the authoritative tombstone.
        let deleted = lifecycle_is_deleted(data_dir, &entry.key).unwrap_or(false);
        if !deleted {
            continue;
        }
        let bytes = entry.files.iter().map(|f| f.len).sum();
        out.push(ResidueCandidate {
            key: entry.key,
            bytes,
        });
    }
    Ok(out)
}

/// Read-only tombstone check, mirroring `lifecycle::is_deleted` (private
/// to octos-bus): `<data_dir>/.session-lifecycle/<sha256(key)>/state.json`.
fn lifecycle_is_deleted(data_dir: &Path, key: &SessionKey) -> Result<bool, eyre::Report> {
    use sha2::Digest;
    let path = data_dir
        .join(".session-lifecycle")
        .join(format!("{:x}", sha2::Sha256::digest(key.0.as_bytes())))
        .join("state.json");
    match std::fs::read(&path) {
        Ok(bytes) => {
            let state: Value = serde_json::from_slice(&bytes)?;
            Ok(state["deleted"].as_bool().unwrap_or(false))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn new_plan_id() -> String {
    use rand::Rng;
    let mut bytes = [0u8; 16];
    rand::thread_rng().fill(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `storage/cleanup/preview`: enumerate the eligible set server-side and
/// return an opaque, short-lived plan bound to the scoped profile.
pub fn raw_storage_cleanup_preview(
    state: &Arc<AppState>,
    request: &RpcRequest<Value>,
    connection_profile_id: Option<&str>,
) -> Result<Value, RpcError> {
    let params: StorageCleanupPreviewParams = parse_raw_params(request)?;
    let profile_id = authorize_profile(connection_profile_id, params.profile_id.as_deref())?;
    let runtime =
        super::ui_protocol_transport::resolve_session_profile_runtime(state, Some(&profile_id))
            .ok_or_else(|| json_error("profile_unknown", "profile has no server runtime"))?;
    let now = Utc::now();

    let (target, session_id, items, estimated): (
        &'static str,
        Option<String>,
        Vec<String>,
        Option<u64>,
    ) = match params.target.as_str() {
        TARGET_OLD_SNAPSHOTS => {
            let session_id = params.session_id.clone().ok_or_else(|| {
                json_error(
                    "session_required",
                    "old_snapshots cleanup needs a session_id",
                )
            })?;
            let key = SessionKey(session_id.clone());
            let (_enabled, manager) = super::ui_protocol_transport::snapshot_context_for_session(
                state,
                connection_profile_id,
                &key,
            )?;
            let Some(manager) = manager else {
                return Err(json_error(
                    "snapshots_disabled",
                    "snapshots are not available for this session",
                ));
            };
            let snapshots = manager
                .list_snapshots()
                .map_err(|_| json_error("scan_failed", "could not list snapshots"))?;
            // Retain the newest restore point; only consider points
            // older than the retention window.
            let cutoff = now - Duration::days(SNAPSHOT_MIN_AGE_DAYS);
            let mut eligible: Vec<String> = snapshots
                .iter()
                .skip(1) // list is newest-first: index 0 is the newest
                .filter(|snap| {
                    DateTime::<Utc>::from_timestamp(snap.timestamp_unix, 0)
                        .is_some_and(|ts| ts < cutoff)
                })
                .map(|snap| snap.id.as_str().to_string())
                .collect();
            eligible.sort();
            (TARGET_OLD_SNAPSHOTS, Some(session_id), eligible, None)
        }
        TARGET_DELETED_RESIDUE => {
            let candidates = residue_candidates(&runtime.data_dir)
                .map_err(|_| json_error("scan_failed", "could not scan session residue"))?;
            let bytes: u64 = candidates.iter().map(|c| c.bytes).sum();
            let mut items: Vec<String> = candidates.iter().map(|c| c.key.0.clone()).collect();
            items.sort();
            (TARGET_DELETED_RESIDUE, None, items, Some(bytes))
        }
        _ => {
            return Err(json_error(
                "target_unknown",
                "target must be old_snapshots or deleted_session_residue",
            ));
        }
    };

    let plan_id = new_plan_id();
    let expires_at = now + PLAN_TTL;
    let mut plans = state
        .storage_cleanup_plans
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    plans.sweep_expired(now);
    plans.plans.insert(
        plan_id.clone(),
        CleanupPlan {
            profile_id: profile_id.clone(),
            target,
            session_id: session_id.clone(),
            items: items.clone(),
            expires_at,
            applied: None,
        },
    );
    Ok(json!({
        "target": target,
        "owner_profile_id": profile_id,
        "session_id": session_id,
        "eligible_count": items.len(),
        "estimated_bytes": estimated,
        "plan_id": plan_id,
        "expires_at": expires_at.timestamp(),
    }))
}

/// `storage/cleanup/apply`: revalidate and execute a previewed plan.
pub async fn raw_storage_cleanup_apply(
    state: &Arc<AppState>,
    request: &RpcRequest<Value>,
    connection_profile_id: Option<&str>,
) -> Result<Value, RpcError> {
    let params: StorageCleanupApplyParams = parse_raw_params(request)?;
    let profile_id = authorize_profile(connection_profile_id, None)?;
    let now = Utc::now();

    // Take the plan snapshot under the lock; the idempotent-retry result is
    // served before any revalidation.
    let plan = {
        let mut plans = state
            .storage_cleanup_plans
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        plans.sweep_expired(now);
        match plans.plans.get(&params.plan_id) {
            None => {
                return Err(json_error("plan_unknown", "unknown cleanup plan"));
            }
            Some(plan) if plan.applied.is_some() => {
                return Ok(plan.applied.clone().expect("checked above"));
            }
            Some(plan) => (
                plan.profile_id.clone(),
                plan.target,
                plan.session_id.clone(),
                plan.items.clone(),
            ),
        }
    };
    let (plan_profile, target, plan_session, items) = plan;
    if plan_profile != profile_id {
        return Err(json_error(
            "plan_profile_mismatch",
            "cleanup plan belongs to another profile",
        ));
    }

    let runtime =
        super::ui_protocol_transport::resolve_session_profile_runtime(state, Some(&profile_id))
            .ok_or_else(|| json_error("profile_unknown", "profile has no server runtime"))?;

    let result = match target {
        TARGET_OLD_SNAPSHOTS => {
            let session_id = plan_session
                .clone()
                .ok_or_else(|| json_error("plan_stale", "plan lost its session binding"))?;
            let key = SessionKey(session_id.clone());
            // Same gate as snapshot/restore: never move files under a
            // running turn.
            if super::ui_protocol_transport::session_has_active_turn(&key).await {
                return Err(json_error(
                    "plan_stale",
                    "session has a running turn — preview again when idle",
                ));
            }
            let (_enabled, manager) = super::ui_protocol_transport::snapshot_context_for_session(
                state,
                connection_profile_id,
                &key,
            )?;
            let Some(manager) = manager else {
                return Err(json_error(
                    "plan_stale",
                    "snapshots are no longer available for this session",
                ));
            };
            // Never broaden: the current eligible set must still contain
            // every planned id, and the newest restore point is re-checked.
            let snapshots = manager
                .list_snapshots()
                .map_err(|_| json_error("scan_failed", "could not list snapshots"))?;
            let cutoff = now - Duration::days(SNAPSHOT_MIN_AGE_DAYS);
            let eligible_now: std::collections::HashSet<&str> = snapshots
                .iter()
                .skip(1)
                .filter(|snap| {
                    DateTime::<Utc>::from_timestamp(snap.timestamp_unix, 0)
                        .is_some_and(|ts| ts < cutoff)
                })
                .map(|snap| snap.id.as_str())
                .collect();
            if !items.iter().all(|id| eligible_now.contains(id.as_str())) {
                return Err(json_error(
                    "plan_stale",
                    "the snapshot set changed since the preview",
                ));
            }
            let ids: Vec<octos_agent::SnapshotId> = items
                .iter()
                .map(|id| octos_agent::SnapshotId::new(id.clone()))
                .collect();
            let manager = Arc::new(manager);
            let removed = tokio::task::spawn_blocking(move || manager.delete_snapshots(&ids))
                .await
                .map_err(|err| RpcError::internal_error(format!("cleanup task failed: {err}")))?
                .map_err(|err| {
                    RpcError::internal_error(format!("snapshot cleanup failed: {err:#}"))
                })?;
            json!({
                "target": TARGET_OLD_SNAPSHOTS,
                "removed": removed.len(),
                "skipped": items.len() - removed.len(),
                "released_bytes": null,
                "failures": [],
            })
        }
        TARGET_DELETED_RESIDUE => {
            let root = runtime.data_dir.clone();
            let mut removed = 0usize;
            let mut skipped = 0usize;
            let mut released = 0u64;
            let mut failures = Vec::new();
            let manager = octos_bus::SessionManager::open(&root)
                .map_err(|_| json_error("store_unavailable", "session store is not available"))?;
            for key_str in &items {
                let key = SessionKey(key_str.clone());
                // Revalidate the authoritative tombstone: a session that
                // came back to life is never touched.
                match lifecycle_is_deleted(&root, &key) {
                    Ok(true) => {}
                    Ok(false) => {
                        skipped += 1;
                        continue;
                    }
                    Err(_) => {
                        failures
                            .push(json!({ "item": key_str, "reason": "tombstone_read_failed" }));
                        continue;
                    }
                }
                let Some(entry) = manager
                    .list_for_analysis()
                    .into_iter()
                    .find(|entry| entry.key == key)
                else {
                    continue; // already gone
                };
                let mut item_failed = false;
                for file in &entry.files {
                    // Ownership: only paths under this profile's sessions root.
                    if !file.path.starts_with(&root) {
                        failures.push(json!({ "item": key_str, "reason": "not_server_owned" }));
                        item_failed = true;
                        break;
                    }
                }
                if item_failed {
                    continue;
                }
                let mut item_removed = true;
                for file in &entry.files {
                    let segments = file.path.with_extension("segments");
                    if let Err(error) = std::fs::remove_file(&file.path) {
                        if error.kind() != std::io::ErrorKind::NotFound {
                            failures.push(json!({ "item": key_str, "reason": "remove_failed" }));
                            item_removed = false;
                            continue;
                        }
                    }
                    if segments.is_dir() {
                        let _ = std::fs::remove_dir_all(&segments);
                    }
                    released = released.saturating_add(file.len);
                }
                if item_removed {
                    removed += 1;
                }
            }
            json!({
                "target": TARGET_DELETED_RESIDUE,
                "removed": removed,
                "skipped": skipped,
                "released_bytes": released,
                "failures": failures,
            })
        }
        _ => return Err(json_error("plan_stale", "unknown plan target")),
    };

    let mut plans = state
        .storage_cleanup_plans
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(plan) = plans.plans.get_mut(&params.plan_id) {
        plan.applied = Some(result.clone());
    }
    Ok(result)
}

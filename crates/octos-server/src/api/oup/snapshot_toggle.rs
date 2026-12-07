//! Per-workspace snapshot estimation, hot toggle, and cancellation (`UPCR-2026-R8E4C2A91`).

use super::super::*;
use crate::runtime::snapshot_toggle::{
    build_workspace_snapshot_manager, effective_snapshot_config, set_workspace_snapshot_override,
};
use octos_agent::{
    MAX_SNAPSHOT_MAX_BYTES, MIN_SNAPSHOT_MAX_BYTES, SnapshotCancelled, SnapshotLimitExceeded,
};
use octos_ui_protocol::ui_protocol::{UiProtocolCapabilities, WorkMode};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex as StdMutex};
use std::time::Instant;

pub(in super::super) const FEATURE: &str = "snapshot.toggle.v1";
const METHODS: [&str; 3] = ["snapshot/estimate", "snapshot/configure", "snapshot/cancel"];

static CONFIGURE_LOCKS: LazyLock<StdMutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(|| StdMutex::new(HashMap::new()));
static IN_FLIGHT_CANCELS: LazyLock<StdMutex<HashMap<PathBuf, Arc<AtomicBool>>>> =
    LazyLock::new(|| StdMutex::new(HashMap::new()));

#[derive(Default)]
struct ConfiguringGuardState {
    sessions: HashMap<SessionKey, usize>,
    workspaces: HashMap<PathBuf, usize>,
}

static SNAPSHOT_CONFIGURING: LazyLock<StdMutex<ConfiguringGuardState>> =
    LazyLock::new(|| StdMutex::new(ConfiguringGuardState::default()));

pub(in super::super) fn is_configuring_session_or_roots(
    wire_id: &SessionKey,
    store_id: &SessionKey,
    roots: &[PathBuf],
) -> bool {
    let guard = SNAPSHOT_CONFIGURING
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if guard.sessions.contains_key(wire_id)
        || (store_id != wire_id && guard.sessions.contains_key(store_id))
    {
        return true;
    }
    roots.iter().any(|r| {
        guard
            .workspaces
            .keys()
            .any(|w| super::session_worktree::paths_overlap(w, r))
    })
}

pub(in super::super) fn blocking_turns(runtime: &ServerRuntime, session: &SessionKey) -> bool {
    let workspaces: Vec<PathBuf> = {
        let guard = SNAPSHOT_CONFIGURING
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if guard.sessions.contains_key(session) {
            return true;
        }
        if guard.workspaces.is_empty() {
            return false;
        }
        guard.workspaces.keys().cloned().collect()
    };
    let entries = runtime
        .session_workspaces
        .entries
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    entries.iter().any(|((_, sid), entry)| {
        if sid != session {
            return false;
        }
        let canon =
            dunce::canonicalize(&entry.value.root).unwrap_or_else(|_| entry.value.root.clone());
        workspaces
            .iter()
            .any(|w| super::session_worktree::paths_overlap(w, &canon))
    })
}

struct SnapshotConfigureGuard {
    keys: Vec<SessionKey>,
    workspace: PathBuf,
}

impl SnapshotConfigureGuard {
    async fn acquire(
        st: &AppState,
        profile_id: &str,
        parent_root: &Path,
        wire_id: &SessionKey,
        store_id: &SessionKey,
    ) -> Result<Self, RpcError> {
        let runtime = st.server_runtime();
        let active = runtime.active_turns.lock().await;
        let canon_parent =
            dunce::canonicalize(parent_root).unwrap_or_else(|_| parent_root.to_path_buf());
        let effective_root =
            super::session_worktree::effective_git_root(st, profile_id, parent_root, wire_id);
        let canon_root = dunce::canonicalize(&effective_root).unwrap_or(effective_root);
        let mut check_roots = vec![canon_root.clone()];
        if canon_parent != canon_root {
            check_roots.push(canon_parent);
        }
        if super::session_worktree::is_mutating_session_or_roots(wire_id, store_id, &check_roots) {
            return Err(err(
                -32004,
                "worktree_transition_in_progress",
                "Wait for the current worktree operation to finish before changing snapshots",
            ));
        }
        for (sid, turn) in active.iter() {
            if matches!(&*turn.state.lock().await, TurnState::Terminal(_)) {
                continue;
            }
            let same_session = sid == wire_id || turn.store == *store_id;
            let same_workspace = !same_session
                && session_workspace_root_for_profile(runtime, Some(&turn.profile_id), sid)
                    .or_else(|| session_workspace_root_for_state(st, sid))
                    .map(|parent| {
                        let eff = super::session_worktree::effective_git_root(
                            st,
                            &turn.profile_id,
                            &parent,
                            sid,
                        );
                        dunce::canonicalize(&eff).unwrap_or(eff)
                    })
                    .is_some_and(|root| super::session_worktree::paths_overlap(&root, &canon_root));
            if same_session || same_workspace {
                return Err(err(
                    -32004,
                    "turn_in_progress",
                    "Wait for the current turn to finish before changing snapshots",
                ));
            }
        }
        if turn_commit::publishing(runtime, wire_id)
            || (store_id != wire_id && turn_commit::publishing(runtime, store_id))
        {
            return Err(err(
                -32004,
                "turn_in_progress",
                "Wait for the current local commit to finish before changing snapshots",
            ));
        }
        let mut keys = vec![wire_id.clone()];
        if store_id != wire_id {
            keys.push(store_id.clone());
        }
        {
            let mut guard = SNAPSHOT_CONFIGURING
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for k in &keys {
                *guard.sessions.entry(k.clone()).or_insert(0) += 1;
            }
            *guard.workspaces.entry(canon_root.clone()).or_insert(0) += 1;
        }
        Ok(Self {
            keys,
            workspace: canon_root,
        })
    }

    fn workspace(&self) -> &Path {
        &self.workspace
    }
}

impl Drop for SnapshotConfigureGuard {
    fn drop(&mut self) {
        let mut guard = SNAPSHOT_CONFIGURING
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for k in &self.keys {
            if let Some(count) = guard.sessions.get_mut(k) {
                if *count <= 1 {
                    guard.sessions.remove(k);
                } else {
                    *count -= 1;
                }
            }
        }
        if let Some(count) = guard.workspaces.get_mut(&self.workspace) {
            if *count <= 1 {
                guard.workspaces.remove(&self.workspace);
            } else {
                *count -= 1;
            }
        }
    }
}

pub(in super::super) fn is_method(m: &str) -> bool {
    METHODS.contains(&m)
}

pub(in super::super) fn is_async_method(m: &str) -> bool {
    m == "snapshot/configure"
}

pub(in super::super) fn spawn_dispatch(
    ws: &WsConnection,
    st: &Arc<AppState>,
    conn_profile: Option<&str>,
    id: String,
    req: &RpcRequest<Value>,
) {
    let ws = ws.clone();
    let st = Arc::clone(st);
    let conn_profile = conn_profile.map(str::to_owned);
    let req = req.clone();
    tokio::spawn(async move {
        match dispatch(&ws, &st, conn_profile.as_deref(), &req).await {
            Ok(result) => {
                let _ = send_rpc_result(&ws, id, result);
            }
            Err(error) => {
                let _ = send_rpc_error(&ws, Some(id), error);
            }
        }
    });
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Params {
    session_id: SessionKey,
    session_ref: Option<String>,
    enabled: Option<bool>,
    max_bytes: Option<u64>,
    take_initial: Option<bool>,
}

struct CancelSlotGuard {
    key: PathBuf,
    flag: Arc<AtomicBool>,
}

impl CancelSlotGuard {
    fn register(key: PathBuf) -> Self {
        let flag = Arc::new(AtomicBool::new(false));
        let mut map = IN_FLIGHT_CANCELS.lock().unwrap_or_else(|e| e.into_inner());
        map.insert(key.clone(), Arc::clone(&flag));
        Self { key, flag }
    }
}

impl Drop for CancelSlotGuard {
    fn drop(&mut self) {
        let mut map = IN_FLIGHT_CANCELS.lock().unwrap_or_else(|e| e.into_inner());
        if map
            .get(&self.key)
            .is_some_and(|existing| Arc::ptr_eq(existing, &self.flag))
        {
            map.remove(&self.key);
        }
    }
}

fn configure_lock(key: &Path) -> Arc<tokio::sync::Mutex<()>> {
    let mut map = CONFIGURE_LOCKS.lock().unwrap_or_else(|e| e.into_inner());
    Arc::clone(
        map.entry(key.to_path_buf())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
    )
}

fn err(code: i64, kind: &str, msg: impl Into<String>) -> RpcError {
    RpcError::new(code, msg.into()).with_data(json!({ "kind": kind }))
}

fn eligible_root(
    ws: &WsConnection,
    st: &AppState,
    op: &OpenedStore,
    wm: Option<WorkMode>,
) -> Option<PathBuf> {
    if ws.is_external()
        || ws.session_ingress
        || !ws.server_owns_turns()
        || wm == Some(WorkMode::Chat)
    {
        return None;
    }
    let root = dunce::canonicalize(&op.workspace.as_ref()?.root).ok()?;
    (root.is_dir() && !path_overlaps_chat_folders(st, &root)).then_some(root)
}

pub(in super::super) fn resolve_profile_snapshot_storage(
    st: &AppState,
    profile_id: &str,
) -> Result<(PathBuf, Option<octos_agent::SnapshotConfig>), RpcError> {
    if crate::runtime::host_scope::profile().is_some_and(|id| id != profile_id) {
        return Err(RpcError::permission_denied("profile is outside host scope"));
    }
    if let Some(rt) = resolve_session_profile_runtime(st, Some(profile_id)) {
        return Ok((rt.data_dir.clone(), rt.snapshots.clone()));
    }
    if crate::runtime::host_scope::active() {
        return Err(err(-32004, "profile_unavailable", "Profile unavailable"));
    }
    let store = profile_store(st)?;
    let profile = store
        .get(profile_id)
        .map_err(|e| err(-32004, "profile_unavailable", format!("read profile: {e}")))?
        .ok_or_else(|| err(-32004, "profile_unavailable", "Profile unavailable"))?;
    Ok((
        store.resolve_data_dir(&profile),
        profile.config.snapshots.clone(),
    ))
}

pub(in super::super) fn advertise(
    ws: &WsConnection,
    st: &AppState,
    op: &OpenedStore,
    wm: Option<WorkMode>,
    caps: &mut UiProtocolCapabilities,
) {
    let Some(parent_root) = eligible_root(ws, st, op, wm) else {
        return;
    };
    let Ok((data_dir, profile_cfg)) = resolve_profile_snapshot_storage(st, &op.profile) else {
        return;
    };
    let root =
        super::session_worktree::effective_git_root(st, &op.profile, &parent_root, &op.wire_id);
    let cfg = effective_snapshot_config(&data_dir, &root, profile_cfg.as_ref());
    if build_workspace_snapshot_manager(&data_dir, root, &cfg).is_none() {
        return;
    }
    if !caps.supported_features.iter().any(|f| f == FEATURE) {
        caps.supported_features.push(FEATURE.to_owned());
    }
    for m in METHODS {
        if !caps.supported_methods.iter().any(|x| x == m) {
            caps.supported_methods.push(m.to_owned());
        }
    }
}

pub(in super::super) async fn dispatch(
    ws: &WsConnection,
    st: &Arc<AppState>,
    conn_profile: Option<&str>,
    req: &RpcRequest<Value>,
) -> Result<Value, RpcError> {
    if ws.is_external() || ws.session_ingress || !ws.server_owns_turns() {
        return Err(err(
            -32003,
            "permission_denied",
            "Snapshot toggle unavailable",
        ));
    }
    let p: Params = serde_json::from_value(req.params.clone())
        .map_err(|_| RpcError::invalid_params("Invalid snapshot toggle parameters"))?;
    if let Some(limit) = p.max_bytes
        && !(MIN_SNAPSHOT_MAX_BYTES..=MAX_SNAPSHOT_MAX_BYTES).contains(&limit)
    {
        return Err(RpcError::invalid_params(format!(
            "max_bytes must be between {MIN_SNAPSHOT_MAX_BYTES} and {MAX_SNAPSHOT_MAX_BYTES}"
        )));
    }
    let op = ws
        .resolve_open_store(st, conn_profile, &p.session_id, p.session_ref.as_deref())?
        .ok_or_else(|| err(-32003, "workspace_unavailable", "Open workspace first"))?;
    let parent_root = eligible_root(ws, st, &op, None).ok_or_else(|| {
        err(
            -32003,
            "workspace_unavailable",
            "Snapshots unavailable for this session",
        )
    })?;
    let (data_dir, profile_cfg) = resolve_profile_snapshot_storage(st, &op.profile)?;

    match req.method.as_str() {
        "snapshot/cancel" => {
            let workspace_root = super::session_worktree::effective_git_root(
                st,
                &op.profile,
                &parent_root,
                &op.wire_id,
            );
            let canon_root =
                dunce::canonicalize(&workspace_root).unwrap_or_else(|_| workspace_root.clone());
            let cancelled = {
                let map = IN_FLIGHT_CANCELS.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(flag) = map.get(&canon_root) {
                    flag.store(true, Ordering::Release);
                    true
                } else {
                    false
                }
            };
            Ok(json!({ "status": "ok", "cancelled": cancelled }))
        }
        "snapshot/estimate" => {
            let workspace_root = super::session_worktree::effective_git_root(
                st,
                &op.profile,
                &parent_root,
                &op.wire_id,
            );
            let canon_root =
                dunce::canonicalize(&workspace_root).unwrap_or_else(|_| workspace_root.clone());
            let mut cfg = effective_snapshot_config(&data_dir, &canon_root, profile_cfg.as_ref());
            if let Some(limit) = p.max_bytes {
                cfg.max_bytes = limit;
            }
            let Some(mgr) = build_workspace_snapshot_manager(&data_dir, canon_root.clone(), &cfg)
            else {
                return Err(err(-32004, "snapshot_unavailable", "git is not available"));
            };
            let est = tokio::task::spawn_blocking(move || mgr.estimate_workspace())
                .await
                .map_err(|e| RpcError::internal_error(format!("estimate task failed: {e}")))?
                .map_err(|e| err(-32004, "snapshot_failed", format!("estimate failed: {e}")))?;
            Ok(json!({
                "status": "ok",
                "enabled": cfg.enabled,
                "available": true,
                "file_count": est.file_count,
                "estimated_bytes": est.estimated_bytes,
                "estimated_ms": est.estimated_ms,
                "max_bytes": est.max_bytes,
                "exceeds_limit": est.exceeds_limit,
                "sampled": est.sampled,
                "has_gitignore": est.has_gitignore,
                "warning": est.warning,
            }))
        }
        "snapshot/configure" => {
            let Some(enabled) = p.enabled else {
                return Err(RpcError::invalid_params("enabled (boolean) is required"));
            };
            let canon_parent =
                dunce::canonicalize(&parent_root).unwrap_or_else(|_| parent_root.clone());
            let lock = configure_lock(&canon_parent);
            let _guard = lock.lock().await;
            let storage_key = op.ledger.storage_session_id(&op.wire_id);
            let turn_guard = SnapshotConfigureGuard::acquire(
                st,
                &op.profile,
                &parent_root,
                &op.wire_id,
                &storage_key,
            )
            .await?;
            let canon_root = turn_guard.workspace().to_path_buf();
            let mut cfg = effective_snapshot_config(&data_dir, &canon_root, profile_cfg.as_ref());
            if let Some(limit) = p.max_bytes {
                cfg.max_bytes = limit;
            }
            let mut initial_snapshot_id: Option<String> = None;
            let mut duration_ms: u64 = 0;
            let mgr =
                build_workspace_snapshot_manager(&data_dir, canon_root.clone(), &cfg).map(Arc::new);
            if enabled {
                let Some(capture_mgr) = mgr.clone() else {
                    return Err(err(-32004, "snapshot_unavailable", "git is not available"));
                };
                if p.take_initial.unwrap_or(true) {
                    let slot = CancelSlotGuard::register(canon_root.clone());
                    let cancel_flag = Arc::clone(&slot.flag);
                    let started = Instant::now();
                    let snap_res = tokio::task::spawn_blocking(move || {
                        capture_mgr.take_snapshot_cancellable("initial", Some(&cancel_flag))
                    })
                    .await
                    .map_err(|e| RpcError::internal_error(format!("snapshot task failed: {e}")))?;
                    drop(slot);
                    duration_ms = started.elapsed().as_millis() as u64;
                    match snap_res {
                        Ok(id) => initial_snapshot_id = Some(id.as_str().to_owned()),
                        Err(e) => return Err(map_capture_error(e)),
                    }
                }
            }
            let saved =
                set_workspace_snapshot_override(&data_dir, &canon_root, enabled, p.max_bytes)
                    .map_err(|e| {
                        RpcError::internal_error(format!("save snapshot setting failed: {e}"))
                    })?;
            st.session_cache.invalidate_profile(&op.profile).await;
            drop(turn_guard);
            let snapshots = if let Some(mgr) = mgr {
                tokio::task::spawn_blocking(move || rpc_profile_llm::snapshot_rows(&mgr))
                    .await
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            Ok(json!({
                "status": "ok",
                "enabled": saved.enabled,
                "max_bytes": saved.max_bytes.unwrap_or(cfg.max_bytes),
                "initial_snapshot_id": initial_snapshot_id,
                "duration_ms": duration_ms,
                "snapshots": snapshots,
            }))
        }
        other => Err(RpcError::method_not_found(other)),
    }
}

fn map_capture_error(error: eyre::Report) -> RpcError {
    if let Some(lim) = error.downcast_ref::<SnapshotLimitExceeded>() {
        return RpcError::new(-32004, format!("{lim}")).with_data(json!({
            "kind": "snapshot_limit_exceeded",
            "actual_bytes": lim.actual_bytes,
            "max_bytes": lim.max_bytes,
        }));
    }
    if error.downcast_ref::<SnapshotCancelled>().is_some() {
        return err(-32004, "snapshot_cancelled", "Initial snapshot cancelled");
    }
    err(
        -32004,
        "snapshot_failed",
        format!("Initial snapshot failed: {error}"),
    )
}

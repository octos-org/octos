//! UPCR-2026-060 — profile-scoped Workspace and SessionRef catalogs.
//!
//! Transcript storage is deliberately untouched. These two small JSON indexes
//! live beside the profile's existing metadata and are seeded only from known
//! session/workspace records, never by crawling the host for `.octos` folders.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use octos_core::{MAIN_PROFILE_ID, SessionKey};
use octos_ui_protocol::ui_protocol::{
    RpcError, SessionRefRecord, WorkspaceSummary, rpc_error_codes,
};
use sha2::{Digest, Sha256};

use super::AppState;
use super::handlers::SessionInfo;

fn registry_error(code: i64, kind: &str, message: impl Into<String>) -> RpcError {
    RpcError::new(code, message).with_data(serde_json::json!({ "kind": kind }))
}

fn store_lock(data_dir: &Path) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    LOCKS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .entry(data_dir.to_path_buf())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct WorkspaceFile {
    workspaces: Vec<WorkspaceSummary>,
}

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct SessionFile {
    sessions: Vec<SessionRefRecord>,
}

pub(super) fn preflight_session_record(
    data_dir: &Path,
    session_id: &SessionKey,
) -> Result<(), RpcError> {
    match octos_bus::SessionManager::session_was_deleted_in_data_dir(data_dir, session_id) {
        Ok(true) => return Err(RpcError::unknown_session(session_id.0.clone())),
        Ok(false) => {}
        Err(_) => {
            return Err(super::ui_protocol_transport::runtime_unavailable_error(
                "Session storage is unavailable; please retry",
            ));
        }
    }
    if !octos_bus::SessionManager::session_known_in_data_dir(data_dir, session_id) {
        return Err(RpcError::unknown_session(session_id.0.clone()));
    }
    Ok(())
}

fn workspace_path(data_dir: &Path) -> PathBuf {
    data_dir.join("workspaces.json")
}

/// Workspace roots a Code session may open for this profile, for startup
/// validation before a shared server-level root is created.
pub fn registered_workspace_roots(data_dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let file: WorkspaceFile = read_json(&workspace_path(data_dir))
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error.message))?;
    Ok(file
        .workspaces
        .into_iter()
        .filter(|workspace| !workspace.archived)
        .map(|workspace| PathBuf::from(workspace.canonical_path))
        .filter(|root| root.is_absolute())
        .collect())
}

fn session_path(data_dir: &Path) -> PathBuf {
    data_dir.join("session-catalog.json")
}

const MAX_CATALOG_BYTES: usize = 8 * 1024 * 1024;

fn read_json<T: for<'de> serde::Deserialize<'de> + Default>(path: &Path) -> Result<T, RpcError> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(T::default()),
        Err(error) => {
            return Err(registry_error(
                rpc_error_codes::INTERNAL_ERROR,
                "workspace_registry_unavailable",
                format!("failed to read catalog {}: {error}", path.display()),
            ));
        }
    };
    if bytes.len() > MAX_CATALOG_BYTES {
        return Err(registry_error(
            rpc_error_codes::INTERNAL_ERROR,
            "workspace_registry_unavailable",
            format!("catalog {} exceeds 8 MiB", path.display()),
        ));
    }
    serde_json::from_slice(&bytes).map_err(|error| {
        registry_error(
            rpc_error_codes::INTERNAL_ERROR,
            "workspace_registry_unavailable",
            format!("catalog {} is invalid: {error}", path.display()),
        )
    })
}

fn write_json<T: serde::Serialize>(path: &Path, value: &T) -> Result<(), RpcError> {
    let parent = path.parent().ok_or_else(|| {
        registry_error(
            rpc_error_codes::INTERNAL_ERROR,
            "workspace_registry_unavailable",
            "catalog path has no parent",
        )
    })?;
    std::fs::create_dir_all(parent).map_err(|error| {
        registry_error(
            rpc_error_codes::INTERNAL_ERROR,
            "workspace_registry_unavailable",
            format!("failed to create catalog directory: {error}"),
        )
    })?;
    let bytes = serde_json::to_vec_pretty(value).map_err(|error| {
        registry_error(
            rpc_error_codes::INTERNAL_ERROR,
            "workspace_registry_unavailable",
            format!("failed to serialize catalog: {error}"),
        )
    })?;
    if bytes.len() > MAX_CATALOG_BYTES {
        return Err(registry_error(
            rpc_error_codes::INTERNAL_ERROR,
            "workspace_registry_unavailable",
            "refusing to write a catalog larger than 8 MiB",
        ));
    }
    let mut temp = tempfile::NamedTempFile::new_in(parent).map_err(|error| {
        registry_error(
            rpc_error_codes::INTERNAL_ERROR,
            "workspace_registry_unavailable",
            format!("failed to create catalog temporary file: {error}"),
        )
    })?;
    std::io::Write::write_all(&mut temp, &bytes).map_err(|error| {
        registry_error(
            rpc_error_codes::INTERNAL_ERROR,
            "workspace_registry_unavailable",
            format!("failed to write catalog: {error}"),
        )
    })?;
    temp.as_file().sync_all().map_err(|error| {
        registry_error(
            rpc_error_codes::INTERNAL_ERROR,
            "workspace_registry_unavailable",
            format!("failed to sync catalog: {error}"),
        )
    })?;
    temp.persist(path).map_err(|error| {
        registry_error(
            rpc_error_codes::INTERNAL_ERROR,
            "workspace_registry_unavailable",
            format!("failed to persist catalog: {}", error.error),
        )
    })?;
    Ok(())
}

fn profile_data_dir(state: &AppState, profile_id: &str) -> Result<PathBuf, RpcError> {
    if let Some(runtime) =
        super::ui_protocol_transport::resolve_session_profile_runtime(state, Some(profile_id))
    {
        return Ok(runtime.data_dir.clone());
    }
    super::handlers::resolve_profile_data_dir_by_id(state, profile_id).map_err(|_| {
        registry_error(
            rpc_error_codes::RESOURCE_NOT_FOUND,
            "profile_not_found",
            "profile runtime was not found",
        )
    })
}

/// The profile's data dir when it can host a registry at all: a live
/// runtime, or a profile-store entry. `None` when the profile is absent —
/// an admin with no `_main` has no `_main` registry, which must not abort
/// resolution or listing for the profiles that DO exist (#2890 follow-up).
fn try_profile_data_dir(state: &AppState, profile_id: &str) -> Option<PathBuf> {
    if let Some(runtime) =
        super::ui_protocol_transport::resolve_session_profile_runtime(state, Some(profile_id))
    {
        return Some(runtime.data_dir.clone());
    }
    super::handlers::resolve_profile_data_dir_by_id(state, profile_id).ok()
}

pub(crate) fn scoped_profile_ids(state: &AppState, profile_id: Option<&str>) -> Vec<String> {
    if let Some(profile_id) = profile_id {
        return vec![profile_id.to_owned()];
    }
    let mut ids: Vec<String> = state.profiles.keys();
    // Profiles that exist only in the store (runtime not yet bootstrapped)
    // still own registries and refs; include them so an unscoped (admin)
    // lookup can resolve their sessions (#2890 follow-up).
    if let Some(store) = state.profile_store.as_ref()
        && let Ok(profiles) = store.list()
    {
        ids.extend(profiles.into_iter().map(|profile| profile.id));
    }
    if !ids.iter().any(|id| id == MAIN_PROFILE_ID) {
        ids.push(MAIN_PROFILE_ID.to_owned());
    }
    ids.sort();
    ids.dedup();
    ids
}

fn canonical_allowed_roots(state: &AppState) -> Vec<PathBuf> {
    state
        .workspace_allowed_roots
        .iter()
        .filter_map(|root| dunce::canonicalize(root).ok())
        .filter(|root| root.as_path() != Path::new("/"))
        .collect()
}

pub(super) fn workspace_allowed(state: &AppState, path: &Path) -> bool {
    if crate::runtime::chat_workspace::workspace_inside_server_root(path) {
        return false;
    }
    if state
        .team_workspaces
        .as_ref()
        .is_some_and(|team| team.store().workspace_for_path(path).is_some())
    {
        return true;
    }
    canonical_allowed_roots(state)
        .iter()
        .any(|root| path == root || path.starts_with(root))
}

pub(super) fn workspace_id(path: &Path) -> String {
    let digest = Sha256::digest(path.to_string_lossy().as_bytes());
    format!(
        "ws_{:x}",
        &digest[..8]
            .iter()
            .fold(0u64, |acc, byte| { (acc << 8) | u64::from(*byte) })
    )
}

fn new_workspace(
    path: PathBuf,
    profile_id: &str,
    display_name: Option<String>,
) -> WorkspaceSummary {
    let now = chrono::Utc::now().timestamp_millis();
    let display_name = display_name
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| {
            path.file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_else(|| path.to_string_lossy().to_string())
        });
    WorkspaceSummary {
        workspace_id: workspace_id(&path),
        canonical_path: path.to_string_lossy().to_string(),
        display_name,
        profile_ids: vec![profile_id.to_owned()],
        created_at_ms: now,
        last_opened_at_ms: Some(now),
        available: true,
        writable: true,
        archived: false,
    }
}

fn import_known_workspaces(state: &AppState, profile_id: &str) -> Result<(), RpcError> {
    let data_dir = profile_data_dir(state, profile_id)?;
    let lock = store_lock(&data_dir);
    let _guard = lock.lock().unwrap_or_else(|error| error.into_inner());
    let mut file: WorkspaceFile = read_json(&workspace_path(&data_dir))?;
    let mut changed = false;
    for root in crate::runtime::workspace_history::load(&data_dir).unwrap_or_default() {
        let Ok(canonical) = dunce::canonicalize(&root) else {
            continue;
        };
        if !workspace_allowed(state, &canonical) {
            continue;
        }
        if file
            .workspaces
            .iter()
            .any(|workspace| workspace.canonical_path == canonical.to_string_lossy())
        {
            continue;
        }
        file.workspaces
            .push(new_workspace(canonical, profile_id, None));
        changed = true;
    }
    if changed {
        file.workspaces
            .sort_by(|left, right| left.canonical_path.cmp(&right.canonical_path));
        write_json(&workspace_path(&data_dir), &file)?;
    }
    Ok(())
}

pub fn list_workspaces(
    state: &AppState,
    profile_id: &str,
) -> Result<Vec<WorkspaceSummary>, RpcError> {
    // No runtime and no store entry => no workspaces for this profile;
    // report an empty list instead of failing an admin's whole listing.
    if try_profile_data_dir(state, profile_id).is_none() {
        return Ok(Vec::new());
    }
    import_known_workspaces(state, profile_id)?;
    let data_dir = profile_data_dir(state, profile_id)?;
    let file: WorkspaceFile = read_json(&workspace_path(&data_dir))?;
    Ok(file
        .workspaces
        .into_iter()
        .filter(|workspace| workspace.profile_ids.iter().any(|id| id == profile_id))
        .map(|mut workspace| {
            let path = PathBuf::from(&workspace.canonical_path);
            workspace.available = path.is_dir();
            workspace.writable = std::fs::metadata(&path)
                .map(|metadata| !metadata.permissions().readonly())
                .unwrap_or(false);
            workspace
        })
        .collect())
}

pub fn register_workspace(
    state: &AppState,
    profile_id: &str,
    path: &str,
    display_name: Option<String>,
) -> Result<WorkspaceSummary, RpcError> {
    let canonical = dunce::canonicalize(path).map_err(|error| {
        registry_error(
            rpc_error_codes::INVALID_PARAMS,
            "workspace_path_invalid",
            format!("workspace path is not an existing directory: {error}"),
        )
    })?;
    if !canonical.is_dir() || !workspace_allowed(state, &canonical) {
        return Err(registry_error(
            rpc_error_codes::PERMISSION_DENIED,
            "workspace_root_denied",
            "workspace path is outside the operator-approved roots",
        ));
    }
    let data_dir = profile_data_dir(state, profile_id)?;
    let lock = store_lock(&data_dir);
    let _guard = lock.lock().unwrap_or_else(|error| error.into_inner());
    let mut file: WorkspaceFile = read_json(&workspace_path(&data_dir))?;
    let now = chrono::Utc::now().timestamp_millis();
    let summary = if let Some(existing) = file
        .workspaces
        .iter_mut()
        .find(|workspace| workspace.canonical_path == canonical.to_string_lossy().as_ref())
    {
        existing.last_opened_at_ms = Some(now);
        existing.available = true;
        existing.archived = false;
        if let Some(name) = display_name.filter(|name| !name.trim().is_empty()) {
            existing.display_name = name;
        }
        if !existing.profile_ids.iter().any(|id| id == profile_id) {
            existing.profile_ids.push(profile_id.to_owned());
        }
        existing.clone()
    } else {
        let summary = new_workspace(canonical, profile_id, display_name);
        file.workspaces.push(summary.clone());
        summary
    };
    write_json(&workspace_path(&data_dir), &file)?;
    Ok(summary)
}

pub fn get_workspace(
    state: &AppState,
    profile_id: &str,
    workspace_id: &str,
) -> Result<WorkspaceSummary, RpcError> {
    list_workspaces(state, profile_id)?
        .into_iter()
        .find(|workspace| workspace.workspace_id == workspace_id)
        .ok_or_else(|| {
            registry_error(
                rpc_error_codes::RESOURCE_NOT_FOUND,
                "workspace_not_found",
                "workspace was not found in the authorized profile",
            )
        })
}

pub fn resolve_workspace_for_create(
    state: &AppState,
    connection_profile_id: Option<&str>,
    workspace_id: &str,
    requested_profile_id: Option<&str>,
) -> Result<(String, WorkspaceSummary), RpcError> {
    if let (Some(connection), Some(requested)) = (connection_profile_id, requested_profile_id)
        && connection != requested
    {
        return Err(registry_error(
            rpc_error_codes::PERMISSION_DENIED,
            "auth_scope_violation",
            "profile_id is outside the authenticated profile",
        ));
    }
    let profile_id = connection_profile_id
        .or(requested_profile_id)
        .unwrap_or(MAIN_PROFILE_ID);
    let workspace = get_workspace(state, profile_id, workspace_id)?;
    if workspace.archived || !workspace.available || !workspace.writable {
        return Err(registry_error(
            rpc_error_codes::INVALID_PARAMS,
            "workspace_unavailable",
            "workspace is archived, unavailable, or not writable",
        ));
    }
    Ok((profile_id.to_owned(), workspace))
}

pub fn session_open_params_for_create(
    state: &AppState,
    connection_profile_id: Option<&str>,
    params: &octos_ui_protocol::ui_protocol::SessionCreateParams,
) -> Result<octos_ui_protocol::ui_protocol::SessionOpenParams, RpcError> {
    let (profile_id, workspace) = resolve_workspace_for_create(
        state,
        connection_profile_id,
        &params.workspace_id,
        params.profile_id.as_deref(),
    )?;
    Ok(octos_ui_protocol::ui_protocol::SessionOpenParams {
        session_id: SessionKey::with_profile(
            &profile_id,
            "api",
            &uuid::Uuid::now_v7().simple().to_string(),
        ),
        session_ref: None,
        topic: None,
        profile_id: Some(profile_id),
        cwd: Some(workspace.canonical_path),
        sandbox: None,
        after: None,
        client_commands: None,
        work_mode: params.work_mode,
    })
}

#[derive(Clone, Copy)]
struct UpsertOptions {
    touch_open: bool,
    discovery: bool,
}

fn session_info_updated_at(info: &SessionInfo) -> Option<i64> {
    info.updated_at
        .as_deref()
        .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
        .map(|value| value.timestamp_millis())
}

fn upsert_session_ref(
    file: &mut SessionFile,
    profile_id: &str,
    session_id: &SessionKey,
    workspace: Option<&WorkspaceSummary>,
    info: &SessionInfo,
    options: UpsertOptions,
) -> (SessionRefRecord, bool) {
    let now = chrono::Utc::now().timestamp_millis();
    let workspace_id = workspace.map(|workspace| workspace.workspace_id.clone());
    if let Some(existing) = file.sessions.iter_mut().find(|record| {
        record.profile_id == profile_id
            && record.session_id == session_id.0
            && record.workspace_id == workspace_id
    }) {
        let mut changed = false;
        if let Some(updated_at_ms) = session_info_updated_at(info)
            && existing.updated_at_ms != updated_at_ms
        {
            existing.updated_at_ms = updated_at_ms;
            changed = true;
        }
        if options.touch_open && existing.last_opened_at_ms != Some(now) {
            existing.last_opened_at_ms = Some(now);
            changed = true;
        }
        if !options.discovery && existing.active_turn != info.active_turn {
            existing.active_turn = info.active_turn;
            changed = true;
        }
        if info.title.is_some() && existing.title != info.title {
            existing.title = info.title.clone();
            changed = true;
        }
        return (existing.clone(), changed);
    }

    let created = session_info_updated_at(info).unwrap_or(now);
    let record = SessionRefRecord {
        session_ref: format!("sr_{}", uuid::Uuid::now_v7().simple()),
        session_id: session_id.0.clone(),
        workspace_id,
        workspace: None,
        profile_id: profile_id.to_owned(),
        title: info.title.clone(),
        created_at_ms: created,
        updated_at_ms: created,
        last_opened_at_ms: options.touch_open.then_some(now),
        storage_kind: if workspace.is_some() {
            "cwd".to_owned()
        } else {
            "profile_global".to_owned()
        },
        active_turn: !options.discovery && info.active_turn,
    };
    file.sessions.push(record.clone());
    (record, true)
}

pub fn ensure_session_ref(
    state: &AppState,
    profile_id: &str,
    session_id: &SessionKey,
    workspace: Option<&WorkspaceSummary>,
    info: &SessionInfo,
    touch_open: bool,
) -> Result<SessionRefRecord, RpcError> {
    let data_dir = profile_data_dir(state, profile_id)?;
    let lock = store_lock(&data_dir);
    let _guard = lock.lock().unwrap_or_else(|error| error.into_inner());
    let mut file: SessionFile = read_json(&session_path(&data_dir))?;
    let (record, changed) = upsert_session_ref(
        &mut file,
        profile_id,
        session_id,
        workspace,
        info,
        UpsertOptions {
            touch_open,
            discovery: false,
        },
    );
    if changed {
        write_json(&session_path(&data_dir), &file)?;
    }
    Ok(with_workspace(record, workspace))
}

/// Reconcile known legacy session metadata in one catalog transaction. Discovery
/// never counts as an open or live-turn persistence change; those are projected
/// onto response rows by the caller.
pub fn index_session_refs(
    state: &AppState,
    profile_id: &str,
    entries: Vec<(SessionKey, Option<WorkspaceSummary>, SessionInfo)>,
) -> Result<Vec<SessionRefRecord>, RpcError> {
    let data_dir = profile_data_dir(state, profile_id)?;
    let lock = store_lock(&data_dir);
    let _guard = lock.lock().unwrap_or_else(|error| error.into_inner());
    let mut file: SessionFile = read_json(&session_path(&data_dir))?;
    let mut changed = false;
    let mut records = Vec::with_capacity(entries.len());
    for (session_id, workspace, info) in entries {
        let (record, row_changed) = upsert_session_ref(
            &mut file,
            profile_id,
            &session_id,
            workspace.as_ref(),
            &info,
            UpsertOptions {
                touch_open: false,
                discovery: true,
            },
        );
        changed |= row_changed;
        records.push(with_workspace(record, workspace.as_ref()));
    }
    if changed {
        write_json(&session_path(&data_dir), &file)?;
    }
    Ok(records)
}

fn with_workspace(
    mut record: SessionRefRecord,
    workspace: Option<&WorkspaceSummary>,
) -> SessionRefRecord {
    record.workspace = workspace.cloned();
    record
}

/// Look up an existing reference without minting one or choosing another workspace.
pub(super) fn admitted_session_ref(
    data_dir: &Path,
    profile: &str,
    session: &SessionKey,
    cwd: Option<&Path>,
) -> eyre::Result<Option<String>> {
    let file: SessionFile =
        read_json(&session_path(data_dir)).map_err(|error| eyre::eyre!(error.message))?;
    let workspace = match cwd {
        Some(path)
            if crate::runtime::chat_workspace::lookup(data_dir, session)?
                .is_some_and(|chat| chat.profile_id == profile && chat.root == path) =>
        {
            None
        }
        other => other.map(workspace_id),
    };
    let mut candidates = file.sessions.into_iter().filter(|r| {
        r.profile_id == profile && r.session_id == session.0 && r.workspace_id == workspace
    });
    let first = candidates.next();
    Ok(first
        .filter(|_| candidates.next().is_none())
        .map(|r| r.session_ref))
}

/// Find a unique owned source without choosing between colliding workspace IDs.
pub(super) fn share_session_ref(
    data_dir: &Path,
    profile: &str,
    session: &str,
) -> eyre::Result<Option<String>> {
    let catalog: SessionFile =
        read_json(&session_path(data_dir)).map_err(|error| eyre::eyre!(error.message))?;
    let mut candidates = catalog
        .sessions
        .into_iter()
        .filter(|row| row.profile_id == profile && row.session_id == session);
    let first = candidates.next();
    Ok(first
        .filter(|_| candidates.next().is_none())
        .map(|row| row.session_ref))
}

/// Resolve an existing notification reference without importing workspace history or
/// selecting the workspace currently open in another connection.
pub(super) fn notification_session(
    state: &AppState,
    data_dir: &Path,
    profile: &str,
    reference: &str,
) -> Option<(SessionKey, Option<PathBuf>)> {
    let catalog: SessionFile = read_json(&session_path(data_dir)).ok()?;
    let row = catalog
        .sessions
        .into_iter()
        .find(|row| row.profile_id == profile && row.session_ref == reference)?;
    let session = SessionKey(row.session_id);
    if session.topic().is_some() || session.profile_id().is_some_and(|p| p != profile) {
        return None;
    }
    let cwd = if let Some(id) = row.workspace_id {
        let workspaces: WorkspaceFile = read_json(&workspace_path(data_dir)).ok()?;
        let workspace = workspaces.workspaces.into_iter().find(|w| {
            w.workspace_id == id && !w.archived && w.profile_ids.iter().any(|p| p == profile)
        })?;
        let path = PathBuf::from(workspace.canonical_path);
        let canonical = dunce::canonicalize(&path).ok()?;
        if canonical != path || !workspace_allowed(state, &canonical) {
            return None;
        }
        Some(canonical)
    } else {
        let chat = crate::runtime::chat_workspace::lookup(data_dir, &session).ok()?;
        if let Some(chat) = chat {
            return (chat.profile_id == profile).then_some((session, Some(chat.root)));
        }
        None
    };
    let record_root = cwd
        .as_deref()
        .filter(|_| state.session_cache.sessions_in_cwd())
        .map(|path| crate::runtime::session::project_sessions_root(path, profile))
        .unwrap_or_else(|| data_dir.to_owned());
    let storage = crate::runtime::session_ownership::raw_storage_identity(&session);
    if preflight_session_record(&record_root, &storage).is_err() {
        return None;
    }
    Some((session, cwd))
}

pub fn resolve_session_ref(
    state: &AppState,
    connection_profile_id: Option<&str>,
    session_ref: &str,
) -> Result<SessionRefRecord, RpcError> {
    for profile_id in scoped_profile_ids(state, connection_profile_id) {
        // A profile with no runtime and no store entry has no session
        // registry; skip it rather than failing the whole lookup (an admin
        // without `_main` must still resolve another profile's refs).
        let Some(data_dir) = try_profile_data_dir(state, &profile_id) else {
            continue;
        };
        let file: SessionFile = read_json(&session_path(&data_dir))?;
        if let Some(record) = file
            .sessions
            .into_iter()
            .find(|record| record.session_ref == session_ref && record.profile_id == profile_id)
        {
            let workspace = match record.workspace_id.as_deref() {
                Some(workspace_id) => Some(get_workspace(state, &profile_id, workspace_id)?),
                None => None,
            };
            return Ok(with_workspace(record, workspace.as_ref()));
        }
    }
    Err(registry_error(
        rpc_error_codes::RESOURCE_NOT_FOUND,
        "session_not_found",
        "session_ref was not found in the authorized profile",
    ))
}

/// Select the persisted row without guessing between workspaces that reuse an ID.
pub(super) fn delete_target(
    state: &AppState,
    profile: &str,
    key: &SessionKey,
    reference: Option<&str>,
) -> Result<(Option<SessionRefRecord>, bool), RpcError> {
    let catalog = match try_profile_data_dir(state, profile) {
        Some(dir) => read_json::<SessionFile>(&session_path(&dir))?,
        None => SessionFile::default(),
    };
    let mut rows = catalog
        .sessions
        .into_iter()
        .filter(|row| row.profile_id == profile && row.session_id == key.0)
        .peekable();
    let first = rows.next();
    let multiple = rows.peek().is_some();
    if multiple && reference.is_none() {
        return Err(RpcError::invalid_params(
            "session_id is ambiguous; delete by session_ref",
        ));
    }
    let row = match reference {
        Some(reference) => Some(
            first
                .into_iter()
                .chain(rows)
                .find(|r| r.session_ref == reference)
                .ok_or_else(|| RpcError::unknown_session(reference.to_owned()))?,
        ),
        None => first,
    };
    Ok((row, multiple))
}

/// Keep other workspace rows, including ones created since selection.
pub(super) fn finish_delete(
    state: &AppState,
    profile: &str,
    key: &SessionKey,
    reference: Option<&str>,
    last: impl FnOnce() -> Result<(), RpcError>,
) -> Result<(), RpcError> {
    let Some(dir) = try_profile_data_dir(state, profile) else {
        return last();
    };
    let lock = store_lock(&dir);
    let _guard = lock.lock().unwrap_or_else(|error| error.into_inner());
    let path = session_path(&dir);
    let mut file: SessionFile = read_json(&path)?;
    let before = file.sessions.len();
    file.sessions.retain(|row| {
        !(row.profile_id == profile
            && row.session_id == key.0
            && Some(row.session_ref.as_str()) == reference)
    });
    if !file
        .sessions
        .iter()
        .any(|row| row.profile_id == profile && row.session_id == key.0)
    {
        last()?;
    }
    if file.sessions.len() != before {
        write_json(&path, &file)?;
    }
    Ok(())
}

/// A profile-global transcript has no workspace discriminator on disk.
pub(super) fn has_different_workspace(
    state: &AppState,
    profile: &str,
    wire: &SessionKey,
    root: &Path,
) -> Result<bool, RpcError> {
    let Some(dir) = try_profile_data_dir(state, profile) else {
        return Ok(false);
    };
    let catalog: SessionFile = read_json(&session_path(&dir))?;
    let workspace = workspace_id(root);
    Ok(catalog.sessions.iter().any(|row| {
        row.session_id == wire.0
            && row.profile_id == profile
            && row.workspace_id.as_ref().is_some_and(|id| id != &workspace)
    }))
}

pub fn catalog_records(
    state: &AppState,
    profile_id: &str,
    workspace_id: Option<&str>,
) -> Result<Vec<SessionRefRecord>, RpcError> {
    let data_dir = profile_data_dir(state, profile_id)?;
    let file: SessionFile = read_json(&session_path(&data_dir))?;
    let workspaces = list_workspaces(state, profile_id)?;
    let mut records = Vec::new();
    for record in file.sessions {
        if workspace_id.is_some() && record.workspace_id.as_deref() != workspace_id {
            continue;
        }
        let workspace = record.workspace_id.as_deref().and_then(|id| {
            workspaces
                .iter()
                .find(|workspace| workspace.workspace_id == id)
        });
        records.push(with_workspace(record, workspace));
    }
    records.sort_by(|left, right| {
        right
            .updated_at_ms
            .cmp(&left.updated_at_ms)
            .then_with(|| left.session_ref.cmp(&right.session_ref))
    });
    Ok(records)
}

/// Paginate the catalog by its total sort key instead of a mutable row offset.
pub fn catalog_page(
    records: &[SessionRefRecord],
    cursor: Option<&str>,
    limit: usize,
) -> Result<(Vec<SessionRefRecord>, Option<String>), RpcError> {
    let after = cursor
        .map(|value| {
            let value = value
                .strip_prefix("v1:")
                .and_then(|value| value.split_once(':'))
                .ok_or_else(|| RpcError::invalid_params("session/list cursor is invalid"))?;
            let updated_at_ms = value
                .0
                .parse::<i64>()
                .map_err(|_| RpcError::invalid_params("session/list cursor is invalid"))?;
            if value.1.is_empty() {
                return Err(RpcError::invalid_params("session/list cursor is invalid"));
            }
            Ok((updated_at_ms, value.1))
        })
        .transpose()?;
    let limit = limit.max(1);
    let mut page: Vec<_> = records
        .iter()
        .filter(|record| {
            after.is_none_or(|(updated_at_ms, session_ref)| {
                record.updated_at_ms < updated_at_ms
                    || (record.updated_at_ms == updated_at_ms
                        && record.session_ref.as_str() > session_ref)
            })
        })
        .take(limit + 1)
        .cloned()
        .collect();
    let next_cursor = if page.len() > limit {
        page.truncate(limit);
        page.last()
            .map(|record| format!("v1:{}:{}", record.updated_at_ms, record.session_ref))
    } else {
        None
    };
    Ok((page, next_cursor))
}

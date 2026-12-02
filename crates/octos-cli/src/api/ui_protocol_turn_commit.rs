//! File images recorded by native tools during a writable Code turn.
use super::*;
use octos_agent::progress::{FileImage, TurnWriteSink};
use octos_core::ui_protocol::{TurnCommitApplyParams, TurnCommitPrepareParams};
use std::collections::{BTreeMap, HashMap};
use std::path::Component;

type Images = BTreeMap<PathBuf, (FileImage, FileImage)>;
const UNAVAILABLE: &str = "turn_commit_unavailable";
const DENIED: &str = "turn_commit_denied";
// The wire patch is independently bounded at 256 KiB. Complete before and
// after images can be larger than the patch when only a few lines changed.
const IMAGE_BUDGET: usize = 4 * 1024 * 1024;

#[derive(Default)]
struct Recording {
    pending: HashMap<String, PathBuf>,
    images: Images,
    bytes: usize,
    invalid: bool,
}

pub(super) struct Capture {
    workspace: PathBuf,
    directory: PathBuf,
    recording: std::sync::Mutex<Option<Recording>>,
}

// A session can be reopened at another workspace. Its previous turn's relative
// file names only apply to the workspace in which the tools recorded them.
fn directory(
    data: &Path,
    profile: &str,
    session: &SessionKey,
    workspace: &Path,
    turn: &TurnId,
) -> Option<PathBuf> {
    use octos_bus::SessionManager;
    let component = |s: &str| SessionManager::bounded_session_file_name(&SessionKey(s.to_owned()));
    Some(
        data.join(".turn-commits")
            .join(component(profile))
            .join(SessionManager::bounded_session_file_name(session))
            .join(component(workspace.to_str()?))
            .join(turn.0.to_string()),
    )
}

fn image_bytes(image: &FileImage) -> usize {
    match image {
        FileImage::Absent => 0,
        FileImage::File { content, .. } => content.len(),
    }
}

impl Capture {
    pub(super) fn new(
        data: &Path,
        profile: &str,
        session: &SessionKey,
        turn: &TurnId,
        workspace: &Path,
    ) -> Option<Arc<Self>> {
        if !cfg!(unix) {
            return None;
        }
        let workspace = workspace.canonicalize().ok()?;
        let data = data.canonicalize().ok()?;
        let directory = directory(&data, profile, session, &workspace, turn)?;
        if directory.starts_with(&workspace) || workspace.starts_with(data.join(".turn-commits")) {
            return None;
        }
        let mut dirs = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            dirs.mode(0o700);
        }
        dirs.recursive(true).create(directory.parent()?).ok()?;
        match dirs.recursive(false).create(&directory) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                // Two tool runs with the same client-supplied turn ID cannot be attributed.
                discard_images(&directory);
                return None;
            }
            Err(_) => return None,
        }
        Some(Arc::new(Self {
            workspace,
            directory,
            recording: std::sync::Mutex::new(Some(Recording::default())),
        }))
    }

    pub(super) fn save_images(&self) -> std::io::Result<()> {
        let mut state = self.recording.lock().unwrap_or_else(|err| err.into_inner());
        let Some(recording) = state.take() else {
            return Ok(());
        };
        if recording.invalid || !recording.pending.is_empty() || recording.images.is_empty() {
            return Ok(());
        }
        // Keep this lock until the rename so a late invalidation can remove the saved file.
        let mut tmp = tempfile::NamedTempFile::new_in(&self.directory)?;
        serde_json::to_writer(&mut tmp, &recording.images)?;
        tmp.as_file().sync_all()?;
        tmp.persist(self.directory.join("images.json"))?;
        #[cfg(unix)]
        std::fs::File::open(&self.directory)?.sync_all()?;
        Ok(())
    }
}

fn discard_images(dir: &Path) {
    if let Err(err) = std::fs::remove_file(dir.join("images.json"))
        && err.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(%err, "could not discard turn file images");
    }
}

impl TurnWriteSink for Capture {
    fn begin(&self, path: &Path) -> Option<String> {
        let mut state = self.recording.lock().ok()?;
        let recording = state.as_mut()?;
        let relative = path.strip_prefix(&self.workspace).ok().filter(|path|
            !path.as_os_str().is_empty() && path.components().all(|part| matches!(part, Component::Normal(s) if s.to_str().is_some_and(|s| !s.eq_ignore_ascii_case(".git")))));
        let Some(relative) = relative else {
            recording.invalid = true;
            return None;
        };
        if recording.invalid
            || recording.pending.len() >= 100
            || recording.pending.values().any(|path| path == relative)
        {
            recording.invalid = true;
            return None;
        }
        let token = uuid::Uuid::new_v4().to_string();
        recording.pending.insert(token.clone(), relative.to_owned());
        Some(token)
    }

    fn finish(&self, token: &str, before: FileImage, after: FileImage) {
        let Ok(mut state) = self.recording.lock() else {
            return;
        };
        let Some(recording) = state.as_mut() else {
            return;
        };
        let Some(path) = recording.pending.remove(token) else {
            recording.invalid = true;
            return;
        };
        if recording.invalid {
            return;
        }
        if let Some((_, previous)) = recording.images.get_mut(&path) {
            if *previous != before {
                recording.invalid = true;
                return;
            }
            recording.bytes -= image_bytes(previous);
            recording.bytes += image_bytes(&after);
            *previous = after;
        } else {
            recording.bytes += image_bytes(&before) + image_bytes(&after);
            recording.images.insert(path, (before, after));
        }
        if recording.bytes > IMAGE_BUDGET || recording.images.len() > 100 {
            recording.invalid = true;
            recording.images.clear();
        }
    }

    fn invalidate(&self) {
        if let Some(rec) = self
            .recording
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .as_mut()
        {
            rec.invalid = true;
        } else {
            discard_images(&self.directory);
        }
    }
}

pub(super) fn writable(
    state: &AppState,
    session: &SessionKey,
    runtime: &crate::runtime::SessionRuntime,
) -> bool {
    runtime.permissions.file_access.allows_write()
        && (!runtime.sandbox.enabled || runtime.sandbox.workspace_write)
        && runtime.sandbox.write_allow_globs.is_none()
        && runtime.sandbox.read_only_view.is_none()
        && runtime.chat_root.is_none()
        && !is_chat_session(state, session)
        && !super::super::host_managed::is_peer_session(session)
        && state.host_managed.is_none()
}

pub(super) enum Operation {
    Prepare(TurnCommitPrepareParams),
    Apply(TurnCommitApplyParams),
}

fn error(kind: &'static str) -> RpcError {
    let error = if kind == DENIED {
        RpcError::permission_denied("Local commit permission denied")
    } else {
        RpcError::invalid_request("Local turn commit could not be completed")
    };
    error.with_data(json!({ "kind": kind }))
}

pub(super) async fn respond(
    ws: &WsConnection,
    state: &Arc<AppState>,
    authenticated: Option<&str>,
    routed: Option<&str>,
    transport: &str,
    id: String,
    op: Operation,
) {
    let result = if transport != "ws" || ws.is_external() {
        Err(error(DENIED))
    } else {
        execute(state, authenticated, routed, op).await
    };
    match result {
        Ok(value) => {
            let _ = send_rpc_result(ws, id, value);
        }
        Err(err) => {
            let _ = send_rpc_error(ws, Some(id), err);
        }
    }
}

async fn execute(
    state: &Arc<AppState>,
    authenticated: Option<&str>,
    routed: Option<&str>,
    op: Operation,
) -> Result<Value, RpcError> {
    let (session, turn) = match &op {
        Operation::Prepare(p) => (p.session_id.clone(), p.turn_id.clone()),
        Operation::Apply(p) => (p.session_id.clone(), p.turn_id.clone()),
    };
    if state.host_managed.is_some()
        || super::super::host_managed::is_peer_session(&session)
        || is_chat_session(state, &session)
    {
        return Err(error(DENIED));
    }
    let ledger = event_ledger(state).await;
    let authorization =
        authorize_existing_session_scope(state, &session, None, authenticated, routed)
            .await
            .map_err(|_| error(DENIED))?;
    let profile_id = workspace_profile_scope(authorization.profile_id.as_deref(), &session);
    let profile =
        resolve_session_profile_runtime(state, Some(&profile_id)).ok_or_else(|| error(DENIED))?;
    let storage = crate::runtime::session_ownership::raw_storage_identity(&session);
    let hint = session_workspaces().runtime_hint(&profile_id, &storage);
    let runtime = state
        .session_cache
        .get_cached_with_hint(&profile, storage, hint)
        .await
        .ok_or_else(|| error(DENIED))?;
    ensure_session_permission_loaded_with_fallback(
        state,
        &session,
        Some(&profile_id),
        Some(authorization._sessions_guard.data_dir()),
    )
    .await
    .map_err(|_| error(DENIED))?;
    let permission = effective_session_permission_state(state, &session, Some(&profile_id))
        .map_err(|_| error(DENIED))?;
    if !writable(state, &session, &runtime)
        || permission.selection.mode == octos_core::ui_protocol::PermissionProfileMode::ReadOnly
        || !permission_selection_allowed(
            state,
            &session,
            permission.selection,
            permission.approval_policy,
            None,
        )
    {
        return Err(error(DENIED));
    }
    let reservation = Publication::reserve(&session).await?;
    let events = ledger
        .snapshot_events_for_turn(&session, &turn)
        .map_err(|_| error(UNAVAILABLE))?;
    let mut starts = 0;
    let mut completed = false;
    for record in events {
        match record.event {
            UiProtocolLedgerEvent::Notification(UiNotification::TurnStarted(_)) => starts += 1,
            UiProtocolLedgerEvent::Notification(UiNotification::TurnCompleted(_)) => {
                completed = true
            }
            _ => {}
        }
    }
    if starts != 1 || !completed {
        return Err(error(UNAVAILABLE));
    }
    let private =
        crate::runtime::chat_workspace::pinned_server_root().map_err(|_| error(UNAVAILABLE))?;
    let workspace = runtime.workspace_root.clone();
    tokio::task::spawn_blocking(move || {
        // Keep both authorization and turn admission through publication even
        // if the requesting transport goes away before the worker completes.
        let _guards = (authorization, reservation);
        let workspace = workspace.canonicalize().map_err(|_| error(UNAVAILABLE))?;
        let dir = directory(&private, &profile_id, &session, &workspace, &turn)
            .ok_or_else(|| error(UNAVAILABLE))?;
        let result = publish(&dir, &workspace, &op).map_err(error)?;
        let Value::Object(mut obj) = result else {
            return Err(error(UNAVAILABLE));
        };
        obj.insert("session_id".into(), json!(session));
        obj.insert("turn_id".into(), json!(turn));
        Ok(Value::Object(obj))
    })
    .await
    .map_err(|_| error(UNAVAILABLE))?
}

fn publish(dir: &Path, workspace: &Path, op: &Operation) -> Result<Value, &'static str> {
    let file = std::fs::File::open(dir.join("images.json")).map_err(|_| UNAVAILABLE)?;
    let images: Images = serde_json::from_reader(file).map_err(|_| UNAVAILABLE)?;
    match op {
        Operation::Prepare(_) => octos_agent::turn_commit::prepare(workspace, dir, &images),
        Operation::Apply(p) => octos_agent::turn_commit::apply(
            workspace,
            dir,
            &images,
            &p.review_id,
            &p.message,
            p.new_branch.as_deref(),
        ),
    }
}

static PUBLICATIONS: std::sync::LazyLock<
    std::sync::Mutex<HashMap<SessionKey, tokio::sync::watch::Sender<()>>>,
> = std::sync::LazyLock::new(Default::default);

struct Publication(SessionKey);

impl Publication {
    async fn reserve(session: &SessionKey) -> Result<Self, RpcError> {
        let registry = active_turns_registry();
        loop {
            let mut previous = {
                let active = registry.lock().await;
                if let Some(turn) = active.get(session)
                    && !matches!(*turn.state.lock().await, TurnState::Terminal(_))
                {
                    return Err(error(UNAVAILABLE));
                }
                let mut publications = PUBLICATIONS.lock().unwrap_or_else(|err| err.into_inner());
                match publications.entry(session.clone()) {
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        entry.insert(tokio::sync::watch::channel(()).0);
                        return Ok(Self(session.clone()));
                    }
                    std::collections::hash_map::Entry::Occupied(entry) => entry.get().subscribe(),
                }
            };
            // Dropping the previous sender wakes every waiting confirmation.
            let _ = previous.changed().await;
        }
    }
}

impl Drop for Publication {
    fn drop(&mut self) {
        PUBLICATIONS
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .remove(&self.0);
    }
}

pub(super) fn publishing(session: &SessionKey) -> bool {
    PUBLICATIONS
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .contains_key(session)
}

pub(super) fn hide_capability(caps: &mut UiProtocolCapabilities) {
    use octos_core::ui_protocol::{UI_PROTOCOL_FEATURE_SESSION_TURN_COMMIT_V1, methods};
    caps.supported_features
        .retain(|f| f != UI_PROTOCOL_FEATURE_SESSION_TURN_COMMIT_V1);
    caps.supported_methods.retain(|m| {
        !matches!(
            m.as_str(),
            methods::SESSION_TURN_COMMIT_PREPARE | methods::SESSION_TURN_COMMIT_APPLY
        )
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_requires_a_supported_checkout_and_a_unique_turn() {
        let data = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let session = SessionKey("one".into());
        let turn = TurnId::new();
        let begin = || Capture::new(data.path(), "alice", &session, &turn, repo.path());
        if cfg!(unix) {
            let first = begin().unwrap();
            let token = first.begin(&repo.path().join("note.txt")).unwrap();
            let after = FileImage::File {
                content: "changed".to_owned(),
                executable: false,
            };
            first.finish(&token, FileImage::Absent, after);
            first.save_images().unwrap();
            assert!(first.directory.join("images.json").is_file());
            assert!(begin().is_none());
            assert!(!first.directory.join("images.json").exists());
        } else {
            assert!(begin().is_none());
            assert!(!data.path().join(".turn-commits").exists());
        }
    }
}

//! Server-owned evidence for a completed Code turn. The native tools see a
//! synchronous recorder; agent output and client-supplied paths never enter it.
use super::*;
use octos_agent::progress::{FileImage, TurnWriteSink};
use octos_core::ui_protocol::{TurnCommitApplyParams, TurnCommitPrepareParams};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::io::Write;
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

#[derive(Serialize, Deserialize)]
struct Evidence {
    workspace: PathBuf,
    checkout: Checkout,
    images: Images,
    complete: bool,
}

/// Keep a renamed, replaced or newly initialized checkout from inheriting a
/// turn's proof even if its canonical spelling and file bytes happen to match.
#[derive(Serialize, Deserialize, PartialEq, Eq, Copy, Clone)]
struct Checkout {
    workspace: (u64, u64),
    git: Option<(u64, u64)>,
}

fn checkout(root: &Path) -> std::io::Result<Checkout> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = root.symlink_metadata()?;
        let git = match root.join(".git").symlink_metadata() {
            Ok(meta) => Some((meta.dev(), meta.ino())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        Ok(Checkout {
            workspace: (meta.dev(), meta.ino()),
            git,
        })
    }
    #[cfg(not(unix))]
    {
        let _ = root;
        Err(std::io::ErrorKind::Unsupported.into())
    }
}

pub(super) struct Capture {
    workspace: PathBuf,
    checkout: Checkout,
    directory: PathBuf,
    // Taking this Option freezes the completed tool run. Unsealed captures
    // vanish on abort or restart and never authorize a review.
    recording: std::sync::Mutex<Option<Recording>>,
}

fn directory(data: &Path, profile: &str, session: &SessionKey, turn: &TurnId) -> PathBuf {
    let key = serde_json::to_vec(&(profile, session)).expect("string session key");
    data.join(".turn-commits")
        .join(format!("{:x}", Sha256::digest(key)))
        .join(turn.0.to_string())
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
        let workspace = workspace.canonicalize().ok()?;
        let data = data.canonicalize().ok()?;
        let directory = directory(&data, profile, session, turn);
        if directory.starts_with(&workspace) || workspace.starts_with(data.join(".turn-commits")) {
            return None;
        }
        let checkout = checkout(&workspace).ok()?;
        if !reserve_directory(&directory).ok()? {
            return None;
        }
        Some(Arc::new(Self {
            workspace,
            checkout,
            directory,
            recording: std::sync::Mutex::new(Some(Recording::default())),
        }))
    }

    pub(super) fn seal(&self) -> std::io::Result<()> {
        let Some(recording) = self
            .recording
            .lock()
            .map_err(|_| std::io::Error::other("incomplete turn evidence"))?
            .take()
        else {
            return Ok(());
        };
        let complete = !recording.invalid && recording.pending.is_empty();
        let images = if complete {
            recording.images
        } else {
            BTreeMap::new()
        };
        let evidence = Evidence {
            workspace: self.workspace.clone(),
            checkout: self.checkout,
            images,
            complete,
        };
        let mut tmp = tempfile::NamedTempFile::new_in(&self.directory)?;
        serde_json::to_writer(&mut tmp, &evidence)?;
        tmp.as_file().sync_all()?;
        tmp.persist_noclobber(self.directory.join("writes.json"))?;
        #[cfg(unix)]
        std::fs::File::open(&self.directory)?.sync_all()?;
        Ok(())
    }
}

fn reserve_directory(directory: &Path) -> std::io::Result<bool> {
    let parent = directory.parent().expect("turn directory");
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(parent)?;
    // Client-chosen turn IDs can recur. A second lifecycle under an old ID
    // must invalidate both reviews instead of inheriting previously sealed proof.
    match builder.recursive(false).create(directory) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            std::fs::File::create(directory.join("ambiguous"))?.sync_all()?;
            return Ok(false);
        }
        Err(e) => return Err(e),
    }
    Ok(true)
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
        } else if let Err(err) =
            std::fs::File::create(self.directory.join("ambiguous")).and_then(|file| file.sync_all())
        {
            tracing::warn!(%err, "could not invalidate closed turn evidence");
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
        execute(state, authenticated, routed, transport, op).await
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
    transport: &str,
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
    let dir = directory(&private, &profile_id, &session, &turn);
    let workspace = runtime.workspace_root.clone();
    let owner =
        serde_json::to_vec(&(transport, authenticated, &profile_id)).expect("string principal");
    tokio::task::spawn_blocking(move || {
        // Keep both authorization and turn admission through publication even
        // if the requesting transport goes away before the worker completes.
        let _guards = (authorization, reservation);
        let result = publish(&dir, &workspace, &owner, &op).map_err(error)?;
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

fn publish(
    dir: &Path,
    workspace: &Path,
    owner: &[u8],
    op: &Operation,
) -> Result<Value, &'static str> {
    let workspace = workspace.canonicalize().map_err(|_| UNAVAILABLE)?;
    let dir = dir.canonicalize().map_err(|_| UNAVAILABLE)?;
    if dir.starts_with(&workspace)
        || dir
            .join("ambiguous")
            .try_exists()
            .map_err(|_| UNAVAILABLE)?
    {
        return Err(UNAVAILABLE);
    }
    let file = std::fs::File::open(dir.join("writes.json")).map_err(|_| UNAVAILABLE)?;
    let evidence: Evidence = serde_json::from_reader(file).map_err(|_| UNAVAILABLE)?;
    if !evidence.complete || evidence.workspace != workspace {
        return Err(UNAVAILABLE);
    }
    if checkout(&workspace).map_err(|_| UNAVAILABLE)? != evidence.checkout {
        return Err("turn_commit_stale");
    }
    let owner_path = dir.join("principal");
    if !owner_path.try_exists().map_err(|_| UNAVAILABLE)? {
        if matches!(op, Operation::Apply(_)) {
            return Err("turn_commit_stale");
        }
        let mut tmp = tempfile::NamedTempFile::new_in(&dir).map_err(|_| UNAVAILABLE)?;
        tmp.write_all(owner)
            .and_then(|_| tmp.as_file().sync_all())
            .map_err(|_| UNAVAILABLE)?;
        if let Err(err) = tmp.persist_noclobber(&owner_path)
            && err.error.kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(UNAVAILABLE);
        }
    }
    if std::fs::read(owner_path).map_err(|_| UNAVAILABLE)? != owner {
        return Err(DENIED);
    }
    match op {
        Operation::Prepare(_) => {
            octos_agent::turn_commit::prepare(&workspace, &dir, &evidence.images)
        }
        Operation::Apply(p) => octos_agent::turn_commit::apply(
            &workspace,
            &dir,
            &evidence.images,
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
            first.seal().unwrap();
            assert!(first.directory.join("writes.json").is_file());
            assert!(begin().is_none());
            assert!(first.directory.join("ambiguous").is_file());
        } else {
            assert!(begin().is_none());
            assert!(!data.path().join(".turn-commits").exists());
        }
    }
}

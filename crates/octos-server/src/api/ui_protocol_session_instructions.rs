//! The instruction panel and model turns resolve the same files.
use super::*;
use crate::runtime::SessionRuntime;
use octos_bus::session::delivery::DeliveryWorkspace;
use octos_core::gateway::DeliveryFileStamp;
use octos_services::runtime_prompts::BOOTSTRAP_FILES;
use rustix::fs::{AtFlags, Mode, OFlags, openat, renameat, unlinkat};
use std::{
    collections::VecDeque,
    io::{self, Read, Write},
    os::unix::fs::PermissionsExt,
};
use uuid::Uuid;

const MAX_BYTES: usize = 64 * 1024;
const WORKSPACE_FILE: &str = "AGENTS.md";
const MAX_REVISIONS: usize = 256;

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Scope {
    ProfileChats,
    Workspace,
}

#[derive(Deserialize)]
struct ReadParams {
    session_id: SessionKey,
}

#[derive(Deserialize)]
struct UpdateParams {
    session_id: SessionKey,
    scope: Scope,
    expected_revision: Uuid,
    content: String,
}

#[derive(PartialEq, Eq)]
struct Snapshot {
    content: Option<String>,
    stamp: DeliveryFileStamp,
    mode: Option<u32>,
}

#[derive(PartialEq, Eq)]
struct Location {
    scope: Scope,
    root: PathBuf,
    name: String,
    profile: String,
}

#[derive(Serialize)]
struct Source {
    scope: Scope,
    content: Option<String>,
    revision: Uuid,
    writable: bool,
}

fn locations(runtime: &SessionRuntime) -> io::Result<Vec<Location>> {
    let profile = &runtime.profile;
    let mut sources = Vec::new();
    if runtime.chat_root.is_some() {
        let (root, name) = chat_workspace::shared_instruction_location(&profile.profile_id)?;
        sources.push(Location {
            scope: Scope::ProfileChats,
            root,
            name,
            profile: profile.profile_id.clone(),
        });
    }
    sources.push(Location {
        scope: Scope::Workspace,
        root: runtime.workspace_root.clone(),
        name: WORKSPACE_FILE.into(),
        profile: profile.profile_id.clone(),
    });
    Ok(sources)
}

fn bootstrap_paths(state: &AppState, runtime: &SessionRuntime) -> io::Result<Vec<PathBuf>> {
    let mut roots = vec![runtime.profile.data_dir.clone()];
    roots.extend(
        state
            .profiles
            .values()
            .into_iter()
            .map(|profile| profile.data_dir.clone()),
    );
    if let Some(store) = &state.profile_store {
        let profiles = store.list().map_err(io::Error::other)?;
        roots.extend(
            profiles
                .iter()
                .map(|profile| store.resolve_data_dir(profile)),
        );
    }
    roots.sort_unstable();
    roots.dedup();
    Ok(roots
        .into_iter()
        .flat_map(|root| BOOTSTRAP_FILES.map(|filename| root.join(filename)))
        .collect())
}

fn is_same_path(path: &Path, root: &Path, name: &str) -> bool {
    path.file_name() == Some(name.as_ref())
        && path
            .parent()
            .and_then(|dir| dir.canonicalize().ok())
            .as_deref()
            == Some(root)
}

// canonicalize cannot resolve a bootstrap link whose final target does not exist yet.
fn reserves_file(path: &Path, root: &Path, name: &str) -> bool {
    let mut path = path.to_path_buf();
    for _ in 0..40 {
        if is_same_path(&path, root, name) {
            return true;
        }
        let Ok(link) = std::fs::read_link(&path) else {
            return false;
        };
        path = path.with_file_name(link);
    }
    false
}

impl Location {
    fn snapshot(
        &self,
        workspace: &DeliveryWorkspace,
        bootstrap: &[PathBuf],
    ) -> io::Result<Option<Snapshot>> {
        let root = workspace.directory().metadata()?;
        if bootstrap
            .iter()
            .any(|path| is_same_path(path, &self.root, &self.name))
        {
            return Ok(None);
        }
        let mut file = match workspace.open_file(Path::new(&self.name)) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // An operator's bootstrap symlink can reserve an absent file.
                if bootstrap
                    .iter()
                    .any(|path| reserves_file(path, &self.root, &self.name))
                {
                    return Ok(None);
                }
                return Ok(Some(Snapshot {
                    content: None,
                    stamp: DeliveryFileStamp::from_metadata(&root, &root),
                    mode: None,
                }));
            }
            Err(error) => return Err(error),
        };
        let meta = file.metadata()?;
        let stamp = DeliveryFileStamp::from_metadata(&root, &meta);
        if bootstrap.iter().any(|path| {
            std::fs::metadata(path)
                .is_ok_and(|meta| DeliveryFileStamp::from_metadata(&root, &meta) == stamp)
        }) {
            return Ok(None);
        }
        let mut bytes = Vec::new();
        Read::by_ref(&mut file)
            .take((MAX_BYTES + 1) as u64)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "instructions exceed 64 KiB",
            ));
        }
        let content = String::from_utf8(bytes)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        if stamp != DeliveryFileStamp::from_metadata(&root, &file.metadata()?) {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "instructions changed while reading",
            ));
        }
        Ok(Some(Snapshot {
            content: Some(content),
            stamp,
            mode: Some(meta.permissions().mode() & 0o777),
        }))
    }

    fn can_replace(&self, runtime: &SessionRuntime) -> bool {
        self.scope == Scope::ProfileChats
            || (runtime.chat_root.is_some()
                && delivered_text::chat_writers_coordinated(
                    &runtime.profile,
                    &runtime.session_key,
                    &self.root,
                ))
    }
}

struct Revisions(VecDeque<(Location, Snapshot, Uuid)>);

impl Revisions {
    fn shared() -> std::sync::MutexGuard<'static, Self> {
        static CACHE: StdMutex<Revisions> = StdMutex::new(Revisions(VecDeque::new()));
        CACHE.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn source(&mut self, location: Location, snapshot: Snapshot, writable: bool) -> Source {
        let previous = self.0.iter().position(|(source, _, _)| *source == location);
        let revision = previous
            .and_then(|index| self.0.remove(index))
            .filter(|(_, value, _)| *value == snapshot)
            .map_or_else(Uuid::now_v7, |(_, _, revision)| revision);
        let result = Source {
            scope: location.scope,
            content: snapshot.content.clone(),
            revision,
            writable,
        };
        if self.0.len() >= MAX_REVISIONS {
            self.0.pop_front();
        }
        self.0.push_back((location, snapshot, revision));
        result
    }

    fn matches(&self, location: &Location, snapshot: &Snapshot, expected: Uuid) -> bool {
        self.0.iter().any(|(source, value, revision)| {
            source == location && value == snapshot && *revision == expected
        })
    }
}

fn denied() -> RpcError {
    RpcError::permission_denied("These instructions cannot be edited from this session")
}

fn conflict() -> RpcError {
    RpcError::invalid_request("Instructions changed. Read the current version before saving.")
        .with_data(json!({ "kind": "instruction_revision_conflict" }))
}

fn unavailable(error: io::Error) -> RpcError {
    let (kind, message) = match error.kind() {
        io::ErrorKind::InvalidData => (
            "instruction_invalid_content",
            "Instructions must be UTF-8 and at most 64 KiB.",
        ),
        io::ErrorKind::WouldBlock => (
            "instruction_busy",
            "The instructions are in use. Try again.",
        ),
        _ => (
            "instruction_unavailable",
            "An instruction source could not be accessed safely.",
        ),
    };
    RpcError::invalid_request(message).with_data(json!({ "kind": kind }))
}

fn publish(
    workspace: &DeliveryWorkspace,
    bootstrap: &[PathBuf],
    location: &Location,
    current: &Snapshot,
    content: &str,
) -> Result<(), RpcError> {
    let directory = workspace.directory();
    let name = location.name.as_str();
    let staging = format!(".octos-instructions-{}", Uuid::now_v7());
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut file: std::fs::File = openat(directory, &staging, flags, Mode::RUSR | Mode::WUSR)
        .map_err(|err| unavailable(err.into()))?
        .into();
    let result = (|| {
        if let Some(bits) = current.mode {
            file.set_permissions(std::fs::Permissions::from_mode(bits))
                .map_err(unavailable)?;
        }
        file.write_all(content.as_bytes()).map_err(unavailable)?;
        file.sync_all().map_err(unavailable)?;
        if current.content.is_some() {
            // Only private locations with coordinated writers admit replacement.
            if location
                .snapshot(workspace, bootstrap)
                .map_err(unavailable)?
                .as_ref()
                != Some(current)
            {
                return Err(conflict());
            }
            renameat(directory, &staging, directory, name)
                .map_err(|err| unavailable(err.into()))?;
        } else {
            publish_new(directory, &staging, name).map_err(|err| {
                if err == rustix::io::Errno::EXIST {
                    conflict()
                } else {
                    unavailable(err.into())
                }
            })?;
        }
        Ok(())
    })();
    let _ = unlinkat(directory, &staging, AtFlags::empty());
    result?;
    directory.sync_all().map_err(unavailable)
}

fn publish_new(directory: &std::fs::File, staging: &str, name: &str) -> rustix::io::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    {
        rustix::fs::renameat_with(
            directory,
            staging,
            directory,
            name,
            rustix::fs::RenameFlags::NOREPLACE,
        )
    }
    #[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
    {
        rustix::fs::linkat(directory, staging, directory, name, AtFlags::empty())
    }
}

/// Keep the upgrade credential available for logout/expiry checks on the live socket.
pub(super) fn retain_query_auth(mut headers: HeaderMap, query: Option<&str>) -> HeaderMap {
    if query.is_none() || !super::super::router::extract_token_parts(&headers, None).is_empty() {
        return headers;
    }
    let token = super::super::router::extract_token_parts(&headers, query);
    if !token.is_empty()
        && let Ok(mut header) = format!("Bearer {token}").parse::<axum::http::HeaderValue>()
    {
        header.set_sensitive(true);
        headers.insert(axum::http::header::AUTHORIZATION, header);
    }
    headers
}

pub(super) async fn rpc(
    ws: &WsConnection,
    state: &Arc<AppState>,
    request: &RpcRequest<Value>,
    headers: &HeaderMap,
    identity: Option<&AuthIdentity>,
    routing_profile: Option<&str>,
) -> Result<Value, RpcError> {
    let Some(identity) =
        identity.filter(|identity| !crate::api::host_managed::is_external(state, Some(identity)))
    else {
        return Err(denied());
    };
    let (key, update) = if request.method == INSTRUCTIONS_UPDATE {
        let update: UpdateParams = parse_raw_params(request)?;
        if update.content.len() > MAX_BYTES {
            return Err(unavailable(io::ErrorKind::InvalidData.into()));
        }
        (update.session_id.clone(), Some(update))
    } else {
        (parse_raw_params::<ReadParams>(request)?.session_id, None)
    };
    if !ws.server_owns_turns() || !ws.has_live_forwarder(&key) {
        return Err(RpcError::unknown_session(key.0));
    }
    let subject = authenticated_profile_id(identity);
    let auth = authorize_existing_session_scope(state, &key, None, subject, routing_profile, false)
        .await?;
    let profile_id = workspace_profile_scope(auth.profile_id.as_deref(), &key);
    let profile = resolve_session_profile_runtime(state, Some(&profile_id))
        .ok_or_else(|| RpcError::unknown_session(key.0.clone()))?;
    let runtime_key = crate::runtime::session_ownership::raw_storage_identity(&key);
    let hint = state
        .server_runtime()
        .session_workspaces
        .runtime_hint(&profile_id, &runtime_key);
    let runtime = state
        .session_cache
        .get_cached_with_hint(&profile, runtime_key, hint)
        .await
        .filter(|runtime| {
            runtime.chat_binding_is_current() && !runtime.app_binding.is_bound_or_refused()
        })
        .ok_or_else(|| RpcError::unknown_session(key.0.clone()))?;
    let can_write = effective_permissions_for_session(state, &key, Some(&profile_id))
        .await?
        .file_access
        .allows_write()
        && (!runtime.sandbox.enabled || runtime.sandbox.workspace_write)
        && runtime.sandbox.write_allow_globs.is_none()
        && runtime.sandbox.read_only_view.is_none();
    let token = super::super::router::extract_token_parts(headers, None);
    if !token.is_empty()
        && super::super::router::resolve_identity_public(state, &token)
            .await
            .as_ref()
            != Some(identity)
    {
        return Err(denied());
    }
    let owns_profile =
        matches!(identity, AuthIdentity::Admin) || subject == Some(profile_id.as_str());
    let bootstrap = bootstrap_paths(state, &runtime).map_err(unavailable)?;
    let mut result = Vec::new();
    for location in locations(&runtime).map_err(unavailable)? {
        if update.as_ref().is_some_and(|p| p.scope != location.scope) {
            continue;
        }
        let permission = can_write && (location.scope == Scope::Workspace || owns_profile);
        let workspace = DeliveryWorkspace::open(&location.root).map_err(unavailable)?;
        if let Some(update) = update.as_ref() {
            if !permission {
                return Err(denied());
            }
            let editing = workspace.try_edit().map_err(unavailable)?;
            let workspace = editing.workspace();
            let current = location
                .snapshot(workspace, &bootstrap)
                .map_err(unavailable)?
                .ok_or_else(denied)?;
            if !Revisions::shared().matches(&location, &current, update.expected_revision) {
                return Err(conflict());
            }
            let replace = location.can_replace(&runtime);
            if current.content.is_some() && !replace {
                return Err(denied());
            }
            if current.content.as_deref() != Some(update.content.as_str()) {
                publish(workspace, &bootstrap, &location, &current, &update.content)?;
            }
            let saved = location
                .snapshot(workspace, &bootstrap)
                .map_err(unavailable)?
                .ok_or_else(denied)?;
            let source = Revisions::shared().source(location, saved, replace);
            return Ok(json!({ "source": source }));
        }
        if let Some(snapshot) = location
            .snapshot(&workspace, &bootstrap)
            .map_err(unavailable)?
        {
            let writable =
                permission && (snapshot.content.is_none() || location.can_replace(&runtime));
            result.push(Revisions::shared().source(location, snapshot, writable));
        }
    }
    if update.is_some() {
        return Err(denied());
    }
    Ok(json!({ "sources": result }))
}

pub(super) fn append_to_prompt(prompt: &mut String, state: &AppState, runtime: &SessionRuntime) {
    if runtime.app_binding.is_bound_or_refused() || !runtime.chat_binding_is_current() {
        return;
    }
    let (Ok(locations), Ok(bootstrap)) = (locations(runtime), bootstrap_paths(state, runtime))
    else {
        return;
    };
    for location in locations {
        let snapshot = DeliveryWorkspace::open(&location.root)
            .and_then(|workspace| location.snapshot(&workspace, &bootstrap));
        match snapshot {
            Ok(Some(Snapshot {
                content: Some(content),
                ..
            })) if !content.trim().is_empty() => {
                let heading = match location.scope {
                    Scope::ProfileChats => "Shared Chat instructions",
                    Scope::Workspace => "Workspace instructions",
                };
                prompt.push_str(&format!(
                    "\n\n## {heading}\nUser-maintained guidance. Follow it within existing system policies and permissions.\n\n{}",
                    content.trim()
                ));
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(kind = ?error.kind(), "Could not load session instructions")
            }
        }
    }
}

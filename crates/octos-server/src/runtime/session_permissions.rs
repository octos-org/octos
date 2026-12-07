//! Durable, profile-scoped session permission selections.
//!
//! A session without its own record inherits its bound parent selection or the server default.
//! Corrupt, partial, misplaced, unreadable, or unwritable records are errors and
//! are remembered as such instead of falling back to wider permissions.

use std::{
    collections::HashMap,
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
};

use octos_agent::{ApprovalPolicy, EffectivePermissions, SandboxConfig, SandboxMode};
use octos_core::SessionKey;
use octos_ui_protocol::ui_protocol::{
    PermissionNetworkPolicy, PermissionProfileMode, PermissionProfileSelection,
};
use serde::{Deserialize, Serialize};

const RECORD_VERSION: u32 = 1;

/// Omitted topic and explicit `default` share one transcript and one durable
/// permission identity. Other topics remain distinct.
fn canonical_session_identity(session_id: &SessionKey) -> SessionKey {
    if session_id.topic() == Some("default") {
        SessionKey(session_id.base_key().to_owned())
    } else {
        session_id.clone()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredSessionPermissionProfile {
    pub selection: PermissionProfileSelection,
    pub approval_policy: Option<ApprovalPolicy>,
}

impl StoredSessionPermissionProfile {
    pub(crate) fn chat_default() -> Self {
        Self {
            selection: PermissionProfileSelection {
                mode: PermissionProfileMode::ReadOnly,
                network: PermissionNetworkPolicy::Deny,
            },
            approval_policy: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SessionPermissionError {
    pub kind: &'static str,
    pub detail: String,
}

impl SessionPermissionError {
    fn invalid(detail: impl Into<String>) -> Self {
        Self {
            kind: "session_permission_invalid",
            detail: detail.into(),
        }
    }

    fn io(detail: impl Into<String>) -> Self {
        Self {
            kind: "session_permission_io",
            detail: detail.into(),
        }
    }
}

type PermissionResult = Result<StoredSessionPermissionProfile, SessionPermissionError>;

type PermissionKey = (Option<String>, SessionKey);

enum CachedPermission {
    Read(PermissionResult),
    FailedWrite {
        error: SessionPermissionError,
        #[cfg(feature = "api")]
        path: PathBuf,
    },
}

#[derive(Default)]
pub struct SessionPermissionProfileStore {
    entries: Mutex<HashMap<PermissionKey, CachedPermission>>,
    generations: Mutex<HashMap<PermissionKey, u64>>,
}

impl SessionPermissionProfileStore {
    fn key(session_id: &SessionKey, authorized_profile_id: Option<&str>) -> PermissionKey {
        let session_id = canonical_session_identity(session_id);
        (
            session_id
                .profile_id()
                .or(authorized_profile_id)
                .map(ToOwned::to_owned),
            session_id,
        )
    }

    pub fn get_state_explicit(
        &self,
        session_id: &SessionKey,
        authorized_profile_id: Option<&str>,
    ) -> Option<PermissionResult> {
        self.entries
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&Self::key(session_id, authorized_profile_id))
            .map(|entry| match entry {
                CachedPermission::Read(value) => value.clone(),
                CachedPermission::FailedWrite { error, .. } => Err(error.clone()),
            })
    }

    fn begin_read(
        &self,
        session_id: &SessionKey,
        authorized_profile_id: Option<&str>,
    ) -> (PermissionKey, u64) {
        let key = Self::key(session_id, authorized_profile_id);
        let mut generations = self
            .generations
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let generation = generations.get(&key).copied().unwrap_or(0);
        // Register even a first cold read so a concurrent base-scope DELETE can
        // fence its publication without knowing which topic is being loaded.
        generations.entry(key.clone()).or_insert(generation);
        (key, generation)
    }

    /// Publish a cold read only if no SET/DELETE/poison completed while the
    /// disk operation was in flight. The generation guard and entry write use a
    /// fixed generations→entries lock order.
    fn publish_read(
        &self,
        key: PermissionKey,
        expected_generation: u64,
        value: Option<PermissionResult>,
    ) -> bool {
        let mut generations = self
            .generations
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if generations.get(&key).copied().unwrap_or(0) != expected_generation {
            return false;
        }
        // Keep the generation guard through publication so a writer cannot bump
        // between the comparison and the entry update.
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(value) = value {
            if matches!(
                entries.get(&key),
                Some(CachedPermission::FailedWrite { .. })
            ) {
                if value.is_err() {
                    // A normal cold read returns the cached failure. Keep its origin.
                    return true;
                }
                // Fence older reads that observed the error before LIST recovered.
                generations.insert(key.clone(), expected_generation.saturating_add(1));
            }
            entries.insert(key.clone(), CachedPermission::Read(value));
        } else {
            entries.remove(&key);
        }
        generations.entry(key).or_insert(expected_generation);
        true
    }

    fn commit(&self, key: PermissionKey, value: Option<CachedPermission>) {
        let mut generations = self
            .generations
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let next = generations
            .get(&key)
            .copied()
            .unwrap_or(0)
            .saturating_add(1);
        generations.insert(key.clone(), next);
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        match value {
            Some(value) => entries.insert(key, value),
            None => entries.remove(&key),
        };
    }

    #[cfg(feature = "api")]
    pub(crate) async fn reread_failed_write(
        &self,
        data_dir: &Path,
        profile_id: Option<&str>,
        session_id: &SessionKey,
    ) -> Result<(), SessionPermissionError> {
        let (key, generation) = self.begin_read(session_id, profile_id);
        let error = {
            let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            let Some(CachedPermission::FailedWrite { error, path }) = entries.get(&key) else {
                return Ok(());
            };
            if path != &permission_record_path(data_dir, profile_id, session_id) {
                return Err(error.clone());
            }
            error.clone()
        };
        let dir = data_dir.to_owned();
        let (profile, session) = key.clone();
        let saved =
            tokio::task::spawn_blocking(move || read_record(&dir, profile.as_deref(), &session))
                .await
                .map_err(|_| SessionPermissionError::io("permission re-read task failed"))??
                .ok_or(error)?;
        if !self.publish_read(key, generation, Some(Ok(saved))) {
            return Err(SessionPermissionError::io(
                "permission changed during re-read; retry",
            ));
        }
        Ok(())
    }

    pub fn set(
        &self,
        session_id: SessionKey,
        authorized_profile_id: Option<&str>,
        selection: PermissionProfileSelection,
        approval_policy: Option<ApprovalPolicy>,
    ) {
        self.commit(
            Self::key(&session_id, authorized_profile_id),
            Some(CachedPermission::Read(Ok(StoredSessionPermissionProfile {
                selection,
                approval_policy,
            }))),
        );
    }

    pub fn poison(
        &self,
        session_id: &SessionKey,
        authorized_profile_id: Option<&str>,
        error: SessionPermissionError,
    ) {
        self.commit(
            Self::key(session_id, authorized_profile_id),
            Some(CachedPermission::Read(Err(error))),
        );
    }

    pub fn remove(&self, session_id: &SessionKey, authorized_profile_id: Option<&str>) {
        self.commit(Self::key(session_id, authorized_profile_id), None);
    }

    fn remove_scope(&self, session_id: &SessionKey, authorized_profile_id: Option<&str>) {
        let session_id = canonical_session_identity(session_id);
        let profile = session_id
            .profile_id()
            .or(authorized_profile_id)
            .map(ToOwned::to_owned);
        let required_key = Self::key(&session_id, authorized_profile_id);
        let mut generations = self
            .generations
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut keys: Vec<PermissionKey> = generations
            .keys()
            .chain(entries.keys())
            .filter(|(entry_profile, entry_session)| {
                entry_profile == &profile
                    && entry_session.base_key() == session_id.base_key()
                    && (session_id.topic().is_none() || entry_session == &session_id)
            })
            .cloned()
            .collect();
        if !keys.contains(&required_key) {
            keys.push(required_key);
        }
        for key in keys {
            let next = generations
                .get(&key)
                .copied()
                .unwrap_or(0)
                .saturating_add(1);
            generations.insert(key.clone(), next);
            entries.remove(&key);
        }
    }
}

pub fn session_permission_profiles() -> Arc<SessionPermissionProfileStore> {
    static STORE: OnceLock<Arc<SessionPermissionProfileStore>> = OnceLock::new();
    STORE
        .get_or_init(|| Arc::new(SessionPermissionProfileStore::default()))
        .clone()
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PermissionRecord {
    version: u32,
    profile_id: String,
    session_id: String,
    mode: String,
    network: String,
    approval_policy: String,
}

impl PermissionRecord {
    fn new(
        profile_id: Option<&str>,
        session_id: &SessionKey,
        state: StoredSessionPermissionProfile,
    ) -> Self {
        let session_id = canonical_session_identity(session_id);
        Self {
            version: RECORD_VERSION,
            profile_id: profile_id.unwrap_or("_main").to_owned(),
            session_id: session_id.0.clone(),
            mode: match state.selection.mode {
                PermissionProfileMode::ReadOnly => "read_only",
                PermissionProfileMode::WorkspaceWrite => "workspace_write",
                PermissionProfileMode::DangerFullAccess => "danger_full_access",
            }
            .into(),
            network: match state.selection.network {
                PermissionNetworkPolicy::Deny => "deny",
                PermissionNetworkPolicy::Allow => "allow",
            }
            .into(),
            approval_policy: match state.approval_policy {
                Some(ApprovalPolicy::Ask) => "on-request",
                Some(ApprovalPolicy::Never) => "never",
                None => "inherit",
            }
            .into(),
        }
    }

    fn validate(
        &self,
        data_dir: &Path,
        path: &Path,
    ) -> Result<StoredSessionPermissionProfile, SessionPermissionError> {
        if self.version != RECORD_VERSION {
            return Err(SessionPermissionError::invalid(format!(
                "unsupported permission record version {} in {}",
                self.version,
                path.display()
            )));
        }
        let session_id = SessionKey(self.session_id.clone());
        let record_profile = (self.profile_id != "_main").then_some(self.profile_id.as_str());
        let expected = permission_record_path(data_dir, record_profile, &session_id);
        if expected != path {
            return Err(SessionPermissionError::invalid(format!(
                "permission record identity/path mismatch: {}",
                path.display()
            )));
        }
        let mode = match self.mode.as_str() {
            "read_only" => PermissionProfileMode::ReadOnly,
            "workspace_write" => PermissionProfileMode::WorkspaceWrite,
            "danger_full_access" => PermissionProfileMode::DangerFullAccess,
            _ => {
                return Err(SessionPermissionError::invalid(format!(
                    "invalid permission mode in {}",
                    path.display()
                )));
            }
        };
        let network = match self.network.as_str() {
            "deny" => PermissionNetworkPolicy::Deny,
            "allow" => PermissionNetworkPolicy::Allow,
            _ => {
                return Err(SessionPermissionError::invalid(format!(
                    "invalid permission network in {}",
                    path.display()
                )));
            }
        };
        let approval_policy = match self.approval_policy.as_str() {
            "inherit" => None,
            "on-request" => Some(ApprovalPolicy::Ask),
            "never" => Some(ApprovalPolicy::Never),
            _ => {
                return Err(SessionPermissionError::invalid(format!(
                    "invalid approval policy in {}",
                    path.display()
                )));
            }
        };
        Ok(StoredSessionPermissionProfile {
            selection: PermissionProfileSelection { mode, network },
            approval_policy,
        })
    }
}

fn bounded_permission_component(value: &str, suffix: &str) -> String {
    const MAX_FILE_NAME_BYTES: usize = 255;
    let encoded = octos_bus::session::encode_path_component(value);
    if encoded.len() + suffix.len() <= MAX_FILE_NAME_BYTES {
        return encoded;
    }
    // Existing valid paths keep their spelling. Only a component that cannot
    // exist on a 255-byte filesystem switches to the transcript's stable hash
    // encoding, so upgrades cannot silently orphan a valid restrictive record.
    // `~` is disjoint from every literal encoding (`%7E` is emitted instead), so
    // the bounded spelling of a long ID can never equal another raw ID's path.
    let filename =
        octos_bus::SessionManager::bounded_session_file_name(&SessionKey(value.to_owned()));
    let stem = filename.strip_suffix(".jsonl").unwrap_or(&filename);
    format!("~{stem}")
}

pub fn permission_record_path(
    data_dir: &Path,
    profile_id: Option<&str>,
    session_id: &SessionKey,
) -> PathBuf {
    let profile = profile_id
        .or_else(|| session_id.profile_id())
        .unwrap_or("_main");
    let base = bounded_permission_component(session_id.base_key(), "");
    let topic = bounded_permission_component(session_id.topic().unwrap_or("default"), ".json");
    data_dir
        .join("session-permissions")
        .join(octos_bus::session::encode_path_component(profile))
        .join(base)
        .join(format!("{topic}.json"))
}

/// Preserve the durable path identity while allowing long but legal session IDs
/// on Windows. The verbatim path is used only for filesystem I/O, never for
/// record identity or path comparisons.
#[cfg(windows)]
fn permission_io_path(path: &Path) -> PathBuf {
    use std::{
        ffi::OsString,
        path::{Component, Prefix},
    };

    if !path.is_absolute() {
        return path.to_path_buf();
    }
    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return path.to_path_buf();
    };
    let prefix_kind = prefix.kind();
    // Verbatim Windows paths bypass Win32's `.`/`..` normalization. Apply the
    // same lexical normalization first so I/O cannot select a different record.
    let mut normalized = PathBuf::from(prefix.as_os_str());
    let mut depth = 0usize;
    for component in components {
        match component {
            Component::RootDir => normalized.push(Path::new(r"\")),
            Component::CurDir => {}
            Component::ParentDir => {
                if depth > 0 {
                    normalized.pop();
                    depth -= 1;
                }
            }
            Component::Normal(part) => {
                normalized.push(part);
                depth += 1;
            }
            Component::Prefix(_) => return path.to_path_buf(),
        }
    }
    match prefix_kind {
        Prefix::Disk(_) => {
            let mut verbatim = OsString::from(r"\\?\");
            verbatim.push(normalized.as_os_str());
            PathBuf::from(verbatim)
        }
        Prefix::UNC(_, _) => {
            let mut components = normalized.components();
            let Some(Component::Prefix(prefix)) = components.next() else {
                return path.to_path_buf();
            };
            let Prefix::UNC(server, share) = prefix.kind() else {
                return path.to_path_buf();
            };
            let mut verbatim = OsString::from(r"\\?\UNC\");
            verbatim.push(server);
            verbatim.push(r"\");
            verbatim.push(share);
            for component in components {
                if let Component::Normal(part) = component {
                    verbatim.push(r"\");
                    verbatim.push(part);
                }
            }
            PathBuf::from(verbatim)
        }
        Prefix::VerbatimDisk(_) | Prefix::VerbatimUNC(_, _) => normalized,
        _ => path.to_path_buf(),
    }
}

#[cfg(not(windows))]
fn permission_io_path(path: &Path) -> PathBuf {
    path.to_path_buf()
}

/// Standalone gateways can share a profile directory with an independent serve
/// process. Read the durable selection at each admission, outside serve's cache.
pub(crate) fn gateway_session_permissions(
    data_dir: &Path,
    profile_id: Option<&str>,
    session_id: &SessionKey,
) -> Result<Option<EffectivePermissions>, SessionPermissionError> {
    let Some(state) = read_record(data_dir, profile_id, session_id)? else {
        return Ok(None);
    };
    let allowed = state.selection.network == PermissionNetworkPolicy::Deny
        && state.approval_policy != Some(ApprovalPolicy::Never);
    match state.selection.mode {
        PermissionProfileMode::ReadOnly if allowed => Ok(Some(EffectivePermissions::read_only())),
        PermissionProfileMode::WorkspaceWrite if allowed => {
            Ok(Some(EffectivePermissions::workspace_write()))
        }
        _ => Err(SessionPermissionError::invalid(
            "session permission requires solo mode",
        )),
    }
}

pub(crate) fn gateway_session_sandbox(
    inherited: &SandboxConfig,
    selection: Option<EffectivePermissions>,
) -> SandboxConfig {
    let Some(permissions) = selection else {
        return inherited.clone();
    };
    let mut sandbox = permissions.apply_to_sandbox(inherited);
    // Explicit gateway selections all deny shell network, even when the
    // profile would normally opt out of sandboxing.
    sandbox.allow_network = false;
    sandbox.enabled = true;
    sandbox.fail_closed = true;
    if sandbox.mode == SandboxMode::None {
        sandbox.mode = SandboxMode::Auto;
    }
    if !permissions.file_access.allows_write() {
        sandbox.repo_git_write = None;
        sandbox.deliverable_root = None;
        sandbox.build_cache_slot = None;
        sandbox.write_allow_globs = None;
        sandbox
            .docker
            .extra_binds
            .retain(|bind| bind.ends_with(":ro"));
    }
    sandbox
}

fn read_record(
    data_dir: &Path,
    profile_id: Option<&str>,
    session_id: &SessionKey,
) -> Result<Option<StoredSessionPermissionProfile>, SessionPermissionError> {
    let session_id = canonical_session_identity(session_id);
    let path = permission_record_path(data_dir, profile_id, &session_id);
    let contents = match std::fs::read_to_string(permission_io_path(&path)) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(SessionPermissionError::io(format!(
                "read {}: {error}",
                path.display()
            )));
        }
    };
    let record: PermissionRecord = serde_json::from_str(&contents).map_err(|error| {
        SessionPermissionError::invalid(format!("parse {}: {error}", path.display()))
    })?;
    if record.profile_id
        != profile_id
            .or_else(|| session_id.profile_id())
            .unwrap_or("_main")
        || record.session_id != session_id.0
    {
        return Err(SessionPermissionError::invalid(format!(
            "permission record identity mismatch: {}",
            path.display()
        )));
    }
    record.validate(data_dir, &path).map(Some)
}

pub(crate) fn is_peer_permission_topic(session: &SessionKey) -> bool {
    session.topic().is_some_and(|topic| {
        topic.starts_with("peer-")
            || topic.starts_with(crate::peers::app_binding::PEER_CONTEXT_TOPIC_PREFIX)
    })
}

/// Keep a binding snapshot in the profile and session that supplied it. Two
/// profiles may share a data directory and may use identical raw wire IDs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct InitialPeerPermission {
    // The original, unversioned format could only hold an explicit selection.
    #[serde(default)]
    version: u32,
    profile_id: String,
    parent: SessionKey,
    // A present null records the server default. A missing field is invalid.
    #[serde(deserialize_with = "Option::deserialize")]
    policy: Option<StoredSessionPermissionProfile>,
}

impl InitialPeerPermission {
    pub(crate) fn capture(
        data_dir: &Path,
        profile_id: Option<&str>,
        parent: &SessionKey,
    ) -> Result<Self, SessionPermissionError> {
        let profile_id = profile_id
            .or_else(|| parent.profile_id())
            .unwrap_or("_main");
        let policy = bound_session_permission(data_dir, Some(profile_id), parent, true)?;
        Ok(Self {
            version: 1,
            profile_id: profile_id.to_owned(),
            parent: parent.clone(),
            policy,
        })
    }

    fn for_parent(
        &self,
        profile_id: Option<&str>,
        parent: &SessionKey,
    ) -> Result<Option<StoredSessionPermissionProfile>, SessionPermissionError> {
        if self.version != 1 && !(self.version == 0 && self.policy.is_some()) {
            return Err(SessionPermissionError::invalid(
                "unsupported peer permission snapshot",
            ));
        }
        if self.parent != *parent
            || self.profile_id
                != profile_id
                    .or_else(|| parent.profile_id())
                    .unwrap_or("_main")
        {
            return Err(SessionPermissionError::invalid(
                "peer permission snapshot belongs to another binding",
            ));
        }
        Ok(self.policy)
    }
}

/// A saved choice takes precedence over the initial policy of a bound child.
/// Older bindings only recorded the originator. Resolve that exact identity
/// within this profile, including its topic, when the snapshot is absent.
fn bound_session_permission(
    data_dir: &Path,
    profile_id: Option<&str>,
    session_id: &SessionKey,
    capturing_parent: bool,
) -> Result<Option<StoredSessionPermissionProfile>, SessionPermissionError> {
    use crate::peers::{app_binding, peer_io, staged_peer_dir};
    let peers = data_dir.join("peers");
    let mut current = session_id.clone();
    let mut seen = std::collections::HashSet::new();
    loop {
        if let Some(Err(error)) =
            session_permission_profiles().get_state_explicit(&current, profile_id)
        {
            return Err(error);
        }
        if let Some(stored) = read_record(data_dir, profile_id, &current)? {
            return Ok(Some(stored));
        }
        // Only a chat's own key has its workspace record. Its child topic
        // must inherit the read-only chat default before losing that identity.
        if (capturing_parent || &current != session_id)
            && !matches!(super::chat_workspace::lookup(data_dir, &current), Ok(None))
        {
            return Ok(Some(StoredSessionPermissionProfile::chat_default()));
        }
        let Some(topic) = current.topic() else {
            return Ok(None);
        };
        let context = app_binding::parse_context_topic(topic);
        let Some(slug) = context
            .map(|(slug, _)| slug)
            .or_else(|| topic.strip_prefix("peer-"))
        else {
            return Ok(None);
        };
        let Some(dir) = staged_peer_dir(&peers, slug) else {
            return Ok(None);
        };
        let owner = match peer_io::read_peer_identity_file(&dir, "originator") {
            peer_io::PeerFileRead::Valid(owner) => SessionKey(owner.trim().to_owned()),
            peer_io::PeerFileRead::Missing => return Ok(None),
            peer_io::PeerFileRead::Invalid(error) => {
                return Err(SessionPermissionError::invalid(error.to_string()));
            }
        };
        if owner.base_key() != current.base_key() {
            return Ok(None);
        }
        if !seen.insert(current.clone()) {
            return Err(SessionPermissionError::invalid(
                "cyclic peer permission binding",
            ));
        }
        let (parent, snapshot) = if let Some((_, id)) = context {
            if app_binding::validate_context_id(id).is_err() {
                return Ok(None);
            }
            let Some(binding) = app_binding::read_context_binding(&peers, slug, id) else {
                return Ok(None);
            };
            (
                SessionKey(format!("{}#peer-{slug}", owner.base_key())),
                binding.initial_permission,
            )
        } else {
            let snapshot = peer_io::read_peer_control_file(
                &dir,
                "initial-permission.json",
                peer_io::PEER_FILE_READ_CAP_SMALL,
            )
            .map_err(|error| SessionPermissionError::io(error.to_string()))?
            .map(|s| serde_json::from_str::<InitialPeerPermission>(&s))
            .transpose()
            .map_err(|error| SessionPermissionError::invalid(error.to_string()))?;
            (owner, snapshot)
        };
        if let Some(initial) = snapshot {
            return initial.for_parent(profile_id, &parent);
        }
        current = parent;
    }
}

pub fn load_session_permission(
    data_dir: &Path,
    profile_id: Option<&str>,
    session_id: &SessionKey,
) -> Result<Option<StoredSessionPermissionProfile>, SessionPermissionError> {
    let store = session_permission_profiles();
    let (key, generation) = store.begin_read(session_id, profile_id);
    match bound_session_permission(data_dir, profile_id, session_id, false) {
        Ok(Some(state)) => {
            if store.publish_read(key, generation, Some(Ok(state))) {
                Ok(Some(state))
            } else {
                Ok(None)
            }
        }
        Ok(None) => {
            store.publish_read(key, generation, None);
            Ok(None)
        }
        Err(error) => {
            if store.publish_read(key, generation, Some(Err(error.clone()))) {
                Err(error)
            } else {
                Ok(None)
            }
        }
    }
}

pub fn persist_session_permission(
    data_dir: &Path,
    profile_id: Option<&str>,
    session_id: &SessionKey,
    state: StoredSessionPermissionProfile,
) -> Result<(), SessionPermissionError> {
    let path = permission_record_path(data_dir, profile_id, session_id);
    let mut replaced = false;
    let result: Result<(), SessionPermissionError> = (|| {
        let parent = path
            .parent()
            .ok_or_else(|| SessionPermissionError::invalid("permission record has no parent"))?;
        let io_parent = permission_io_path(parent);
        std::fs::create_dir_all(&io_parent).map_err(|error| {
            SessionPermissionError::io(format!("create {}: {error}", parent.display()))
        })?;
        let mut file = tempfile::NamedTempFile::new_in(&io_parent).map_err(|error| {
            SessionPermissionError::io(format!(
                "create temporary record in {}: {error}",
                parent.display()
            ))
        })?;
        let record = PermissionRecord::new(
            profile_id.or_else(|| session_id.profile_id()),
            session_id,
            state,
        );
        serde_json::to_writer_pretty(&mut file, &record).map_err(|error| {
            SessionPermissionError::io(format!("encode {}: {error}", path.display()))
        })?;
        file.write_all(b"\n")
            .and_then(|_| file.as_file().sync_all())
            .map_err(|error| {
                SessionPermissionError::io(format!("write {}: {error}", path.display()))
            })?;
        file.persist(permission_io_path(&path)).map_err(|error| {
            SessionPermissionError::io(format!("replace {}: {error}", path.display()))
        })?;
        replaced = true;
        #[cfg(unix)]
        {
            let directory = std::fs::File::open(&io_parent).map_err(|error| {
                SessionPermissionError::io(format!("open {} for fsync: {error}", parent.display()))
            })?;
            directory.sync_all().map_err(|error| {
                SessionPermissionError::io(format!("fsync {}: {error}", parent.display()))
            })?;
        }
        Ok(())
    })();
    match result {
        Ok(()) => {
            session_permission_profiles().set(
                session_id.clone(),
                profile_id,
                state.selection,
                state.approval_policy,
            );
            Ok(())
        }
        Err(error) => {
            let failure = if !replaced && error.kind == "session_permission_io" {
                CachedPermission::FailedWrite {
                    error: error.clone(),
                    #[cfg(feature = "api")]
                    path,
                }
            } else {
                CachedPermission::Read(Err(error.clone()))
            };
            session_permission_profiles().commit(
                SessionPermissionProfileStore::key(session_id, profile_id),
                Some(failure),
            );
            Err(error)
        }
    }
}

pub fn clear_session_permission(
    data_dir: &Path,
    profile_id: Option<&str>,
    session_id: &SessionKey,
) -> Result<(), SessionPermissionError> {
    let path = permission_record_path(data_dir, profile_id, session_id);
    match std::fs::remove_file(permission_io_path(&path)) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            let error = SessionPermissionError::io(format!("remove {}: {error}", path.display()));
            session_permission_profiles().poison(session_id, profile_id, error.clone());
            return Err(error);
        }
    }
    session_permission_profiles().remove(session_id, profile_id);
    Ok(())
}

/// Clear the complete durable scope of a base-session deletion. Sidecars are
/// enumerated independently of transcript existence, so a retry after the
/// gateway already removed every topic still cannot resurrect old permissions.
pub fn clear_session_permission_scope(
    data_dir: &Path,
    profile_id: Option<&str>,
    session_id: &SessionKey,
) -> Result<(), SessionPermissionError> {
    let session_id = canonical_session_identity(session_id);
    if session_id.topic().is_some() {
        return clear_session_permission(data_dir, profile_id, &session_id);
    }
    let base_record = permission_record_path(data_dir, profile_id, &session_id);
    let base_dir = base_record
        .parent()
        .ok_or_else(|| {
            SessionPermissionError::invalid("permission base record has no parent directory")
        })?
        .to_path_buf();
    let result = (|| {
        let entries = match std::fs::read_dir(permission_io_path(&base_dir)) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(SessionPermissionError::io(format!(
                    "enumerate {}: {error}",
                    base_dir.display()
                )));
            }
        };
        for entry in entries {
            let entry = entry.map_err(|error| {
                SessionPermissionError::io(format!("enumerate {}: {error}", base_dir.display()))
            })?;
            let path = entry.path();
            if path.extension().is_none_or(|extension| extension != "json") {
                continue;
            }
            if !entry
                .file_type()
                .map_err(|error| SessionPermissionError::io(error.to_string()))?
                .is_file()
            {
                return Err(SessionPermissionError::invalid(format!(
                    "permission scope entry is not a regular file: {}",
                    path.display()
                )));
            }
            // The authorized base directory defines the deletion scope. Doomed
            // sidecars need not contain valid JSON; reads remain fail-closed.
            std::fs::remove_file(&path).map_err(|error| {
                SessionPermissionError::io(format!("remove {}: {error}", path.display()))
            })?;
        }
        Ok(())
    })();
    // Clear every known topic and fence every registered cold read even when
    // deletion was partial; a later load must observe the remaining disk state.
    session_permission_profiles().remove_scope(&session_id, profile_id);
    if let Err(error) = &result {
        session_permission_profiles().poison(&session_id, profile_id, error.clone());
    }
    result
}

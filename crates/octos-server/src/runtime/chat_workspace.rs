//! One server-created workspace per chat (UPCR-2026-R1EFC56A3).
//!
//! A chat's folder and record live in one of two layouts. Profiles known when
//! the server starts keep the original `<profile data_dir>/chats/<name>/` and
//! `<profile data_dir>/chats/<name>.json`. Profiles registered while the
//! server runs use the stable root `<server data_dir>/chat-workspaces/<profile>/<name>/`;
//! that root exists before the first sandbox, so a shell command's hiding
//! rules already cover every future runtime profile. The record sits outside
//! the folder, so nothing the chat writes can change whose folder it is. Both
//! layouts use the same record shape and are looked up together. If a session
//! resolves in both, the lookup fails closed instead of choosing one.
//!
//! The folder is the chat's whole filesystem: its session runtime is scoped to
//! it with no shared zones, its tools are cut down to [`CHAT_TOOLS`], and its
//! transcript stays in the profile store rather than inside the folder. The
//! folder lives as long as the session and is removed when the session is
//! deleted.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

use chrono::{DateTime, Utc};
use octos_core::SessionKey;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[cfg(feature = "api")]
pub(crate) mod connector_grants;
pub(crate) mod connector_revisions;

const CHATS_DIR: &str = "chats";
const CHAT_WORKSPACES_DIR: &str = "chat-workspaces";

#[derive(Default)]
struct ChatWorkspaceLayout {
    /// Stable root known before the first sandbox is built. New runtime
    /// profiles create chats here; legacy profiles keep their old root.
    server_root: Option<PathBuf>,
    /// Server-owned roots that are safe to recreate while wrapping a command.
    /// A root leaves this set as soon as it is known to hold content.
    healable_server_roots: std::collections::BTreeSet<PathBuf>,
    /// Canonical server root -> identity captured while it existed.
    server_root_identities: std::collections::HashMap<PathBuf, String>,
    /// Server roots that may hold chats and therefore require their recorded
    /// directory identity to match on every command wrap.
    populated_server_roots: std::collections::BTreeSet<PathBuf>,
    /// Canonical profile data dir -> server-level profile root chosen for it.
    /// Keeping this separate from the current server root keeps unit-test
    /// states independent and preserves a profile across unrelated reconfigures.
    profile_server_roots: std::collections::HashMap<PathBuf, PathBuf>,
    /// Canonical profile data dir -> that profile's pre-upgrade chats root.
    legacy_profiles: std::collections::HashMap<PathBuf, PathBuf>,
}

fn chat_layout() -> &'static RwLock<ChatWorkspaceLayout> {
    static LAYOUT: std::sync::OnceLock<RwLock<ChatWorkspaceLayout>> = std::sync::OnceLock::new();
    LAYOUT.get_or_init(|| RwLock::new(ChatWorkspaceLayout::default()))
}

fn layout_read() -> RwLockReadGuard<'static, ChatWorkspaceLayout> {
    chat_layout()
        .read()
        .unwrap_or_else(|error| error.into_inner())
}

fn layout_write() -> RwLockWriteGuard<'static, ChatWorkspaceLayout> {
    chat_layout()
        .write()
        .unwrap_or_else(|error| error.into_inner())
}

/// The tools a chat keeps. Every one of them reads and writes only through
/// the session scope (or, for `send_file`, only from the chat's folder); no
/// shell, process, network, delegation or plugin tool is on the list, and a
/// tool added later stays out until it is listed here.
pub(crate) const CHAT_TOOLS: &[&str] = &[
    "read_file",
    "list_dir",
    "glob",
    "grep",
    "write_file",
    "create_office_file",
    "edit_file",
    "diff_edit",
    "apply_patch",
    "send_file",
    "ask_user_question",
    "memory_search",
    "memory_load",
    "memory_note",
    "save_memory",
    "recall",
    "recall_memory",
    "record_memory_use",
    "tool_search",
    "discover_tools",
    "run_tool",
];

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ConnectorGrant {
    pub(crate) incarnation: Uuid,
    pub(crate) binding: Uuid,
    pub(crate) tools: BTreeSet<String>,
}

pub(crate) type ConnectorGrants = BTreeMap<String, ConnectorGrant>;

#[derive(Serialize, Deserialize)]
struct ChatRecord {
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    connector_grants: ConnectorGrants,
    session_id: String,
    profile_id: String,
    created_at: DateTime<Utc>,
}

/// A chat and the folder it owns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChatWorkspace {
    pub session_id: SessionKey,
    pub profile_id: String,
    /// Canonical path of the chat's folder.
    pub root: PathBuf,
}

pub(crate) fn chats_root(data_dir: &Path) -> PathBuf {
    data_dir.join(CHATS_DIR)
}

fn canonical_dir(path: &Path) -> PathBuf {
    octos_runtime_support::canonicalize_lossy(path)
}

fn registered_path(path: &Path) -> PathBuf {
    path.components().collect()
}

pub(crate) fn root_identity(path: &Path) -> std::io::Result<String> {
    let metadata = std::fs::metadata(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(format!("{}:{}", metadata.dev(), metadata.ino()))
    }
    #[cfg(not(unix))]
    {
        Ok(format!("{:?}", metadata.created().ok()))
    }
}

fn track_populated_server_root(root: &Path) -> std::io::Result<()> {
    let root = registered_path(root);
    let current = root_identity(&root)?;
    let expected = layout_read().server_root_identities.get(&root).cloned();
    if expected.as_deref() != Some(current.as_str()) {
        return Err(std::io::Error::other(format!(
            "server chats root {} changed identity before becoming populated",
            root.display()
        )));
    }
    let mut layout = layout_write();
    layout.healable_server_roots.remove(&root);
    layout.populated_server_roots.insert(root);
    Ok(())
}

fn overlaps_path(left: &Path, right: &Path) -> bool {
    left.starts_with(right) || right.starts_with(left)
}

fn profile_folder_name(profile_id: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = format!("{:x}", Sha256::digest(profile_id.as_bytes()));
    digest[..32].to_owned()
}

fn server_root() -> Option<PathBuf> {
    layout_read().server_root.clone()
}

/// Pin the server-wide hidden directory before allocating any private records
/// under it. Callers may use dot-prefixed control directories alongside the
/// hashed Chat profile names.
#[cfg(feature = "api")]
pub(crate) fn pinned_server_root() -> std::io::Result<PathBuf> {
    let root = server_root().ok_or_else(|| std::io::Error::other("server state not configured"))?;
    track_populated_server_root(&root)?;
    Ok(root)
}

/// Keep shared instructions in reserved server state, outside every Chat.
#[cfg(all(unix, feature = "api"))]
pub(crate) fn shared_instruction_location(profile_id: &str) -> std::io::Result<(PathBuf, String)> {
    let root = pinned_server_root()?;
    Ok((
        root,
        format!("instructions-{}.md", profile_folder_name(profile_id)),
    ))
}

fn server_profile_root(profile_id: &str) -> Option<PathBuf> {
    server_root().map(|root| root.join(profile_folder_name(profile_id)))
}

fn server_profile_roots(data_dir: &Path, profile_id: &str) -> Vec<PathBuf> {
    let profile_dir = canonical_dir(data_dir);
    let mut roots = Vec::new();
    if let Some(root) = layout_read().profile_server_roots.get(&profile_dir) {
        roots.push(root.clone());
    }
    if let Some(root) = server_profile_root(profile_id)
        && !roots.contains(&root)
    {
        roots.push(root);
    }
    roots
}

/// Validate the one server-level root. A profile data directory may contain
/// the root (standard installs often use the state home itself); the real
/// conflict is with that profile's legacy chats root. A workspace may likewise
/// be an ancestor, but never at or below the root.
fn validate_server_root(
    root: &Path,
    profile_data_dirs: &[PathBuf],
    workspace_roots: &[PathBuf],
) -> std::io::Result<()> {
    for profile_dir in profile_data_dirs {
        let legacy_root = canonical_dir(&chats_root(profile_dir));
        if overlaps_path(root, &legacy_root) {
            return Err(std::io::Error::other(format!(
                "server chats root {} overlaps legacy profile chats root {}",
                root.display(),
                legacy_root.display()
            )));
        }
    }
    for workspace in workspace_roots {
        let workspace = canonical_dir(workspace);
        if workspace.starts_with(root) {
            return Err(std::io::Error::other(format!(
                "allowed workspace {} is inside server chats root {}",
                workspace.display(),
                root.display()
            )));
        }
    }
    Ok(())
}

/// Move the pre-release #3326 root into the release root. Both locations on
/// the same startup mean we cannot prove a merge is safe; refuse instead of
/// silently choosing one.
fn migrate_server_root(
    data_dir: &Path,
    profile_data_dirs: &[PathBuf],
    root: &Path,
) -> std::io::Result<()> {
    let old_raw = data_dir.join(CHATS_DIR);
    let new_raw = data_dir.join(CHAT_WORKSPACES_DIR);
    let old_meta = match std::fs::symlink_metadata(&old_raw) {
        Ok(meta) => Some(meta),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    if old_meta
        .as_ref()
        .is_some_and(|meta| meta.file_type().is_symlink())
    {
        return Err(std::io::Error::other(format!(
            "old server chats root {} is a symlink; refusing to move its target",
            old_raw.display()
        )));
    }
    if let Ok(meta) = std::fs::symlink_metadata(&new_raw)
        && meta.file_type().is_symlink()
    {
        return Err(std::io::Error::other(format!(
            "server chats root {} is a symlink; refusing to write through it",
            new_raw.display()
        )));
    }
    let old = canonical_dir(&old_raw);
    if old == root {
        return Ok(());
    }
    if profile_data_dirs
        .iter()
        .any(|profile| canonical_dir(&chats_root(profile)) == old)
    {
        // The old path is this profile's legacy root, not the pre-release
        // server root. It may hold pre-upgrade chats and must stay put.
        return Ok(());
    }
    if profile_data_dirs
        .iter()
        .any(|profile| canonical_dir(profile).starts_with(&old))
    {
        return Err(std::io::Error::other(format!(
            "old server chats root {} contains a configured profile data directory; refusing to move the profile",
            old_raw.display()
        )));
    }
    let Some(old_meta) = old_meta else {
        return Ok(());
    };
    if !old_meta.is_dir() {
        return Err(std::io::Error::other(format!(
            "old server chats root {} is not a directory",
            old_raw.display()
        )));
    }
    let old_empty = std::fs::read_dir(&old)?.next().is_none();
    match std::fs::symlink_metadata(&new_raw) {
        Ok(meta) if meta.is_dir() => {
            if std::fs::read_dir(&new_raw)?.next().is_some() && !old_empty {
                return Err(std::io::Error::other(format!(
                    "cannot move old server chats root {} to {}: both directories contain data",
                    old_raw.display(),
                    new_raw.display()
                )));
            }
            if old_empty {
                std::fs::remove_dir(&old_raw)?;
                return Ok(());
            }
            std::fs::remove_dir(&new_raw)?;
        }
        Ok(_) => {
            return Err(std::io::Error::other(format!(
                "server chats root {} is not a directory",
                new_raw.display()
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    std::fs::rename(&old_raw, &new_raw).map_err(|error| {
        std::io::Error::other(format!(
            "cannot move old server chats root {} to {}: {error}",
            old_raw.display(),
            new_raw.display()
        ))
    })
}

/// Create and reserve the one server-level root. Its stable address is known
/// before any sandbox is built, so even a profile created later is already
/// hidden from every command started by this process.
pub fn configure_server_root(
    data_dir: &Path,
    profile_data_dirs: &[PathBuf],
    workspace_roots: &[PathBuf],
) -> std::io::Result<PathBuf> {
    let root = registered_path(&canonical_dir(&data_dir.join(CHAT_WORKSPACES_DIR)));
    validate_server_root(&root, profile_data_dirs, workspace_roots)?;
    migrate_server_root(data_dir, profile_data_dirs, &root)?;
    private_dir(&root, true)?;
    let identity = root_identity(&root)?;
    let is_empty = root.read_dir()?.next().is_none();
    reserved_folders()
        .add(root.clone())
        .map_err(std::io::Error::other)?;
    let mut layout = layout_write();
    layout.server_root = Some(root.clone());
    layout.server_root_identities.insert(root.clone(), identity);
    if is_empty {
        layout.healable_server_roots.insert(root.clone());
    }
    drop(layout);
    if !is_empty {
        track_populated_server_root(&root)?;
    }
    Ok(root)
}

/// A workspace inside the fixed server-level chats root is invalid. A larger
/// ancestor workspace (commonly `$HOME` for a standard install) is valid: the
/// root itself is already in the process-wide hidden set before any command
/// starts, matching the pre-existing per-profile chat hiding.
#[cfg(feature = "api")]
pub(crate) fn workspace_inside_server_root(path: &Path) -> bool {
    let Some(root) = server_root() else {
        return false;
    };
    canonical_dir(path).starts_with(canonical_dir(&root))
}

/// Stop hiding a deleted legacy profile's chats root. Runtime-created
/// profiles share the stable server root, which remains registered for the
/// other profiles.
#[cfg(feature = "api")]
pub(crate) fn unregister_profile(data_dir: &Path) {
    let profile_dir = canonical_dir(data_dir);
    let mut layout = layout_write();
    layout.profile_server_roots.remove(&profile_dir);
    if layout.legacy_profiles.remove(&profile_dir).is_some() {
        drop(layout);
        reserved_folders().remove(&chats_root(&profile_dir));
    }
}

/// Let the shared hidden-folder list repair the server-owned Chat root at
/// command wrap time. A legacy root is never healed from inside a sandboxed
/// command: it may have been renamed by an earlier command, so its absence
/// cannot prove that its contents are gone.
pub fn install_missing_root_healer() {
    reserved_folders().on_missing_folder(Arc::new(move |folder, command_roots| {
        heal_missing_folder(folder, command_roots)
    }));
    reserved_folders().on_existing_folder(Arc::new(|folder, resolved| {
        verify_existing_folder(folder, resolved)
    }));
}

fn verify_existing_folder(folder: &Path, resolved: &Path) -> Result<(), String> {
    // The registered path is the lookup key; `resolved` only describes the
    // object currently found there.
    let folder = registered_path(folder);
    if std::fs::symlink_metadata(&folder)
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(false)
    {
        return Err(format!(
            "hidden chats path {} is a symlink replacement",
            folder.display()
        ));
    }
    let populated = layout_read().populated_server_roots.contains(&folder);
    if !populated {
        return Ok(());
    }
    let expected = layout_read().server_root_identities.get(&folder).cloned();
    let current = root_identity(resolved).map_err(|error| {
        format!(
            "server chats root {} cannot be identified: {error}",
            folder.display()
        )
    })?;
    if expected.as_deref() != Some(current.as_str()) {
        return Err(format!(
            "server chats root {} was replaced instead of restored",
            folder.display()
        ));
    }
    Ok(())
}

fn heal_missing_folder(folder: &Path, command_roots: &[PathBuf]) -> Result<bool, String> {
    // The registered path is the lookup key; normalizing strips a trailing
    // separator without resolving a symlink replacement.
    let folder = registered_path(folder);
    if layout_read().healable_server_roots.contains(&folder) {
        if command_roots
            .iter()
            .any(|root| overlaps_path(&folder, &canonical_dir(root)))
        {
            return Err(format!(
                "server chats root {} overlaps a workspace/read root available to this command",
                folder.display()
            ));
        }
        private_dir(&folder, true).map_err(|error| {
            format!(
                "server chats root {} is missing and could not be recreated: {error}",
                folder.display()
            )
        })?;
        let identity = root_identity(&folder).map_err(|error| {
            format!(
                "server chats root {} was recreated but its identity could not be read: {error}",
                folder.display()
            )
        })?;
        layout_write()
            .server_root_identities
            .insert(folder.clone(), identity);
        tracing::warn!(path = %folder.display(), "recreated missing server chats root");
        return Ok(true);
    }
    Err(format!(
        "hidden chats root {} is missing. Refusing to run the command; restore the directory, or have an operator verify its contents are deleted and unregister it with the repair flow.",
        folder.display()
    ))
}

/// T-0700: a lock-free cleanup handle for fixture-built profile runtimes.
/// A test that only bootstraps a profile runtime writes no
/// shared singletons — its registrations are keyed per profile — so it needs
/// only the drop-time cleanup. Holding this until after the tempdir would
/// drop closes the leak: another test's backend never meets a registered
/// root whose folder is already gone ("cannot be accounted for" refusals
/// under parallel suites on bwrap and AppContainer).
#[cfg(all(any(test, feature = "test-util"), feature = "api"))]
pub(crate) struct HiddenFixtureCleanup {
    root: PathBuf,
}

#[cfg(all(any(test, feature = "test-util"), feature = "api"))]
pub(crate) fn hidden_fixture_cleanup(root: &Path) -> HiddenFixtureCleanup {
    HiddenFixtureCleanup {
        root: canonical_dir(root),
    }
}

#[cfg(all(any(test, feature = "test-util"), feature = "api"))]
impl Drop for HiddenFixtureCleanup {
    fn drop(&mut self) {
        cleanup_registered_under(&self.root);
    }
}

#[cfg(all(any(test, feature = "test-util"), feature = "api"))]
fn cleanup_registered_under(root: &Path) {
    let mut layout = layout_write();
    layout
        .legacy_profiles
        .retain(|data_dir, _| !data_dir.starts_with(root));
    layout
        .profile_server_roots
        .retain(|data_dir, _| !data_dir.starts_with(root));
    layout
        .healable_server_roots
        .retain(|r| !r.starts_with(root));
    layout
        .server_root_identities
        .retain(|r, _| !r.starts_with(root));
    layout
        .populated_server_roots
        .retain(|r| !r.starts_with(root));
    if layout
        .server_root
        .as_ref()
        .is_some_and(|r| r.starts_with(root))
    {
        layout.server_root = None;
    }
    drop(layout);
    let reserved = reserved_folders();
    for folder in reserved.folders() {
        if canonical_dir(&folder).starts_with(root) {
            reserved.remove(&folder);
        }
    }
}

/// A runtime-created profile must never move the server-level chats root into
/// its own data directory, or its data directory into that root. This is the
/// runtime half of the startup validation in `octos serve`.
pub(crate) fn ensure_profile_data_dir_safe(data_dir: &Path) -> std::io::Result<()> {
    let Some(root) = server_root() else {
        return Ok(());
    };
    let profile_dir = canonical_dir(data_dir);
    if overlaps_path(&root, &profile_dir) {
        return Err(std::io::Error::other(format!(
            "profile data directory {} overlaps server chats root {}",
            profile_dir.display(),
            root.display()
        )));
    }
    Ok(())
}

/// A chat's folder and record name, the same for every spelling of a
/// session id that reaches the chat's transcript: the session store files the
/// `default` topic as the bare id, and storage that folds case (as most macOS
/// and Windows volumes do) makes ids that differ only in ASCII case one
/// transcript. Where storage tells case apart, those stay separate sessions.
/// [`lookup`] refuses every spelling but the chat's own. Normalization follows
/// the profile's transcript store (`data_dir`), even when the chat folder is
/// under the server-level root on another volume.
fn chat_folder_name(data_dir: &Path, session_id: &SessionKey) -> String {
    use sha2::{Digest, Sha256};
    let base = session_id.base_key();
    let base = if folds_case(data_dir) {
        base.to_ascii_lowercase()
    } else {
        base.to_owned()
    };
    let digest = format!("{:x}", Sha256::digest(base.as_bytes()));
    digest[..32].to_owned()
}

fn folder_name(data_dir: &Path, session_id: &SessionKey) -> String {
    let name = chat_folder_name(data_dir, session_id);
    match sample_mode(session_id) {
        Some(mode) => format!("sample-{}-{name}", mode.as_str()),
        None => name,
    }
}

pub(crate) fn sample_mode(
    session_id: &SessionKey,
) -> Option<octos_ui_protocol::ui_protocol::WorkMode> {
    use octos_ui_protocol::ui_protocol::WorkMode;
    if session_id.channel() != "api" || session_id.profile_id().is_none() {
        return None;
    }
    let (mode, id) = session_id
        .chat_id()
        .strip_prefix("octos-sample-")?
        .split_once('-')?;
    if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    match mode {
        "chat" => Some(WorkMode::Chat),
        "code" => Some(WorkMode::Code),
        _ => None,
    }
}

#[cfg(feature = "api")]
pub(crate) async fn lock_samples() -> tokio::sync::MutexGuard<'static, ()> {
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    LOCK.lock().await
}

/// Whether the profile's transcript storage folds ASCII case. `sessions` is
/// the authoritative runtime store directory; `chats` is the fallback for a
/// legacy-only data directory that has not initialized sessions yet.
fn folds_case(data_dir: &Path) -> bool {
    for (lower, upper) in [
        (data_dir.join("sessions"), data_dir.join("SESSIONS")),
        (
            chats_root(data_dir),
            data_dir.join(CHATS_DIR.to_ascii_uppercase()),
        ),
    ] {
        if let (Ok(lower), Ok(upper)) = (std::fs::metadata(lower), std::fs::metadata(upper))
            && same_entry(&lower, &upper)
        {
            return true;
        }
    }
    false
}

#[cfg(unix)]
fn same_entry(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    (a.dev(), a.ino()) == (b.dev(), b.ino())
}

/// Both spellings resolve: only storage that folds case has both here.
#[cfg(not(unix))]
fn same_entry(_: &std::fs::Metadata, _: &std::fs::Metadata) -> bool {
    true
}

/// Whether `session_id` may be a spelling of a chat's transcript: no topic,
/// or the default one. Any other topic is a transcript of its own.
fn may_be_chat(session_id: &SessionKey) -> bool {
    session_id
        .topic()
        .is_none_or(|topic| topic.eq_ignore_ascii_case("default"))
}

fn record_candidates(data_dir: &Path, session_id: &SessionKey) -> Vec<(PathBuf, PathBuf)> {
    record_roots(data_dir, session_id.profile_id())
        .into_iter()
        .map(|root| {
            let name = folder_name(data_dir, session_id);
            let path = root.join(format!("{name}.json"));
            (root, path)
        })
        .collect()
}

fn record_roots(data_dir: &Path, profile_id: Option<&str>) -> Vec<PathBuf> {
    let mut roots = vec![chats_root(data_dir)];
    if let Some(profile_id) = profile_id {
        let server_roots = server_profile_roots(data_dir, profile_id)
            .into_iter()
            .filter(|root| !roots.contains(root))
            .collect::<Vec<_>>();
        roots.extend(server_roots);
    }
    roots
}

/// The chat `session_id` owns under `data_dir`. `Ok(None)`: it has no chat
/// record. An error: it has one whose binding cannot be used (the record names
/// another session, as for another spelling of the chat's id, or the folder is
/// missing, unreadable or a symlink). A recorded chat stays a chat, so every
/// caller refuses on the error instead of running the session as an ordinary
/// one. Legacy and server roots are both checked; records in both fail closed.
pub(crate) fn lookup(
    data_dir: &Path,
    session_id: &SessionKey,
) -> std::io::Result<Option<ChatWorkspace>> {
    let Some((record, root)) = read_record(data_dir, session_id)? else {
        if sample_mode(session_id).is_some() {
            return Err(unusable("the sample record is missing"));
        }
        return Ok(None);
    };
    let folder = root.join(folder_name(data_dir, session_id));
    if !std::fs::symlink_metadata(&folder)?.is_dir() {
        return Err(unusable("its folder is not a directory"));
    }
    Ok(Some(ChatWorkspace {
        session_id: session_id.clone(),
        profile_id: record.profile_id,
        root: std::fs::canonicalize(&folder)?,
    }))
}

/// `session_id`'s chat record and its root, if it has one; one naming another
/// session is an error. A session with a topic of its own has none. Finding a
/// record in both roots refuses rather than choosing one.
fn read_record(
    data_dir: &Path,
    session_id: &SessionKey,
) -> std::io::Result<Option<(ChatRecord, PathBuf)>> {
    if !may_be_chat(session_id) {
        return Ok(None);
    }
    let mut found = None;
    for (root, path) in record_candidates(data_dir, session_id) {
        let bytes = match read_record_bytes(&path, sample_mode(session_id).is_some()) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if found.is_some() {
            return Err(unusable("its record exists in multiple chat roots"));
        }
        let record: ChatRecord = serde_json::from_slice(&bytes)?;
        if record.session_id != session_id.0 {
            return Err(unusable("its record names another session"));
        }
        found = Some((record, root));
    }
    Ok(found)
}

fn read_record_bytes(path: &Path, sample: bool) -> std::io::Result<Vec<u8>> {
    if sample {
        let root = path
            .parent()
            .ok_or_else(|| unusable("sample record has no root"))?;
        if !std::fs::symlink_metadata(root)?.is_dir() || !std::fs::symlink_metadata(path)?.is_file()
        {
            return Err(unusable("sample record is outside its private directory"));
        }
    }
    std::fs::read(path)
}

/// Candidate snapshot-store dirs for `session_id`'s chat (T-0793, BH3GEI
/// r4): derived from the record roots and the key-derived folder name, so
/// deletion finds the store even when the record is gone (a retry after a
/// partial delete) or the folder is missing or a replaced symlink. The
/// hash input at capture time was the canonical folder; when the folder
/// itself cannot be canonicalized its PARENT is, and a symlink is never
/// followed.
#[cfg(feature = "api")]
pub(crate) fn chat_snapshot_dirs(data_dir: &Path, session_id: &SessionKey) -> Vec<PathBuf> {
    if !may_be_chat(session_id) {
        return Vec::new();
    }
    let name = folder_name(data_dir, session_id);
    let mut dirs: Vec<PathBuf> = Vec::new();
    for (root, _) in record_candidates(data_dir, session_id) {
        let folder = root.join(&name);
        let canonical = match std::fs::symlink_metadata(&folder) {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
                std::fs::canonicalize(&folder).unwrap_or_else(|_| folder.clone())
            }
            _ => match (folder.parent(), folder.file_name()) {
                (Some(parent), Some(leaf)) => std::fs::canonicalize(parent)
                    .map(|p| p.join(leaf))
                    .unwrap_or_else(|_| folder.clone()),
                _ => folder.clone(),
            },
        };
        let dir = data_dir
            .join("snapshots")
            .join(octos_agent::snapshot::workspace_hash(&canonical));
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

fn unusable(why: &str) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!("chat workspace unusable: {why}"),
    )
}

#[cfg(feature = "api")]
fn creation_root(data_dir: &Path, profile_id: &str) -> std::io::Result<PathBuf> {
    let profile_dir = canonical_dir(data_dir);
    if layout_read().legacy_profiles.contains_key(&profile_dir) {
        return Ok(chats_root(data_dir));
    }
    if let Some(root) = layout_read().profile_server_roots.get(&profile_dir) {
        return Ok(root.clone());
    }
    if let Some(root) = server_profile_root(profile_id) {
        pinned_server_root()?;
        layout_write()
            .profile_server_roots
            .insert(profile_dir, root.clone());
        return Ok(root);
    }
    if cfg!(test) {
        // Existing inline fixtures exercise the legacy layout without a serve
        // startup. Production servers always configure the root or fail to
        // start, so this branch is not a runtime escape hatch.
        return Ok(chats_root(data_dir));
    }
    Err(std::io::Error::other(
        "server chats root is not configured for a runtime-created profile",
    ))
}

/// Create the chat's folder and record, or return the existing ones for the
/// same session (a retried create is harmless). Existing profiles registered
/// at server startup stay in their legacy root; profiles registered later use
/// the stable server root.
#[cfg(feature = "api")]
pub(crate) fn create(
    data_dir: &Path,
    profile_id: &str,
    session_id: &SessionKey,
) -> std::io::Result<ChatWorkspace> {
    if sample_mode(session_id).is_some() {
        return Err(unusable("reserved sample session id"));
    }
    create_seeded(data_dir, profile_id, session_id, None)
}

#[cfg(feature = "api")]
pub(crate) fn prepare_sample(
    data_dir: &Path,
    profile_id: &str,
    mode: octos_ui_protocol::ui_protocol::WorkMode,
    files: BTreeMap<String, String>,
) -> std::io::Result<ChatWorkspace> {
    let mut existing = None;
    let prefix = format!("sample-{}-", mode.as_str());
    for root in record_roots(data_dir, Some(profile_id)) {
        match std::fs::symlink_metadata(&root) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Err(unusable("sample root is not a directory")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        }
        for entry in std::fs::read_dir(&root)? {
            let entry = entry?;
            let path = entry.path();
            if !entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with(&prefix) && name.ends_with(".json"))
            {
                continue;
            }
            let record: ChatRecord = serde_json::from_slice(&read_record_bytes(&path, true)?)?;
            if record.profile_id != profile_id {
                continue;
            }
            let key = SessionKey(record.session_id);
            if sample_mode(&key) != Some(mode)
                || path != root.join(format!("{}.json", folder_name(data_dir, &key)))
                || existing.replace(key).is_some()
            {
                return Err(unusable("invalid or duplicate sample record"));
            }
        }
    }
    if let Some(key) = existing {
        return lookup(data_dir, &key)?.ok_or_else(|| unusable("sample record vanished"));
    }
    let key = SessionKey::with_profile(
        profile_id,
        "api",
        &format!("octos-sample-{}-{}", mode.as_str(), Uuid::new_v4().simple()),
    );
    create_seeded(data_dir, profile_id, &key, Some(files))
}

#[cfg(feature = "api")]
fn create_seeded(
    data_dir: &Path,
    profile_id: &str,
    session_id: &SessionKey,
    files: Option<BTreeMap<String, String>>,
) -> std::io::Result<ChatWorkspace> {
    if files.is_none()
        && let Some(existing) = lookup(data_dir, session_id)?
    {
        return Ok(existing);
    }
    let root = creation_root(data_dir, profile_id)?;
    if root == chats_root(data_dir) {
        // No chat exists that other sessions are not kept out of.
        reserve_profile(data_dir)?;
    } else {
        private_dir(&root, true)?;
    }
    let _locked = connector_grants::lock_records(&root)?;
    if files.is_none()
        && let Some(existing) = lookup(data_dir, session_id)?
    {
        return Ok(existing);
    }
    let name = folder_name(data_dir, session_id);
    let folder = root.join(&name);
    if files.is_some() {
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&folder)?;
    } else {
        private_dir(&folder, false)?;
    }
    let record = serde_json::to_vec(&ChatRecord {
        connector_grants: Default::default(),
        session_id: session_id.0.clone(),
        profile_id: profile_id.to_owned(),
        created_at: Utc::now(),
    })?;
    let path = root.join(format!("{name}.json"));
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    let written = (|| {
        use std::io::Write;
        if let Some(files) = &files {
            std::fs::create_dir(folder.join("ledger"))?;
            for (leaf, contents) in files {
                std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(folder.join(leaf))?
                    .write_all(contents.as_bytes())?;
            }
        }
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(&record)?;
        file.sync_all()?;
        // Link the private record before publishing it. An arbitrary child process
        // can outlive a hook, so its first launch permanently withdraws this
        // incarnation's proof. Old chats and unsupported filesystems lack proof.
        #[cfg(unix)]
        if let Err(error) = std::fs::hard_link(&tmp, path.with_extension("edit-scope")) {
            tracing::debug!(%error, "chat has no coordinated edit scope");
        }
        std::fs::rename(&tmp, &path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
        if files.is_some() {
            let _ = std::fs::remove_dir_all(&folder);
        }
    }
    written?;
    lookup(data_dir, session_id)?.ok_or_else(|| std::io::Error::other("chat folder vanished"))
}

#[cfg(all(unix, feature = "api"))]
pub(crate) fn has_coordinated_writers(root: &Path) -> std::io::Result<bool> {
    let record = std::fs::symlink_metadata(root.with_extension("json"))?;
    match std::fs::symlink_metadata(root.with_extension("edit-scope")) {
        Ok(scope) => Ok(scope.is_file() && same_entry(&record, &scope)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(all(unix, feature = "api"))]
pub(super) fn before_hook_launch(
    data_dir: &Path,
    payload: &octos_agent::hooks::HookPayload,
) -> std::io::Result<()> {
    let cwd = payload.cwd.as_deref().map(Path::new);
    let chat = match &payload.session_id {
        Some(id) => lookup(data_dir, &SessionKey(id.clone()))?,
        None => None,
    };
    if let Some(cwd) = cwd
        && is_in_chat_folder(data_dir, cwd)
        && !chat
            .as_ref()
            .is_some_and(|c| canonical_dir(cwd).starts_with(&c.root))
    {
        return Err(unusable("hook workspace has no matching chat binding"));
    }
    let Some(chat) = chat else { return Ok(()) };
    let workspace = octos_bus::session::delivery::DeliveryWorkspace::open(&chat.root)?;
    workspace.try_writer_lease()?;
    if octos_bus::SessionManager::pending_delivery_edit(data_dir, &chat.session_id)? {
        return Err(std::io::Error::other(
            "chat edit requires reconciliation before hook launch",
        ));
    }
    match std::fs::remove_file(chat.root.with_extension("edit-scope")) {
        Ok(()) => std::fs::File::open(
            chat.root
                .parent()
                .ok_or_else(|| unusable("missing chat parent"))?,
        )?
        .sync_all(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Give a chat whose folder is missing, or has a symlink in its place, a
/// fresh, empty, private folder again, so it can be opened to be deleted. The
/// symlink is removed, never followed. A usable chat, or a session that is
/// not a chat, is left alone.
#[cfg(feature = "api")]
pub(crate) fn restore_folder(data_dir: &Path, session_id: &SessionKey) -> std::io::Result<()> {
    let Some((_record, root)) = read_record(data_dir, session_id)? else {
        return Ok(());
    };
    if lookup(data_dir, session_id).is_ok() {
        return Ok(());
    }
    let folder = root.join(folder_name(data_dir, session_id));
    match std::fs::symlink_metadata(&folder) {
        Ok(meta) if !meta.is_dir() => std::fs::remove_file(&folder)?,
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    private_dir(&folder, false)
}

/// A real directory only the server user can enter. A leftover folder from an
/// interrupted create is reused; a symlink in its place is refused.
fn private_dir(path: &Path, recursive: bool) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(recursive);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    match builder.create(path) {
        Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => return Err(error),
        _ => {}
    }
    if std::fs::symlink_metadata(path)?.is_dir() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "{} is not a directory",
            path.display()
        )))
    }
}

/// Every chat recorded for `profile_id`, across its legacy and server roots.
/// A duplicate or unusable record is skipped here; direct lookup refuses it.
#[cfg(feature = "api")]
pub(crate) fn list(data_dir: &Path, profile_id: &str) -> Vec<ChatWorkspace> {
    let mut roots = vec![chats_root(data_dir)];
    let server_roots = server_profile_roots(data_dir, profile_id)
        .into_iter()
        .filter(|root| !roots.contains(root))
        .collect::<Vec<_>>();
    roots.extend(server_roots);
    roots
        .into_iter()
        .flat_map(|root| {
            let entries = match std::fs::read_dir(root) {
                Ok(entries) => entries,
                Err(_) => return Vec::new(),
            };
            entries
                .flatten()
                .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
                .filter_map(|entry| {
                    let record: ChatRecord =
                        serde_json::from_slice(&std::fs::read(entry.path()).ok()?).ok()?;
                    Some(record.session_id)
                })
                .collect::<Vec<_>>()
        })
        .filter_map(|session_id| lookup(data_dir, &SessionKey(session_id)).ok()?)
        .collect()
}

/// Whether a workspace at `path` would reach into the chat folders under
/// `data_dir`: it lies in one, or it holds them from inside the data
/// directory (the data directory itself, or its `chats` folder). A folder
/// above the data directory is not refused: the data directory may sit in a
/// project (`--data-dir`, `OCTOS_HOME`) or in the user's home, and refusing
/// those would refuse the project or the home itself.
#[cfg(feature = "api")]
pub(crate) fn overlaps_chat_folders(data_dir: &Path, path: &Path) -> bool {
    let data_dir = std::fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_path_buf());
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    // A filesystem or volume root (`/`, `C:\`, a UNC share root) is an
    // ancestor of every state home; admitting it would hand the workspace a
    // far broader filesystem scope than any home or project. Refuse it
    // outright, whatever the reserved layout is.
    if path.parent().is_none() {
        return true;
    }
    let holds = path.starts_with(&data_dir) && chats_root(&data_dir).starts_with(&path);
    // T-0730 review (alan0x P1): the server-root check is directional and
    // explicit. Refused: at/below the server root (a hidden root cannot hide
    // itself); inside the state tree (`~/.octos`, `~/.octos/profiles/<id>`);
    // and any folder CONTAINING the state home (`$HOME` on a standard
    // install) — it holds profile state (transcripts, credentials, memory)
    // that the process-global hidden set cannot mask without also hiding the
    // no-hint session workspaces that live under each profile data dir, so
    // admitting it is blocked on a per-workspace containment design.
    let server_holds = server_root().is_some_and(|root| {
        let root = canonical_dir(&root);
        if path.starts_with(&root) {
            return true;
        }
        let Some(state_home) = root.parent() else {
            return false;
        };
        path.starts_with(state_home) || state_home.starts_with(&path)
    });
    holds || server_holds || is_in_chat_folder(&data_dir, &path)
}

/// The chats folders of the profiles this process serves, shared by every
/// scope and `send_file` of a session that is not a chat, so a profile that
/// starts later still keeps its chats from sessions already running.
pub(crate) fn reserved_folders() -> octos_runtime_support::HiddenFolders {
    static RESERVED: std::sync::OnceLock<octos_runtime_support::HiddenFolders> =
        std::sync::OnceLock::new();
    RESERVED.get_or_init(Default::default).clone()
}

/// Reserve a profile's chats folder as the profile starts. A profile already
/// known when the server starts is legacy and keeps its old root; a profile
/// registered later reserves the stable server root instead, so the folder
/// that will hold its future chats existed before every sandbox did.
pub(crate) fn register_profile(data_dir: &Path) {
    let profile_dir = canonical_dir(data_dir);
    let result = if layout_read().legacy_profiles.contains_key(&profile_dir) {
        reserve_profile(data_dir)
    } else if let Some(root) = server_root() {
        reserved_folders()
            .add(root.clone())
            .map_err(std::io::Error::other)
            .and_then(|()| private_dir(&root, true))
    } else {
        // A non-server process has no server-level root; preserve the old
        // per-profile layout there. `octos serve` always configures one.
        reserve_profile(data_dir)
    };
    if let Err(error) = result {
        tracing::warn!(%error, "cannot reserve this profile's chats");
    }
}

/// A profile that existed when the server started keeps its pre-upgrade
/// chats root — but only when that root holds real pre-upgrade data. A
/// profile installed after the server-level root shipped has an empty or
/// absent legacy root; marking it legacy would split its chats across roots
/// after the first restart (T-0670). Runtime-created profiles are
/// deliberately not marked here.
pub fn register_existing_profile(data_dir: &Path) -> std::io::Result<()> {
    let profile_dir = canonical_dir(data_dir);
    if !has_pre_upgrade_chat_data(&profile_dir)? {
        return Ok(());
    }
    reserve_profile(&profile_dir)?;
    layout_write()
        .legacy_profiles
        .insert(profile_dir.clone(), chats_root(&profile_dir));
    Ok(())
}

/// Whether the profile's legacy chats root holds something a pre-upgrade
/// server must have written: any entry at all. An empty directory left
/// behind by an older startup, or no directory, proves nothing. A symlink or
/// a non-directory entry counts as evidence so the root stays reserved and
/// reads of it fail closed instead of silently rerouting new chats.
fn has_pre_upgrade_chat_data(profile_dir: &Path) -> std::io::Result<bool> {
    let root = chats_root(profile_dir);
    let metadata = match std::fs::symlink_metadata(&root) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if !metadata.is_dir() {
        return Ok(true);
    }
    Ok(std::fs::read_dir(&root)?.next().is_some())
}

/// [`register_profile`], by the folder the data directory resolves to: a
/// custom one may be spelled with `..` or through a symlinked parent. The
/// folder is made now, so a sandbox can hide it from a shell that started
/// before the profile's first chat.
fn reserve_profile(data_dir: &Path) -> std::io::Result<()> {
    let root = chats_root(&canonical_dir(data_dir));
    reserved_folders()
        .add(root.clone())
        .map_err(std::io::Error::other)?;
    private_dir(&root, true)
}

/// The chats folders a session that is not a chat keeps out of: its own
/// profile's under `data_dir` and those of every profile this process
/// serves, since one workspace (a project or home above them) may hold
/// several profiles' data directories. Each as named and canonical.
#[cfg(feature = "api")]
pub(crate) fn reserved_roots(data_dir: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for root in std::iter::once(chats_root(data_dir)).chain(reserved_folders().folders()) {
        roots.extend(std::fs::canonicalize(&root));
        roots.push(root);
    }
    roots.sort();
    roots.dedup();
    roots
}

/// Whether `path` is in a reserved chats folder ([`reserved_roots`]) of any
/// of `data_dirs`: a chat's folder or files, or a chat's record.
#[cfg(feature = "api")]
pub(crate) fn is_reserved<'a>(data_dirs: impl IntoIterator<Item = &'a Path>, path: &Path) -> bool {
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    data_dirs
        .into_iter()
        .flat_map(reserved_roots)
        .any(|root| path.starts_with(root))
}

/// The chats folders that `session_id`'s workspace file reads and listings
/// skip ([`reserved_roots`]); none for a chat, which reads only its own
/// folder.
#[cfg(feature = "api")]
pub(crate) fn hidden_from(data_dir: &Path, session_id: &SessionKey) -> Vec<PathBuf> {
    if !matches!(lookup(data_dir, session_id), Ok(None)) {
        return Vec::new();
    }
    reserved_roots(data_dir)
}

/// Whether `path` is inside one of the legacy chat folders under `data_dir`,
/// or inside the server-level root.
pub(crate) fn is_in_chat_folder(data_dir: &Path, path: &Path) -> bool {
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut roots = vec![chats_root(data_dir)];
    roots.extend(server_root());
    roots.into_iter().any(|root| {
        let Ok(root) = std::fs::canonicalize(root) else {
            return false;
        };
        path.strip_prefix(&root)
            .is_ok_and(|rest| rest.components().next().is_some())
    })
}

/// Delete the chat's folder, then its record.
#[cfg(feature = "api")]
pub(crate) fn remove(data_dir: &Path, session_id: &SessionKey) -> std::io::Result<()> {
    remove_folder(data_dir, session_id)?;
    remove_record(data_dir, session_id)
}

#[cfg(all(test, feature = "api"))]
thread_local! {
    /// Makes [`remove_folder`] fail on this thread, as a read-only mount would.
    pub(crate) static FAIL_FOLDER_REMOVAL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Delete the chat's folder and keep its record, so the session stays a chat
/// (an unusable one) until [`remove_record`]. Not a chat: nothing to do. A
/// folder already gone is fine, and a symlink in its place is removed, never
/// followed.
#[cfg(feature = "api")]
pub(crate) fn remove_folder(data_dir: &Path, session_id: &SessionKey) -> std::io::Result<()> {
    let Some((_record, root)) = read_record(data_dir, session_id)? else {
        return Ok(());
    };
    #[cfg(test)]
    if FAIL_FOLDER_REMOVAL.with(std::cell::Cell::get) {
        return Err(std::io::Error::other("injected folder removal failure"));
    }
    let folder = root.join(folder_name(data_dir, session_id));
    match std::fs::symlink_metadata(&folder) {
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(&folder),
        Ok(_) => std::fs::remove_file(&folder),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Delete the chat's record, if it has one: the last step of deleting a chat.
#[cfg(feature = "api")]
pub(crate) fn remove_record(data_dir: &Path, session_id: &SessionKey) -> std::io::Result<()> {
    // Never another session's: a topic of its own has none, and another
    // spelling of a chat's id leaves the chat's. A record too damaged to
    // name its session still goes. Duplicate records fail closed instead of
    // choosing one.
    if !may_be_chat(session_id) {
        return Ok(());
    }
    let candidates = record_candidates(data_dir, session_id);
    let mut present = None;
    for (root, path) in &candidates {
        if path.try_exists()? && present.replace((root, path)).is_some() {
            return Err(unusable("its record exists in multiple chat roots"));
        }
    }
    // A delivered-text edit scope sits beside each record and goes with it.
    let forget_edit_scopes = || -> std::io::Result<()> {
        #[cfg(unix)]
        for (_, path) in &candidates {
            match std::fs::remove_file(path.with_extension("edit-scope")) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                result => result?,
            }
        }
        Ok(())
    };
    let Some((root, path)) = present else {
        return forget_edit_scopes();
    };
    let _locked = connector_grants::lock_records(root)?;
    for (_, other) in &candidates {
        if other != path && other.try_exists()? {
            return Err(unusable("its record exists in multiple chat roots"));
        }
    }
    let bytes = match read_record_bytes(path, sample_mode(session_id).is_some()) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return forget_edit_scopes(),
        Err(error) => return Err(error),
    };
    let record = serde_json::from_slice::<ChatRecord>(&bytes).ok();
    if record
        .as_ref()
        .is_some_and(|record| record.session_id != session_id.0)
    {
        return Err(unusable("its record names another session"));
    }
    std::fs::remove_file(path)?;
    forget_edit_scopes()?;
    if let Some(record) = record {
        for grant in record.connector_grants.into_values() {
            connector_grants::cancel(grant.incarnation);
        }
    }
    Ok(())
}

/// Cut a registry down to the compiled-in [`CHAT_TOOLS`]: a plugin or MCP tool
/// that takes one of their names is dropped too.
pub(crate) fn confine_chat_tools(tools: &mut octos_agent::ToolRegistry) {
    #[cfg(unix)]
    tools.coordinate_chat_writes();
    let writable = tools.origin("write_file") == Some(octos_agent::ToolOrigin::Builtin);
    tools.retain_builtin(|name| {
        CHAT_TOOLS.contains(&name) && (name != "create_office_file" || writable)
    });
}

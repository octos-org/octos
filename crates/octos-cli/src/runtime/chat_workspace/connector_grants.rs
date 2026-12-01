//! Durable consent belongs to the private Chat record, which is removed with the Chat.
use super::{ChatRecord, folder_name, lookup, read_record, unusable};
use octos_core::SessionKey;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use uuid::Uuid;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ConnectorGrant {
    pub(crate) incarnation: Uuid,
    pub(crate) binding: Uuid,
    pub(crate) tools: BTreeSet<String>,
}

pub(crate) type Grants = BTreeMap<String, ConnectorGrant>;

/// The lock lives in the protected parent, outside every Chat workspace. Its
/// identity survives atomic record replacement. Creation and deletion use it too.
pub(super) fn lock_records(root: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join(".connector-records.lock"))?;
    fs2::FileExt::lock_exclusive(&file)?;
    Ok(file)
}

fn write_record(path: &Path, record: &ChatRecord) -> io::Result<()> {
    let root = path
        .parent()
        .ok_or_else(|| unusable("missing Chat record parent"))?;
    let mut tmp = tempfile::NamedTempFile::new_in(root)?;
    serde_json::to_writer(tmp.as_file_mut(), record)?;
    tmp.flush()?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|err| err.error)?;
    #[cfg(unix)]
    File::open(root)?.sync_all()?;
    Ok(())
}

fn check_profile(profile: &str, session: &SessionKey, record: &ChatRecord) -> io::Result<()> {
    if session.topic().is_some()
        || session.profile_id() != Some(profile)
        || record.profile_id != profile
    {
        return Err(unusable(
            "connector access requires the owning Chat and profile",
        ));
    }
    Ok(())
}

pub(crate) fn read(data_dir: &Path, profile: &str, session: &SessionKey) -> io::Result<Grants> {
    let (record, _) = read_record(data_dir, session)?.ok_or_else(|| unusable("missing Chat"))?;
    check_profile(profile, session, &record)?;
    if lookup(data_dir, session)?.is_none() {
        return Err(unusable("missing Chat workspace"));
    }
    Ok(record.connector_grants)
}

/// Pin the live Chat across the final check and local MCP queue admission.
pub(crate) fn locked(
    data_dir: &Path,
    profile: &str,
    session: &SessionKey,
) -> io::Result<(File, Grants)> {
    let (_, root) = read_record(data_dir, session)?.ok_or_else(|| unusable("missing Chat"))?;
    let guard = lock_records(&root)?;
    let (record, live) = read_record(data_dir, session)?.ok_or_else(|| unusable("Chat removed"))?;
    check_profile(profile, session, &record)?;
    if live != root || lookup(data_dir, session)?.is_none() {
        return Err(unusable("Chat workspace changed"));
    }
    Ok((guard, record.connector_grants))
}

pub(crate) fn update<T>(
    data_dir: &Path,
    profile: &str,
    session: &SessionKey,
    operation: impl FnOnce(&mut Grants) -> io::Result<T>,
) -> io::Result<T> {
    let (before, root) = read_record(data_dir, session)?.ok_or_else(|| unusable("missing Chat"))?;
    check_profile(profile, session, &before)?;
    let _locked = lock_records(&root)?;
    let (mut record, current_root) =
        read_record(data_dir, session)?.ok_or_else(|| unusable("Chat removed"))?;
    check_profile(profile, session, &record)?;
    if root != current_root
        || before.created_at != record.created_at
        || lookup(data_dir, session)?.is_none()
    {
        return Err(unusable("Chat changed during connector access update"));
    }
    let previous = record.connector_grants.clone();
    let result = operation(&mut record.connector_grants)?;
    if previous == record.connector_grants {
        return Ok(result);
    }
    write_record(
        &root.join(format!("{}.json", folder_name(data_dir, session))),
        &record,
    )?;
    Ok(result)
}

/// The binding identifies the configured transport. A changed binding or a new
/// enable starts a fresh incarnation; retrying the same enable preserves it.
pub(crate) fn set_access(
    data_dir: &Path,
    profile: &str,
    session: &SessionKey,
    id: &str,
    binding: Option<Uuid>,
) -> io::Result<Option<ConnectorGrant>> {
    update(data_dir, profile, session, |grants| {
        let Some(binding) = binding else {
            if let Some(old) = grants.remove(id) {
                cancel(old.incarnation);
            }
            return Ok(None);
        };
        if let Some(grant) = grants.get(id).filter(|grant| grant.binding == binding) {
            return Ok(Some(grant.clone()));
        }
        let grant = ConnectorGrant {
            incarnation: Uuid::new_v4(),
            binding,
            tools: BTreeSet::new(),
        };
        if let Some(old) = grants.insert(id.to_owned(), grant.clone()) {
            cancel(old.incarnation);
        }
        Ok(Some(grant))
    })
}

pub(crate) fn forget_tool(
    data_dir: &Path,
    profile: &str,
    session: &SessionKey,
    id: &str,
    tool: &str,
) -> io::Result<Option<ConnectorGrant>> {
    update(data_dir, profile, session, |grants| {
        let Some(grant) = grants.get_mut(id) else {
            return Ok(None);
        };
        grant.tools.remove(tool);
        Ok(Some(grant.clone()))
    })
}

pub(crate) fn remember_tool(
    data_dir: &Path,
    profile: &str,
    session: &SessionKey,
    id: &str,
    incarnation: Uuid,
    tool: &str,
) -> io::Result<()> {
    update(data_dir, profile, session, |grants| {
        let grant = grants
            .get_mut(id)
            .filter(|grant| grant.incarnation == incarnation)
            .ok_or_else(|| unusable("connector approval expired"))?;
        grant.tools.insert(tool.to_owned());
        Ok(())
    })
}

// Only the API runtime can have a live MCP request; both CLI builds still
// invalidate persisted consent when a profile changes.
#[cfg(feature = "api")]
pub(crate) use cancellation::{cancel, token};

#[cfg(not(feature = "api"))]
pub(crate) fn cancel(_: Uuid) {}

#[cfg(feature = "api")]
mod cancellation {
    use super::*;
    type Token = tokio_util::sync::CancellationToken;
    type TokenMap = std::sync::Mutex<BTreeMap<Uuid, std::sync::Weak<Token>>>;

    fn tokens() -> &'static TokenMap {
        static TOKENS: std::sync::OnceLock<TokenMap> = std::sync::OnceLock::new();
        TOKENS.get_or_init(Default::default)
    }

    pub(crate) fn token(id: Uuid, parent: Option<&Token>) -> std::sync::Arc<Token> {
        let mut tokens = tokens().lock().unwrap_or_else(|p| p.into_inner());
        if let Some(existing) = tokens.get(&id).and_then(std::sync::Weak::upgrade) {
            return existing;
        }
        tokens.retain(|_, weak| weak.strong_count() > 0);
        let token = std::sync::Arc::new(parent.map(Token::child_token).unwrap_or_default());
        tokens.insert(id, std::sync::Arc::downgrade(&token));
        token
    }

    pub(crate) fn cancel(id: Uuid) {
        if let Some(token) = tokens()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&id)
            .and_then(|weak| weak.upgrade())
        {
            token.cancel();
        }
    }
}

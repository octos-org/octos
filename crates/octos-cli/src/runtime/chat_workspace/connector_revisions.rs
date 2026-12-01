//! A private profile revision fences old transports and saved Chat grants across
//! disable, delete and endpoint changes. Profile updates and dispatch share the lock.
use crate::profiles::{ProfileStore, UserProfile};
use octos_agent::McpServerConfig;
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use uuid::Uuid;

pub(crate) struct ProfileLock {
    _lock: File,
    revisions: PathBuf,
}

pub(crate) fn eligible<'a>(
    servers: &'a [McpServerConfig],
    id: &str,
) -> Option<&'a McpServerConfig> {
    let mut matching = servers.iter().filter(|row| row.connector_id() == id);
    let row = matching.next()?;
    (row.enabled
        && !id.trim().is_empty()
        && row.id.as_deref() == Some(id)
        && matching.next().is_none())
    .then_some(row)
}

pub(crate) fn same_transport(a: &McpServerConfig, b: &McpServerConfig) -> bool {
    a.id == b.id
        && a.enabled == b.enabled
        && a.allowlist_entry_id == b.allowlist_entry_id
        && a.url == b.url
        && a.command == b.command
        && a.args == b.args
        && a.env == b.env
        && a.headers == b.headers
        && a.oauth == b.oauth
        && a.scopes == b.scopes
}

impl ProfileLock {
    pub(crate) fn acquire(store: &ProfileStore, profile: &str) -> io::Result<Self> {
        if Path::new(profile).file_name() != Some(std::ffi::OsStr::new(profile)) {
            return Err(io::Error::other("invalid connector profile"));
        }
        let path = store.profile_path(profile);
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path.with_extension("connector-lock"))?;
        fs2::FileExt::lock_exclusive(&lock)?;
        Ok(Self {
            _lock: lock,
            revisions: path.with_extension("connector-revisions"),
        })
    }

    fn read(&self) -> io::Result<BTreeMap<String, Uuid>> {
        match std::fs::read(&self.revisions) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(e) => Err(e),
        }
    }

    fn write(&self, revisions: &BTreeMap<String, Uuid>) -> io::Result<()> {
        let parent = self
            .revisions
            .parent()
            .ok_or_else(|| io::Error::other("missing profile registry"))?;
        let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
        serde_json::to_writer(tmp.as_file_mut(), revisions)?;
        tmp.flush()?;
        tmp.as_file().sync_all()?;
        tmp.persist(&self.revisions).map_err(|e| e.error)?;
        #[cfg(unix)]
        File::open(parent)?.sync_all()?;
        Ok(())
    }

    pub(crate) fn revision(&self, id: &str) -> io::Result<Option<Uuid>> {
        Ok(self.read()?.get(id).copied())
    }

    pub(crate) fn enable(&self, id: &str) -> io::Result<Uuid> {
        let mut revisions = self.read()?;
        if let Some(revision) = revisions.get(id) {
            return Ok(*revision);
        }
        let revision = Uuid::new_v4();
        revisions.insert(id.to_owned(), revision);
        self.write(&revisions)?;
        Ok(revision)
    }

    /// Called with the same lock still held by the subsequent profile save or
    /// deletion. A failed profile write may narrow authority, never restore it.
    pub(crate) fn before_change(
        &self,
        store: &ProfileStore,
        profile: &str,
        next: Option<&UserProfile>,
    ) -> eyre::Result<()> {
        let mut revisions = self.read()?;
        if revisions.is_empty() {
            return Ok(());
        }
        let previous = store.get(profile)?;
        let mut removed = Vec::new();
        revisions.retain(|id, revision| {
            let keep = previous.as_ref().zip(next).is_some_and(|(old, new)| {
                store.resolve_data_dir(old) == store.resolve_data_dir(new)
                    && eligible(&old.config.mcp_servers, id)
                        .zip(eligible(&new.config.mcp_servers, id))
                        .is_some_and(|(a, b)| same_transport(a, b))
            });
            if !keep {
                removed.push(*revision);
            }
            keep
        });
        if !removed.is_empty() {
            self.write(&revisions)?;
            for revision in removed {
                super::connector_grants::cancel(revision);
            }
        }
        Ok(())
    }
}

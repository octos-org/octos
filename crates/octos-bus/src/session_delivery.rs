//! Workspace provenance for files published by a server-side delivery channel.
//! A retained download and a client-supplied transcript attachment do not
//! establish where the agent worked.

use super::*;

#[path = "session_delivery_edit.rs"]
mod edit;
pub use edit::{DeliveryEditRequest, DeliveryEditResult, EditError, edit_format};
use std::ffi::OsStr;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Component;

use rustix::fs::{Mode, OFlags, open, openat};
use sha2::{Digest, Sha256};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct DeliveryIdentity {
    device: u64,
    inode: u64,
}

impl From<&std::fs::Metadata> for DeliveryIdentity {
    fn from(metadata: &std::fs::Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }
}

/// All lookups are descriptor-relative, including the initial walk of the absolute root.
pub struct DeliveryWorkspace {
    root: PathBuf,
    directory: std::fs::File,
}

impl DeliveryWorkspace {
    pub fn open(root: &Path) -> io::Result<Self> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mut parts = root.components();
        if parts.next() != Some(Component::RootDir) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected an absolute workspace",
            ));
        }
        let mut fd = open("/", flags, Mode::empty())?;
        for part in parts {
            let Component::Normal(name) = part else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid workspace component",
                ));
            };
            fd = openat(&fd, name, flags, Mode::empty())?;
        }
        Ok(Self {
            root: root.into(),
            directory: fd.into(),
        })
    }

    fn parent<'a>(&self, relative: &'a Path) -> io::Result<(std::fs::File, &'a OsStr)> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mut directory = self.directory.try_clone()?;
        let mut parts = relative.components();
        let Some(Component::Normal(name)) = parts.next_back() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid delivery name",
            ));
        };
        for part in parts {
            let Component::Normal(part) = part else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid delivery parent",
                ));
            };
            directory = openat(&directory, part, flags, Mode::empty())?.into();
        }
        Ok((directory, name))
    }

    pub fn open_file(&self, relative: &Path) -> io::Result<std::fs::File> {
        let (parent, name) = self.parent(relative)?;
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
        let file: std::fs::File = openat(&parent, name, flags, Mode::empty())?.into();
        let meta = file.metadata()?;
        if !meta.is_file() || meta.nlink() != 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a single-link regular file",
            ));
        }
        Ok(file)
    }

    /// The pinned root for descriptor-relative workspace operations.
    pub fn directory(&self) -> &std::fs::File {
        &self.directory
    }

    /// A model writer holds this descriptor for its complete write interval.
    /// Shared writers can coexist. A user edit requires exclusive access.
    pub fn try_writer_lease(&self) -> io::Result<()> {
        fs2::FileExt::try_lock_shared(&self.directory)
    }

    pub fn try_edit(self) -> io::Result<EditingWorkspace> {
        fs2::FileExt::try_lock_exclusive(&self.directory)?;
        Ok(EditingWorkspace(self))
    }

    fn origin(
        &self,
        reference: &str,
        stamp: octos_core::gateway::DeliveryFileStamp,
    ) -> io::Result<Option<WorkspaceDelivery>> {
        let Ok(relative) = Path::new(reference).strip_prefix(&self.root) else {
            return Ok(None);
        };
        let original = self.open_file(relative)?;
        let root = self.directory.metadata()?;
        let file = original.metadata()?;
        if octos_core::gateway::DeliveryFileStamp::from_metadata(&root, &file) != stamp {
            return Ok(None);
        }
        Ok(Some(WorkspaceDelivery {
            delivery_id: uuid::Uuid::now_v7(),
            workspace: self.root.clone(),
            workspace_identity: (&root).into(),
            relative: relative.into(),
            original_identity: (&file).into(),
        }))
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceDelivery {
    delivery_id: uuid::Uuid,
    workspace: PathBuf,
    workspace_identity: DeliveryIdentity,
    pub relative: PathBuf,
    original_identity: DeliveryIdentity,
}

/// The bytes and revision are read from the same open file. A revision also
/// identifies the tenant's session and the committed delivery that supplied it.
pub struct DeliverySnapshot {
    pub bytes: Vec<u8>,
    pub revision: String,
}

impl WorkspaceDelivery {
    pub fn snapshot(
        &self,
        workspace: &DeliveryWorkspace,
        session: &SessionKey,
        reference: &str,
    ) -> io::Result<DeliverySnapshot> {
        let bytes = self.snapshot_bytes(workspace, reference, MAX_EDIT_BYTES as u64)?;
        validate_text(&bytes)?;
        let revision = self.revision(session, reference, &bytes);
        Ok(DeliverySnapshot { bytes, revision })
    }

    /// Read a bounded copy from the file identity recorded at delivery.
    pub fn snapshot_bytes(
        &self,
        workspace: &DeliveryWorkspace,
        reference: &str,
        limit: u64,
    ) -> io::Result<Vec<u8>> {
        use std::io::Read;
        let conflict = || io::Error::other("delivered file or workspace changed");
        if self.workspace != workspace.root
            || self.workspace_identity != (&workspace.directory.metadata()?).into()
            || Path::new(reference).strip_prefix(&workspace.root) != Ok(self.relative.as_path())
        {
            return Err(conflict());
        }
        let file = workspace.open_file(&self.relative)?;
        let before = file.metadata()?;
        if self.original_identity != (&before).into() {
            return Err(conflict());
        }
        let oversized = || {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "delivered file exceeds the snapshot limit",
            )
        };
        if before.len() > limit {
            return Err(oversized());
        }
        let mut bytes = Vec::new();
        (&file)
            .take(limit.saturating_add(1))
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > limit {
            return Err(oversized());
        }
        let after = workspace.open_file(&self.relative)?.metadata()?;
        if self.original_identity != (&after).into()
            || before.len() != bytes.len() as u64
            || after.len() != before.len()
            || (before.ctime(), before.ctime_nsec()) != (after.ctime(), after.ctime_nsec())
        {
            return Err(conflict());
        }
        Ok(bytes)
    }

    fn revision(&self, session: &SessionKey, reference: &str, bytes: &[u8]) -> String {
        let mut hash = Sha256::new();
        hash.update(b"octos:workspace-delivery:v1");
        hash.update(self.delivery_id.as_bytes());
        for value in [
            session.0.as_bytes(),
            reference.as_bytes(),
            self.workspace.as_os_str().as_encoded_bytes(),
        ] {
            hash.update((value.len() as u64).to_be_bytes());
            hash.update(value);
        }
        for id in [&self.workspace_identity, &self.original_identity] {
            hash.update(id.device.to_be_bytes());
            hash.update(id.inode.to_be_bytes());
        }
        hash.update(bytes);
        format!("{:x}", hash.finalize())
    }
}

pub const MAX_EDIT_BYTES: usize = 256 * 1024;

pub(crate) fn validate_text(bytes: &[u8]) -> io::Result<()> {
    if bytes.len() > MAX_EDIT_BYTES || bytes.contains(&0) || std::str::from_utf8(bytes).is_err() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected UTF-8 text up to 256 KiB",
        ));
    }
    Ok(())
}

/// This object retains the exclusive workspace descriptor until history and the
/// receipt have been committed. Its constructor must only be used for a
/// workspace whose other writers participate in the same locking protocol.
pub struct EditingWorkspace(DeliveryWorkspace);

impl EditingWorkspace {
    pub fn workspace(&self) -> &DeliveryWorkspace {
        &self.0
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Receipt {
    session: SessionKey,
    generation: u64,
    reference: String,
    seq: usize,
    timestamp: DateTime<Utc>,
    origin: WorkspaceDelivery,
}

fn receipt_path(dir: &Path, reference: &str) -> PathBuf {
    dir.join(format!("{:x}.json", Sha256::digest(reference.as_bytes())))
}

// A rollback can reuse a sequence slot for a later turn.
fn row_receipt_path(rows: &Path, seq: usize, timestamp: DateTime<Utc>) -> PathBuf {
    rows.join(format!(
        "{seq}-{}-{}.json",
        timestamp.timestamp(),
        timestamp.timestamp_subsec_nanos()
    ))
}

impl Receipt {
    fn store(&self, dir: &Path) -> Result<()> {
        let rows = receipt_path(dir, &self.reference).with_extension("rows");
        crate::media::ensure_private_dir(&rows)?;
        write_synced_json(&row_receipt_path(&rows, self.seq, self.timestamp), self)?;
        lifecycle::sync_dir(dir)
    }
}

fn write_synced_json(path: &Path, value: &impl Serialize) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = rewrite_tmp_path(path);
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = (|| -> Result<()> {
        serde_json::to_writer(&mut file, value)?;
        file.flush()?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)?;
        lifecycle::sync_dir(path.parent().expect("session state directory"))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

pub(super) fn record(
    guard: &lifecycle::Guard,
    key: &SessionKey,
    data_dir: &Path,
    binding: DeliveryWorkspaceHandle,
    message: &Message,
    seq: usize,
) -> Result<()> {
    let (root, stamp) = binding;
    if data_dir.canonicalize()?.starts_with(&root) {
        // A checkout-local session store is writable by its own workspace tools.
        return Ok(());
    }
    let workspace = DeliveryWorkspace::open(&root)?;
    let dir = guard.delivery_dir();
    for reference in &message.media {
        let Some(origin) = workspace.origin(reference, stamp)? else {
            continue;
        };
        crate::media::ensure_private_dir(&dir)?;
        let receipt = Receipt {
            session: key.clone(),
            generation: guard.delivery_generation(),
            reference: reference.clone(),
            seq,
            timestamp: message.timestamp,
            origin,
        };
        receipt.store(&dir)?;
        lifecycle::sync_dir(dir.parent().expect("session lifecycle directory"))?;
    }
    Ok(())
}

impl SessionManager {
    /// Resolve a delivery in the current, rollback-aware transcript. The caller
    /// supplies the authorized workspace, never a row or a source path.
    pub async fn committed_delivery(
        &self,
        key: &SessionKey,
        workspace: &DeliveryWorkspace,
        reference: &str,
    ) -> Result<Option<WorkspaceDelivery>> {
        Ok(self
            .committed_delivery_row(key, workspace, reference)
            .await?
            .map(|(_, origin)| origin))
    }

    pub async fn committed_delivery_row(
        &self,
        key: &SessionKey,
        workspace: &DeliveryWorkspace,
        reference: &str,
    ) -> Result<Option<(chrono::DateTime<chrono::Utc>, WorkspaceDelivery)>> {
        Ok(self
            .locked_delivery(key, workspace, reference)
            .await?
            .map(|(_, receipt)| (receipt.timestamp, receipt.origin)))
    }

    // Keep the lifecycle guard through selection and the save's journal write.
    async fn locked_delivery(
        &self,
        key: &SessionKey,
        workspace: &DeliveryWorkspace,
        reference: &str,
    ) -> Result<Option<(lifecycle::Guard, Receipt)>> {
        let data_dir = self.data_dir();
        if tokio::fs::canonicalize(&data_dir)
            .await?
            .starts_with(&workspace.root)
        {
            return Ok(None);
        }
        let guard = lifecycle::Guard::acquire_async(&data_dir, key).await?;
        let generation = guard.delivery_generation();
        if !guard.is_live_delivery(generation) {
            return Ok(None);
        }
        let legacy_path = receipt_path(&guard.delivery_dir(), reference);
        let rows = legacy_path.with_extension("rows");
        let legacy: Option<Receipt> = match tokio::fs::read(&legacy_path).await {
            Ok(bytes) => Some(serde_json::from_slice(&bytes)?),
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(err.into()),
        };
        if legacy.is_none() && !tokio::fs::try_exists(&rows).await? {
            return Ok(None);
        }
        let Some(mut session) = self.load(key).await else {
            return Ok(None);
        };
        let mut before = usize::MAX;
        loop {
            for (index, row) in session.messages.iter().enumerate().rev() {
                let seq = session.base_seq + index;
                if seq >= before
                    || row.role != MessageRole::Assistant
                    || row.source.is_some()
                    || !row.media.iter().any(|item| item == reference)
                {
                    continue;
                }
                let receipt: Receipt =
                    match tokio::fs::read(row_receipt_path(&rows, seq, row.timestamp)).await {
                        Ok(bytes) => serde_json::from_slice(&bytes)?,
                        Err(err) if err.kind() == io::ErrorKind::NotFound => {
                            let Some(receipt) = legacy.as_ref().filter(|r| r.seq == seq) else {
                                continue;
                            };
                            receipt.clone()
                        }
                        Err(err) => return Err(err.into()),
                    };
                if receipt.seq == seq
                    && receipt.generation == generation
                    && &receipt.session == key
                    && receipt.reference == reference
                    && receipt.origin.workspace == workspace.root
                    && receipt.timestamp == row.timestamp
                {
                    return Ok(Some((guard, receipt)));
                }
            }
            if session.base_seq == 0 || session.base_seq >= before {
                return Ok(None);
            }
            before = session.base_seq;
            let Some(full) = self.load_full(key).await else {
                return Ok(None);
            };
            session = full;
        }
    }
}

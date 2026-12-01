//! Workspace provenance for files published by a server-side delivery channel.
//! A retained download and a client-supplied transcript attachment do not
//! establish where the agent worked.

use super::*;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Component;

use rustix::fs::{Mode, OFlags, open, openat};
use sha2::{Digest, Sha256};

#[derive(Debug, Eq, PartialEq, Serialize, Deserialize)]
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

    fn open_file(&self, relative: &Path) -> io::Result<std::fs::File> {
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mut directory = self.directory.try_clone()?;
        let mut parts = relative.components().peekable();
        while let Some(part) = parts.next() {
            let Component::Normal(name) = part else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid workspace-relative path",
                ));
            };
            if parts.peek().is_some() {
                directory =
                    openat(&directory, name, flags | OFlags::DIRECTORY, Mode::empty())?.into();
            } else {
                let file: std::fs::File =
                    openat(&directory, name, flags | OFlags::NONBLOCK, Mode::empty())?.into();
                let meta = file.metadata()?;
                if !meta.is_file() || meta.nlink() != 1 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "expected a single-link regular file",
                    ));
                }
                return Ok(file);
            }
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "missing file name",
        ))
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

#[derive(Debug, Eq, PartialEq, Serialize, Deserialize)]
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
        limit: usize,
    ) -> io::Result<DeliverySnapshot> {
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
        let limit = u64::try_from(limit).map_err(io::Error::other)?;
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
        hash.update(&bytes);
        Ok(DeliverySnapshot {
            bytes,
            revision: format!("{:x}", hash.finalize()),
        })
    }
}

#[derive(Serialize, Deserialize)]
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

pub(super) fn record(
    guard: &lifecycle::Guard,
    key: &SessionKey,
    data_dir: &Path,
    binding: DeliveryWorkspaceHandle,
    message: &Message,
    seq: usize,
) -> Result<()> {
    use std::io::Write;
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
        let path = receipt_path(&dir, reference);
        let tmp = rewrite_tmp_path(&path);
        let result = (|| -> Result<()> {
            let mut file = std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&tmp)?;
            let receipt = Receipt {
                session: key.clone(),
                generation: guard.delivery_generation(),
                reference: reference.clone(),
                seq,
                timestamp: message.timestamp,
                origin,
            };
            serde_json::to_writer(&mut file, &receipt)?;
            file.flush()?;
            file.sync_all()?;
            std::fs::rename(&tmp, &path)?;
            lifecycle::sync_dir(&dir)?;
            lifecycle::sync_dir(dir.parent().expect("session lifecycle directory"))
        })();
        if result.is_err()
            && let Err(error) = std::fs::remove_file(&tmp)
            && error.kind() != io::ErrorKind::NotFound
        {
            warn!(%error, "could not remove unfinished delivery receipt");
        }
        result?;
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
        let data_dir = self.data_dir();
        let root = workspace.root.clone();
        let reference = reference.to_owned();
        let lookup_key = key.clone();
        let Some((_guard, receipt)) = tokio::task::spawn_blocking(move || -> Result<_> {
            if data_dir.canonicalize()?.starts_with(&root) {
                return Ok(None);
            }
            let guard = lifecycle::Guard::acquire(&data_dir, &lookup_key)?;
            let bytes = match std::fs::read(receipt_path(&guard.delivery_dir(), &reference)) {
                Ok(bytes) => bytes,
                Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(err) => return Err(err.into()),
            };
            let receipt: Receipt = serde_json::from_slice(&bytes)?;
            Ok((guard.is_live_delivery(receipt.generation)
                && receipt.session == lookup_key
                && receipt.reference == reference
                && receipt.origin.workspace == root)
                .then_some((guard, receipt)))
        })
        .await??
        else {
            return Ok(None);
        };
        let Some(mut session) = self.load(key).await else {
            return Ok(None);
        };
        if receipt.seq < session.base_seq {
            let Some(full) = self.load_full(key).await else {
                return Ok(None);
            };
            session = full;
        }
        let row = receipt
            .seq
            .checked_sub(session.base_seq)
            .and_then(|index| session.messages.get(index));
        Ok(row
            .is_some_and(|row| {
                row.role == MessageRole::Assistant
                    && row.source.is_none()
                    && row.timestamp == receipt.timestamp
                    && row.media.contains(&receipt.reference)
            })
            .then_some(receipt.origin))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_the_committed_delivery_in_its_own_session_has_an_origin() {
        let state = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let workspace = DeliveryWorkspace::open(&root).unwrap();
        let path = root.join("notes.md");
        std::fs::write(&path, b"meeting notes").unwrap();
        let reference = path.to_str().unwrap();
        let key = SessionKey("p:api:notes".into());
        let mut row = Message::assistant_with_thread("notes", octos_core::ThreadId::new("turn"));
        row.media.push(reference.into());
        let mut manager = SessionManager::open(state.path()).unwrap();
        let stamp = octos_core::gateway::DeliveryFileStamp::from_metadata(
            &root.metadata().unwrap(),
            &path.metadata().unwrap(),
        );
        manager
            .add_workspace_delivery(&key, row.clone(), root.clone(), stamp)
            .await
            .unwrap();
        drop(manager);
        let mut reopened = SessionManager::open(state.path()).unwrap();
        let origin = reopened
            .committed_delivery(&key, &workspace, reference)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(origin.relative, Path::new("notes.md"));
        let snapshot = || origin.snapshot(&workspace, &key, reference, 256);
        let first = snapshot().unwrap();
        assert_eq!(first.bytes, b"meeting notes");
        std::fs::write(&path, b"changed notes").unwrap();
        assert_ne!(first.revision, snapshot().unwrap().revision);
        std::fs::rename(&path, root.join("previous")).unwrap();
        std::fs::write(&path, b"changed notes").unwrap();
        assert!(snapshot().is_err());
        let other = SessionKey("p:api:other".into());
        reopened.add_message_with_seq(&other, row).await.unwrap();
        assert!(
            reopened
                .committed_delivery(&other, &workspace, reference)
                .await
                .unwrap()
                .is_none()
        );
        reopened.clear_existing(&key).await.unwrap();
        assert!(
            reopened
                .committed_delivery(&key, &workspace, reference)
                .await
                .unwrap()
                .is_none()
        );
    }
}

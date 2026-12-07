//! An edit is first journaled in server-owned session state. A staged file's
//! identity distinguishes a completed rename from an unpublished replacement
//! even if the process stops before the user row or its receipt is written.
use super::*;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use uuid::Uuid;

pub struct DeliveryEditRequest {
    pub reference: String,
    pub expected_revision: String,
    pub operation_id: Uuid,
    pub bytes: Vec<u8>,
    pub allow_html: bool,
}

/// Formats permitted by the negotiated delivered-text contract.
pub fn edit_format(path: &Path, allow_html: bool) -> Option<&'static str> {
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "md" | "markdown" => Some("markdown"),
        "csv" => Some("csv"),
        "htm" | "html" if allow_html => Some("html"),
        _ => None,
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct DeliveryEditResult {
    pub operation_id: Uuid,
    pub reference: String,
    pub revision: String,
    pub message_seq: usize,
}

#[derive(Debug)]
pub enum EditError {
    Ineligible,
    Denied,
    InvalidContent,
    Conflict,
    Busy,
    Mismatch,
    Pending,
    Storage(eyre::Report),
}

impl From<eyre::Report> for EditError {
    fn from(error: eyre::Report) -> Self {
        Self::Storage(error)
    }
}
impl From<io::Error> for EditError {
    fn from(error: io::Error) -> Self {
        Self::Storage(error.into())
    }
}

#[derive(Serialize, Deserialize)]
struct Completed {
    fingerprint: String,
    result: DeliveryEditResult,
}

#[derive(Serialize, Deserialize)]
struct Pending {
    fingerprint: String,
    id: Uuid,
    nonce: Uuid,
    stage_id: Uuid,
    timestamp: DateTime<Utc>,
    delivery: Receipt,
    expected_revision: String,
    replacement: String,
    staged: Option<WorkspaceDelivery>,
    published: bool,
}

fn read_optional<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>, EditError> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| EditError::Storage(e.into())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn request_fingerprint(request: &DeliveryEditRequest) -> String {
    let mut hash = Sha256::new();
    for bytes in [
        request.reference.as_bytes(),
        request.expected_revision.as_bytes(),
        &request.bytes,
    ] {
        hash.update((bytes.len() as u64).to_be_bytes());
        hash.update(bytes);
    }
    format!("{:x}", hash.finalize())
}

fn completed_path(dir: &Path, id: Uuid) -> PathBuf {
    dir.join(format!("edit-{id}.json"))
}

impl EditingWorkspace {
    fn publish(
        &self,
        pending: &mut Pending,
        dir: &Path,
        bytes: &[u8],
        writable: bool,
    ) -> Result<(), EditError> {
        let receipt = &pending.delivery;
        if pending.published {
            return Ok(());
        }
        let original = &receipt.origin;
        let snapshot = |origin: &WorkspaceDelivery| {
            origin.snapshot(&self.0, &receipt.session, &receipt.reference)
        };
        let (parent, name) = self
            .0
            .parent(&original.relative)
            .map_err(|_| EditError::Conflict)?;
        let mut stage_name = format!(".octos-edit-{}.tmp", pending.stage_id);
        let mut stage_relative = original.relative.with_file_name(&stage_name);
        let pending_path = dir.join("edit-pending.json");

        // Detect publication before checking today's permission. A revoked
        // permission forbids a new write but cannot undo one already committed.
        let already_published = pending.staged.as_ref().is_some_and(|new_origin| {
            snapshot(new_origin).is_ok_and(|current| current.bytes == bytes)
        });
        if !already_published {
            let current = snapshot(original);
            let stale =
                current.as_ref().map(|s| &s.revision).ok() != Some(&pending.expected_revision);
            if !writable || stale {
                // A missing staged inode can also mean a prior rename whose
                // destination has since changed. Keep the journal unresolved.
                if let Some(staged) = &pending.staged {
                    let owned = self
                        .0
                        .open_file(&stage_relative)
                        .and_then(|file| file.metadata())
                        .is_ok_and(|meta| {
                            staged.original_identity == DeliveryIdentity::from(&meta)
                        });
                    if !owned {
                        return Err(EditError::Pending);
                    }
                    rustix::fs::unlinkat(
                        &parent,
                        stage_name.as_str(),
                        rustix::fs::AtFlags::empty(),
                    )
                    .map_err(io::Error::from)?;
                    parent.sync_all()?;
                }
                std::fs::remove_file(&pending_path)?;
                lifecycle::sync_dir(dir)?;
                return Err(if writable {
                    EditError::Conflict
                } else {
                    EditError::Denied
                });
            }
            let mode = self
                .0
                .open_file(&original.relative)?
                .metadata()?
                .permissions()
                .mode();
            // A crash before recording the stage inode cannot have published it.
            // Leave an unverified name alone and reserve a fresh one in this chat.
            if pending.staged.is_none() && self.0.open_file(&stage_relative).is_ok() {
                pending.stage_id = Uuid::now_v7();
                stage_name = format!(".octos-edit-{}.tmp", pending.stage_id);
                stage_relative = original.relative.with_file_name(&stage_name);
                write_synced_json(&pending_path, pending)?;
            }
            let stage = match self.0.open_file(&stage_relative) {
                Ok(file) => {
                    let identity = DeliveryIdentity::from(&file.metadata()?);
                    let Some(staged) = pending.staged.as_ref() else {
                        return Err(EditError::Pending);
                    };
                    if identity != staged.original_identity {
                        return Err(EditError::Pending);
                    }
                    file
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    if pending.staged.is_some() {
                        return Err(EditError::Pending);
                    }
                    let flags = OFlags::RDWR
                        | OFlags::CREATE
                        | OFlags::EXCL
                        | OFlags::NOFOLLOW
                        | OFlags::CLOEXEC;
                    let fd = openat(&parent, stage_name.as_str(), flags, Mode::RUSR | Mode::WUSR)
                        .map_err(io::Error::from)?;
                    let mut file = std::fs::File::from(fd);
                    file.write_all(bytes)?;
                    file.set_permissions(std::fs::Permissions::from_mode(mode & 0o7777))?;
                    file.sync_all()?;
                    parent.sync_all()?;
                    let mut staged = original.clone();
                    staged.original_identity = (&file.metadata()?).into();
                    pending.staged = Some(staged);
                    write_synced_json(&pending_path, pending)?;
                    file
                }
                Err(e) => return Err(e.into()),
            };
            let mut temp = pending.staged.clone().ok_or(EditError::Pending)?;
            temp.relative = stage_relative;
            let tmp_ref = self.0.root.join(&temp.relative);
            if !temp
                .snapshot(
                    &self.0,
                    &receipt.session,
                    tmp_ref.to_str().ok_or(EditError::InvalidContent)?,
                )
                .is_ok_and(|current| current.bytes == bytes)
            {
                return Err(EditError::Pending);
            }
            drop(stage);
            rustix::fs::renameat(&parent, stage_name.as_str(), &parent, name)
                .map_err(io::Error::from)?;
        }
        parent.sync_all()?;
        let staged = pending.staged.as_ref().ok_or(EditError::Pending)?;
        let mut updated = receipt.clone();
        updated.origin = staged.clone();
        updated.store(dir)?;
        pending.published = true;
        write_synced_json(&pending_path, pending)?;
        Ok(())
    }
}

impl SessionManager {
    /// Called with a shared writer lease, so a save cannot appear between this
    /// read and a turn's subsequent context load. No new storage is created.
    pub fn pending_delivery_edit(data_dir: &Path, key: &SessionKey) -> io::Result<bool> {
        lifecycle::Guard::directory(data_dir, key)
            .join("delivered-sources/edit-pending.json")
            .try_exists()
    }

    /// A completed operation remains readable after permissions or writer
    /// availability change. Looking up its receipt never accesses the workspace.
    pub async fn completed_delivery_edit(
        &self,
        key: &SessionKey,
        request: &DeliveryEditRequest,
    ) -> Result<Option<DeliveryEditResult>, EditError> {
        let guard = lifecycle::Guard::acquire_async(&self.data_dir(), key).await?;
        if !guard.is_live_delivery(guard.delivery_generation()) {
            return Err(EditError::Ineligible);
        }
        let Some(done) = read_optional::<Completed>(&completed_path(
            &guard.delivery_dir(),
            request.operation_id,
        ))?
        else {
            return Ok(None);
        };
        if done.fingerprint != request_fingerprint(request) {
            return Err(EditError::Mismatch);
        }
        Ok(Some(done.result))
    }

    /// The caller must keep the authoritative permission/binding guard and the
    /// exclusive workspace lease for the entire future, including cancellation.
    pub async fn save_delivered_text(
        &mut self,
        workspace: &EditingWorkspace,
        key: &SessionKey,
        request: Option<&DeliveryEditRequest>,
        writable: bool,
        adopt: impl FnOnce(&Path, &SessionKey, &Message, usize) -> Result<()>,
    ) -> Result<Option<DeliveryEditResult>, EditError> {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        if let Some(req) = request {
            validate_text(&req.bytes).map_err(|_| EditError::InvalidContent)?;
        }
        let data_dir = self.data_dir();
        if data_dir.canonicalize()?.starts_with(&workspace.0.root) {
            return Err(EditError::Ineligible);
        }
        let fingerprint = request.map(request_fingerprint);
        let guard = lifecycle::Guard::acquire_async(&data_dir, key).await?;
        let generation = guard.delivery_generation();
        if !guard.is_live_delivery(generation) {
            return Err(EditError::Ineligible);
        }
        let dir = guard.delivery_dir();
        if let Some(req) = request
            && let Some(done) = read_optional::<Completed>(&completed_path(&dir, req.operation_id))?
        {
            if Some(&done.fingerprint) != fingerprint.as_ref() {
                return Err(EditError::Mismatch);
            }
            return Ok(Some(done.result));
        }
        let pending_path = dir.join("edit-pending.json");
        let pending = read_optional::<Pending>(&pending_path)?;
        drop(guard);
        if pending.is_none() && request.is_none() {
            return Ok(None);
        }
        if let (Some(old), Some(req)) = (&pending, request) {
            if old.id != req.operation_id {
                return Err(EditError::Pending);
            }
            if Some(&old.fingerprint) != fingerprint.as_ref() {
                return Err(EditError::Mismatch);
            }
        }
        let reference = pending
            .as_ref()
            .map(|p| p.delivery.reference.as_str())
            .or_else(|| request.map(|r| r.reference.as_str()))
            .ok_or(EditError::Ineligible)?;
        let (guard, live) = self
            .locked_delivery(key, &workspace.0, reference)
            .await?
            .ok_or(EditError::Ineligible)?;
        if live.generation != generation {
            return Err(EditError::Ineligible);
        }
        let origin = &live.origin;
        let mut pending = match pending {
            Some(p) if p.delivery.origin.delivery_id == origin.delivery_id => p,
            Some(_) => return Err(EditError::Pending),
            None => {
                if !writable {
                    return Err(EditError::Denied);
                }
                let req = request.ok_or(EditError::Ineligible)?;
                if edit_format(&origin.relative, req.allow_html).is_none() {
                    return Err(EditError::Ineligible);
                }
                let current = origin
                    .snapshot(&workspace.0, key, reference)
                    .map_err(|_| EditError::Conflict)?;
                if current.revision != req.expected_revision {
                    return Err(EditError::Conflict);
                }
                let p = Pending {
                    fingerprint: fingerprint.ok_or(EditError::Mismatch)?,
                    id: req.operation_id,
                    nonce: Uuid::now_v7(),
                    stage_id: Uuid::now_v7(),
                    timestamp: Utc::now(),
                    delivery: live,
                    expected_revision: req.expected_revision.clone(),
                    replacement: STANDARD.encode(&req.bytes),
                    staged: None,
                    published: false,
                };
                write_synced_json(&pending_path, &p)?;
                p
            }
        };
        let bytes = STANDARD
            .decode(&pending.replacement)
            .map_err(|e| EditError::Storage(e.into()))?;
        workspace.publish(&mut pending, &dir, &bytes, writable)?;
        drop(guard);
        let relative = pending
            .delivery
            .origin
            .relative
            .to_str()
            .ok_or(EditError::Ineligible)?;
        let cmid = octos_core::ClientMessageId::new(format!("delivered-edit-{}", pending.nonce));
        let mut row = Message::user_rooting_thread(
            format!(
                "User edited workspace file {}.",
                serde_json::to_string(relative).map_err(|e| EditError::Storage(e.into()))?
            ),
            cmid,
        );
        row.timestamp = pending.timestamp;
        row.source = Some("delivered_text_edit".into());
        let (seq, _, _) = self.add_message_once_with_receipt(key, row.clone()).await?;
        let guard = lifecycle::Guard::acquire_async(&data_dir, key).await?;
        if !guard.is_live_delivery(generation) {
            return Err(EditError::Ineligible);
        }
        let transcript = self.session_write_path(key);
        std::fs::File::open(&transcript)?.sync_all()?;
        lifecycle::sync_dir(transcript.parent().ok_or(EditError::Pending)?)?;
        adopt(&data_dir, key, &row, seq)?;
        let result = DeliveryEditResult {
            operation_id: pending.id,
            reference: pending.delivery.reference.clone(),
            revision: pending.staged.as_ref().ok_or(EditError::Pending)?.revision(
                key,
                &pending.delivery.reference,
                &bytes,
            ),
            message_seq: seq,
        };
        write_synced_json(
            &completed_path(&dir, pending.id),
            &Completed {
                fingerprint: pending.fingerprint,
                result: result.clone(),
            },
        )?;
        std::fs::remove_file(&pending_path)?;
        lifecycle::sync_dir(&dir)?;
        Ok(Some(result))
    }
}

use std::path::{Path, PathBuf};

use octos_bus::SessionManager;
use octos_bus::session_artifacts::{
    ArtifactRetentionPolicy, DeliveredDownloadOpen, open_delivered_download,
};

use octos_core::SessionKey;

/// Store a browser-downloadable copy of each file the agent delivers, under
/// `download_root` (the profile data dir `/api/files` resolves). The
/// transcript keeps the original paths — what a local client shows — and
/// `/api/files` serves the copy for a `(session, path)` request; without it a
/// delivery from an approved external project folder was `403` forever.
/// Runs the copies off the runtime.
pub(super) async fn store_delivered_media_copies(
    download_root: &Path,
    session_id: &SessionKey,
    media: &[String],
    retention: octos_bus::session_artifacts::ArtifactRetentionPolicy,
) {
    if media.is_empty() {
        return;
    }
    let root = download_root.to_path_buf();
    let key = session_id.clone();
    let media = media.to_vec();
    if let Err(error) = tokio::task::spawn_blocking(move || {
        octos_bus::session_artifacts::store_delivered_copies_with_policy(
            &root, &key, &media, retention,
        );
    })
    .await
    {
        tracing::warn!(%error, "api/serve: delivered-media copy task failed");
    }
}

/// The retained copy for an authorized session and exact transcript reference.
pub(super) struct DeliveredDownloadRequest {
    pub(super) profile_root: PathBuf,
    pub(super) transcript_root: PathBuf,
    pub(super) session: SessionKey,
    pub(super) reference: String,
    pub(super) retention: ArtifactRetentionPolicy,
}

impl DeliveredDownloadRequest {
    pub(super) fn open(&self) -> std::io::Result<DeliveredDownloadOpen> {
        let open = |session| {
            open_delivered_download(&self.profile_root, session, &self.reference, self.retention)
        };
        let own = open(&self.session)?;
        if !matches!(own, DeliveredDownloadOpen::Missing) {
            return Ok(own);
        }

        // Only fork-time grants can authorize this lookup. The reference
        // remains opaque and is never reopened as an ancestor's host path.
        let grants = SessionManager::session_media_references(&self.transcript_root, &self.session);
        let mut sources = grants
            .into_iter()
            .filter(|grant| grant.path == self.reference)
            .map(|grant| SessionKey(grant.source_session));
        let Some(source) = sources.next() else {
            return Ok(own);
        };
        if source == self.session || sources.any(|other| other != source) {
            return Ok(own);
        }

        open(&source)
    }
}

use std::path::{Path, PathBuf};

use octos_bus::SessionManager;
use octos_bus::session_artifacts::{
    ArtifactRetentionPolicy, DeliveredDownloadOpen, open_delivered_download,
};

use octos_core::{Message, SessionKey};

/// Store a browser-downloadable copy of each file the agent delivers, under
/// `download_root` (the profile data dir `/api/files` resolves). The
/// transcript keeps the original paths — what a local client shows — and
/// `/api/files` serves the copy for a `(session, path)` request; without it a
/// delivery from an approved external project folder was `403` forever.
/// Runs the copies off the runtime.
pub(super) async fn store_delivered_media_copies(
    download_root: &Path,
    session_id: &SessionKey,
    message: &mut Message,
    retention: octos_bus::session_artifacts::ArtifactRetentionPolicy,
) {
    if message.media.is_empty() {
        return;
    }
    let root = download_root.to_path_buf();
    let key = session_id.clone();
    let media = message.media.clone();
    // The persisted assistant row and the copy share an ID even when two
    // deliveries have the same timestamp or a sequence slot is reused.
    let message_id = uuid::Uuid::new_v4();
    message.client_message_id = Some(message_id.to_string());
    if let Err(error) = tokio::task::spawn_blocking(move || {
        octos_bus::session_artifacts::store_delivered_copies_for_message(
            &root,
            &key,
            &media,
            retention,
            Some(message_id),
        );
    })
    .await
    {
        tracing::warn!(%error, "api/serve: delivered-media copy task failed");
    }
}

pub(super) fn retention_policy(state: &super::AppState, profile: &str) -> ArtifactRetentionPolicy {
    state
        .profiles
        .get(profile)
        .map(|runtime| runtime.artifact_retention)
        .or_else(|| {
            state.profile_store.as_ref().and_then(|store| {
                store
                    .get(profile)
                    .ok()
                    .flatten()
                    .and_then(|profile| profile.config.artifact_retention)
            })
        })
        .unwrap_or_default()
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

/// The download API receives the legacy session key. Match the scoped
/// reference to the workspace currently admitted for that key.
pub(super) fn admits_background_download(
    state: &super::AppState,
    profile: &str,
    data_dir: &Path,
    session_id: &str,
    reference: &str,
) -> bool {
    let Some((session_ref, _)) = reference
        .strip_prefix("bg-output/")
        .and_then(|suffix| suffix.split_once('/'))
    else {
        return false;
    };
    let key = SessionKey(session_id.to_owned());
    let cwd = super::ui_protocol_transport::session_workspace_root_for_profile(
        state.server_runtime(),
        Some(profile),
        &key,
    );
    let Ok(Some(current)) = crate::api::workspace_registry::admitted_session_ref(
        data_dir,
        profile,
        &key,
        cwd.as_deref(),
    ) else {
        return false;
    };
    current == session_ref
        && crate::api::workspace_registry::notification_session(
            state,
            data_dir,
            profile,
            session_ref,
        )
        .is_some()
}

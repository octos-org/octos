//! Local peer presentation: open OUP child sessions, never assemble agents.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use eyre::Result;
use octos_core::SessionKey;
use octos_ui_protocol::ui_protocol::*;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::oup_session::{OupFrontend, OupSession};

pub(crate) struct OupPeerHost {
    state: Arc<crate::api::AppState>,
    peers: Mutex<HashMap<SessionKey, (CancellationToken, JoinHandle<()>)>>,
}

impl OupPeerHost {
    pub(crate) fn new(state: Arc<crate::api::AppState>) -> Self {
        Self {
            state,
            peers: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn event(&self, event: &UiNotification) {
        match event {
            UiNotification::PeerStaged(event) => {
                // Server-autonomous peers are already opened and started
                // server-side; avoid opening a duplicate client transport.
                if event.server_autonomous != Some(true) {
                    self.open_peer(event.clone());
                }
            }
            UiNotification::PeerClosed(event) => {
                let key = SessionKey(format!("{}#{}", event.session_id.base_key(), event.topic));
                if let Some((stop, _)) = self.peers.lock().unwrap().get(&key) {
                    stop.cancel();
                }
            }
            _ => {}
        }
    }

    fn open_peer(
        &self,
        event: PeerStagedEvent,
    ) -> Option<tokio::sync::oneshot::Receiver<Result<(), String>>> {
        let key = SessionKey(format!("{}#{}", event.session_id.base_key(), event.topic));
        let mut peers = self.peers.lock().unwrap();
        // A finished transport may reopen, but a live writer is never replaced.
        if peers.get(&key).is_some_and(|(_, task)| !task.is_finished()) {
            return None;
        }
        let state = self.state.clone();
        let stop = CancellationToken::new();
        let stopped = stop.clone();
        let (ready, receiver) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            if let Err(error) = serve_peer(state, event, stopped, ready).await {
                eprintln!("Peer session failed: {error}");
            }
        });
        peers.insert(key, (stop, task));
        Some(receiver)
    }

    /// Restore transports for this terminal's own staged peers before accepting
    /// another master turn. Keep the peer identity, transcript and budget; do
    /// not synthesize a new task, adopt another host, or replay an old brief.
    pub(crate) async fn restore(&self, master: &SessionKey, workspace: &Path) -> Result<usize> {
        use crate::peers::{self, peer_io};
        let profile_id = master
            .profile_id()
            .ok_or_else(|| eyre::eyre!("peer restore requires a profile-scoped session"))?;
        let runtime = self
            .state
            .profiles
            .get(profile_id)
            .ok_or_else(|| eyre::eyre!("peer restore profile is unavailable"))?;
        let root = runtime.data_dir.join("peers");
        let workspace = workspace.canonicalize()?;
        let entries = match std::fs::read_dir(&root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(error.into()),
        };
        let mut restored = 0;
        for entry in entries {
            let slug = entry?.file_name().to_string_lossy().into_owned();
            let Some(dir) = peers::staged_peer_dir(&root, &slug) else {
                continue;
            };
            if peers::peer_send_input_authorized(&root, &slug, &master.0).is_err()
                || peers::peer_is_closed(&root, &slug)
                || peers::app_binding::peer_is_host_owned(&root, &slug)
                || peers::peer_trusted_session(profile_id, &slug).is_some()
            {
                continue;
            }
            let Some(recorded) =
                peer_io::read_peer_file(&dir, "workspace-root", peer_io::PEER_FILE_READ_CAP_SMALL)
            else {
                eprintln!("Peer '{slug}' has no workspace binding; automatic restore skipped");
                continue;
            };
            if Path::new(&recorded).canonicalize().ok().as_ref() != Some(&workspace) {
                continue;
            }
            let Some(brief) =
                peer_io::read_peer_file(&dir, "brief.md", peer_io::PEER_FILE_READ_CAP_LARGE)
            else {
                continue;
            };
            let cwd = match peer_io::read_peer_file(
                &dir,
                "workspace-mode",
                peer_io::PEER_FILE_READ_CAP_SMALL,
            )
            .as_deref()
            {
                Some("shared") => workspace.clone(),
                Some("fenced") => {
                    let fenced = dir.join("wt");
                    let metadata = std::fs::symlink_metadata(&fenced)?;
                    eyre::ensure!(
                        metadata.is_dir() && !metadata.file_type().is_symlink(),
                        "peer '{slug}' has an invalid fenced workspace"
                    );
                    fenced
                }
                _ => {
                    eyre::bail!("peer '{slug}' has no valid workspace mode; cannot restore safely")
                }
            };
            let event = PeerStagedEvent {
                session_id: master.clone(),
                topic: format!("peer-{slug}"),
                brief,
                brief_path: dir.join("brief.md").to_string_lossy().into_owned(),
                worktree_branch: (cwd != workspace).then(|| format!("peer/{slug}")),
                cwd: cwd.to_string_lossy().into_owned(),
                slug,
                profile_id: profile_id.to_owned(),
                server_autonomous: None,
            };
            if let Some(ready) = self.open_peer(event) {
                ready
                    .await
                    .map_err(|_| eyre::eyre!("peer transport closed before restore completed"))?
                    .map_err(|error| eyre::eyre!(error))?;
                restored += 1;
            }
        }
        Ok(restored)
    }

    pub(crate) async fn close(&self) {
        self.state.server_runtime().shutdown_autonomous_peers();
        let peers = std::mem::take(&mut *self.peers.lock().unwrap());
        for (stop, _) in peers.values() {
            stop.cancel();
        }
        for (_, (_, task)) in peers {
            let _ = task.await;
        }
    }
}

impl Drop for OupPeerHost {
    fn drop(&mut self) {
        self.state.server_runtime().shutdown_autonomous_peers();
        // Cancellation lets the owner close the OUP transport and settle its
        // server-side work; aborting the task would skip that cleanup.
        for (stop, _) in self.peers.get_mut().unwrap().values() {
            stop.cancel();
        }
    }
}

struct PeerFrontend(String);

#[async_trait::async_trait]
impl OupFrontend for PeerFrontend {
    async fn event(&self, event: UiNotification) -> Result<Option<UiCommand>> {
        // The OUP backend already parked the request in the canonical contract
        // store. Only the master's peer_respond may answer it.
        match event {
            UiNotification::ApprovalRequested(event) => {
                eprintln!("Peer '{}' awaits approval: {}", self.0, event.title)
            }
            UiNotification::UserQuestionRequested(event) => {
                eprintln!("Peer '{}' awaits input: {}", self.0, event.title)
            }
            _ => {}
        }
        Ok(None)
    }
}

async fn serve_peer(
    state: Arc<crate::api::AppState>,
    event: PeerStagedEvent,
    stop: CancellationToken,
    ready: tokio::sync::oneshot::Sender<Result<(), String>>,
) -> Result<()> {
    let key = SessionKey(format!("{}#{}", event.session_id.base_key(), event.topic));
    let session =
        match OupSession::open(state, key, std::path::Path::new(&event.cwd), None, true).await {
            Ok(session) => session,
            Err(error) => {
                let _ = ready.send(Err(error.to_string()));
                return Err(error);
            }
        };
    let frontend = PeerFrontend(event.slug.clone());
    let work = async {
        // A reopened, already-started peer must not replay its initial brief.
        let initial = session
            .hydrate()
            .await?
            .messages
            .unwrap_or_default()
            .is_empty();
        let _ = ready.send(Ok(()));
        if initial {
            session
                .turn(&event.brief, None, &AtomicBool::new(false), &frontend)
                .await?;
        }
        session.listen(&frontend).await
    };
    let result = tokio::select! {
        result = work => result,
        _ = stop.cancelled() => Ok(()),
    };
    session.close().await?;
    result
}

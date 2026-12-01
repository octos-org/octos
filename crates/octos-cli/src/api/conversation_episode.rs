//! Once-per-session Conversation-episode handoff for the two ContextManager
//! bridges (issue #1620 / T-0405).
//!
//! The legacy `Agent` path persists the first compaction summary as an
//! `EpisodeSource::Conversation` episode; the serve (`AppUiPromptContextBridge`)
//! and gateway (`SessionActorPromptContextBridge`) bridges compacted context
//! WITHOUT that handoff, so their sessions never produced a Conversation
//! episode. This module is the shared implementation both bridges call after
//! an installed compaction.
//!
//! Idempotency: the episode id is deterministic — `conversation_<uuid-v5>`
//! over `(profile_id, session_key)` — and the existence check runs against
//! the durable store, not an in-memory latch, so reconnects, per-turn Agent
//! reconstruction (serve builds a fresh `Agent` per turn, resetting the
//! legacy `AtomicBool`), and process restarts cannot duplicate the episode.
//! The handoff never fails the turn: a store error is logged and retried on
//! the next compaction (no false ACK), mirroring the legacy path.

use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;

use octos_llm::{EmbeddingPriority, EmbeddingProvider};
use octos_memory::{Episode, EpisodeOutcome, EpisodeSource, EpisodeStore, RecallStore};
use tracing::{info, warn};

use crate::context_manager::{ContextCompactionStatus, ContextManager, TranscriptItemKind};
use octos_core::{AgentId, SessionKey, TaskId};

/// Memory wiring one bridge needs for the handoff: the session's own
/// episode/recall stores (namespace-resolved by the caller, so app-bound and
/// multi-tenant sessions keep their isolation), the profile embedder that
/// makes the episode recallable, and the session's workspace root.
#[derive(Clone)]
pub(crate) struct BridgeMemoryContext {
    pub profile_id: String,
    pub workspace_root: std::path::PathBuf,
    pub memory: Arc<EpisodeStore>,
    pub memory_enabled: bool,
    pub embedder: Option<Arc<dyn EmbeddingProvider>>,
    pub recall: Option<Arc<RecallStore>>,
}

/// Deterministic episode id for a session's Conversation handoff. SHA-256
/// over the profile + session key + workspace root (truncated to 128 bits)
/// keeps profiles and workspaces isolated even when the legacy session id is
/// reused, and avoids adding a new uuid feature just for v5.
pub(crate) fn conversation_episode_id(
    profile_id: &str,
    session_key: &SessionKey,
    workspace_root: &Path,
) -> String {
    use sha2::{Digest, Sha256};
    let key = format!(
        "octos-conversation-episode-v1\u{1}{profile_id}\u{1}{}\u{1}{}",
        session_key.0,
        workspace_root.to_string_lossy()
    );
    let digest = Sha256::digest(key.as_bytes());
    let hex: String = digest[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("conversation_{hex}")
}

/// Hand off the authoritative compaction summary as a Conversation episode.
///
/// `compaction_performed` gates the call to an actually-installed compaction.
/// The summary text is read back from the compaction record's ledger item —
/// the SAME authoritative text the context ledger installed — rather than a
/// re-derived projection. `None`/no-op cases (no compaction, no summary row,
/// disabled memory, no embedder) return without side effects.
#[allow(clippy::too_many_arguments)]
pub(crate) fn handoff_conversation_episode(
    manager: &Arc<StdMutex<ContextManager>>,
    session_key: &SessionKey,
    profile_id: &str,
    workspace_root: &Path,
    memory: &Arc<EpisodeStore>,
    memory_enabled: bool,
    embedder: &Option<Arc<dyn EmbeddingProvider>>,
    recall: &Option<Arc<RecallStore>>,
    compaction_performed: bool,
) {
    let guard = manager.lock().unwrap_or_else(|error| error.into_inner());
    handoff_conversation_episode_from_manager(
        &guard,
        session_key,
        profile_id,
        workspace_root,
        memory,
        memory_enabled,
        embedder,
        recall,
        compaction_performed,
    );
}

/// Direct-manager variant used by the pre-turn compaction producers. The
/// durable record must be `Installed`: a failed snapshot write must never
/// become the authoritative Conversation episode.
#[allow(clippy::too_many_arguments)]
pub(crate) fn handoff_conversation_episode_from_manager(
    manager: &ContextManager,
    session_key: &SessionKey,
    profile_id: &str,
    workspace_root: &Path,
    memory: &Arc<EpisodeStore>,
    memory_enabled: bool,
    embedder: &Option<Arc<dyn EmbeddingProvider>>,
    recall: &Option<Arc<RecallStore>>,
    compaction_performed: bool,
) {
    if !compaction_performed || !memory_enabled {
        return;
    }
    // No embedder, no handoff, so every completed handoff records a vector.
    let Some(embedder) = embedder.clone() else {
        return;
    };
    let (summary, episode_id) = {
        let Some(record) = manager.compactions().last() else {
            return;
        };
        if record.status != ContextCompactionStatus::Installed {
            return;
        }
        let Some(summary_item_id) = record.summary_item_id.as_ref() else {
            return;
        };
        let Some(summary) = manager.ledger_items().iter().find_map(|item| {
            if &item.id == summary_item_id {
                if let TranscriptItemKind::CompactionSummary { summary, .. } = &item.kind {
                    return Some(summary.clone());
                }
            }
            None
        }) else {
            return;
        };
        (
            summary,
            conversation_episode_id(profile_id, session_key, workspace_root),
        )
    };
    let summary = octos_core::truncated_utf8(&summary, 500, "...");
    if summary.trim().is_empty() {
        return;
    }
    let mut episode = Episode::new(
        TaskId::new(),
        AgentId(session_key.0.clone()),
        workspace_root.to_path_buf(),
        summary,
        EpisodeOutcome::Success,
    );
    episode.id = episode_id.clone();
    episode.source = EpisodeSource::Conversation;
    let memory = memory.clone();
    let recall = recall.clone();
    let session = session_key.0.clone();
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            save_episode_once(episode, memory, embedder, recall, &session).await;
        });
    } else {
        warn!(session = %session, "no tokio runtime for conversation episode handoff; skipped (retry on next compaction)");
    }
}

/// Atomically insert-if-absent against the durable episode id. The returned
/// permit stays locked through recall and embedding; only full success calls
/// `complete`, so errors and process termination remain retryable rather than
/// being falsely acknowledged as a finished handoff.
async fn save_episode_once(
    episode: Episode,
    memory: Arc<EpisodeStore>,
    embedder: Arc<dyn EmbeddingProvider>,
    recall: Option<Arc<RecallStore>>,
    session: &str,
) {
    let permit = match memory.store_if_absent(episode, recall.clone()).await {
        Ok(Some(permit)) => permit,
        Ok(None) => return, // already handed off (restart / reconnect / second bridge)
        Err(error) => {
            warn!(session = %session, error = %error, "failed to save conversation episode from context bridge; will retry on next compaction");
            return;
        }
    };
    // The permit's episode is the first claim, which may be an earlier
    // compaction than this one: recall and the vector follow its text.
    let ep_id = permit.episode().id.clone();
    let summary = permit.episode().summary.clone();
    let mut succeeded = true;
    if let Some(recall) = &recall {
        let mirror = octos_memory::record_from_episode(permit.episode());
        if let Err(error) = recall.upsert(vec![mirror], vec![None]) {
            warn!(session = %session, error = %error, "failed to mirror conversation episode into the recall index");
            succeeded = false;
        }
    }
    // The embedder's identity as the profile's recall records it; a vector
    // cached by another embedder or at another width is embedded again.
    let embedder_id = recall.as_ref().map(|r| r.embedder_id()).unwrap_or_default();
    let vector = match permit.completed_vector(&embedder_id, embedder.dimension()) {
        Some(vector) => Some(vector.to_vec()),
        None => match embedder
            .embed_with_priority(&[summary.as_str()], EmbeddingPriority::Background)
            .await
        {
            Ok(vecs) => vecs.into_iter().next(),
            Err(error) => {
                warn!(error = %error, "failed to embed conversation episode");
                None
            }
        },
    };
    let Some(vector) = vector else {
        warn!(session = %session, episode_id = %ep_id, "conversation handoff incomplete; will retry on next compaction");
        return;
    };
    if let Some(recall) = &recall {
        if let Err(error) = recall.store_vector(&format!("episode:{ep_id}"), &vector) {
            warn!(error = %error, "failed to mirror conversation-episode vector into recall");
            succeeded = false;
        }
    }
    if let Err(error) = memory.store_embedding(&ep_id, vector.clone()).await {
        warn!(error = %error, "failed to store conversation-episode embedding");
        succeeded = false;
    }
    if !succeeded {
        warn!(session = %session, episode_id = %ep_id, "conversation handoff incomplete; will retry on next compaction");
        return;
    }
    if let Err(error) = permit.complete(&vector, &embedder_id) {
        warn!(session = %session, episode_id = %ep_id, error = %error, "failed to mark conversation handoff complete; will retry");
        return;
    }
    info!(session = %session, episode_id = %ep_id, "saved conversation episode from context bridge (#1620)");
}

#[cfg(test)]
#[path = "conversation_episode_test_support.rs"]
pub(crate) mod test_support;

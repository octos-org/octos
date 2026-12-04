//! Per-`AppState` OUP server runtime container.
//!
//! Replaces the process-global `OnceLock` / `LazyLock` registries that
//! previously lived inside `ui_protocol_transport.rs` and its helper modules,
//! restoring clean isolation across concurrent `AppState` instances in tests
//! and multi-instance embeddings.

use super::*;

pub(crate) type IngressGrantLocks =
    StdMutex<HashMap<(String, String), std::sync::Weak<TokioMutex<()>>>>;

pub(crate) type TurnCommitPublications =
    StdMutex<HashMap<SessionKey, tokio::sync::watch::Sender<()>>>;

pub(crate) type SkillScanInflightMap =
    TokioMutex<HashMap<String, tokio::sync::watch::Receiver<Option<u64>>>>;

/// Mutable runtime registries owned by one `AppState` (never shared across
/// separate `AppState` instances).
pub(crate) struct ServerRuntime {
    pub(crate) active_turns: SharedActiveTurns,
    pub(crate) turn_persist_cursors: TurnPersistCursors,
    pub(crate) turn_persist_cursor_prune_throttle: Arc<StdMutex<Option<std::time::Instant>>>,
    pub(crate) session_workspaces: Arc<SessionWorkspaceStore>,
    pub(crate) session_open_profiles: Arc<SessionOpenProfileStore>,
    pub(crate) session_context_statuses: Arc<SessionContextStatusStore>,
    pub(crate) context_managers: Arc<AppUiSessionContextManagerRegistry>,
    pub(crate) context_persist_locks: Arc<AppUiContextPersistLocks>,
    pub(crate) session_compaction_overrides: Arc<SessionCompactionStore>,
    pub(crate) skill_action_batch_semaphore: Arc<tokio::sync::Semaphore>,
    pub(crate) exclusive_skill_action_semaphore: Arc<tokio::sync::Semaphore>,
    pub(crate) host_peer_staging_locks: Arc<StdMutex<HashMap<PathBuf, Arc<TokioMutex<()>>>>>,
    pub(crate) peer_consumption_write_lock: Arc<StdMutex<()>>,
    pub(crate) skill_scan_inflight: Arc<SkillScanInflightMap>,
    pub(crate) turn_admissions: Arc<StdMutex<HashMap<(String, String), usize>>>,
    pub(crate) fork_reservations: Arc<StdMutex<HashSet<(PathBuf, String)>>>,
    pub(crate) btw_in_flight: Arc<StdMutex<HashSet<(String, SessionKey)>>>,
    pub(crate) btw_live_drafts: Arc<StdMutex<HashMap<(SessionKey, TurnId), String>>>,
    pub(crate) goal_event_generations: Arc<StdMutex<HashMap<String, u64>>>,
    pub(crate) contracts: Arc<UiProtocolContractStores>,
    pub(crate) peer_purge_in_flight: Arc<StdMutex<HashSet<String>>>,
    pub(crate) turn_commit_publications: Arc<TurnCommitPublications>,
    pub(crate) ingress_grant_locks: Arc<IngressGrantLocks>,
    pub(crate) sub_providers_mutation_lock: Arc<TokioMutex<()>>,
    pub(crate) local_profile_create_lock: Arc<StdMutex<()>>,
}

impl Default for ServerRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl ServerRuntime {
    pub(crate) fn new() -> Self {
        Self {
            active_turns: Arc::new(TokioMutex::new(HashMap::new())),
            turn_persist_cursors: Arc::new(TokioMutex::new(HashMap::new())),
            turn_persist_cursor_prune_throttle: Arc::new(StdMutex::new(None)),
            session_workspaces: Arc::new(SessionWorkspaceStore::default()),
            session_open_profiles: Arc::new(SessionOpenProfileStore::default()),
            session_context_statuses: Arc::new(SessionContextStatusStore::default()),
            context_managers: Arc::new(StdMutex::new(HashMap::new())),
            context_persist_locks: Arc::new(StdMutex::new(HashMap::new())),
            session_compaction_overrides: Arc::new(SessionCompactionStore::default()),
            skill_action_batch_semaphore: Arc::new(tokio::sync::Semaphore::new(
                MAX_ACTIVE_SKILL_ACTION_BATCHES,
            )),
            exclusive_skill_action_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
            host_peer_staging_locks: Arc::new(StdMutex::new(HashMap::new())),
            peer_consumption_write_lock: Arc::new(StdMutex::new(())),
            skill_scan_inflight: Arc::new(TokioMutex::new(HashMap::new())),
            turn_admissions: Arc::new(StdMutex::new(HashMap::new())),
            fork_reservations: Arc::new(StdMutex::new(HashSet::new())),
            btw_in_flight: Arc::new(StdMutex::new(HashSet::new())),
            btw_live_drafts: Arc::new(StdMutex::new(HashMap::new())),
            goal_event_generations: Arc::new(StdMutex::new(HashMap::new())),
            contracts: Arc::new(UiProtocolContractStores::default()),
            peer_purge_in_flight: Arc::new(StdMutex::new(HashSet::new())),
            turn_commit_publications: Arc::new(StdMutex::new(HashMap::new())),
            ingress_grant_locks: Arc::new(StdMutex::new(HashMap::new())),
            sub_providers_mutation_lock: Arc::new(TokioMutex::new(())),
            local_profile_create_lock: Arc::new(StdMutex::new(())),
        }
    }

    pub(crate) fn host_peer_staging_lock(&self, peers_root: &Path) -> Arc<TokioMutex<()>> {
        self.host_peer_staging_locks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .entry(peers_root.to_path_buf())
            .or_default()
            .clone()
    }

    pub(crate) async fn acquire_ingress_grant_lock(
        &self,
        session: &SessionKey,
        profile: &str,
    ) -> tokio::sync::OwnedMutexGuard<()> {
        let key = (session.0.clone(), profile.to_owned());
        let lock = {
            let mut locks = self
                .ingress_grant_locks
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            locks.retain(|_, lock| lock.strong_count() > 0);
            if let Some(lock) = locks.get(&key).and_then(std::sync::Weak::upgrade) {
                lock
            } else {
                let lock = Arc::new(TokioMutex::new(()));
                locks.insert(key, Arc::downgrade(&lock));
                lock
            }
        };
        lock.lock_owned().await
    }
}

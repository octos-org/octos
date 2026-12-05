// R-05 (robust audit): `session/open` live-forwarder admission quota.
// Extracted from `ui_protocol_transport.rs` to keep the transport under
// the quality ratchet; the items below live in the same module via
// `include!`.

/// R-05 (robust audit): every `session/open` used to install a forwarder
/// task + map entry + durable ledger append with NO per-connection or
/// process-wide quota — the ledger's own 1024-session LRU never evicts a
/// forwarder whose receiver is still alive, so a client opening distinct
/// sessions grew tasks, memory and disk without bound. These caps bound
/// the fan-out a single connection (and the whole process) can hold.
/// 128 distinct open sessions per connection is far past any real client
/// (the dashboard opens a handful); 4096 process-wide bounds the
/// multi-tenant sum.
const MAX_LIVE_FORWARDERS_PER_CONNECTION: usize = 128;
const MAX_LIVE_FORWARDERS_GLOBAL: usize = 4096;
static LIVE_FORWARDERS_GLOBAL: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// R-05: RAII guard for one process-wide forwarder slot. Held by the
/// forwarder task; released when the task ends (including abort). The
/// counter reference is `'static` so tests can substitute their own
/// (leaked) counter instead of the process-global one.
struct GlobalLiveForwarderPermit(&'static std::sync::atomic::AtomicUsize);

impl GlobalLiveForwarderPermit {
    fn try_acquire(counter: &'static std::sync::atomic::AtomicUsize) -> Option<Self> {
        let mut current = counter.load(std::sync::atomic::Ordering::Relaxed);
        loop {
            if current >= MAX_LIVE_FORWARDERS_GLOBAL {
                return None;
            }
            match counter.compare_exchange_weak(
                current,
                current + 1,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Relaxed,
            ) {
                Ok(_) => return Some(Self(counter)),
                Err(observed) => current = observed,
            }
        }
    }
}

impl Drop for GlobalLiveForwarderPermit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// R-05 admission decision for one `session/open`.
enum ForwarderAdmission {
    /// A forwarder may be installed; the permit holds the global slot
    /// until the forwarder task ends.
    Admitted(GlobalLiveForwarderPermit),
    /// Refused: the per-connection or process-wide cap is reached.
    Refused(&'static str),
}

/// R-05: reap finished forwarders (their entries otherwise linger until a
/// reopen or connection cleanup) and decide whether this open may install
/// a forwarder. `reopening` is `true` when the caller already retired the
/// previous forwarder for this same session above (abort + await, which
/// also released its global slot). The counter is injectable so tests do
/// not share the process-global one.
async fn admit_live_forwarder(
    forwarders: &SharedLiveForwarders,
    session_id: &SessionKey,
    reopening: bool,
) -> ForwarderAdmission {
    admit_live_forwarder_with_counter(
        forwarders,
        session_id,
        reopening,
        &LIVE_FORWARDERS_GLOBAL,
    )
    .await
}

async fn admit_live_forwarder_with_counter(
    forwarders: &SharedLiveForwarders,
    session_id: &SessionKey,
    reopening: bool,
    counter: &'static std::sync::atomic::AtomicUsize,
) -> ForwarderAdmission {
    let (raced, at_cap) = {
        let mut map = forwarders.lock().await;
        map.retain(|_, handle| !handle.is_finished());
        // Race guard: a concurrent open could have reinstalled this
        // session's forwarder between the caller's retire and this
        // admission; remove it here and retire it the same way below.
        let raced = map.remove(session_id);
        (raced, map.len() >= MAX_LIVE_FORWARDERS_PER_CONNECTION)
    };
    let replacing = reopening || raced.is_some();
    if let Some(existing) = raced {
        existing.abort();
        let _ = existing.await;
    }
    if !replacing && at_cap {
        return ForwarderAdmission::Refused("connection");
    }
    // A reopen replaces a forwarder whose global slot was already released
    // when the retired task ended, so taking a fresh permit cannot
    // double-count — while SKIPPING the acquire on reopens would leak the
    // counter downward (the replacement would run holding no slot, and
    // reopen churn would silently disable the process-wide cap). At the
    // exact cap boundary a reopen can therefore be refused transiently.
    match GlobalLiveForwarderPermit::try_acquire(counter) {
        Some(permit) => ForwarderAdmission::Admitted(permit),
        None => ForwarderAdmission::Refused("global"),
    }
}

#[derive(Clone)]
struct OpenedStore {
    wire_id: SessionKey,
    profile: String,
    reference: Option<String>,
    workspace: Option<SessionWorkspaceBinding>,
    ledger: Arc<UiProtocolLedger>,
    sessions: Arc<TokioMutex<octos_bus::SessionManager>>,
}

impl OpenedStore {
    fn key(&self) -> SessionKey {
        self.ledger.storage_session_id(&self.wire_id)
    }
}

struct ForwardedSession {
    count: usize,
    store: OpenedStore,
}

/// A live forwarder's entry in [`WsConnection::live_forwarder_sessions`],
/// released when the forwarder task ends — including on abort, which drops
/// the task's future.
struct LiveForwarderRegistration {
    sessions: Arc<StdMutex<HashMap<SessionKey, ForwardedSession>>>,
    session_id: SessionKey,
}

impl Drop for LiveForwarderRegistration {
    fn drop(&mut self) {
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(count) = sessions.get_mut(&self.session_id) {
            count.count -= 1;
            if count.count == 0 {
                sessions.remove(&self.session_id);
            }
        }
    }
}

fn shared_transcript_error() -> RpcError {
    RpcError::invalid_params(
        "This transcript already belongs to another workspace; use a different session ID",
    )
    .with_data(json!({"kind":"workspace_store_conflict"}))
}

fn ambiguous_open_session() -> RpcError {
    RpcError::invalid_params("Multiple workspaces share this session ID; select a session_ref")
        .with_data(json!({"kind":"ambiguous_session"}))
}

// The pending stores are indexed by wire id. On collision a prompt must also
// have its own request in this workspace's history before it can be replayed.
fn pending_in_store(
    ledger: &UiProtocolLedger,
    wire: &SessionKey,
    matches: impl Fn(&UiProtocolLedgerEvent) -> bool,
) -> bool {
    !ledger.ambiguous(wire)
        || ledger
            .snapshot_for_store(&ledger.storage_session_id(wire), None, Some(&matches))
            .is_ok_and(|(events, _)| !events.is_empty())
}

fn approval_in_store(ledger: &UiProtocolLedger, prompt: &ApprovalRequestedEvent) -> bool {
    pending_in_store(ledger, &prompt.session_id, |event| {
        matches!(event,
        UiProtocolLedgerEvent::Notification(UiNotification::ApprovalRequested(row)) if row.approval_id == prompt.approval_id)
    })
}

fn question_in_store(ledger: &UiProtocolLedger, prompt: &UserQuestionRequestedEvent) -> bool {
    pending_in_store(ledger, &prompt.session_id, |event| {
        matches!(event,
        UiProtocolLedgerEvent::Notification(UiNotification::UserQuestionRequested(row)) if row.question_id == prompt.question_id)
    })
}

impl WsConnection {
    fn resolve_open_store(
        &self,
        state: &AppState,
        profile: Option<&str>,
        wire: &SessionKey,
        reference: Option<&str>,
    ) -> Result<Option<OpenedStore>, RpcError> {
        let sessions = self
            .live_forwarder_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut matches = sessions.values().map(|entry| &entry.store).filter(|store| {
            &store.wire_id == wire
                && reference.is_none_or(|r| store.reference.as_deref() == Some(r))
        });
        let first = matches.next().cloned();
        if matches.next().is_some() {
            return Err(ambiguous_open_session());
        }
        drop(sessions);
        if reference.is_some() && first.is_none() {
            return Err(RpcError::unknown_session(wire.0.clone()));
        }
        if let Some(store) = &first {
            if profile.is_some_and(|profile| profile != store.profile) {
                return Err(RpcError::unknown_session(wire.0.clone()));
            }
            if let Some(reference) = store.reference.as_deref() {
                let row = super::workspace_registry::resolve_session_ref(
                    state,
                    Some(&store.profile),
                    reference,
                )?;
                if row.session_id != wire.0
                    || row.workspace_id.is_some()
                        && !row.workspace.is_some_and(|w| {
                            w.available
                                && !w.archived
                                && store.workspace.as_ref().is_some_and(|opened| {
                                    opened.root == Path::new(&w.canonical_path)
                                        && super::workspace_registry::workspace_allowed(
                                            state,
                                            &opened.root,
                                        )
                                })
                        })
                {
                    return Err(RpcError::unknown_session(wire.0.clone()));
                }
            }
        }
        Ok(first)
    }

    fn open_wire_ids(&self) -> HashSet<SessionKey> {
        self.live_forwarder_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|entry| entry.store.wire_id.clone())
            .collect()
    }

    fn register_live_forwarder(&self, store: OpenedStore) -> LiveForwarderRegistration {
        let key = store.key();
        let mut sessions = self
            .live_forwarder_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let entry = sessions
            .entry(key.clone())
            .or_insert(ForwardedSession { count: 0, store });
        entry.count += 1;
        LiveForwarderRegistration {
            sessions: self.live_forwarder_sessions.clone(),
            session_id: key,
        }
    }
}

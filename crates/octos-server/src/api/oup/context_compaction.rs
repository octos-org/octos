//! Session open-profile registry, context compaction/persistence, ledger boot, and prompt requesters.

use super::*;

/// #2162 — server-owned binding from a successfully opened session's wire id
/// to the profile the open resolved it under. `session/open` accepts a raw
/// id (no embedded profile) plus an explicit `profile_id`, but follow-up
/// methods resolve the profile from the id, the connection's auth scope, or
/// the routed host — an unscoped admin connection supplies none of those, so
/// a session that just opened successfully reports `unknown_session` on
/// hydrate and `_main` (unresolved) on status. Every successful open records
/// the resolved profile here — reopening the same wire id under another
/// profile rebinds it (last open owns the wire id) — and the lookup paths
/// consult it as the weakest tier after id / connection / routed profiles.
/// Per-process only: after a serve restart the binding is gone and lookups
/// degrade to today's behavior.
#[derive(Default)]
pub(crate) struct SessionOpenProfileStore {
    pub(super) entries: std::sync::Mutex<HashMap<SessionKey, SessionSideEntry<String>>>,
}

impl SessionOpenProfileStore {
    pub(crate) fn record(&self, session_id: SessionKey, profile_id: &str) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        session_side_insert(&mut entries, session_id, profile_id.to_owned());
    }

    pub(crate) fn lookup(&self, session_id: &SessionKey) -> Option<String> {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        session_side_get(&mut entries, session_id)
    }

    pub(crate) fn remove(&self, session_id: &SessionKey) {
        self.entries
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(session_id);
    }
}

/// Resolve the profile that actually owns an opened session. Embedded profile
/// prefixes are authoritative; the server-recorded open binding covers raw
/// `web-*` ids on unscoped admin connections.
pub(crate) fn session_bound_profile_id(
    runtime: &ServerRuntime,
    session_id: &SessionKey,
) -> Option<String> {
    session_id
        .profile_id()
        .map(ToOwned::to_owned)
        .or_else(|| runtime.session_open_profiles.lookup(session_id))
}

/// Clear process-local metadata that would otherwise resurrect deleted session
/// state on a later open. Workspace bindings are profile-scoped; the remaining
/// legacy stores are keyed by their full SessionKey and are removed per candidate.
pub(crate) fn clear_session_side_metadata(
    state: &AppState,
    profile_id: &str,
    session_id: &SessionKey,
) {
    let runtime = state.server_runtime();
    runtime.session_workspaces.remove(profile_id, session_id);
    session_permission_profiles().remove(session_id, Some(profile_id));
    if session_id.profile_id().is_none() {
        session_permission_profiles().remove(session_id, None);
    }
    runtime.session_context_statuses.remove(session_id);
    runtime.session_open_profiles.remove(session_id);
    runtime
        .session_compaction_overrides
        .remove(profile_id, session_id);
}

/// Register a `peer-<slug>` session's wire key so `peer_send_input` can resolve
/// it, and re-home any injections queued against the peer's PREVIOUS wire key
/// onto this one (#436 P1 #1 reconnect). No-op for non-peer / unprofiled
/// sessions.
pub(super) fn register_peer_wire_session(state: &Arc<AppState>, session_id: &SessionKey) {
    let Some((profile_id, slug)) = peer_slug_and_profile(session_id) else {
        return;
    };
    peer_wire_registry().register(peer_wire_key(profile_id, slug), session_id.clone());
    // #436 — a peer retired via peer_close must not resurrect: if the durable
    // close marker exists, skip re-homing so an injection queued just before the
    // close is never migrated onto the reopened wire. Belt-and-suspenders — the
    // continuation-drain freshness gates also refuse a closed target — but this
    // stops the re-home at the source.
    if resolve_session_profile_runtime(state, Some(profile_id))
        .is_some_and(|runtime| peer_is_closed(&runtime.data_dir.join("peers"), slug))
    {
        return;
    }
    // Reconnect: migrate any pending injection stranded on the peer's old wire
    // key to this newly-opened session so it is delivered, not lost.
    let rehomed = default_agent_orchestrator()
        .retarget_peer_send_input_continuations(profile_id, slug, session_id);
    if rehomed > 0 {
        tracing::debug!(
            slug,
            rehomed,
            session = %session_id,
            "re-homed pending peer_send_input injections to reopened peer session"
        );
    }
}

/// Evict a `peer-<slug>` session's wire mapping on session/connection close so
/// a closed peer is not a stale injection target (#436 P1 #5). Conditional on
/// the mapping still pointing at THIS session, so a concurrent reopen wins.
pub(super) fn evict_peer_wire_session(session_id: &SessionKey) {
    let Some((profile_id, slug)) = peer_slug_and_profile(session_id) else {
        return;
    };
    peer_wire_registry().evict_if_value(&peer_wire_key(profile_id, slug), session_id);
}

pub(crate) fn update_session_context_status(
    runtime: &ServerRuntime,
    session_id: &SessionKey,
    mut status: Value,
) {
    // A later ordinary prompt-cache/post-turn publication must not erase the
    // durability failure for the same compaction generation. A new installed
    // generation has a different id/status and naturally clears the marker.
    let previous = runtime.session_context_statuses.get(session_id);
    let preserve_persistence_failure = previous.as_ref().is_some_and(|previous| {
        previous.get("degraded").and_then(Value::as_bool) == Some(true)
            && previous
                .get("persistence_failed")
                .is_some_and(Value::is_object)
            && previous.pointer("/compaction/last/compaction_id")
                == status.pointer("/compaction/last/compaction_id")
            && status
                .pointer("/compaction/last/status")
                .and_then(Value::as_str)
                == Some("failed")
    });
    if preserve_persistence_failure {
        status["degraded"] = Value::Bool(true);
        status["persistence_failed"] = previous
            .as_ref()
            .and_then(|previous| previous.get("persistence_failed"))
            .cloned()
            .unwrap_or(Value::Null);
    }
    runtime
        .session_context_statuses
        .set(session_id.clone(), status);
}

pub(crate) type AppUiSessionContextManagerRegistry =
    StdMutex<HashMap<SessionKey, std::sync::Weak<StdMutex<ContextManager>>>>;

/// Live per-session `ContextManager` registry entry. The turn runner registers
/// its per-turn manager in `ServerRuntime::context_managers` and the returned
/// guard removes it when the turn unwinds, so delivery-time paths resolve the
/// current session manager rather than a stale `Arc` retained by a long-lived
/// sender closure.
#[must_use = "the live registration is removed when this guard drops"]
pub(super) struct AppUiSessionContextRegistration {
    pub(super) registry: Arc<AppUiSessionContextManagerRegistry>,
    pub(super) session_id: SessionKey,
    pub(super) manager: std::sync::Weak<StdMutex<ContextManager>>,
}

impl Drop for AppUiSessionContextRegistration {
    fn drop(&mut self) {
        let mut registry = self
            .registry
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if registry
            .get(&self.session_id)
            .is_some_and(|current| current.ptr_eq(&self.manager))
        {
            registry.remove(&self.session_id);
        }
    }
}

pub(super) fn register_appui_session_context_manager(
    runtime: &ServerRuntime,
    session_id: &SessionKey,
    manager: &Arc<StdMutex<ContextManager>>,
) -> AppUiSessionContextRegistration {
    let mut registry = runtime
        .context_managers
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    registry.retain(|_, weak| weak.strong_count() > 0);
    registry.insert(session_id.clone(), Arc::downgrade(manager));
    AppUiSessionContextRegistration {
        registry: runtime.context_managers.clone(),
        session_id: session_id.clone(),
        manager: Arc::downgrade(manager),
    }
}

pub(super) fn live_appui_session_context_manager(
    runtime: &ServerRuntime,
    session_id: &SessionKey,
) -> Option<Arc<StdMutex<ContextManager>>> {
    runtime
        .context_managers
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(session_id)
        .and_then(std::sync::Weak::upgrade)
}

pub(crate) type AppUiContextPersistLocks =
    StdMutex<HashMap<SessionKey, std::sync::Weak<StdMutex<()>>>>;

/// Per-session lock serializing load/mutate/persist sequences for the context
/// snapshot so concurrent writers cannot regress the newest generation.
pub(super) fn appui_context_persist_lock(
    runtime: &ServerRuntime,
    session_id: &SessionKey,
) -> Arc<StdMutex<()>> {
    appui_context_persist_lock_from(&runtime.context_persist_locks, session_id)
}

pub(super) fn appui_context_persist_lock_from(
    locks: &AppUiContextPersistLocks,
    session_id: &SessionKey,
) -> Arc<StdMutex<()>> {
    let mut locks = locks.lock().unwrap_or_else(|error| error.into_inner());
    // Each writer (including a waiter) holds an Arc before taking the session
    // mutex. Pruning only expired Weak entries cannot split a live lock.
    locks.retain(|_, lock| lock.strong_count() > 0);
    if let Some(lock) = locks.get(session_id).and_then(std::sync::Weak::upgrade) {
        return lock;
    }
    let lock = Arc::new(StdMutex::new(()));
    locks.insert(session_id.clone(), Arc::downgrade(&lock));
    lock
}

pub(super) fn persist_appui_context_snapshot(
    runtime: &ServerRuntime,
    data_dir: &Path,
    session_id: &SessionKey,
    manager: &ContextManager,
) -> Result<PathBuf, String> {
    let lock = appui_context_persist_lock(runtime, session_id);
    let _guard = lock.lock().unwrap_or_else(|error| error.into_inner());
    persist_context_manager_snapshot(data_dir, &session_id.to_string(), manager)
}

pub(super) fn persist_appui_context_transition(
    runtime: &ServerRuntime,
    data_dir: &Path,
    session_id: &SessionKey,
    manager: &ContextManager,
) -> Result<PathBuf, String> {
    let lock = appui_context_persist_lock(runtime, session_id);
    let _guard = lock.lock().unwrap_or_else(|error| error.into_inner());
    crate::context_manager::persist_context_manager_incremental(
        data_dir,
        &session_id.to_string(),
        manager,
    )
}

pub(crate) fn appui_context_status_value(manager: &ContextManager) -> Value {
    appui_context_status_with_state(manager, &manager.state())
}

pub(super) fn appui_context_status_with_state(
    manager: &ContextManager,
    state: &crate::context_manager::ContextState,
) -> Value {
    let last_compaction = manager.compactions().last().map(|record| {
        json!({
            "compaction_id": record.compaction_id.as_str(),
            "checkpoint_id": record.checkpoint_id.as_str(),
            "status": record.status,
            "policy_id": record.policy_id,
            "trigger": record.trigger,
            "input_generation": record.input_generation,
            "output_generation": record.output_generation,
            "input_transcript_hash": record.input_transcript_hash,
            "replacement_transcript_hash": record.replacement_transcript_hash,
            "installed_transcript_hash": record.installed_transcript_hash,
            "input_item_count": record.input_item_count,
            "retained_count": record.retained_item_ids.len(),
            "dropped_count": record.dropped_item_ids.len(),
            "summary_item_id": record.summary_item_id.as_ref().map(|id| id.as_str()),
            "token_estimate_before": record.token_estimate_before,
            "token_estimate_after": record.token_estimate_after,
            "error": record.error,
        })
    });
    json!({
        "schema": "octos.context.lifecycle.v1",
        "state": state,
        "compaction": {
            "count": manager.compactions().len(),
            "last": last_compaction,
        }
    })
}

pub(super) fn appui_compaction_persistence_error(
    data_dir: &Path,
    session_id: &SessionKey,
    operation: &str,
    error: &str,
) -> (String, Value) {
    let path = context_ledger_path(data_dir, &session_id.to_string());
    let detail = format!(
        "persistence_failed operation={operation} session={} path={} error={error}",
        session_id.0,
        path.display()
    );
    let data = json!({
        "operation": operation,
        "session": session_id.to_string(),
        "path": path,
        "error": error,
    });
    (detail, data)
}

/// Convert an automatic compaction's already-built lifecycle/status view into
/// an explicit degraded result when its new snapshot could not be written.
/// The in-memory manager may still serve this turn, but it must not be
/// presented as a durable installed generation.
pub(super) fn appui_mark_compaction_persistence_failed(
    runtime: &ServerRuntime,
    data_dir: &Path,
    session_id: &SessionKey,
    manager: &mut ContextManager,
    notifications: &mut [UiNotification],
    operation: &str,
    error: &str,
) -> Value {
    let (detail, persistence) =
        appui_compaction_persistence_error(data_dir, session_id, operation, error);
    manager.mark_last_compaction_failed(detail.clone());
    let combined_error = manager
        .compactions()
        .last()
        .and_then(|record| record.error.clone())
        .unwrap_or_else(|| detail.clone());
    for notification in notifications {
        if let UiNotification::ContextCompactionCompleted(event) = notification {
            event.compaction.status = "failed".to_owned();
            event.compaction.error = Some(combined_error.clone());
        }
    }
    let mut status = appui_context_status_value(manager);
    status["degraded"] = Value::Bool(true);
    status["persistence_failed"] = persistence;
    if let Some(last) = status.pointer_mut("/compaction/last") {
        last["status"] = Value::String("failed".to_owned());
        last["error"] = Value::String(combined_error);
    }
    update_session_context_status(runtime, session_id, status.clone());
    status
}

pub(super) fn appui_manual_compaction_persistence_error(
    data_dir: &Path,
    session_id: &SessionKey,
    error: &str,
    compaction_error: Option<&str>,
) -> RpcError {
    let (detail, mut data) =
        appui_compaction_persistence_error(data_dir, session_id, "manual_snapshot", error);
    let detail = match compaction_error.filter(|previous| !previous.is_empty()) {
        Some(previous) => format!("{previous}; {detail}"),
        None => detail,
    };
    data["kind"] = Value::String("compaction_persist_failed".to_owned());
    if let Some(previous) = compaction_error {
        data["compaction_error"] = Value::String(previous.to_owned());
    }
    RpcError::internal_error(detail).with_data(data)
}

pub(super) fn context_recovery_state_string(state: &impl Serialize) -> String {
    serde_json::to_value(state)
        .ok()
        .and_then(|value| value.as_str().map(ToOwned::to_owned))
        .unwrap_or_else(|| "unknown".to_owned())
}

pub(super) fn ui_context_state_for(
    session_id: &SessionKey,
    manager: &ContextManager,
) -> UiContextState {
    ui_context_state_from_snapshot(session_id, manager.state())
}

pub(super) fn ui_context_state_from_snapshot(
    session_id: &SessionKey,
    state: crate::context_manager::ContextState,
) -> UiContextState {
    UiContextState {
        session_id: session_id.clone(),
        thread_id: state.thread_id,
        generation: state.generation,
        transcript_hash: state.transcript_hash,
        item_count: state.item_count,
        token_estimate: state.token_estimate,
        recovery_state: context_recovery_state_string(&state.recovery_state),
        last_checkpoint_id: state
            .last_checkpoint_id
            .as_ref()
            .map(|id| id.as_str().to_owned()),
        last_compaction_id: state
            .last_compaction_id
            .as_ref()
            .map(|id| id.as_str().to_owned()),
        cache_epoch_id: state.cache_epoch_id,
        last_cache_invalidation_reason: state.last_cache_invalidation_reason,
        semantic_head_id: state.semantic_head_id,
        semantic_head_kind: state.semantic_head_kind,
    }
}

pub(super) fn retain_negotiated_semantic_cache_diagnostics(
    state: &mut UiContextState,
    features: ConnectionUiFeatures,
) {
    if features.context_semantic_cache_available() {
        return;
    }
    state.cache_epoch_id = None;
    state.last_cache_invalidation_reason = None;
    state.semantic_head_id = None;
    state.semantic_head_kind = None;
}

pub(super) fn retain_negotiated_context_payload_diagnostics(
    context: &mut Value,
    features: ConnectionUiFeatures,
) {
    if features.context_semantic_cache_available() {
        return;
    }
    let Some(state) = context.get_mut("state").and_then(Value::as_object_mut) else {
        return;
    };
    state.remove("cache_epoch_id");
    state.remove("last_cache_invalidation_reason");
    state.remove("semantic_head_id");
    state.remove("semantic_head_kind");
}

pub(super) fn context_snapshot_for_features(
    mut context: Option<Value>,
    mut context_state: Option<UiContextState>,
    features: ConnectionUiFeatures,
) -> (Option<Value>, Option<UiContextState>) {
    if let Some(context) = &mut context {
        retain_negotiated_context_payload_diagnostics(context, features);
    }
    if let Some(context_state) = &mut context_state {
        retain_negotiated_semantic_cache_diagnostics(context_state, features);
    }
    (context, context_state)
}

pub(super) fn context_event_for_features(
    mut event: UiProtocolLedgerEvent,
    features: ConnectionUiFeatures,
) -> UiProtocolLedgerEvent {
    let UiProtocolLedgerEvent::Notification(notification) = &mut event else {
        return event;
    };
    match notification {
        UiNotification::SessionOpened(opened) => {
            if let Some(context) = &mut opened.context {
                retain_negotiated_context_payload_diagnostics(context, features);
            }
            if let Some(context_state) = &mut opened.context_state {
                retain_negotiated_semantic_cache_diagnostics(context_state, features);
            }
        }
        UiNotification::ContextCompactionCompleted(completed) => {
            retain_negotiated_semantic_cache_diagnostics(&mut completed.context_state, features);
        }
        UiNotification::ContextCompactionStarted(started) => {
            retain_negotiated_semantic_cache_diagnostics(&mut started.context_state, features);
        }
        UiNotification::ContextNormalizationReported(reported) => {
            retain_negotiated_semantic_cache_diagnostics(&mut reported.context_state, features);
        }
        UiNotification::ContextStateReported(reported) => {
            retain_negotiated_semantic_cache_diagnostics(&mut reported.context_state, features);
        }
        _ => {}
    }
    event
}

pub(super) fn appui_context_inspection_snapshot(
    runtime: &ServerRuntime,
    data_dir: &Path,
    session_id: &SessionKey,
    history: &[Message],
    persist: bool,
) -> (Value, UiContextState) {
    let persist_lock = appui_context_persist_lock(runtime, session_id);
    let persist_guard = persist_lock
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if session_id.profile_id().is_some()
        && let Some(live) = live_appui_session_context_manager(runtime, session_id)
    {
        // Other paths use manager → persist lock order; drop writer lock first.
        drop(persist_guard);
        return appui_context_reports_from_live(runtime, session_id, &live, true);
    }
    let _persist_guard = persist_guard;
    let (manager, ledger_status) =
        load_or_rebuild_context_manager(data_dir, session_id.to_string(), None, history);
    tracing::debug!(
        session = %session_id.0,
        ledger_status = ?ledger_status,
        persist,
        "appui context manager loaded for inspection"
    );
    // Hydrate (`persist = true`) repairs missing/stale checkpoints (UPCR-2026-R523FBCDA);
    // read-only GET paths (`persist = false`, #2445) never write to disk.
    if persist
        && session_id.profile_id().is_some()
        && (ledger_status != crate::context_manager::ContextLedgerLoadStatus::Loaded
            || manager.snapshot_repaired())
        && let Err(error) =
            persist_context_manager_snapshot(data_dir, &session_id.to_string(), &manager)
    {
        warn!(session = %session_id.0, error = %error, "failed to persist appui context manager inspection snapshot");
    }
    appui_context_reports(
        runtime,
        session_id,
        &manager,
        session_id.profile_id().is_some(),
    )
}

fn appui_context_reports_from_live(
    runtime: &ServerRuntime,
    session_id: &SessionKey,
    live: &StdMutex<ContextManager>,
    publish: bool,
) -> (Value, UiContextState) {
    let (status, state) = {
        let guard = live.lock().unwrap_or_else(|e| e.into_inner());
        let state = guard.state();
        (appui_context_status_with_state(&guard, &state), state)
    };
    finalize_context_reports(runtime, session_id, status, state, publish)
}

pub(super) fn appui_context_status_fast_path(
    runtime: &ServerRuntime,
    session_id: &SessionKey,
) -> Option<(Value, UiContextState)> {
    session_id.profile_id()?;
    if let (Some(c), Some(s)) = appui_context_status_snapshot_for_session(runtime, session_id) {
        return Some((c, s));
    }
    let live = {
        let lock = appui_context_persist_lock(runtime, session_id);
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        live_appui_session_context_manager(runtime, session_id)?
    };
    Some(appui_context_reports_from_live(
        runtime, session_id, &live, true,
    ))
}

/// Produce legacy status and the typed view from the same semantic projection.
pub(super) fn appui_context_reports(
    runtime: &ServerRuntime,
    session_id: &SessionKey,
    manager: &ContextManager,
    publish: bool,
) -> (Value, UiContextState) {
    let state = manager.state();
    let status = appui_context_status_with_state(manager, &state);
    finalize_context_reports(runtime, session_id, status, state, publish)
}

fn finalize_context_reports(
    runtime: &ServerRuntime,
    session_id: &SessionKey,
    mut status: Value,
    state: crate::context_manager::ContextState,
    publish: bool,
) -> (Value, UiContextState) {
    if publish {
        update_session_context_status(runtime, session_id, status.clone());
        if let Some(published) = runtime.session_context_statuses.get(session_id) {
            status = published;
        }
    }
    (status, ui_context_state_from_snapshot(session_id, state))
}

pub(super) fn appui_context_status_snapshot_for_session(
    runtime: &ServerRuntime,
    session_id: &SessionKey,
) -> (Option<Value>, Option<UiContextState>) {
    let context = runtime.session_context_statuses.get(session_id);
    let context_state = context
        .as_ref()
        .and_then(|context| context.get("state"))
        .and_then(|state| serde_json::from_value::<UiContextState>(state.clone()).ok());
    (context, context_state)
}

pub(super) async fn appui_context_status_snapshot_for_state(
    state: &Arc<AppState>,
    connection_profile_id: Option<&str>,
    routed_profile_id: Option<&str>,
    session_id: &SessionKey,
) -> (Option<Value>, Option<UiContextState>) {
    // During an active turn, prompt preparation can install and persist a
    // compacted ContextManager generation before the final assistant row is
    // committed. A status read in that window must report the live
    // model-visible generation, not rebuild from the durable user-facing
    // session rows and accidentally overwrite the prompt-time context ledger.
    // A raw id is not a global cache identity: the same wire id may exist
    // under two authenticated profiles. Only structural profile keys may use
    // the process-global context cache; raw ids rebuild from the authorized
    // profile's manager below instead of reading another profile's snapshot.
    let runtime = state.server_runtime();
    if let Some((context, context_state)) = appui_context_status_fast_path(runtime, session_id) {
        return (Some(context), Some(context_state));
    }
    if let Some(sessions) =
        resolve_sessions_for_lookup(state, connection_profile_id, routed_profile_id, session_id)
            .await
    {
        let snapshot_input = {
            let mut sessions_guard = sessions.lock().await;
            if sessions_guard.session_known(session_id) {
                let data_dir = sessions_guard.data_dir();
                sessions_guard
                    .load(session_id)
                    .await
                    .map(|session| (data_dir, session.messages))
            } else {
                None
            }
        };
        if let Some((data_dir, history)) = snapshot_input {
            let (context, context_state) =
                appui_context_inspection_snapshot(runtime, &data_dir, session_id, &history, false);
            return (Some(context), Some(context_state));
        }
    }
    if session_id.profile_id().is_some() {
        appui_context_status_snapshot_for_session(runtime, session_id)
    } else {
        // Never fall back to an unscoped raw cache entry for another profile.
        (None, None)
    }
}

pub(super) fn ui_context_compaction_record_for(
    record: &ContextCompactionRecord,
) -> UiContextCompactionRecord {
    UiContextCompactionRecord {
        compaction_id: record.compaction_id.as_str().to_owned(),
        checkpoint_id: record.checkpoint_id.as_str().to_owned(),
        status: context_recovery_state_string(&record.status),
        policy_id: record.policy_id.clone(),
        trigger: record.trigger.clone(),
        input_generation: record.input_generation,
        output_generation: record.output_generation,
        input_transcript_hash: record.input_transcript_hash.clone(),
        replacement_transcript_hash: record.replacement_transcript_hash.clone(),
        installed_transcript_hash: record.installed_transcript_hash.clone(),
        input_item_count: record.input_item_count,
        retained_count: record.retained_item_ids.len(),
        dropped_count: record.dropped_item_ids.len(),
        summary_item_id: record
            .summary_item_id
            .as_ref()
            .map(|id| id.as_str().to_owned()),
        token_estimate_before: record.token_estimate_before,
        token_estimate_after: record.token_estimate_after,
        error: record.error.clone(),
    }
}

pub(super) fn appui_context_compaction_notification(
    session_id: &SessionKey,
    manager: &ContextManager,
    record: &ContextCompactionRecord,
) -> UiNotification {
    UiNotification::ContextCompactionCompleted(ContextCompactionCompletedEvent {
        session_id: session_id.clone(),
        context_state: ui_context_state_for(session_id, manager),
        compaction: ui_context_compaction_record_for(record),
    })
}

pub(super) fn appui_context_normalization_notification(
    session_id: &SessionKey,
    frame: &PromptFrame,
) -> UiNotification {
    UiNotification::ContextNormalizationReported(ContextNormalizationReportedEvent {
        session_id: session_id.clone(),
        context_state: UiContextState {
            session_id: session_id.clone(),
            thread_id: frame.context_state.thread_id.clone(),
            generation: frame.context_state.generation,
            transcript_hash: frame.context_state.transcript_hash.clone(),
            item_count: frame.context_state.item_count,
            token_estimate: frame.context_state.token_estimate,
            recovery_state: context_recovery_state_string(&frame.context_state.recovery_state),
            last_checkpoint_id: frame
                .context_state
                .last_checkpoint_id
                .as_ref()
                .map(|id| id.as_str().to_owned()),
            last_compaction_id: frame
                .context_state
                .last_compaction_id
                .as_ref()
                .map(|id| id.as_str().to_owned()),
            cache_epoch_id: frame.context_state.cache_epoch_id.clone(),
            last_cache_invalidation_reason: frame
                .context_state
                .last_cache_invalidation_reason
                .clone(),
            semantic_head_id: frame.context_state.semantic_head_id.clone(),
            semantic_head_kind: frame.context_state.semantic_head_kind.clone(),
        },
        normalization: UiContextNormalizationReport {
            generation: frame.report.generation,
            input_transcript_hash: frame.report.input_transcript_hash.clone(),
            output_prompt_hash: frame.report.output_prompt_hash.clone(),
            model_capability_id: frame.report.model_capability_id.clone(),
            prompt_message_count: frame.messages.len(),
            token_estimate: frame.report.token_estimate,
            repaired_count: frame.report.repaired_item_ids.len(),
            dropped_count: frame.report.dropped_item_ids.len(),
            synthetic_count: frame.report.synthetic_item_ids.len(),
            truncated_count: frame.report.truncated_item_ids.len(),
        },
    })
}

pub(super) fn appui_manual_compaction_result(
    session_id: &SessionKey,
    record: &ContextCompactionRecord,
    failure_reason: Option<&str>,
) -> Value {
    let status = match record.status {
        ContextCompactionStatus::Installed => "installed",
        ContextCompactionStatus::Failed => "failed",
    };
    let failed = record.status == ContextCompactionStatus::Failed
        || record.budget_outcome == ContextCompactionBudgetOutcome::RejectedOverBudget;
    let reason = failed.then(|| {
        failure_reason.unwrap_or(match record.budget_outcome {
            ContextCompactionBudgetOutcome::RejectedOverBudget => "rejected_over_budget",
            _ => "compaction_failed",
        })
    });
    serde_json::json!({
        "session_id": session_id.to_string(),
        "compacted": !failed,
        "status": status,
        "reason": reason,
        "input_generation": record.input_generation,
        "output_generation": record.output_generation,
        "token_estimate_before": record.token_estimate_before,
        "token_estimate_after": record.token_estimate_after,
    })
}

pub(super) fn publish_appui_context_status(
    runtime: &ServerRuntime,
    session_id: &SessionKey,
    manager: &ContextManager,
) {
    update_session_context_status(runtime, session_id, appui_context_status_value(manager));
}

pub(super) fn appui_context_compact_threshold_tokens(
    llm_provider: &dyn octos_llm::LlmProvider,
) -> usize {
    octos_agent::compaction::compact_threshold_tokens(llm_provider.context_window())
}

pub(super) fn env_usize(name: &str) -> Option<usize> {
    std::env::var(name)
        .ok()
        .and_then(|raw| raw.trim().parse::<usize>().ok())
}

/// Token budgets shared by every AppUI compaction site for one threshold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct AppUiCompactionBudgets {
    pub(super) target_after: usize,
    pub(super) summary_budget: u32,
    pub(super) semantic_target: usize,
}

pub(super) fn appui_compaction_budgets_for(
    threshold_tokens: usize,
    target_override: Option<usize>,
) -> AppUiCompactionBudgets {
    let threshold_tokens = threshold_tokens.max(1);
    // Keep about the verbatim tail plus one summary, like the local compactor.
    let derived_target = (threshold_tokens * 2 / 3)
        .min(
            octos_agent::compaction::KEEP_RECENT_TOKENS
                + octos_agent::compaction::SUMMARY_BUDGET_TOKENS as usize,
        )
        .max(1);
    let target_after = match target_override {
        Some(requested) if requested >= 1 && requested < threshold_tokens => requested,
        Some(requested) => {
            warn!(
                requested,
                threshold_tokens,
                derived_target,
                "invalid OCTOS_CONTEXT_COMPACT_TARGET_TOKENS: the post-compaction target must be \
                 at least 1 and below the compaction threshold; using the derived target"
            );
            derived_target
        }
        None => derived_target,
    };
    let summary_budget = (target_after / 3)
        .clamp(256, 4096)
        .min(target_after.saturating_sub(1))
        .max(1);
    let semantic_target = target_after
        .saturating_sub(summary_budget)
        .max(target_after / 2)
        .max(1);
    AppUiCompactionBudgets {
        target_after,
        summary_budget: summary_budget as u32,
        semantic_target,
    }
}

/// The compaction threshold left for the transcript once the system prompt
/// and tool declarations (`overhead`) are taken out. With a small context
/// window they can exceed the whole threshold; the transcript still gets up
/// to 1024 tokens, or the summary budget derived from it shrinks to one token.
pub(super) fn transcript_threshold(threshold_tokens: usize, overhead: usize) -> usize {
    let floor = threshold_tokens.clamp(1, 1024);
    threshold_tokens.saturating_sub(overhead).max(floor)
}

#[test]
fn a_large_prompt_overhead_leaves_room_for_a_summary() {
    assert_eq!(transcript_threshold(89_600, 7_200), 82_400);
    assert_eq!(transcript_threshold(500, 900), 500);
    // An 8k window: the threshold is below the overhead.
    let threshold = transcript_threshold(5_600, 7_200);
    assert_eq!(threshold, 1024);
    assert_eq!(
        appui_compaction_budgets_for(threshold, None).summary_budget,
        256
    );
}

pub(super) fn appui_compaction_budgets(threshold_tokens: usize) -> AppUiCompactionBudgets {
    appui_compaction_budgets_for(
        threshold_tokens,
        env_usize("OCTOS_CONTEXT_COMPACT_TARGET_TOKENS"),
    )
}

pub(super) fn appui_semantic_compact_policy(
    trigger: impl Into<String>,
    budgets: AppUiCompactionBudgets,
) -> CompactContextPolicy {
    CompactContextPolicy {
        policy_id: "semantic-boundary-v1".to_owned(),
        trigger: trigger.into(),
        // Reserve room for the summary itself. The newest user request and any
        // open tool interaction remain raw even if they exceed this soft tail
        // target; a long turn's oldest closed tool blocks go to the summary.
        keep_recent_tokens: Some(budgets.semantic_target),
        target_tokens_after_compaction: Some(budgets.target_after),
        ..CompactContextPolicy::default()
    }
}

/// Effective LLM-vs-heuristic decision for a session: the per-session `/context`
/// override if set, else the server `--llm-compaction` default. Read by all
/// three compaction sites (auto pre-turn, auto in-loop, manual `session/compact`).
pub(super) fn session_compaction_llm_enabled(
    profile_id: &str,
    session_id: &SessionKey,
    state: &AppState,
) -> bool {
    state
        .server_runtime()
        .session_compaction_overrides
        .get(profile_id, session_id)
        .unwrap_or(state.llm_compaction)
}

/// Persist a per-session compaction-mode override, scoped to `profile_id`.
pub(super) fn set_session_compaction_llm(
    state: &AppState,
    profile_id: &str,
    session_id: &SessionKey,
    llm: bool,
) {
    state
        .server_runtime()
        .session_compaction_overrides
        .set(profile_id, session_id, llm);
}

/// Effective compaction mode as a wire string (`"llm"` / `"heuristic"`), for the
/// `session/status/read` payload and the `session/compact*` RPC replies so the
/// `/context` menu can render + reflect the current selection.
pub(super) fn session_compaction_mode_str(
    profile_id: &str,
    session_id: &SessionKey,
    state: &AppState,
) -> &'static str {
    if session_compaction_llm_enabled(profile_id, session_id, state) {
        "llm"
    } else {
        "heuristic"
    }
}

/// Produce an LLM-summarization compaction summary for the AppUI path, falling
/// back to the deterministic [`compact_messages`] heuristic whenever the LLM
/// summary errors, times out, or the runtime is unsupported — so it can never
/// break a turn. Only invoked when the `--llm-compaction` serve flag is on
/// (`AppState::llm_compaction`); the flag-off path calls the heuristic directly.
/// Returns the summary and the LLM call's usage (zero for the heuristic).
pub(super) fn appui_compaction_summary(
    llm_provider: &Arc<dyn octos_llm::LlmProvider>,
    frame: &crate::context_manager::PromptFrame,
    budget_tokens: u32,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> (String, octos_llm::TokenUsage) {
    let (summary, usage) = octos_agent::compaction::llm_compaction_summary_with_budget(
        llm_provider,
        &frame.messages,
        budget_tokens,
        std::time::Duration::from_secs(
            octos_agent::compaction::DEFAULT_LLM_COMPACTION_TIMEOUT_SECS,
        ),
        cancel,
    );
    if let Some(summary) = summary {
        return (summary, usage);
    }
    info!(
        compaction_path = "heuristic_fallback",
        budget_tokens, "LLM compaction unavailable, failed, timed out, or returned empty text"
    );
    (frame.compact_summary(budget_tokens), usage)
}

/// Route identity for the prompt-cache epoch: the `ProviderMetadata`
/// `{provider, model}` pair, i.e. the same label the serving lane reports
/// through `provider_metadata_for_index` once a response arrives. Using
/// `provider_name()` here would compare a `label@host` router tag against
/// the untagged metadata label and rotate the epoch on every call.
pub(crate) fn prompt_cache_lane_identity(
    llm_provider: &dyn octos_llm::LlmProvider,
) -> (String, String) {
    let metadata = llm_provider.provider_metadata();
    (metadata.provider, metadata.model)
}

pub(super) fn appui_context_prompt_policy(
    llm_provider: &dyn octos_llm::LlmProvider,
) -> PromptBuildPolicy {
    PromptBuildPolicy {
        include_reasoning: PromptBuildPolicy::reasoning_for_model(llm_provider.model_id()),
        supports_media: true,
        max_prompt_token_estimate: None,
        context_pressure_budget: None,
        strip_reasoning_content: false,
        model_capability_id: format!(
            "{}/{}",
            llm_provider.provider_name(),
            llm_provider.model_id()
        ),
        redact_memory_events: false,
    }
}

/// Threshold-gated compaction body shared by the pre-turn prompt path and the
/// session-open snapshot. Compacts `manager` IN PLACE when its estimate
/// exceeds the provider-derived threshold and returns the lifecycle
/// started/completed notifications describing the pass; empty when the
/// estimate is already under threshold.
pub(super) fn appui_compact_context_if_over_threshold(
    manager: &mut ContextManager,
    session_id: &SessionKey,
    llm_provider: &Arc<dyn octos_llm::LlmProvider>,
    llm_compaction_enabled: bool,
    trigger: &str,
) -> Vec<UiNotification> {
    let threshold = appui_context_compact_threshold_tokens(llm_provider.as_ref());
    let policy = appui_context_prompt_policy(llm_provider.as_ref());
    if !manager.should_auto_compact(threshold, policy.include_reasoning) {
        return Vec::new();
    }
    let budgets = appui_compaction_budgets(threshold);
    let summary_budget = budgets.summary_budget;
    let mut compact_policy = appui_semantic_compact_policy(trigger, budgets);
    compact_policy.include_reasoning_in_budget = policy.include_reasoning;
    if !manager.should_retry_compaction(&compact_policy) {
        return Vec::new();
    }
    let mut lifecycle_notifications = Vec::new();
    // UPCR-2026-026: the started event precedes the (synchronous) pass;
    // clients render the in-progress state from it and must tolerate
    // started/completed arriving in one delivery batch.
    lifecycle_notifications.push(UiNotification::ContextCompactionStarted(
        ContextCompactionStartedEvent {
            session_id: session_id.clone(),
            context_state: ui_context_state_for(session_id, manager),
            trigger: trigger.to_owned(),
            threshold_tokens: threshold,
        },
    ));
    let summary_messages = manager.compaction_input(&compact_policy, &policy);
    if summary_messages.messages.is_empty() {
        let record = manager.record_failed_compaction(
            compact_policy,
            "no closed semantic prefix is safe to compact",
        );
        lifecycle_notifications.push(appui_context_compaction_notification(
            session_id, manager, &record,
        ));
        return lifecycle_notifications;
    }
    let summary = if llm_compaction_enabled {
        appui_compaction_summary(llm_provider, &summary_messages, summary_budget, None).0
    } else {
        summary_messages.compact_summary(summary_budget)
    };
    let record = manager.compact_context(summary, compact_policy);
    info!(
        session = %session_id.0,
        compaction_id = %record.compaction_id.as_str(),
        checkpoint_id = %record.checkpoint_id.as_str(),
        input_generation = record.input_generation,
        output_generation = ?record.output_generation,
        token_estimate_before = record.token_estimate_before,
        token_estimate_after = ?record.token_estimate_after,
        target_tokens_after_compaction = ?record.target_tokens_after_compaction,
        pinned_token_estimate = ?record.pinned_token_estimate,
        budget_outcome = ?record.budget_outcome,
        trigger,
        "appui context manager compact_context finished before model prompt"
    );
    lifecycle_notifications.push(appui_context_compaction_notification(
        session_id, manager, &record,
    ));
    lifecycle_notifications
}

/// Session-open flavor of [`appui_context_inspection_snapshot`]: same
/// load → publish → persist, but first runs the SAME threshold compaction the
/// pre-turn path would run on the next message. Without this, a session whose
/// ledger was REBUILT from a long raw history (legacy/stale/invalid snapshot)
/// publishes an over-window estimate that sits on the client's context gauge
/// from open until the first turn — field report 2026-08-07: a freshly booted
/// serve hydrated a 3k-message session to a 1.17M-token ledger and the TUI
/// read `ctx 1.2M/1M` while idle.
///
/// `llm_provider` is the SAME provider the session's turns resolve (peer lane
/// → profile primary); its `context_window()` derives the threshold. `None`
/// (no materialized session runtime) fails OPEN — publish as-is — because
/// compacting against a guessed default window could destructively
/// over-compact a long-window session's context.
///
/// The compaction here is always the DETERMINISTIC summarizer
/// (`llm_compaction_enabled=false`): `session/open` is an interactive RPC and
/// must not spend an LLM call per session at boot. The returned lifecycle
/// started/completed notifications (empty when nothing compacted) must be
/// appended to the session's ledger BEFORE the open computes its replay head,
/// so the open's own replay delivers them and the client renders the
/// compaction UX — an open-time 1.17M→4K rewrite must not be silent.
pub(super) fn appui_context_open_snapshot(
    runtime: &ServerRuntime,
    data_dir: &Path,
    session_id: &SessionKey,
    history: &[Message],
    llm_provider: Option<&Arc<dyn octos_llm::LlmProvider>>,
    episode_handoff: Option<&crate::conversation_episode::BridgeMemoryContext>,
) -> (Value, UiContextState, Vec<UiNotification>) {
    // While a turn owns the ledger, report its live generation and never
    // compact or persist from disk underneath it. The live check, load,
    // compaction, and persist share the session writer lock.
    let persist_lock = appui_context_persist_lock(runtime, session_id);
    let persist_guard = persist_lock
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if let Some(live) = live_appui_session_context_manager(runtime, session_id) {
        drop(persist_guard);
        let scoped = session_id.profile_id().is_some();
        let (status, state) = appui_context_reports_from_live(runtime, session_id, &live, scoped);
        if !scoped {
            update_session_context_status(runtime, session_id, status.clone());
        }
        return (status, state, Vec::new());
    }
    let _persist_guard = persist_guard;
    let (mut manager, ledger_status) =
        load_or_rebuild_context_manager(data_dir, session_id.to_string(), None, history);
    tracing::debug!(
        session = %session_id.0,
        ledger_status = ?ledger_status,
        "appui context manager loaded for session open"
    );
    let mut lifecycle_notifications = match llm_provider {
        Some(provider) => appui_compact_context_if_over_threshold(
            &mut manager,
            session_id,
            provider,
            false,
            "appui_open",
        ),
        None => Vec::new(),
    };
    let (mut status, mut state) = appui_context_reports(runtime, session_id, &manager, true);
    // Rewriting the snapshot costs a full serialize + fsync of a ledger that
    // reaches tens of MB on a long session. A ledger that loaded clean, took
    // no compaction and learned nothing new is byte-identical to what is
    // already on disk, so opening a Session does not rewrite it.
    let snapshot_is_worth_writing = ledger_status
        != crate::context_manager::ContextLedgerLoadStatus::Loaded
        || !lifecycle_notifications.is_empty()
        || manager.snapshot_repaired();
    if snapshot_is_worth_writing
        && let Err(error) =
            persist_context_manager_snapshot(data_dir, &session_id.to_string(), &manager)
    {
        warn!(
            session = %session_id.0,
            error = %error,
            "failed to persist appui context manager open snapshot"
        );
        if !lifecycle_notifications.is_empty() {
            status = appui_mark_compaction_persistence_failed(
                runtime,
                data_dir,
                session_id,
                &mut manager,
                &mut lifecycle_notifications,
                "open_snapshot",
                &error,
            );
            state = ui_context_state_for(session_id, &manager);
        }
    }
    if let Some(handoff) = episode_handoff {
        crate::conversation_episode::handoff_conversation_episode_from_manager(
            &manager,
            session_id,
            &handoff.profile_id,
            &handoff.workspace_root,
            &handoff.memory,
            handoff.memory_enabled,
            &handoff.embedder,
            &handoff.recall,
            true,
        );
    }
    (status, state, lifecycle_notifications)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn appui_context_history_for_agent(
    runtime: &ServerRuntime,
    data_dir: &Path,
    session_id: &SessionKey,
    history: &[Message],
    llm_provider: &Arc<dyn octos_llm::LlmProvider>,
    llm_compaction_enabled: bool,
    trigger: &str,
    episode_handoff: Option<&crate::conversation_episode::BridgeMemoryContext>,
) -> (
    Vec<Message>,
    Arc<StdMutex<ContextManager>>,
    Vec<UiNotification>,
    AppUiSessionContextRegistration,
) {
    // Load, optional compaction, persistence, and publication as the live
    // manager are one writer-locked operation for this session.
    let persist_lock = appui_context_persist_lock(runtime, session_id);
    let persist_guard = persist_lock
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let (mut manager, ledger_status) =
        load_or_rebuild_context_manager(data_dir, session_id.to_string(), None, history);
    tracing::debug!(
        session = %session_id.0,
        ledger_status = ?ledger_status,
        "appui context manager loaded for turn"
    );
    let policy = appui_context_prompt_policy(llm_provider.as_ref());
    let mut lifecycle_notifications = appui_compact_context_if_over_threshold(
        &mut manager,
        session_id,
        llm_provider,
        llm_compaction_enabled,
        trigger,
    );
    publish_appui_context_status(runtime, session_id, &manager);
    if let Err(error) =
        persist_context_manager_snapshot(data_dir, &session_id.to_string(), &manager)
    {
        warn!(
            session = %session_id.0,
            error = %error,
            "failed to persist appui context manager snapshot"
        );
        if !lifecycle_notifications.is_empty() {
            appui_mark_compaction_persistence_failed(
                runtime,
                data_dir,
                session_id,
                &mut manager,
                &mut lifecycle_notifications,
                "pre_turn_snapshot",
                &error,
            );
        }
    }
    // #1620: the pre-turn producer can install the session's first
    // compaction before the in-loop bridge exists. Hand it off AFTER the
    // snapshot outcome is known; the helper accepts only Installed records.
    if let Some(handoff) = episode_handoff {
        crate::conversation_episode::handoff_conversation_episode_from_manager(
            &manager,
            session_id,
            &handoff.profile_id,
            &handoff.workspace_root,
            &handoff.memory,
            handoff.memory_enabled,
            &handoff.embedder,
            &handoff.recall,
            true,
        );
    }
    let frame = manager.for_prompt(&policy);
    lifecycle_notifications.push(appui_context_normalization_notification(session_id, &frame));
    let manager = Arc::new(StdMutex::new(manager));
    let registration = register_appui_session_context_manager(runtime, session_id, &manager);
    drop(persist_guard);
    (
        frame.messages,
        manager,
        lifecycle_notifications,
        registration,
    )
}

/// Append model-visible runtime facts after durable conversation history and
/// re-project the prompt. These events intentionally bypass the canonical
/// chat transcript (they are wake/snapshot metadata, not user-authored chat
/// rows) but remain durable in the ContextManager v2 snapshot.
pub(super) struct TailContextEvent {
    pub(super) kind: ContextEventKind,
    pub(super) label: &'static str,
    pub(super) content: String,
    /// None for one-shot notices; Some for snapshots whose empty initial
    /// state adds no information. A later clearing snapshot is still recorded.
    pub(super) snapshot_is_empty: Option<bool>,
}

impl From<(ContextEventKind, &'static str, String)> for TailContextEvent {
    fn from((kind, label, content): (ContextEventKind, &'static str, String)) -> Self {
        Self {
            kind,
            label,
            content,
            snapshot_is_empty: None,
        }
    }
}

pub(super) fn appui_append_tail_context_events(
    runtime: &ServerRuntime,
    data_dir: &Path,
    session_id: &SessionKey,
    llm_provider: &Arc<dyn octos_llm::LlmProvider>,
    context_manager: &Arc<StdMutex<ContextManager>>,
    history: &mut Vec<Message>,
    events: Vec<TailContextEvent>,
) {
    if events.is_empty() {
        return;
    }
    let mut manager = context_manager
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let mut appended = 0usize;
    for event in events {
        let recorded = match event.snapshot_is_empty {
            Some(empty) => {
                manager.record_context_snapshot(event.kind, event.label, event.content, empty)
            }
            None => manager.record_context_event(event.kind, event.label, event.content),
        };
        appended += usize::from(recorded.is_some());
    }
    if appended == 0 {
        return;
    }

    *history = manager
        .for_prompt(&appui_context_prompt_policy(llm_provider.as_ref()))
        .messages;
    publish_appui_context_status(runtime, session_id, &manager);
    if let Err(error) = persist_appui_context_snapshot(runtime, data_dir, session_id, &manager) {
        warn!(
            session = %session_id.0,
            error = %error,
            "failed to persist appui tail context events"
        );
    }
    tracing::debug!(
        session = %session_id.0,
        appended,
        "appui appended volatile runtime context at the prompt tail"
    );
}

/// Force a context-compaction pass on a session's ledger, bypassing the
/// auto-compaction threshold. Powers the manual `session/compact` UI method.
///
/// Mirrors the pre-turn path [`appui_context_history_for_agent`] but always runs
/// the compaction body (no `token_estimate > threshold` gate). Returns the
/// lifecycle notifications to emit (`ContextCompactionStarted` + `Completed`)
/// and a small result value (`token_estimate` before/after) for the RPC reply.
/// Snapshot persistence is part of the RPC transaction: an unwritten snapshot
/// is an error, not an installed result or a successful lifecycle completion.
pub(super) fn appui_force_compact_context(
    runtime: &ServerRuntime,
    data_dir: &Path,
    session_id: &SessionKey,
    history: &[Message],
    llm_provider: &Arc<dyn octos_llm::LlmProvider>,
    llm_compaction_enabled: bool,
) -> Result<(Vec<UiNotification>, serde_json::Value), RpcError> {
    const TRIGGER: &str = "appui_manual_compact";
    // The caller holds the session writer lock across its live-turn check and
    // this load → compact → persist sequence.
    let (mut manager, ledger_status) =
        load_or_rebuild_context_manager(data_dir, session_id.to_string(), None, history);
    tracing::debug!(
        session = %session_id.0,
        ledger_status = ?ledger_status,
        "appui context manager loaded for manual compaction"
    );
    let threshold = appui_context_compact_threshold_tokens(llm_provider.as_ref());
    let policy = appui_context_prompt_policy(llm_provider.as_ref());
    let mut lifecycle_notifications = Vec::new();
    // Forced: unlike the pre-turn path there is no `token_estimate > threshold`
    // gate — the user explicitly asked to compact now.
    lifecycle_notifications.push(UiNotification::ContextCompactionStarted(
        ContextCompactionStartedEvent {
            session_id: session_id.clone(),
            context_state: ui_context_state_for(session_id, &manager),
            trigger: TRIGGER.to_owned(),
            threshold_tokens: threshold,
        },
    ));
    let budgets = appui_compaction_budgets(threshold);
    let summary_budget = budgets.summary_budget;
    let compact_policy = appui_semantic_compact_policy(TRIGGER, budgets);
    let summary_messages = manager.compaction_input(&compact_policy, &policy);
    if summary_messages.messages.is_empty() {
        let record = manager.record_failed_compaction(
            compact_policy,
            "no closed semantic prefix is safe to compact",
        );
        lifecycle_notifications.push(appui_context_compaction_notification(
            session_id, &manager, &record,
        ));
        let result =
            appui_manual_compaction_result(session_id, &record, Some("no_safe_semantic_boundary"));
        persist_context_manager_snapshot(data_dir, &session_id.to_string(), &manager).map_err(
            |error| {
                appui_manual_compaction_persistence_error(
                    data_dir,
                    session_id,
                    &error,
                    record.error.as_deref(),
                )
            },
        )?;
        publish_appui_context_status(runtime, session_id, &manager);
        return Ok((lifecycle_notifications, result));
    }
    let summary = if llm_compaction_enabled {
        appui_compaction_summary(llm_provider, &summary_messages, summary_budget, None).0
    } else {
        summary_messages.compact_summary(summary_budget)
    };
    let record = manager.compact_context(summary, compact_policy);
    info!(
        session = %session_id.0,
        compaction_id = %record.compaction_id.as_str(),
        token_estimate_before = record.token_estimate_before,
        token_estimate_after = ?record.token_estimate_after,
        target_tokens_after_compaction = ?record.target_tokens_after_compaction,
        pinned_token_estimate = ?record.pinned_token_estimate,
        budget_outcome = ?record.budget_outcome,
        trigger = TRIGGER,
        "appui manual compact_context finished"
    );
    let result = appui_manual_compaction_result(session_id, &record, None);
    lifecycle_notifications.push(appui_context_compaction_notification(
        session_id, &manager, &record,
    ));
    persist_context_manager_snapshot(data_dir, &session_id.to_string(), &manager).map_err(
        |error| {
            appui_manual_compaction_persistence_error(
                data_dir,
                session_id,
                &error,
                record.error.as_deref(),
            )
        },
    )?;
    publish_appui_context_status(runtime, session_id, &manager);
    Ok((lifecycle_notifications, result))
}

pub(super) fn appui_manual_compact_session(
    runtime: &ServerRuntime,
    data_dir: &Path,
    session_id: &SessionKey,
    history: &[Message],
    llm_provider: &Arc<dyn octos_llm::LlmProvider>,
    llm_compaction_enabled: bool,
) -> Result<(Vec<UiNotification>, serde_json::Value), RpcError> {
    let persist_lock = appui_context_persist_lock(runtime, session_id);
    let _persist_guard = persist_lock
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if live_appui_session_context_manager(runtime, session_id).is_some() {
        return Err(RpcError::invalid_request(format!(
            "session {} has an active turn; context compaction is deferred until the turn completes",
            session_id.0
        ))
        .with_data(serde_json::json!({
            "kind": "compaction_deferred_active_turn",
            "session_id": session_id.to_string(),
        })));
    }
    appui_force_compact_context(
        runtime,
        data_dir,
        session_id,
        history,
        llm_provider,
        llm_compaction_enabled,
    )
}

/// Shared profile-id resolution for `session/compact` and
/// `session/compact/mode/set`: enforces connection scope via
/// `raw_scoped_llm_profile_id` and, for an unscoped connection passing a raw
/// (unprefixed) session ID without an explicit `profile_id`, consults
/// `state.server_runtime().session_open_profiles` so both RPCs target the same
/// profile.
pub(super) fn resolve_session_compact_profile_id(
    state: &AppState,
    params_profile_id: Option<String>,
    session_id: &SessionKey,
    connection_profile_id: Option<&str>,
) -> Result<String, RpcError> {
    let authorized_profile_id = raw_scoped_llm_profile_id(
        params_profile_id.clone(),
        Some(session_id),
        connection_profile_id,
    )?;
    if connection_profile_id.is_none()
        && authorized_profile_id == MAIN_PROFILE_ID
        && nonempty(params_profile_id).is_none()
        && session_id.profile_id().is_none()
    {
        Ok(state
            .server_runtime()
            .session_open_profiles
            .lookup(session_id)
            .unwrap_or(authorized_profile_id))
    } else {
        Ok(authorized_profile_id)
    }
}

/// `session/compact/mode/set`: set the per-session compaction-mode override
/// from the `/context` menu. Params `{ session_id, mode: "llm" | "heuristic" }`.
/// The override wins over the server `--llm-compaction` default for BOTH the
/// automatic compaction and manual `session/compact`.
pub(super) fn handle_session_compact_mode_set(
    state: &Arc<AppState>,
    connection_profile_id: Option<&str>,
    request: &RpcRequest<Value>,
) -> Result<Value, RpcError> {
    let params: RawProfileParams = parse_raw_params(request)?;
    let Some(session_id) = params.session_id.clone() else {
        return Err(RpcError::invalid_params("session_id is required"));
    };
    let profile_id = resolve_session_compact_profile_id(
        state,
        params.profile_id,
        &session_id,
        connection_profile_id,
    )?;
    let llm = match request.params.get("mode").and_then(Value::as_str) {
        Some("llm") => true,
        Some("heuristic") => false,
        _ => {
            return Err(RpcError::invalid_params(
                "mode is required and must be \"llm\" or \"heuristic\"",
            ));
        }
    };
    set_session_compaction_llm(state, &profile_id, &session_id, llm);
    Ok(json!({
        "session_id": session_id,
        "mode": session_compaction_mode_str(&profile_id, &session_id, state),
    }))
}

/// `session/compact`: force a context-compaction pass on an open session,
/// bypassing the auto-compaction threshold (powers the manual `/compact`
/// command). Resolves the already-open session runtime — a cache hit for the
/// active session — mirroring [`tool_status_list_result`]'s resolution, then
/// runs [`appui_force_compact_context`] and emits its lifecycle notifications
/// so clients render the compaction the same way they do the automatic pass.
pub(super) async fn handle_session_compact(
    ws: &WsConnection,
    state: &Arc<AppState>,
    ledger: &Arc<UiProtocolLedger>,
    features: ConnectionUiFeatures,
    connection_profile_id: Option<&str>,
    request: &RpcRequest<Value>,
) -> Result<Value, RpcError> {
    let params: RawProfileParams = parse_raw_params(request)?;
    let Some(session_id) = params.session_id.clone() else {
        return Err(RpcError::invalid_params("session_id is required"));
    };
    let profile_id = resolve_session_compact_profile_id(
        state,
        params.profile_id,
        &session_id,
        connection_profile_id,
    )?;
    let Some(profile_runtime) = ensure_session_profile_runtime(state, Some(&profile_id)).await?
    else {
        return Err(runtime_unavailable_error(format!(
            "no runtime for profile {profile_id}; cannot compact session {session_id}"
        )));
    };
    // Epoch BEFORE permission resolution (codex #1639). For an already-open
    // session this is a cache hit that returns the existing runtime.
    let permissions_epoch = state.session_cache.session_generation(&session_id);
    let permissions =
        effective_permissions_for_session(state, &session_id, Some(&profile_id)).await?;
    let workspace_hint = state
        .server_runtime()
        .session_workspaces
        .runtime_hint(&profile_id, &session_id);
    let session_runtime = state
        .session_cache
        .get_or_init_with_permissions(
            &profile_runtime,
            session_id.clone(),
            workspace_hint,
            permissions,
            permissions_epoch,
        )
        .await
        .map_err(|error| {
            runtime_unavailable_error(format!("failed to resolve session runtime: {error}"))
        })?;

    let llm_provider = session_llm_provider_for(&session_id, &session_runtime);
    // #1666: the per-project ledger lives under `sessions_root`, not
    // `profile.data_dir` — the forced path must touch the SAME ledger the
    // pre-turn path uses.
    let data_dir = session_runtime.sessions_root.clone();
    let history: Vec<Message> = {
        let mut sessions = session_runtime.sessions.lock().await;
        let session = sessions.get_or_create(&session_id).await;
        // Forced compaction has the same source-of-truth requirement as turn
        // start: a bounded tail cannot prove that a persisted ledger covers
        // the canonical session head.
        session.messages.clone()
    };

    let (notifications, result) = appui_manual_compact_session(
        state.server_runtime(),
        &data_dir,
        &session_id,
        &history,
        &llm_provider,
        session_compaction_llm_enabled(&profile_id, &session_id, state),
    )?;
    emit_session_compact_notifications(ws, ledger, features, notifications)?;
    Ok(result)
}

#[derive(Clone)]
pub(super) struct AppUiLoopPromptScratch {
    pub(super) manager: ContextManager,
    pub(super) observed_messages: usize,
    /// Cached runtime System captured at TurnStart. Reused on every
    /// `Iteration` phase within the same turn so the merge logic does
    /// not re-capture an already-merged `messages[0]` (which would
    /// duplicate the compaction summary content on each iteration).
    /// Cleared/replaced when a new TurnStart phase fires.
    pub(super) runtime_system: Option<Message>,
    /// Highest durable source sequence absorbed from the canonical manager.
    /// Non-external rows committed by a concurrent mid-turn path after this
    /// watermark are adopted before the next prompt projection and before
    /// scratch copyback; `external_record` rows are deferred from the scratch
    /// entirely (UPCR-2026-042) and re-folded into canonical at copyback.
    pub(super) source_watermark: Option<usize>,
    /// Token estimate last pushed to the client as `context/state_reported`
    /// this turn (`context.state.v1`). `None` until the first report, so a
    /// fresh turn always reports once.
    pub(super) last_reported_token_estimate: Option<usize>,
    /// Escalated context-pressure tier after `PromptContextPhase::Retry`
    /// recoveries in this turn. Sticky across subsequent `Iteration` projections
    /// so `loop_runner`'s `Retry -> continue -> Iteration` bounce (and later
    /// tool iterations of the same overflowing turn) cannot re-inflate the
    /// prompt back above the provider window.
    pub(super) retry_pressure_level: u8,
}

/// Minimum movement of the token estimate before another
/// `context/state_reported` is pushed: 2% of the compaction threshold, never
/// below 1024 tokens. Keeps the stream to a few dozen events over a long turn
/// instead of one per iteration.
pub(super) fn context_state_report_step(threshold_tokens: usize) -> usize {
    (threshold_tokens / 50).max(1024)
}

/// Default per-turn history budget (tokens) for the model prompt on a voice
/// turn. Caps ONLY the outgoing projection the model sees — the persisted
/// transcript is untouched — so older turns are trimmed (recent-first kept,
/// any compaction summary preserved) to keep the spoken-turn prefill small.
/// Override via `OCTOS_VOICE_MAX_PROMPT_TOKENS`.
pub(super) const VOICE_TURN_MAX_PROMPT_TOKENS: usize = 8000;

/// Delivery hook for mid-turn (in-loop) compaction lifecycle notifications.
/// Captures the turn's `WsConnection` + ledger + negotiated features so the
/// (sync) bridge can reach the client without owning connection state.
pub(super) type ContextLifecycleNotify = Arc<dyn Fn(UiNotification) + Send + Sync>;

pub(super) struct AppUiPromptContextBridge {
    pub(super) server_runtime: Arc<ServerRuntime>,
    pub(super) session_id: SessionKey,
    pub(super) data_dir: PathBuf,
    pub(super) context_manager: Arc<StdMutex<ContextManager>>,
    pub(super) scratch: StdMutex<Option<AppUiLoopPromptScratch>>,
    /// When true, the outgoing model prompt is capped at
    /// [`VOICE_TURN_MAX_PROMPT_TOKENS`] (see [`Self::outgoing_prompt_policy`]).
    pub(super) voice_turn: bool,
    /// UPCR-2026-026 follow-up: the in-loop compaction pass previously ran
    /// SILENTLY (tracing + passive status store only), so a session whose
    /// context fills mid-turn never surfaced any compaction UX — and the
    /// compacted snapshot it persisted then starved the pre-turn (emitting)
    /// site forever. When set, the threshold block in
    /// [`Self::prepare_prompt`] emits `ContextCompactionStarted`/`Completed`
    /// through this hook. `None` in tests and paths without a client.
    pub(super) context_lifecycle_notify: Option<ContextLifecycleNotify>,
    /// `context.state.v1` negotiated: [`Self::prepare_prompt`] also pushes
    /// `context/state_reported` through the lifecycle hook as the estimate
    /// moves. Off unless the client asked, since it is a new notification kind.
    pub(super) context_state_updates: bool,
    /// Provider for the OPT-IN LLM-summarization compaction path
    /// (`--llm-compaction` serve flag). `None` = heuristic only (also the
    /// fallback whenever an LLM summary fails, and the flag-off state). Set on
    /// the per-turn bridge only when the flag is on; child/spawn bridges leave
    /// it `None`.
    pub(super) llm_compaction_provider: Option<Arc<dyn octos_llm::LlmProvider>>,
    pub(super) token_estimation_provider: Option<Arc<dyn octos_llm::LlmProvider>>,
    pub(super) token_estimation_tools: Vec<octos_llm::ToolSpec>,
    /// UPCR-2026-035: render earlier `memory_update` context events as "no
    /// memory" in the outgoing prompt (a turn without the app's context).
    pub(super) redact_memory_events: bool,
    /// UPCR-2026-034: a prompt-only message (the other lane's recent turns,
    /// read-only) put in front of the turn's own prompt on every model call
    /// of the turn. It is added AFTER the context manager projected the
    /// prompt and is never recorded, so it reaches neither the transcript
    /// nor the context ledger.
    pub(super) ephemeral_block: Option<Message>,
    /// The turn's own prompt row (the last user row at `TurnStart`), before
    /// which [`Self::ephemeral_block`] goes.
    pub(super) ephemeral_anchor: StdMutex<Option<Message>>,
    /// #1620: session memory wiring for the once-per-session Conversation
    /// episode handoff after an installed compaction. `None` disables the
    /// handoff (child/spawn bridges, tests without memory).
    pub(super) episode_handoff: Option<crate::conversation_episode::BridgeMemoryContext>,
    /// In-loop summary-call usage, until the agent counts it in the turn.
    pub(super) compaction_usage: StdMutex<octos_llm::TokenUsage>,
}

impl AppUiPromptContextBridge {
    pub(super) fn new(
        server_runtime: Arc<ServerRuntime>,
        session_id: SessionKey,
        data_dir: PathBuf,
        context_manager: Arc<StdMutex<ContextManager>>,
        voice_turn: bool,
    ) -> Self {
        Self {
            server_runtime,
            session_id,
            data_dir,
            context_manager,
            scratch: StdMutex::new(None),
            voice_turn,
            context_lifecycle_notify: None,
            context_state_updates: false,
            llm_compaction_provider: None,
            token_estimation_provider: None,
            token_estimation_tools: Vec::new(),
            redact_memory_events: false,
            ephemeral_block: None,
            ephemeral_anchor: StdMutex::new(None),
            episode_handoff: None,
            compaction_usage: StdMutex::default(),
        }
    }

    pub(super) fn with_episode_handoff(
        mut self,
        context: crate::conversation_episode::BridgeMemoryContext,
    ) -> Self {
        self.episode_handoff = Some(context);
        self
    }

    pub(super) fn with_redacted_memory_events(mut self, redact: bool) -> Self {
        self.redact_memory_events = redact;
        self
    }

    pub(super) fn with_ephemeral_block(mut self, block: Option<Message>) -> Self {
        self.ephemeral_block = block;
        self
    }

    /// Put the prompt-only block in front of the turn's own prompt row in
    /// the outgoing `messages` (after that row was projected). Skipped when
    /// the row is no longer in the prompt.
    pub(super) fn insert_ephemeral_block(&self, messages: &mut Vec<Message>) {
        let Some(block) = &self.ephemeral_block else {
            return;
        };
        let anchor = self
            .ephemeral_anchor
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let Some(anchor) = anchor.as_ref() else {
            return;
        };
        if let Some(index) = messages
            .iter()
            .rposition(|message| prompt_message_matches(message, anchor))
        {
            messages.insert(index, block.clone());
        }
    }

    pub(super) fn with_context_lifecycle_notify(mut self, notify: ContextLifecycleNotify) -> Self {
        self.context_lifecycle_notify = Some(notify);
        self
    }

    pub(super) fn with_context_state_updates(mut self, enabled: bool) -> Self {
        self.context_state_updates = enabled;
        self
    }

    pub(super) fn with_token_estimation_provider(
        mut self,
        provider: Arc<dyn octos_llm::LlmProvider>,
        tools: Vec<octos_llm::ToolSpec>,
    ) -> Self {
        self.token_estimation_provider = Some(provider);
        self.token_estimation_tools = tools;
        self
    }

    pub(super) fn with_llm_compaction_provider(
        mut self,
        provider: Arc<dyn octos_llm::LlmProvider>,
    ) -> Self {
        self.llm_compaction_provider = Some(provider);
        self
    }

    /// Voice-turn history budget (tokens), env-overridable.
    pub(super) fn voice_prompt_budget() -> usize {
        std::env::var("OCTOS_VOICE_MAX_PROMPT_TOKENS")
            .ok()
            .and_then(|raw| raw.parse::<usize>().ok())
            .unwrap_or(VOICE_TURN_MAX_PROMPT_TOKENS)
    }

    /// Policy for the FINAL outgoing projection (`for_prompt`) sent to the
    /// model. Identical to [`Self::prompt_policy`] except that voice turns add
    /// a `max_prompt_token_estimate` cap. Kept separate from `prompt_policy`
    /// because the coverage/record and compaction passes MUST run uncapped —
    /// capping their `for_prompt` view would make the manager treat trimmed-off
    /// older messages as "not covered" and re-record them, duplicating the
    /// persisted transcript.
    pub(super) fn outgoing_prompt_policy(
        &self,
        request: &PromptContextRequest,
    ) -> PromptBuildPolicy {
        let mut policy = Self::prompt_policy(request);
        policy.redact_memory_events = self.redact_memory_events;
        if self.voice_turn {
            policy.max_prompt_token_estimate = Some(Self::voice_prompt_budget());
        }
        policy
    }

    pub(super) fn threshold_tokens(request: &PromptContextRequest) -> usize {
        octos_agent::compaction::compact_threshold_tokens(request.context_window)
    }

    pub(super) fn prompt_policy(request: &PromptContextRequest) -> PromptBuildPolicy {
        PromptBuildPolicy {
            include_reasoning: PromptBuildPolicy::reasoning_for_model(&request.model_id),
            supports_media: true,
            max_prompt_token_estimate: None,
            context_pressure_budget: None,
            strip_reasoning_content: false,
            model_capability_id: format!("{}/{}", request.provider_name, request.model_id),
            redact_memory_events: false,
        }
    }

    pub(super) fn adopt_canonical_source_rows(
        &self,
        scratch: &mut AppUiLoopPromptScratch,
        canonical: &ContextManager,
    ) -> usize {
        // UPCR-2026-042: external records are deferred from the in-flight
        // turn — adoption skips them so a row appended mid-turn cannot reach
        // this turn's next model request. The copy-back below re-folds them
        // into canonical instead.
        let adopted = scratch
            .manager
            .adopt_source_items_except_event_kind(canonical, EXTERNAL_RECORD_EVENT_KIND);
        scratch.source_watermark = scratch
            .source_watermark
            .max(canonical.source_high_watermark());
        if !adopted.is_empty() {
            debug!(
                session = %self.session_id.0,
                adopted = adopted.len(),
                source_watermark = ?scratch.source_watermark,
                "appui scratch adopted mid-turn canonical context rows"
            );
        }
        adopted.len()
    }
}

impl PromptContextManager for AppUiPromptContextBridge {
    fn take_compaction_usage(&self) -> octos_llm::TokenUsage {
        std::mem::take(
            &mut *self
                .compaction_usage
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
        )
    }

    fn prepare_prompt(
        &self,
        request: PromptContextRequest,
        messages: &mut Vec<Message>,
    ) -> Result<PromptContextReport, String> {
        let messages_before = messages.len();
        let policy = Self::prompt_policy(&request);
        let mut scratch_guard = self
            .scratch
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if request.phase == PromptContextPhase::TurnStart && self.ephemeral_block.is_some() {
            *self
                .ephemeral_anchor
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = messages
                .iter()
                .rev()
                .find(|message| message.role == MessageRole::User)
                .cloned();
        }
        if request.phase == PromptContextPhase::TurnStart || scratch_guard.is_none() {
            let mut manager = self
                .context_manager
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            record_prompt_messages_not_covered_by_context(&mut manager, &policy, messages);
            let source_watermark = manager.source_high_watermark();
            *scratch_guard = Some(AppUiLoopPromptScratch {
                manager,
                observed_messages: messages.len(),
                runtime_system: None,
                source_watermark,
                last_reported_token_estimate: None,
                retry_pressure_level: 0,
            });
        }
        let scratch = scratch_guard
            .as_mut()
            .ok_or_else(|| "appui prompt context scratch was not initialized".to_string())?;
        if request.phase != PromptContextPhase::TurnStart
            && scratch.observed_messages < messages.len()
        {
            for message in messages.iter().skip(scratch.observed_messages) {
                scratch.manager.record_message(message);
            }
        } else if scratch.observed_messages > messages.len() {
            scratch.observed_messages = messages.len();
        }
        // Absorb durable rows committed since the last sync after recording
        // loop-local messages, allowing a durable twin to stamp an in-flight
        // row instead of being duplicated.
        {
            let canonical = self
                .context_manager
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            self.adopt_canonical_source_rows(scratch, &canonical);
        }

        // Runtime instructions and tool declarations are outside the transcript
        // ledger but still consume the model's context window.
        let overhead = self
            .token_estimation_provider
            .as_ref()
            .map_or(0, |provider| {
                let system = scratch.runtime_system.as_ref().or_else(|| {
                    messages
                        .first()
                        .filter(|message| message.role == MessageRole::System)
                });
                provider.estimate_request_tokens(
                    &system.into_iter().cloned().collect::<Vec<_>>(),
                    &self.token_estimation_tools,
                ) as usize
            });
        let threshold = transcript_threshold(Self::threshold_tokens(&request), overhead);
        let mut compaction_performed = false;
        let mut compaction_attempted = false;
        // UPCR-2026-026 follow-up: surface the MID-TURN pass to the client.
        // This is where compaction actually happens for a session whose
        // context fills during a long (multi-agent) turn — and the compacted
        // snapshot persisted below starves the pre-turn (emitting) site, so
        // without these events the user never sees any compaction UX at all.
        // Events are COLLECTED here and emitted only after `scratch_guard`
        // drops (codex round-2): on the stdio transport the delivery path can
        // block on a bounded SyncSender under backpressure, and a blocking
        // send while holding the scratch mutex would stall the bridge.
        let is_retry = request.phase == PromptContextPhase::Retry;
        if is_retry {
            scratch.retry_pressure_level = scratch.retry_pressure_level.saturating_add(1);
        }
        let mut lifecycle_events: Vec<UiNotification> = Vec::new();
        let over_threshold = scratch
            .manager
            .should_auto_compact(threshold, policy.include_reasoning);
        let compaction_pass = if over_threshold || is_retry {
            let effective_threshold = if is_retry {
                let current_est = scratch
                    .manager
                    .token_estimate_for_reasoning(policy.include_reasoning);
                threshold.min(current_est.saturating_mul(3) / 4).max(1)
            } else {
                threshold
            };
            let budgets = appui_compaction_budgets(effective_threshold);
            let trigger = format!("agent_loop:{}", request.phase.as_str());
            let mut compact_policy = appui_semantic_compact_policy(trigger.clone(), budgets);
            compact_policy.include_reasoning_in_budget = policy.include_reasoning;
            if is_retry {
                compact_policy.keep_recent_tokens = compact_policy
                    .keep_recent_tokens
                    .map(|keep| (keep / 2).max(1024));
                compact_policy.keep_recent_items = compact_policy.keep_recent_items.min(2);
            }
            let can_compact = scratch.manager.should_retry_compaction(&compact_policy)
                && (over_threshold
                    || !scratch
                        .manager
                        .compaction_input(&compact_policy, &policy)
                        .messages
                        .is_empty());
            can_compact.then_some((trigger, budgets.summary_budget, compact_policy))
        } else {
            None
        };
        if let Some((trigger, summary_budget, compact_policy)) = compaction_pass {
            compaction_attempted = true;
            if self.context_lifecycle_notify.is_some() {
                lifecycle_events.push(UiNotification::ContextCompactionStarted(
                    ContextCompactionStartedEvent {
                        session_id: self.session_id.clone(),
                        context_state: ui_context_state_for(&self.session_id, &scratch.manager),
                        trigger: trigger.clone(),
                        threshold_tokens: Self::threshold_tokens(&request),
                    },
                ));
            }
            let summary_messages = scratch.manager.compaction_input(&compact_policy, &policy);
            let record = if summary_messages.messages.is_empty() {
                scratch.manager.record_failed_compaction(
                    compact_policy,
                    "no closed semantic prefix is safe to compact",
                )
            } else {
                let summary = match &self.llm_compaction_provider {
                    Some(provider) => {
                        let (summary, usage) = appui_compaction_summary(
                            provider,
                            &summary_messages,
                            summary_budget,
                            request.cancel.as_ref(),
                        );
                        octos_agent::compaction::add_token_usage(
                            &mut self
                                .compaction_usage
                                .lock()
                                .unwrap_or_else(|error| error.into_inner()),
                            &usage,
                        );
                        summary
                    }
                    None => summary_messages.compact_summary(summary_budget),
                };
                let record = scratch.manager.compact_context(summary, compact_policy);
                compaction_performed = record.output_generation.is_some();
                record
            };
            if self.context_lifecycle_notify.is_some() {
                lifecycle_events.push(appui_context_compaction_notification(
                    &self.session_id,
                    &scratch.manager,
                    &record,
                ));
            }
            info!(
                session = %self.session_id.0,
                compaction_mode = if self.llm_compaction_provider.is_some() { "llm" } else { "heuristic" },
                phase = request.phase.as_str(),
                iteration = request.iteration,
                compaction_id = %record.compaction_id.as_str(),
                checkpoint_id = %record.checkpoint_id.as_str(),
                token_estimate_before = record.token_estimate_before,
                token_estimate_after = ?record.token_estimate_after,
                target_tokens_after_compaction = ?record.target_tokens_after_compaction,
                pinned_token_estimate = ?record.pinned_token_estimate,
                budget_outcome = ?record.budget_outcome,
                status = ?record.status,
                "appui context manager semantic compaction finished for in-loop model prompt"
            );
            publish_appui_context_status(&self.server_runtime, &self.session_id, &scratch.manager);
        }

        // Capture the caller's runtime System ONCE per turn at
        // TurnStart, then reuse across iterations. Pre-fix the bridge
        // re-captured `messages[0]` on every iteration, but after the
        // first in-place merge `messages[0]` already contained
        // `runtime + compaction_summary`. Re-capturing that on the
        // next iteration and merging again with a fresh frame summary
        // duplicated the summary. The TurnStart cache holds the
        // original, untainted runtime System for the rest of the turn.
        if request.phase == PromptContextPhase::TurnStart {
            scratch.runtime_system = messages
                .first()
                .filter(|m| m.role == MessageRole::System)
                .cloned();
        }
        let runtime_system = scratch.runtime_system.clone();
        // Project the OUTGOING prompt with the (possibly voice-capped) policy.
        // `policy` above stays uncapped for the record/coverage/compaction
        // passes so the persisted transcript is never re-recorded from a
        // trimmed view.
        let mut out_policy = self.outgoing_prompt_policy(&request);
        // Compaction cannot summarize the pinned tail of a long tool loop;
        // keep the outgoing request inside the provider window regardless.
        // After a `ContextOverflow` retry in this turn, progressively tighten
        // the outgoing budget and drop historical `reasoning_content` across
        // both the `Retry` call and subsequent `Iteration` projections.
        let pressure_numerator = match scratch.retry_pressure_level {
            0 => APPUI_CONTEXT_PRESSURE_NUMERATOR,
            1 => 65,
            _ => 45,
        };
        let pressure_budget = (request.context_window as usize * pressure_numerator
            / APPUI_CONTEXT_PRESSURE_DENOMINATOR)
            .saturating_sub(overhead)
            .max(1);
        out_policy.context_pressure_budget = Some(pressure_budget);
        if scratch.retry_pressure_level > 0 {
            out_policy.strip_reasoning_content = true;
            if scratch.retry_pressure_level >= 2 {
                out_policy.max_prompt_token_estimate = Some(
                    out_policy
                        .max_prompt_token_estimate
                        .map_or(pressure_budget, |cap| cap.min(pressure_budget)),
                );
            }
        }
        let frame = scratch.manager.for_prompt(&out_policy);
        // `context.state.v1`: push the live estimate so the client's gauge
        // follows the turn instead of freezing at the session-open value
        // until the next compaction. Rate-limited by movement, collected
        // here and emitted with the other lifecycle events after the scratch
        // lock drops.
        if self.context_state_updates && self.context_lifecycle_notify.is_some() {
            let estimate = frame.report.token_estimate.saturating_add(overhead);
            let moved = scratch
                .last_reported_token_estimate
                .is_none_or(|last| estimate.abs_diff(last) >= context_state_report_step(threshold));
            if moved {
                scratch.last_reported_token_estimate = Some(estimate);
                let mut context_state = ui_context_state_for(&self.session_id, &scratch.manager);
                // Report the size of the prompt the model will actually be
                // sent, not the whole transcript's estimate: capped tool
                // outputs and spilled artifacts make the transcript several
                // times larger than the projection (a 210k-token prompt read
                // "ctx 1M/1M ~100%" against the transcript number), and a
                // gauge that says full while the provider bills a fifth of
                // that is the misleading signal this feature exists to fix.
                context_state.token_estimate = estimate;
                lifecycle_events.push(UiNotification::ContextStateReported(
                    octos_ui_protocol::ui_protocol::ContextStateReportedEvent {
                        session_id: self.session_id.clone(),
                        context_state,
                        threshold_tokens: Self::threshold_tokens(&request),
                        iteration: request.iteration,
                    },
                ));
            }
        }
        let prompt_replaced = messages.len() != frame.messages.len()
            || messages
                .iter()
                .zip(frame.messages.iter())
                .any(|(left, right)| !prompt_message_matches(left, right));
        *messages = frame.messages;
        if let Some(system) = runtime_system {
            // Re-apply the agent's runtime System prompt. Two cases:
            //
            //   a) `frame.messages` leads with a System message.
            //      Concatenate the runtime System CONTENT into that
            //      existing System rather than inserting a second one.
            //      We do this in-place to avoid producing two
            //      consecutive `System` messages because
            //      `normalize_system_messages` runs BEFORE this bridge
            //      (`loop_compaction.rs:35`) — anything we emit here
            //      goes straight to the provider, and multi-System
            //      payloads are rejected by Anthropic (single `system`
            //      field) and other providers. Since compaction
            //      summaries render as protected User rows (see
            //      `for_prompt`'s CompactionSummary arm), this arm is
            //      effectively a legacy guard.
            //
            //   b) `frame.messages` does not lead with a System (the
            //      normal case, including post-compaction where the
            //      frame leads with the User-role summary). Insert the
            //      runtime System at index 0.
            //
            // Safe to merge unconditionally because
            // `record_message_with_source_ref` early-returns for
            // `System` role (`context_manager.rs:752`) so the frame
            // never contains the runtime System itself.
            match messages.first_mut() {
                Some(first) if first.role == MessageRole::System => {
                    let existing = std::mem::take(&mut first.content);
                    first.content = if existing.is_empty() {
                        system.content
                    } else {
                        format!("{}\n\n{}", system.content, existing)
                    };
                }
                _ => messages.insert(0, system),
            }
        }
        self.insert_ephemeral_block(messages);
        scratch.observed_messages = messages.len();
        {
            let mut canonical = self
                .context_manager
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            self.adopt_canonical_source_rows(scratch, &canonical);
            // Deferred external records never entered the scratch, so the
            // wholesale copy-back below would silently drop them. Fold them
            // into a throwaway copy of the scratch state instead: they stay
            // out of this turn's prompts and surface to the next turn's
            // TurnStart clone (UPCR-2026-042). The rebase guard on the folded
            // state then rejects any remaining newer canonical facts the
            // fold did not carry over (compaction records, cache epoch,
            // journal lineage).
            let has_external_rows = canonical.ledger_items().iter().any(|item| {
                item.source_ref
                    .as_ref()
                    .is_some_and(|source| source.source_event_kind == EXTERNAL_RECORD_EVENT_KIND)
            });
            let merged = if has_external_rows {
                let mut folded = scratch.manager.clone();
                folded.adopt_source_items_with_event_kind(&canonical, EXTERNAL_RECORD_EVENT_KIND);
                folded
            } else {
                scratch.manager.clone()
            };
            if !merged.rebase_context_persistence_after_merge(&canonical) {
                return Err(
                    "newer canonical context facts were not preserved by scratch merge".into(),
                );
            }
            *canonical = merged;
            publish_appui_context_status(&self.server_runtime, &self.session_id, &canonical);
            // Ordinary iterations append the dirty suffix. Compaction installs
            // a fresh replay baseline; migration and size-based rotation are
            // handled by the incremental writer itself. Do not acknowledge a
            // failed write on scratch, so the next iteration can retry it.
            let persistence_start = std::time::Instant::now();
            let persistence = if compaction_performed {
                persist_appui_context_snapshot(
                    &self.server_runtime,
                    &self.data_dir,
                    &self.session_id,
                    &canonical,
                )
            } else {
                persist_appui_context_transition(
                    &self.server_runtime,
                    &self.data_dir,
                    &self.session_id,
                    &canonical,
                )
            };
            info!(
                session = %self.session_id.0,
                phase = request.phase.as_str(),
                iteration = request.iteration,
                full_checkpoint_requested = compaction_performed,
                persistence_ms = persistence_start.elapsed().as_millis(),
                persistence_ok = persistence.is_ok(),
                "in-loop context persistence finished"
            );
            match persistence {
                Ok(_) => {
                    scratch
                        .manager
                        .acknowledge_identical_context_persistence(&canonical);
                }
                Err(error) => {
                    warn!(
                        session = %self.session_id.0,
                        error = %error,
                        "failed to persist appui prompt context manager"
                    );
                    if compaction_attempted {
                        appui_mark_compaction_persistence_failed(
                            &self.server_runtime,
                            &self.data_dir,
                            &self.session_id,
                            &mut canonical,
                            &mut lifecycle_events,
                            "in_loop_snapshot",
                            &error,
                        );
                        scratch.manager = canonical.clone();
                    }
                }
            }
        }
        let report = PromptContextReport {
            prompt_replaced,
            compaction_performed,
            messages_before,
            messages_after: messages.len(),
            token_estimate: Some(frame.report.token_estimate.saturating_add(overhead)),
            generation: Some(frame.context_state.generation),
        };
        // Emit AFTER releasing the scratch lock (see the collection comment
        // above): a blocking stdio send while holding `scratch` would stall
        // any concurrent bridge user. Wire order (started → completed, one
        // delivery batch) matches the pre-turn site, which also returns both
        // events together.
        drop(scratch_guard);
        // #1620: hand the installed compaction summary off as the session's
        // single Conversation episode. Runs AFTER the scratch lock is
        // released and never fails the turn; the durable-id check makes
        // reconnects/restarts idempotent.
        if let Some(handoff) = self.episode_handoff.as_ref() {
            crate::conversation_episode::handoff_conversation_episode(
                &self.context_manager,
                &self.session_id,
                &handoff.profile_id,
                &handoff.workspace_root,
                &handoff.memory,
                handoff.memory_enabled,
                &handoff.embedder,
                &handoff.recall,
                compaction_performed,
            );
        }
        if let Some(notify) = self.context_lifecycle_notify.as_ref() {
            for event in lifecycle_events {
                notify(event);
            }
        }
        Ok(report)
    }

    fn prompt_cache_epoch_id(&self) -> Option<String> {
        self.context_manager
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .cache_epoch()
            .map(|epoch| epoch.epoch_id.clone())
    }

    fn observe_effective_provider_route(&self, provider_name: &str, model_id: &str) {
        // Keep the per-loop scratch and durable canonical manager coherent.
        // `prepare_prompt` locks in this same order before copying scratch back
        // to canonical; rotating only canonical here would therefore be undone
        // on the very next model iteration after a failover.
        let snapshot = {
            let mut scratch_guard = self
                .scratch
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let scratch_rotated = scratch_guard.as_mut().is_some_and(|scratch| {
                scratch
                    .manager
                    .observe_effective_provider_route(provider_name, model_id)
            });
            let mut canonical = self
                .context_manager
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let canonical_rotated =
                canonical.observe_effective_provider_route(provider_name, model_id);
            (scratch_rotated || canonical_rotated).then(|| canonical.clone())
        };

        let Some(snapshot) = snapshot else {
            return;
        };
        let epoch = snapshot
            .cache_epoch()
            .expect("an effective-route rotation retains an initialized epoch");
        tracing::info!(
            session = %self.session_id.0,
            provider = provider_name,
            model = model_id,
            epoch_id = %epoch.epoch_id,
            "appui prompt cache epoch rotated to effective provider route"
        );
        publish_appui_context_status(&self.server_runtime, &self.session_id, &snapshot);
        match persist_appui_context_snapshot(
            &self.server_runtime,
            &self.data_dir,
            &self.session_id,
            &snapshot,
        ) {
            Ok(_) => {
                let mut scratch = self
                    .scratch
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                let mut canonical = self
                    .context_manager
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                canonical.acknowledge_identical_context_persistence(&snapshot);
                if let Some(scratch) = scratch.as_mut() {
                    scratch
                        .manager
                        .acknowledge_identical_context_persistence(&snapshot);
                }
            }
            Err(error) => warn!(
                session = %self.session_id.0,
                error = %error,
                "failed to persist effective provider-route cache epoch"
            ),
        }
    }
}

/// Source-event kind tagging out-of-band `session/append_message` rows
/// (UPCR-2026-042). Load-bearing for the mid-turn deferral policy — the
/// adoption filter and copy-back fold key on it — so it lives in one place.
pub(super) const EXTERNAL_RECORD_EVENT_KIND: &str = "external_record";

pub(super) fn replace_voice_user_message_content(
    messages: &mut [Message],
    transcript: Option<&str>,
) {
    let Some(transcript) = transcript.map(str::trim).filter(|s| !s.is_empty()) else {
        return;
    };
    if let Some(message) = messages
        .iter_mut()
        .find(|message| message.role == MessageRole::User)
    {
        message.content = transcript.to_owned();
    }
}

/// The legacy `turn/start` path only has nothing to process when silent audio
/// is the request's sole input. The two-phase voice admission path rejects
/// no-speech before a turn reaches this function.
pub(super) fn should_short_circuit_no_speech(
    had_audio_media: bool,
    had_non_audio_media: bool,
    had_audio_input: bool,
    prompt_is_empty: bool,
) -> bool {
    had_audio_media && !had_non_audio_media && !had_audio_input && prompt_is_empty
}

/// User-visible content of a voice turn: the typed prompt (if any) combined
/// with the ASR transcript, exactly as the LLM prompt is assembled — but
/// WITHOUT the `[语音模式:…]` scaffolding that gets appended to the prompt
/// afterwards. This is both the base the prompt builds on and the value
/// persisted into history via [`replace_voice_user_message_content`], so a
/// mixed typed-text + audio turn keeps the typed text in the persisted user
/// message (#1555 review). Pure-voice turns (empty typed prompt) persist the
/// bare transcript, unchanged from before.
pub(super) fn combine_typed_prompt_with_transcript(typed_prompt: &str, transcript: &str) -> String {
    if typed_prompt.trim().is_empty() {
        transcript.to_owned()
    } else {
        format!("{typed_prompt}\n{transcript}")
    }
}

/// Identify the per-project ledger storage scope for a
/// [`SessionRuntime`] — the UI-protocol half of `appui.sessions_in_cwd`
/// isolation (#1666).
///
/// The ledger is owned by the application runtime, rooted at its data dir, and
/// it keys each session's ring/dir by the session id alone. With
/// `sessions_in_cwd` the SAME wire id can belong to different projects, so a
/// relocated session (`sessions_root != profile.data_dir`) registers a
/// 16-hex digest of its canonical `sessions_root`; the ledger then keeps that
/// project's events under a distinct storage identity. Flag-OFF (or no cwd
/// hint) resolves `sessions_root == profile.data_dir` → scope `None` →
/// byte-identical legacy behavior (and clears a stale registration if the
/// flag was toggled off).
pub(super) fn session_storage_scope(
    root: &std::path::Path,
    profile_dir: &std::path::Path,
) -> Option<String> {
    (root != profile_dir).then(|| {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(root.as_os_str().as_encoded_bytes());
        hasher.finalize()[..8]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    })
}

/// A multiplexed reconnect may have reopened a peer but not its master. A
/// turn/start carries no cwd: never let a known scoped master bootstrap with
/// a missing hint and fork a seq-1 bare ledger/history. Resume the scoped
/// session only after an explicit session/open. Historical
/// cwd metadata alone cannot restore ephemeral sandbox narrowing safely.
pub(super) fn require_recovered_scoped_session_open(
    state: &AppState,
    ledger: &UiProtocolLedger,
    session_id: &SessionKey,
    profile_id: &str,
) -> Result<(), RpcError> {
    if !state.session_cache.sessions_in_cwd()
        || state
            .server_runtime()
            .session_workspaces
            .runtime_hint(profile_id, session_id)
            .is_some()
    {
        return Ok(());
    }
    if !ledger.has_recovered_scoped_history(session_id) {
        return Ok(());
    }
    Err(RpcError::invalid_request(
        "session/open with an explicit cwd is required before resuming this scoped session",
    )
    .with_data(json!({"kind":"session_open_required", "session_id":session_id})))
}

/// Event ledger owned by one application runtime.
///
/// First call decides the durability path:
/// - With a `data_dir` from `AppState.sessions`, builds a Path-A durable
///   ledger, runs disk recovery, and spawns the idle-eviction sweep.
/// - Without a sessions manager (unit tests, headless smoke), builds a
///   RAM-only ledger that still enforces the LRU + idle-TTL caps but
///   does not persist.
///
/// Connections within that runtime share the same Arc. Separate embedded
/// runtimes must never inherit the first instance's durability directory.
pub(crate) async fn event_ledger(state: &AppState) -> Arc<UiProtocolLedger> {
    // The data_dir read is the only async step; it runs OUTSIDE the once-init
    // (two racers both computing it is benign — the loser's value is dropped).
    let data_dir = match &state.sessions {
        Some(sessions) => Some(sessions.lock().await.data_dir()),
        None => None,
    };
    let (installed, installed_now) =
        event_ledger_init_once(&state.ui_protocol.ledger, data_dir.clone());
    let observer = state
        .ui_protocol
        .commit_observer
        .get_or_init(|| message_commit_observer(installed.clone()));
    if let Some(root) = data_dir {
        octos_bus::set_scoped_message_commit_observer(&root, observer);
    }
    for profile in state.profiles.values() {
        octos_bus::set_scoped_message_commit_observer(&profile.data_dir, observer);
    }
    // The winning initializer starts exactly one sweep per runtime. Scoped
    // registrations above all retain this runtime's single commit observer.
    if installed_now {
        let _handle = spawn_eviction_task(installed.clone());
    }
    installed
}

/// #1973 fix-round — the once-init core of [`event_ledger`]: build the ledger
/// (running DISK RECOVERY for a durable config) strictly INSIDE the
/// `OnceLock::get_or_init` closure, which runs at most once per lock.
///
/// Before, recovery ran BEFORE `get_or_init`: two callers racing the first
/// initialization (the global master-continuation drain and the stdio
/// connection both call [`event_ledger`] at serve boot) could BOTH replay the
/// same on-disk JSONL and BOTH synthesize orphan-terminal records —
/// interleaving appends into the live log before one loser's ledger was
/// discarded. `get_or_init` blocks the losing racer until the winner's
/// closure returns; recovery is fast boot-time disk replay and runs once per
/// runtime, so briefly parking a second initializer is the correct trade
/// (and the pre-existing behavior already ran this same blocking I/O on the
/// async path).
///
/// Returns the installed ledger plus whether THIS call ran the init closure —
/// the caller uses that to spawn the eviction sweep / commit observer exactly
/// once. Extracted (with the `OnceLock` injected) so a test can race N
/// threads against a fresh lock and pin the exactly-once guarantee.
pub(super) fn event_ledger_init_once(
    once: &OnceLock<Arc<UiProtocolLedger>>,
    data_dir: Option<PathBuf>,
) -> (Arc<UiProtocolLedger>, bool) {
    let mut installed_now = false;
    let installed = once
        .get_or_init(|| {
            installed_now = true;
            let config = match data_dir {
                Some(dir) => LedgerConfig::durable(dir),
                None => LedgerConfig::ephemeral(EVENT_LEDGER_RETAINED_PER_SESSION),
            };
            if config.data_dir.is_some() {
                let outcome = UiProtocolLedger::recover(config);
                info!(
                    target = "octos::ledger",
                    sessions_recovered = outcome.sessions_recovered,
                    events_recovered = outcome.events_recovered,
                    "ui protocol ledger initialized with durable backing"
                );
                outcome.ledger
            } else {
                Arc::new(UiProtocolLedger::with_config(config))
            }
        })
        .clone();
    (installed, installed_now)
}

/// Install the durable-commit observer that records every successful
/// `add_message_with_seq` commit as a canonical v2 projection envelope.
///
/// Per UPCR-2026-012 the observer fires AFTER `add_message_with_seq`'s
/// disk write returned Ok and the in-memory mirror was updated, so any
/// recorded notification always reflects a row that is durably visible.
/// A commit failure (size cap, fsync error) returns Err from
/// `append_to_disk` and the observer is skipped — the
/// "MUST NOT emit on commit failure" invariant.
///
/// The v2 emitter takes the per-session global lock, assigns the durable
/// cursor during append, and serializes concurrent commits in commit order.
///
/// Delivery model: the envelope is persisted to the ledger ring (disk +
/// in-memory). Clients receive the canonical v2 projection via two paths,
/// whichever wins the race: (a) cursor-based replay on
/// `session/open { after: <cursor> }`, or (b) the per-session live
/// publish-subscribe broadcast (`UiProtocolLedger::subscribe`) drained
/// by `spawn_live_forwarder` for currently connected WebSocket clients.
/// Both paths are reconciled by the forwarder's `baseline_seq` filter
/// (replay snapshot head) and `from_connection` self-suppression so
/// each event reaches each WS exactly once. Issue #760 / PR #761
/// closed the original "no live fan-out" gap; clients that go offline
/// still resync via cursor on reconnect.
/// Bounded channel capacity for the per-session `SendFileTool` sink. Each
/// session drains its own channel into the canonical-persist path, so 64
/// pending messages is generous; if a runaway tool ever exceeds this we'd
/// rather backpressure the agent loop than balloon memory.
pub(super) const SEND_FILE_CHANNEL_CAPACITY: usize = 64;

/// Context supplied by the background-result path to the post-commit
/// observer. The observer is the only place that can turn a successful
/// canonical session write into a durable UI event, so this avoids a second
/// post-persist notification lane and keeps commit ordering authoritative.
#[derive(Clone)]
pub(super) struct BackgroundChildProjection {
    pub(super) parent_turn_id: String,
    pub(super) response_to_client_message_id: Option<String>,
    pub(super) task_id: Option<String>,
    pub(super) tool_call_id: Option<String>,
    pub(super) media: Vec<String>,
}

/// Projection disposition for one canonical message commit.
#[derive(Clone)]
pub(super) enum MessageProjectionOverride {
    /// Exact assistant iteration supplied by the immutable Agent output log.
    AssistantSegment(String),
    /// Emit the committed row as a linked v2 background child stream.
    BackgroundChild(BackgroundChildProjection),
    /// The persisted row is a per-file companion already represented by the
    /// following background-child envelope, so keep it transcript-only.
    Suppress,
}

tokio::task_local! {
    pub(super) static MESSAGE_PROJECTION_OVERRIDE: Option<MessageProjectionOverride>;
}

/// Pre-stamp `thread_id` on a row about to be persisted by the standalone
/// turn loop so every User/Assistant/Tool row from the same turn shares the
/// originating `TurnId`-derived thread id.
///
/// Caller-supplied `thread_id` values are preserved. System rows are left
/// alone (they aren't thread-scoped). For `User`/`Assistant`/`Tool` rows
/// missing a `thread_id`, the supplied `turn_thread_id` is stamped.
///
/// **M10 Phase 6.1**: extending this from Assistant/Tool only to also cover
/// `User` closes the empty-placeholder bubble. `process_message_inner`
/// builds the user row with `client_message_id: None`, so without the
/// pre-stamp `derive_thread_id_for_new_write` falls back to a fresh
/// `now_v7()` for the user row while assistant rows are stamped with the
/// `TurnId`. The SPA reducer keys threads on `thread_id`; a divergent user
/// thread leaves an empty pending bubble in the user's thread and creates
/// an orphan thread for the assistant rows.
pub(super) fn pre_stamp_turn_thread_id(message: Message, turn_thread_id: &str) -> Message {
    let mut to_save = message;
    if to_save.thread_id.is_none()
        && matches!(
            to_save.role,
            MessageRole::User | MessageRole::Assistant | MessageRole::Tool
        )
    {
        to_save.thread_id = Some(turn_thread_id.to_owned());
    }
    to_save
}

/// Shared persist helper used by the api/serve background-result sender
/// (spawn_only completions) and the `send_file` sink. Builds an assistant
/// `Message` with the given content + media + thread_id, writes it through
/// the canonical session helper (which serialises with other writers via
/// the per-key Tokio mutex and triggers `MessageCommitObserver`), then
/// invalidates the cached `SessionManager` entry so subsequent
/// `session/hydrate` and `/api/sessions/:id/messages` reads pick up the
/// new row instead of the pre-persist snapshot.
///
/// Returns the exact committed message and sequence on success so callers
/// that own an OUP ContextManager can advance its canonical source head in
/// the same commit path. Persist failures remain in the returned error so
/// turn-owning callers can emit a failed terminal instead of false success.
pub(super) async fn persist_assistant_with_media(
    sessions: &Arc<TokioMutex<octos_bus::SessionManager>>,
    data_dir: &Path,
    session_id: &SessionKey,
    message: Message,
    label: &str,
) -> eyre::Result<(Message, usize)> {
    let committed_message = message.clone();
    // Capture the stamped timestamp BEFORE the canonical persist
    // consumes the message — `MessageCommitObserver` derives the wire
    // `message_id` from `(session_id, committed_seq, message.timestamp)`
    // for the canonical background-child payload.
    let committed_seq =
        octos_bus::session::persist_message_through_canonical_path(data_dir, session_id, message)
            .await
            .map_err(|error| {
                error.wrap_err(format!(
                    "persist assistant message: label={label} session={}",
                    session_id.0
                ))
            })?;

    sessions.lock().await.invalidate_cache(session_id);
    Ok((committed_message, committed_seq))
}

/// M9-γ-7 (issue #844): the agent loop's iterative tool-calling pattern
/// commits an Assistant `Message` per LLM iteration. When the LLM returns
/// only `tool_calls` (no text content) and no media — the metadata-only
/// shape that bracketed every `tool/started` → `tool/completed` cycle —
/// the persisted row is invisible to the user but still triggers
/// `MessageCommitObserver`. Pre-fix the ledger emitted N
/// assistant-persisted projection envelopes per turn for an N-iteration loop, all
/// carrying the same `thread_id`. The web reducer keyed off `thread_id`
/// merged them into a "phantom" empty assistant bubble that briefly
/// flickered into the chat pane (the 2026-05-09 phantom-bubble bug).
///
/// The defensive web-side fix in octos-web #92 hid those bubbles. The
/// authoritative server-side fix is to suppress the v2 assistant-persisted
/// emit for these intermediate metadata-only assistant rows so the wire
/// surface emits exactly one canonical assistant-persisted envelope per turn for the final
/// user-visible assistant text.
///
/// Filter: skip emission when the row is `Assistant`, content is
/// empty after `trim()`, and `media` is empty. Tool messages (role
/// `Tool`) and assistant rows with text or media are unaffected. Once
/// the SSE chat path is deleted (α-5/α-6) and the WS turn loop is sole
/// transport, this filter remains correct because the filtering criteria
/// describe a metadata-only row (no rendering surface) regardless of
/// transport.
pub(super) fn is_metadata_only_assistant_row(message: &octos_core::Message) -> bool {
    message.role == octos_core::MessageRole::Assistant
        && message.content.trim().is_empty()
        && message.media.is_empty()
}

pub(super) fn message_commit_observer(
    ledger: Arc<UiProtocolLedger>,
) -> octos_bus::MessageCommitObserver {
    scoped_message_observer(Arc::downgrade(&ledger), None)
}

pub(super) fn scoped_message_observer(
    ledger: std::sync::Weak<UiProtocolLedger>,
    scope: Option<String>,
) -> octos_bus::MessageCommitObserver {
    let observer: octos_bus::MessageCommitObserver =
        Arc::new(move |session_key, message, committed_seq| {
            if is_metadata_only_assistant_row(message) {
                return;
            }
            let Some(ledger) = ledger.upgrade() else {
                return;
            };
            let ledger = ledger.bound(session_key, scope.clone());
            let projection_override = MESSAGE_PROJECTION_OVERRIDE
                .try_with(|value| value.clone())
                .ok()
                .flatten();
            if matches!(
                &projection_override,
                Some(MessageProjectionOverride::Suppress)
            ) {
                return;
            }

            let message_id = format!(
                "{}:{committed_seq}:{}",
                session_key.0,
                message.timestamp.timestamp_nanos_opt().unwrap_or(0)
            );
            if let Some(MessageProjectionOverride::BackgroundChild(context)) = projection_override {
                let task_id = context
                    .task_id
                    .unwrap_or_else(|| format!("untracked-{message_id}"));
                let child_stream_id = format!("{}:background:{task_id}", context.parent_turn_id);
                if let Err(error) = ledger.try_emit_envelope_v2(
                    session_key,
                    child_stream_id,
                    PayloadV2::BackgroundChildCompleted {
                        parent_turn_id: context.parent_turn_id,
                        response_to_client_message_id: context.response_to_client_message_id,
                        task_id,
                        content: message.content.clone(),
                        tool_call_id: context.tool_call_id,
                        message_id,
                        source: "background".to_owned(),
                        persisted_at: message.timestamp,
                        media: context.media,
                    },
                    None,
                ) {
                    warn_ledger_failure("background-child projection", &error);
                }
                return;
            }

            let Some(thread_id) = message.thread_id.clone() else {
                return;
            };
            match message.role {
                MessageRole::Assistant => {
                    let assistant_segment_id = match projection_override {
                        Some(MessageProjectionOverride::AssistantSegment(identity)) => identity,
                        // Legacy/other canonical writers provide no provable stream
                        // correlation. Preserve their unique durable row identity;
                        // never let one uncorrelated row finalize another's bubble.
                        _ => format!("{thread_id}:assistant:canonical:{message_id}"),
                    };
                    let payload = PayloadV2::AssistantPersisted {
                        text: message.content.clone(),
                        assistant_segment_id,
                        meta: MessageMeta {
                            message_id,
                            persisted_at: message.timestamp,
                            media: message.media.clone(),
                        },
                    };
                    if let Err(error) =
                        ledger.try_emit_envelope_v2(session_key, thread_id, payload, None)
                    {
                        warn_ledger_failure("assistant persistence projection", &error);
                    }
                }
                MessageRole::User => {
                    // UPCR-2026-RF506E103: a recorded workspace peer message
                    // is not typed input. It never becomes a `user_message`
                    // envelope (which every client renders as the user's own
                    // prompt); connections that negotiated the record get it
                    // as an attributed notification instead.
                    if let Some(peer_message) = workspace_team::message_record(message) {
                        let received = UiNotification::PeerTeamMessageReceived(
                            octos_ui_protocol::ui_protocol::PeerTeamMessageReceivedEvent {
                                session_id: session_key.clone(),
                                topic: None,
                                thread_id,
                                message_id,
                                seq: committed_seq as u64,
                                persisted_at: message.timestamp,
                                peer_message,
                            },
                        );
                        if let Err(error) = ledger.try_append_notification(received) {
                            warn_ledger_failure("workspace peer message record", &error);
                        }
                        return;
                    }
                    let files: Vec<FileRef> = message
                        .media
                        .iter()
                        .map(|path| {
                            let size_bytes = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
                            FileRef {
                                path: path.clone(),
                                mime: "application/octet-stream".into(),
                                size_bytes,
                            }
                        })
                        .collect();
                    let payload = PayloadV2::UserMessage {
                        text: message.content.clone(),
                        files,
                    };
                    if let Err(error) = ledger.try_emit_envelope_v2(
                        session_key,
                        thread_id,
                        payload,
                        message.client_message_id.clone(),
                    ) {
                        warn_ledger_failure("user-message persistence projection", &error);
                    }
                }
                MessageRole::Tool | MessageRole::System => {
                    // Tool lifecycle remains represented by its canonical
                    // ToolStart/ToolProgress/ToolEnd projection path; system
                    // rows do not render in chat.
                }
            }
        });
    observer
}

/// Process-global pending diff-preview store. Mirrors
/// [`event_ledger`]'s lazy initialization: with a `data_dir` from the
/// sessions manager, the first call hydrates from disk and installs a
/// durable store; without one we install an ephemeral fallback.
/// Subsequent calls return the same `Arc` regardless of the
/// `state` they're given — by design, the store is process-singleton.
pub(super) async fn diff_preview_store(
    state: &AppState,
    contracts: &UiProtocolContractStores,
) -> Arc<PendingDiffPreviewStore> {
    let data_dir = match &state.sessions {
        Some(sessions) => Some(sessions.lock().await.data_dir()),
        None => None,
    };
    contracts.diff_previews(data_dir.as_deref())
}

pub(super) struct AbortOnDrop {
    pub(super) abort: AbortHandle,
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.abort.abort();
    }
}

/// Interval between successive status-word rotations on the in-flight
/// thinking bubble. Mirrors the gateway status loop in `status_layers`
/// (`tick % 8 == 0`) so the cadence feels identical across surfaces.
pub(super) const STATUS_WORD_INTERVAL: std::time::Duration = std::time::Duration::from_secs(8);

/// #2066 round 4 (codex fix 2) — cadence of the AppUI goal-turn in-flight
/// heartbeat, mirroring the session actor's `IN_FLIGHT_HEARTBEAT_INTERVAL`
/// (#2003): well under the 30-minute staleness horizon, coarse enough to be
/// free.
pub(super) const APPUI_IN_FLIGHT_HEARTBEAT_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(60);

/// Bounds for how often a connection renews the session-runtime cache entry
/// of every Session it holds open.
///
/// The cache evicts a runtime once it has been idle for its `idle_ttl` (30
/// minutes under `octos serve`). Rebuilding is correct but slow — a long
/// session costs seconds to reload from disk, which the UI pays on its next
/// `session/open`, close to the client's 30 s request timeout, and which shows
/// up as a stalled "restoring session" in the web client. A client with the
/// Session OPEN means it is not idle, so renew a quarter of the way into that
/// window: often enough to survive a missed tick, rare enough to be free.
pub(super) const APPUI_SESSION_KEEPALIVE_MIN: std::time::Duration =
    std::time::Duration::from_secs(5);
pub(super) const APPUI_SESSION_KEEPALIVE_MAX: std::time::Duration =
    std::time::Duration::from_secs(300);

/// Renewal cadence for a cache holding entries for `idle_ttl`.
pub(super) fn appui_session_keepalive_interval(
    idle_ttl: std::time::Duration,
) -> std::time::Duration {
    (idle_ttl / 4).clamp(APPUI_SESSION_KEEPALIVE_MIN, APPUI_SESSION_KEEPALIVE_MAX)
}

/// Whether a keep-alive round is due, recording the tick when it is.
pub(super) fn appui_keepalive_due(
    last: &mut Option<std::time::Instant>,
    now: std::time::Instant,
    interval: std::time::Duration,
) -> bool {
    match *last {
        // First tick after the connection opens: the runtime was just used by
        // session/open, so wait a full interval before the first renewal.
        None => {
            *last = Some(now);
            false
        }
        Some(previous) if now.duration_since(previous) >= interval => {
            *last = Some(now);
            true
        }
        Some(_) => false,
    }
}

/// Renew every Session this connection holds open (see
/// [`appui_session_keepalive_interval`]).
pub(super) async fn appui_keep_open_sessions_alive(
    state: &Arc<AppState>,
    open_sessions: &std::collections::HashSet<SessionKey>,
) {
    let mut renewed = 0usize;
    for session_id in open_sessions {
        renewed += state.session_cache.keep_session_alive(session_id).await;
    }
    if renewed > 0 {
        tracing::debug!(
            target: "octos::ui_protocol::ws",
            sessions = renewed,
            "renewed cached session runtimes held open by this connection"
        );
    }
}

/// Whether the prompt contains CJK code points.
pub(super) fn prompt_has_cjk(prompt: &str) -> bool {
    prompt.chars().any(|c| {
        matches!(
            c,
            '\u{4E00}'..='\u{9FFF}'
            | '\u{3400}'..='\u{4DBF}'
            | '\u{F900}'..='\u{FAFF}'
        )
    })
}

/// Spawn a per-turn tokio task that rotates a creative status word
/// every [`STATUS_WORD_INTERVAL`] through the progress channel for the
/// SPA `ThinkingIndicator`. Mirrors the gateway status words
/// (`✦ Pondering...`, `✦ 正在炼丹...`) but for the WS surface — the
/// frame goes through the existing `progress_tx` pipeline which the
/// mapper at `ui_protocol_progress::map_status_word` lifts onto
/// `progress/updated{kind:"status_word"}`.
///
/// The task exits when EITHER the cancel flag flips (the per-turn
/// handler signals it via [`StatusWordRotatorGuard`] on its way out)
/// OR the progress channel's receiver drops (function scope unwinds
/// and the consumer is gone). Backpressure failures (`try_send` ==
/// `Full`) just skip that rotation — a missed word is harmless.
pub(super) fn spawn_status_word_rotator(
    progress_tx: tokio::sync::mpsc::Sender<String>,
    prompt: &str,
    cancel: Arc<std::sync::atomic::AtomicBool>,
) {
    use crate::persona_service::{DEFAULT_STATUS_WORDS, DEFAULT_STATUS_WORDS_ZH};

    let is_cjk = prompt_has_cjk(prompt);
    let pool: Vec<&'static str> = if is_cjk {
        DEFAULT_STATUS_WORDS_ZH.to_vec()
    } else {
        DEFAULT_STATUS_WORDS.to_vec()
    };
    if pool.is_empty() {
        return;
    }

    // Slow per-turn offset so back-to-back turns don't always start on
    // the same word. Using `SystemTime` here is fine — the offset has
    // no correctness role, only aesthetic spread.
    let start_idx = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as usize)
        .unwrap_or(0)
        % pool.len();

    tokio::spawn(async move {
        let mut idx = start_idx;
        loop {
            tokio::time::sleep(STATUS_WORD_INTERVAL).await;
            if cancel.load(std::sync::atomic::Ordering::Acquire) || progress_tx.is_closed() {
                return;
            }
            let word = pool[idx % pool.len()];
            idx = idx.wrapping_add(1);
            let payload = serde_json::json!({
                "type": "status_word",
                "label": word,
            });
            let Ok(json) = serde_json::to_string(&payload) else {
                continue;
            };
            // Backpressure failure → drop this rotation. The next
            // tick will pick a fresh word. The SPA caches the last
            // rendered word so a missed frame just delays the next
            // visible swap by 8s.
            let _ = progress_tx.try_send(json);
        }
    });
}

/// RAII guard that flips the rotator's cancellation flag on drop so
/// the spawned task exits cleanly when `run_standalone_turn` returns
/// (including on early-return / panic / interrupt paths).
pub(super) struct StatusWordRotatorGuard {
    pub(super) cancel: Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for StatusWordRotatorGuard {
    fn drop(&mut self) {
        self.cancel
            .store(true, std::sync::atomic::Ordering::Release);
    }
}

pub(super) struct BoundedChannelReporter {
    pub(super) delivery: progress_delivery::ProgressDelivery,
    /// PR F (M8.10 thread-binding): bound `thread_id` for every progress
    /// event this reporter emits. Set once at turn-start to the originating
    /// `TurnId`; from then on every JSON payload carries `thread_id` so the
    /// SPA reducer can demultiplex without a sticky-map fallback. `None`
    /// preserves the legacy untagged path for callers that haven't migrated.
    pub(super) thread_id: Option<String>,
}

impl BoundedChannelReporter {
    pub(super) fn new(
        tx: tokio::sync::mpsc::Sender<String>,
        progress_dropped: Arc<AtomicU64>,
    ) -> Self {
        Self {
            delivery: progress_delivery::ProgressDelivery::new(tx, progress_dropped),
            thread_id: None,
        }
    }

    /// PR F: bind a `thread_id` to this reporter. Typically the originating
    /// `TurnId` (the `params.turn_id` passed into `run_standalone_turn`),
    /// stamped into every emitted SSE payload so wire events are routed
    /// to the right per-turn bubble on the client.
    pub(super) fn with_thread_id(mut self, thread_id: Option<String>) -> Self {
        self.thread_id = thread_id.filter(|s| !s.is_empty());
        self
    }
}

impl octos_agent::ProgressReporter for BoundedChannelReporter {
    fn report(&self, event: octos_agent::ProgressEvent) {
        self.delivery.push(crate::api::events::event_to_json(
            &event,
            self.thread_id.as_deref(),
        ));
    }

    /// Issue #960 fix: expose the per-turn `thread_id` bound at
    /// construction (`with_thread_id(Some(turn_id.0.to_string()))`) so
    /// `agent/execution.rs`'s spawn_only intercept can capture it as
    /// `bg_originating_client_message_id` and surface it on the
    /// `turn/spawn_complete` envelope's
    /// `response_to_client_message_id`. Without this override the
    /// default `None` implementation strips the binding even though the
    /// struct field is populated, and the SPA reducer's thread-map
    /// lookup falls through and silently drops the completion bubble.
    fn thread_id(&self) -> Option<&str> {
        self.thread_id.as_deref()
    }
}

/// Forward a `BackgroundTask` snapshot from `TaskSupervisor::set_on_change`
/// into the per-turn progress channel.
///
/// **Terminal updates** (`completed` / `failed` / `cancelled`) MUST NOT be
/// dropped under WebSocket backpressure — dropping one leaves the UI
/// stuck on `running` indefinitely even though the agent has long since
/// moved on (M9 review finding #6). For these, a `try_send` failure
/// upgrades to a spawned `tx.send().await` with a [`TERMINAL_TASK_SEND_TIMEOUT`]
/// budget so the update is durable through ordinary backpressure but does
/// not pile up zombies if the consumer is permanently gone.
///
/// **Non-terminal updates** are coalesce-friendly: the next update will
/// overwrite, so a drop has no correctness impact and we keep the
/// non-blocking `try_send` fast-path.
///
/// `progress_dropped` increments on the immediate `try_send` failure (so
/// the `protocol/replay_lossy` machinery is informed), regardless of
/// terminal status. The dedicated `ws.send.timeout.terminal` metric fires
/// only when even the awaited send hits the timeout — i.e., the case the
/// fix exists to make observable.
pub(super) fn forward_task_progress_to_channel(
    tx: &tokio::sync::mpsc::Sender<String>,
    progress_dropped: &Arc<AtomicU64>,
    task: &octos_agent::BackgroundTask,
    runtime_profile_id: Option<&str>,
) {
    let event = background_task_to_progress_json(task);
    let Ok(json) = serde_json::to_string(&event) else {
        return;
    };
    forward_task_progress_json_to_channel(tx, progress_dropped, task, "task_progress", json);

    let mirrored = match upsert_background_task_agent(task, runtime_profile_id) {
        Ok(mirrored) => mirrored,
        Err(error) => {
            tracing::warn!(task_id = %task.id, error = %error.message, "task progress mirror admission failed");
            return;
        }
    };
    if let Some((session_id, agent)) = mirrored {
        let event = json!({
            "type": "agent_updated",
            "session_id": session_id,
            "agent": agent,
        });
        if let Ok(json) = serde_json::to_string(&event) {
            forward_task_progress_json_to_channel(
                tx,
                progress_dropped,
                task,
                "agent_updated",
                json,
            );
        }
    }
}

/// Mirror a TERMINAL `BackgroundTask` snapshot onto the durable, per-session
/// ledger as an `agent/updated` notification.
///
/// **Why this exists (stuck-chip root cause):** the per-turn progress channel
/// (`forward_task_progress_to_channel` → `progress_tx`) is torn down when the
/// spawning turn ends. A spawn_only background child that outlives its turn and
/// only THEN goes terminal has no live receiver — the terminal `task_progress`
/// AND `agent_updated` frames are both dropped ("terminal task update dropped:
/// progress receiver gone"), so the client's chip never flips off
/// "Orchestrating…".
///
/// [`send_notification_durable`] appends the event to the per-session ledger
/// (in-memory ring + disk + `publish_live` broadcast) BEFORE it attempts live
/// delivery to `ws`. That append is connection-independent, so the terminal
/// flip survives the originating connection being gone: a reconnecting client
/// replays it via cursor, and any sibling connection on the same session sees
/// it on the live broadcast forwarder. The carried [`UiAgentRecord`] includes
/// `task_id` + `status`, which the TUI uses to reconcile its chip.
///
/// Only TERMINAL snapshots (`completed` / `failed` / `cancelled`) are mirrored
/// here — non-terminal updates already flow on the live per-turn channel and
/// are coalesce-friendly, so appending each to the durable ledger would only
/// bloat replay history with redundant in-flight states.
pub(super) fn forward_terminal_agent_update_durable(
    ws: &dyn TurnConnection,
    ledger: &UiProtocolLedger,
    task: &octos_agent::BackgroundTask,
    runtime_profile_id: Option<&str>,
) {
    if !task.status.is_terminal() {
        return;
    }
    let (session_id, agent_value) = match upsert_background_task_agent(task, runtime_profile_id) {
        Ok(Some(mirrored)) => mirrored,
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(task_id = %task.id, error = %error.message, "durable terminal mirror admission failed");
            return;
        }
    };
    let Ok(agent) =
        serde_json::from_value::<octos_ui_protocol::ui_protocol::UiAgentRecord>(agent_value)
    else {
        return;
    };
    let _ = send_notification_durable(
        ws,
        ledger,
        UiNotification::AgentUpdated(AgentUpdatedEvent { session_id, agent }),
    );
}

pub(super) fn forward_task_progress_json_to_channel(
    tx: &tokio::sync::mpsc::Sender<String>,
    progress_dropped: &Arc<AtomicU64>,
    task: &octos_agent::BackgroundTask,
    method: &'static str,
    json: String,
) {
    if tx.try_send(json.clone()).is_ok() {
        return;
    }
    progress_dropped.fetch_add(1, Ordering::Relaxed);
    metrics::counter!("ws.send.drop.backpressure", "method" => method).increment(1);
    if !task.status.is_terminal() {
        // Non-terminal: drop is fine, next update overwrites.
        return;
    }
    // Terminal: spawn a durable awaited send. The runtime owns the JoinHandle,
    // so this survives the sync callback returning. A `tx.send().await` failure
    // means the receiver was dropped (turn over) — nothing to deliver to. The
    // timeout protects against a permanently-stuck consumer.
    let tx = tx.clone();
    let task_id = task.id.clone();
    let lifecycle = task.lifecycle_state();
    tokio::spawn(async move {
        match tokio::time::timeout(TERMINAL_TASK_SEND_TIMEOUT, tx.send(json)).await {
            Ok(Ok(())) => {}
            Ok(Err(_send_err)) => {
                // Receiver dropped; nothing observable to deliver. Not a bug.
                tracing::debug!(
                    target: "octos::ui_protocol::ws",
                    %task_id,
                    ?lifecycle,
                    "terminal task update dropped: progress receiver gone"
                );
            }
            Err(_elapsed) => {
                metrics::counter!(
                    "ws.send.timeout.terminal",
                    "method" => method
                )
                .increment(1);
                tracing::warn!(
                    target: "octos::ui_protocol::ws",
                    %task_id,
                    ?lifecycle,
                    timeout_ms = TERMINAL_TASK_SEND_TIMEOUT.as_millis() as u64,
                    "terminal task update timed out under sustained backpressure"
                );
            }
        }
    });
}

/// #1842(b) — the closed-peer PARK check: whether this session is a peer whose
/// interactive parks must be refused because it has been closed.
///
/// Resolution inputs, both deliberate:
/// - **profile**: `peers_root` is the peers dir of the profile runtime the turn
///   is ACTUALLY running under — `session_runtime.profile.data_dir.join("peers")`,
///   captured onto the requester at construction, byte-identical to the root
///   [`build_peer_close_callback`] closes into and [`stage_peer`] stages into.
///   NOT a profile parsed out of the `SessionKey`: a raw client session (the
///   SPA's per-tab `web-9c1f#peer-edison` handle) carries no profile in its key,
///   so a key-parsing gate silently skipped exactly those sessions (one of the
///   three reverted #1842 attempts). It is not re-resolved through
///   `state.profiles` either — [`resolve_session_profile_runtime`] can hand a
///   turn a DYNAMIC profile runtime that is absent from that map, and a lookup
///   miss would fail the gate open for precisely those profiles.
/// - **slug**: the session's `peer-<slug>` topic, VALIDATED with
///   [`peer_slug_is_safe`], so a hostile topic is treated as a non-peer session
///   instead of a path that escapes `peers/`.
///
/// The verdict itself is the DURABLE `peers/<slug>/closed` marker — the same
/// authority `peer_list`, `peer_respond`, `peer_target_is_closed` and
/// `register_peer_wire_session` already read. Reusing it (instead of a second,
/// parallel in-memory closed-set) means there is no divergent state to keep in
/// sync, the gate survives a serve restart, and it is CLEARED by the single
/// [`stage_peer`] restage transaction for free: staging RESERVES a fresh
/// `peers/<slug>` (`create_dir` is the atomic claim — an existing dir is either
/// auto-suffixed or rejected), so a restaged peer never inherits a marker and
/// parks normally again.
///
/// A session that is not a peer (or has an unsafe peer topic) is never refused.
/// Re-reads the durable marker on every call: the post-check leg is only
/// meaningful because a close that lands after the precheck is observed here.
pub(super) fn peer_session_is_closed(peers_root: &Path, session_id: &SessionKey) -> bool {
    session_id
        .topic()
        .and_then(|topic| topic.strip_prefix("peer-"))
        .is_some_and(|slug| {
            !slug.is_empty() && peer_slug_is_safe(slug) && peer_is_closed(peers_root, slug)
        })
}

/// #1842(b) POST-check leg for an APPROVAL park: a close whose marker landed
/// AFTER this park registered — the check-then-park window — must not leave a
/// live pending entry (`peer_list` hides a closed peer and `peer_respond`
/// refuses it, so it would stay parked until the connection tears down).
/// Cancels the just-registered entry fail-closed, with the SAME reason the
/// close sweep ([`cancel_peer_pending_on_close`]) uses. Returns whether the
/// park was refused.
///
/// Together with the precheck this is race-free: the close writes its durable
/// marker BEFORE sweeping the pending store, and the park registers BEFORE
/// re-reading the marker — so either this post-check observes the marker, or
/// the registration happened before the marker write and the close's own sweep
/// observes the entry. Never neither.
pub(super) fn refuse_registered_approval_park_for_closed_peer(
    peers_root: &Path,
    contracts: &UiProtocolContractStores,
    session_id: &SessionKey,
    approval_id: &ApprovalId,
    turn_id: &TurnId,
) -> bool {
    if !peer_session_is_closed(peers_root, session_id) {
        return false;
    }
    contracts.approvals.cancel_pending_approval(
        session_id,
        approval_id,
        turn_id,
        APPROVAL_CANCELLED_REASON_PEER_CLOSED,
    );
    true
}

/// #1842(b) POST-check leg for a QUESTION park. Mirrors
/// [`refuse_registered_approval_park_for_closed_peer`].
pub(super) fn refuse_registered_question_park_for_closed_peer(
    peers_root: &Path,
    contracts: &UiProtocolContractStores,
    ledger: &UiProtocolLedger,
    session_id: &SessionKey,
    question_id: &octos_ui_protocol::ui_protocol::QuestionId,
) -> bool {
    if !peer_session_is_closed(peers_root, session_id) {
        return false;
    }
    if let Some(event) = cancel_question_notification(
        &contracts.user_questions,
        session_id,
        question_id,
        user_question_cancelled_reasons::PEER_CLOSED,
    ) {
        if let Err(error) = ledger.try_append_notification(event) {
            warn_ledger_failure("question cancellation", &error);
        }
    }
    true
}

pub(super) struct UiProtocolApprovalRequester {
    pub(super) ws: Arc<dyn TurnConnection>,
    pub(super) ledger: Arc<UiProtocolLedger>,
    pub(super) contracts: Arc<UiProtocolContractStores>,
    /// Held so the FIX-07 audit log can resolve `<data_dir>/audit/` from
    /// `state.sessions.lock().data_dir()` on the auto-resolved decision
    /// path (and any future direct-decision paths).
    pub(super) state: Arc<AppState>,
    /// #1842(b) — `peers/` under the RESOLVED runtime profile this turn was
    /// admitted under (`session_runtime.profile.data_dir`). The closed-peer park
    /// gate keys off THIS, never off a profile parsed from `session_id` (a raw
    /// client session key carries no profile — exactly how a reverted attempt
    /// stayed bypassable) and never off a `state.profiles` re-lookup (a dynamic
    /// profile runtime is not in that map). See [`peer_session_is_closed`].
    pub(super) peers_root: PathBuf,
    pub(super) session_id: SessionKey,
    pub(super) turn_id: TurnId,
    pub(super) features: ConnectionUiFeatures,
    pub(super) mcp_text: Option<Arc<dyn octos_agent::mcp::text::Ui>>,
}

#[async_trait::async_trait]
impl octos_agent::ToolApprovalRequester for UiProtocolApprovalRequester {
    fn mcp_text(&self) -> Option<Arc<dyn octos_agent::mcp::text::Ui>> {
        self.mcp_text.clone()
    }

    async fn request_approval(&self, request: ToolApprovalRequest) -> ToolApprovalDecision {
        if let Some(group) = self.ws.group()
            && !group.current(&self.state, &self.ledger).await
        {
            return ToolApprovalDecision::Deny;
        }
        let approval_id = ApprovalId::new();
        // UPCR-2026-035: a once-only approval (a host-routed app tool's exact
        // call) is never answered by a remembered scope.
        let once_only = request.once_only;
        // UPCR-2026-036 (OctoSense ADR 0004 G1): an external client's
        // approval belongs to that client. The host and every other
        // connection neither see it (live, on replay, in pending lists and
        // hydrate) nor answer it. Registered before anything about it
        // reaches the ledger.
        let external_turn = self.ws.is_external();
        if external_turn && self.ws.group().is_none() {
            crate::api::host_managed::register_external_prompt(
                &approval_id.0.to_string(),
                self.ws.connection_id().0,
            );
        }
        let event = approval_event_from_tool_request(
            request,
            self.session_id.clone(),
            approval_id.clone(),
            self.turn_id.clone(),
            self.features,
        );

        self.request_event(event, once_only, None, None).await
    }

    async fn request_resource_approval(
        &self,
        request: ToolApprovalRequest,
        workspace: &str,
        rule: &octos_core::resource_rules::ResourceRule,
    ) -> ToolApprovalDecision {
        approval_rules::request_card(self, request, workspace, rule).await
    }

    async fn request_browser_action_approval(
        &self,
        request: ToolApprovalRequest,
        details: octos_ui_protocol::browser_action::ApprovalBrowserActionDetails,
        cancel_rx: tokio::sync::watch::Receiver<Option<String>>,
    ) -> octos_agent::ToolApprovalOutcome {
        browser_view::effects::request_browser_approval(self, request, details, cancel_rx).await
    }
}

impl UiProtocolApprovalRequester {
    pub(super) async fn request_event(
        &self,
        event: ApprovalRequestedEvent,
        once_only: bool,
        connector: Option<crate::ui_stores::approvals::ConnectorDecision>,
        resource: Option<crate::ui_stores::approvals::WorkspaceRuleOffer>,
    ) -> ToolApprovalDecision {
        let approval_id = event.approval_id.clone();
        let external_turn = self.ws.is_external();
        // Scope-policy short circuit: if the user previously chose
        // `approve_for_*` for a matching tool/turn/session, resolve this
        // approval automatically. Emit BOTH:
        //   1. `approval/auto_resolved` (FIX-06): informational, carries
        //      the scope/match identifiers so the client can reason about
        //      *why* the request did not surface.
        //   2. `approval/decided` (FIX-07): the canonical durable record
        //      of the decision; flagged with `auto_resolved = true` and
        //      a `policy_id` so audit/replay treat it identically to a
        //      manual decision.
        // The audit log writer also runs here so auto-resolved decisions
        // appear in the JSON-Lines log next to manual ones (compliance
        // requirement: every decision is recorded).
        //
        // An external client's answer never records a scope, so a scope that
        // matches its turn was recorded by someone else (the host): it may
        // deny for the external client (fail closed) but never approve.
        if let Some(hit) = (!once_only)
            .then(|| {
                self.contracts
                    .scopes
                    .lookup(&self.session_id, &event.tool_name, &self.turn_id)
            })
            .flatten()
            .filter(|hit| !(external_turn && hit.decision == ApprovalDecision::Approve))
        {
            // FIX-01: `ApprovalDecision` is non-Copy because of `Unknown(String)`;
            // clone for the wire payload so the original survives for the
            // runtime decision below.
            let auto = ApprovalAutoResolvedEvent {
                session_id: self.session_id.clone(),
                topic: self.session_id.topic().map(ToOwned::to_owned),
                approval_id: approval_id.clone(),
                turn_id: self.turn_id.clone(),
                tool_name: event.tool_name.clone(),
                scope: hit.scope_wire().to_owned(),
                scope_match: hit.scope_match.clone(),
                decision: hit.decision.clone(),
            };
            // Best-effort: if the notification fails to send (connection
            // closed) we still apply the recorded decision — the runtime
            // already trusts the policy. Per FIX-04, `approval/auto_resolved`
            // is durable: drops surface as `protocol/replay_lossy`.
            let _ = send_notification_durable_offloaded_budgeted(
                &self.ws,
                &self.ledger,
                UiNotification::ApprovalAutoResolved(auto),
            )
            .await;

            // FIX-07: build + emit the canonical `approval/decided` record.
            // `decided_by` is empty because the decision is system-issued
            // (matches the spec's "system-decided" convention).
            let policy_id = format!("policy:{}:{}", hit.scope_wire(), hit.scope_match);
            let decided_event = ApprovalDecidedEvent {
                session_id: self.session_id.clone(),
                topic: self.session_id.topic().map(ToOwned::to_owned),
                approval_id: approval_id.clone(),
                turn_id: self.turn_id.clone(),
                decision: hit.decision.clone(),
                scope: Some(hit.scope_wire().to_owned()),
                decided_at: Utc::now(),
                decided_by: String::new(),
                auto_resolved: true,
                policy_id: Some(policy_id),
                client_note: None,
            };
            match send_notification_durable_offloaded_budgeted(
                &self.ws,
                &self.ledger,
                UiNotification::ApprovalDecided(decided_event.clone()),
            )
            .await
            {
                Err(SendError::LifecycleFailure(reason)) => {
                    tracing::warn!(
                        reason,
                        "auto-resolved decision was not durable; denying execution"
                    );
                    return ToolApprovalDecision::Deny;
                }
                Err(error) => {
                    tracing::warn!(
                        ?error,
                        "auto-resolved decision was durable but not delivered live"
                    );
                }
                Ok(()) => {}
            }
            log_decision_tracing(&decided_event, Some(event.tool_name.as_str()));
            if let Some(sessions) = self.state.sessions.as_ref() {
                let data_dir = sessions.lock().await.data_dir();
                let audit = self.contracts.audit_log(&data_dir);
                if let Err(error) = audit.record(&decided_event, Some(event.tool_name.as_str())) {
                    tracing::warn!(
                        target: "octos.approvals.decision",
                        approval_id = %decided_event.approval_id.0,
                        error = %error,
                        "failed to append approval audit log entry (auto-resolved)"
                    );
                }
            }
            return match hit.decision {
                ApprovalDecision::Approve => ToolApprovalDecision::Approve,
                ApprovalDecision::Deny => ToolApprovalDecision::Deny,
                // FIX-01: forward-compat fallback. A recorded decision the
                // current server doesn't understand fails closed.
                ApprovalDecision::Unknown(_) => ToolApprovalDecision::Deny,
            };
        }

        // #1842(b) PRE-check — a CLOSED peer must never park. `peer_list` hides
        // a closed peer and `peer_respond` refuses it, so a park registered
        // here would be invisible AND unanswerable until the connection tears
        // down. Fail closed with the same verdict the close sweep produces
        // (dropped oneshot → Deny), and register nothing at all.
        if peer_session_is_closed(&self.peers_root, &self.session_id) {
            tracing::debug!(
                target: "octos::ui_protocol::ws",
                session = %self.session_id,
                tool = %event.tool_name,
                "refusing an approval park for a CLOSED peer (fail-closed deny)"
            );
            return ToolApprovalDecision::Deny;
        }

        // UPCR-2026-035: a host-routed call's approval belongs to the peer's
        // host connection only: other connections neither see it (live or on
        // replay) nor answer it. Registered before the ledger append below.
        // The entry records the owning connection and the peer's route, so
        // `approval/respond` checks connections, never a (client-chosen) turn
        // id.
        let host_route = (event.approval_kind.as_deref() == Some(approval_kinds::HOST_TOOL))
            .then(|| {
                crate::peers::host_tools::host_route_for_session(&self.peers_root, &self.session_id)
            })
            .flatten();
        let response_rx = self.contracts.approvals.request_runtime_entry(
            event.clone(),
            Some(self.ws.connection_id().0),
            once_only || self.ws.group().is_some(),
            host_route.clone(),
            connector,
            resource,
            self.ws
                .group()
                .map(super::external_turns::AdmittedGroup::approval),
        );
        if let Some(route) = host_route {
            crate::peers::host_tools::register_host_approval(&approval_id.0.to_string(), route);
        }
        if external_turn && self.ws.group().is_none() {
            self.contracts.approvals.mark_external(&approval_id);
        }

        // #1449 drop-guard: arm a guard keyed to THIS pending approval the
        // instant it is registered. If our future is dropped before a clean
        // resolution (per-tool timeout, turn interrupt, panic, connection
        // close), the guard's `Drop` cancels the entry — guaranteeing the
        // kept-pending-on-`Closed` wait below can never hang the turn forever
        // on an approval no client will answer. Disarmed on every clean exit.
        let mut waiter_guard = PendingApprovalWaiterGuard::new(
            self.contracts.clone(),
            self.session_id.clone(),
            approval_id.clone(),
            self.turn_id.clone(),
        );

        // #1842(b) POST-check — closes the check-then-park window: a close
        // whose durable marker landed between the precheck and the register
        // above would otherwise be missed by BOTH this park and the close's
        // pending sweep. Runs before the wake + the `approval/requested` send,
        // so a refused park leaves nothing on the wire either.
        if refuse_registered_approval_park_for_closed_peer(
            &self.peers_root,
            self.contracts.as_ref(),
            &self.session_id,
            &approval_id,
            &self.turn_id,
        ) {
            waiter_guard.disarm();
            drop(response_rx);
            tracing::debug!(
                target: "octos::ui_protocol::ws",
                session = %self.session_id,
                approval_id = %approval_id.0,
                "peer closed while this approval was registering; cancelled the park"
            );
            return ToolApprovalDecision::Deny;
        }

        // #peer-respond — a peer parking on an approval is surfaced as
        // `awaiting_input` and answered via `peer_respond` PURELY through the
        // process-global pending store: `request_runtime` above already
        // registered this `(approval_id, session)` entry, which peer_list /
        // peer_respond read authoritatively. Nothing is written to the peer's
        // filesystem here, so a peer can never park invisibly on an fs failure.

        // #peer-awaiting-wake — the peer is now GENUINELY parked (its pending
        // oneshot is registered by `request_runtime` above). WAKE its originator
        // (master) with an autonomous continuation so an IDLE master is notified
        // to answer it via peer_list → peer_respond, instead of only discovering
        // the block if it happens to be taking turns. This runs ONLY on the real
        // park path: the scope-policy AUTO-RESOLVE short-circuit returned far
        // above (before `request_runtime`), so an auto-approved request never
        // reaches here and never wakes the master. No-op for a non-peer session
        // or an unresolvable originator. The enqueue is a quick scheduler push —
        // it does NOT block; we await `response_rx` below exactly as before, and
        // the woken master resolves that oneshot from a different task.
        wake_master_on_peer_awaiting_input(
            self.state.as_ref(),
            &self.session_id,
            &approval_id.0.to_string(),
            PeerPendingKind::Approval,
            &peer_pending_prompt_summary(&event.title, &event.body),
        );

        // Approvals are durable: if the WS drop strands the request, the
        // ledger still records it and the client can rehydrate.
        if let Err(err) = send_notification_durable_offloaded_budgeted(
            &self.ws,
            &self.ledger,
            UiNotification::ApprovalRequested(event),
        )
        .await
        {
            match err {
                SendError::Closed | SendError::FatalClosed => {
                    // Keep the approval pending: a reconnecting client replays
                    // the ledger and can still answer. `waiter_guard` is the
                    // backstop that releases the wait if it never reconnects.
                    tracing::warn!(
                        target: "octos::ui_protocol::ws",
                        error = ?err,
                        "approval/requested direct delivery failed; waiting for reconnect/replay"
                    );
                }
                other => {
                    cancel_approval_after_request_send_failure(
                        self.contracts.as_ref(),
                        &self.ws,
                        &self.ledger,
                        &self.session_id,
                        &approval_id,
                        &self.turn_id,
                    )
                    .await;
                    // Explicit cancel already ran; disarm so `Drop` does not
                    // re-cancel (a no-op on a now-cancelled entry, but cleaner).
                    waiter_guard.disarm();
                    tracing::warn!(
                        target: "octos::ui_protocol::ws",
                        error = ?other,
                        "approval/requested notification not delivered; denying"
                    );
                    return ToolApprovalDecision::Deny;
                }
            }
        }

        // Await boundary: the turn stays paused until the client decides
        // (resolves the oneshot) or the entry is cancelled (sender dropped →
        // Err → Deny). If OUR future is dropped here, `waiter_guard` cancels
        // the entry so this can never block indefinitely.
        let decision = response_rx.await.unwrap_or(ApprovalDecision::Deny);
        // Clean resolution — disarm so the guard does not re-cancel.
        waiter_guard.disarm();
        // N117: an approval answered while the binding was being revoked must
        // not authorize anything. Recheck under the group admission lock —
        // the workspace-write gate rechecks again before every write, so a
        // revoke landing after this check is still refused there.
        if matches!(decision, ApprovalDecision::Approve)
            && let Some(group) = self.ws.group()
        {
            let _permit = self.ledger.group_admission.lock().await;
            if !group.current(&self.state, &self.ledger).await {
                return ToolApprovalDecision::Deny;
            }
        }
        match decision {
            ApprovalDecision::Approve => ToolApprovalDecision::Approve,
            ApprovalDecision::Deny => ToolApprovalDecision::Deny,
            // FIX-01 added Unknown(_) for forward-compat. Treat any
            // unrecognized decision as Deny — fail closed at the trust
            // boundary.
            ApprovalDecision::Unknown(_) => ToolApprovalDecision::Deny,
        }
    }
}

/// #2811 — async so the cancel notification enqueues through the same
/// budgeted offloaded durable lane the calling arms use (#2815): a send
/// that failed on a stalled consumer left the very same queue full, so an
/// unbudgeted cooperative park here would move the hang one frame later.
/// The `approval/cancelled` ledger row is appended by `prepare_durable_send`
/// before the enqueue attempt, so a shed cancel frame still reaches a
/// reconnecting client via replay.
pub(super) async fn cancel_approval_after_request_send_failure(
    contracts: &UiProtocolContractStores,
    ws: &dyn TurnConnection,
    ledger: &UiProtocolLedger,
    session_id: &SessionKey,
    approval_id: &ApprovalId,
    turn_id: &TurnId,
) {
    let Some(cancelled) = contracts.approvals.cancel_pending_approval(
        session_id,
        approval_id,
        turn_id,
        APPROVAL_CANCELLED_REASON_REQUEST_SEND_FAILED,
    ) else {
        return;
    };

    let _ = send_notification_durable_offloaded_budgeted(
        ws,
        ledger,
        UiNotification::ApprovalCancelled(ApprovalCancelledEvent {
            session_id: session_id.clone(),
            topic: session_id.topic().map(ToOwned::to_owned),
            approval_id: cancelled.approval_id,
            turn_id: cancelled.turn_id,
            reason: APPROVAL_CANCELLED_REASON_REQUEST_SEND_FAILED.to_owned(),
        }),
    )
    .await;
}

/// Record every cancelled question before waiting on any transport queue.
/// A second abort while sending must not lose the remainder of a drained batch.
pub(super) async fn cancel_turn_questions_durable(
    ws: &dyn TurnConnection,
    ledger: &UiProtocolLedger,
    questions: &PendingQuestionStore,
    session_id: &SessionKey,
    turn_id: &TurnId,
) {
    let sends = questions
        .cancel_pending_for_turn(
            session_id,
            turn_id,
            user_question_cancelled_reasons::TURN_INTERRUPTED,
        )
        .into_iter()
        .filter_map(|question| {
            prepare_durable_send(
                ws,
                ledger,
                UiNotification::UserQuestionCancelled(
                    UserQuestionCancelledEvent::turn_interrupted(
                        session_id.clone(),
                        question.question_id,
                        question.turn_id,
                    ),
                ),
            )
            .ok()
            .flatten()
        })
        .collect::<Vec<_>>();
    for (frame, meta) in sends {
        let sent = ws.send_durable_offloaded(frame, &meta.method).await;
        let _ = finish_durable_send(ws, ledger, meta, sent);
    }
}

pub(super) fn cancel_question_notification(
    questions: &PendingQuestionStore,
    session_id: &SessionKey,
    question_id: &octos_ui_protocol::ui_protocol::QuestionId,
    reason: &str,
) -> Option<UiNotification> {
    let question = questions.cancel_pending_question(session_id, question_id, reason)?;
    Some(UiNotification::UserQuestionCancelled(
        UserQuestionCancelledEvent::new(
            session_id.clone(),
            question.question_id,
            question.turn_id,
            reason,
        ),
    ))
}

/// RAII drop-guard around the approval requester's wait on `response_rx`
/// (#1449) — the approval-store analogue of [`PendingQuestionWaiterGuard`].
///
/// #1449 keeps an approval PENDING when the direct `approval/requested` send
/// fails with `Closed`/`FatalClosed` (betting on a reconnect + ledger replay to
/// redeliver it), instead of failing closed with an immediate deny. That is the
/// right call for a transient disconnect, but it removes the one thing that
/// previously guaranteed the waiting tool future could not block forever. If
/// the client never reconnects AND the turn is autonomous (so it outlives the
/// connection and the `cancel_pending_for_turn` drain never fires),
/// `response_rx.await` would otherwise park indefinitely on an approval no
/// client can answer.
///
/// This guard ties cleanup to the lifetime of the waiting future itself: if the
/// future is dropped before a clean resolution — a per-tool timeout firing, a
/// turn interrupt aborting the task, a panic unwinding, or the connection
/// closing — `Drop` CANCELS the matching pending approval. Cancellation drops
/// the entry's runtime sender, so `response_rx.await` resolves to `Err` and the
/// tool fails closed (`Deny`) rather than hanging. It also closes the same
/// cancel-on-interrupt race the question guard does (an approval inserted after
/// the turn-interrupt drain would otherwise leak).
///
/// DISARMED on a clean resolution (a decision arrived, or an explicit
/// send-failure cancel already ran). `cancel_pending_approval` only acts on a
/// still-`Pending` entry, so an armed drop after a clean resolution is harmless.
pub(super) struct PendingApprovalWaiterGuard {
    pub(super) contracts: Arc<UiProtocolContractStores>,
    pub(super) session_id: SessionKey,
    pub(super) approval_id: ApprovalId,
    pub(super) turn_id: TurnId,
    pub(super) armed: bool,
}

impl PendingApprovalWaiterGuard {
    pub(super) fn new(
        contracts: Arc<UiProtocolContractStores>,
        session_id: SessionKey,
        approval_id: ApprovalId,
        turn_id: TurnId,
    ) -> Self {
        Self {
            contracts,
            session_id,
            approval_id,
            turn_id,
            armed: true,
        }
    }

    /// Mark the wait as resolved cleanly so the guard does not cancel on drop.
    pub(super) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PendingApprovalWaiterGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        // Resolve the waiter by cancelling the still-pending entry (drops its
        // runtime sender → `response_rx` errs → Deny). Best-effort and without
        // a wire notification here: on a dropped future the connection is
        // typically gone, and the turn-interrupt path emits `approval/cancelled`
        // wherever a live client still exists.
        self.contracts.approvals.cancel_pending_approval(
            &self.session_id,
            &self.approval_id,
            &self.turn_id,
            APPROVAL_CANCELLED_REASON_WAITER_DROPPED,
        );
    }
}

/// UPCR-2026-023 bridge: implements the agent's [`UserQuestionRequester`]
/// trait by minting a `question_id`, parking the request in the
/// [`PendingQuestionStore`], emitting `user_question/requested`, and awaiting
/// the oneshot the `user_question/respond` handler resolves. Mirrors
/// [`UiProtocolApprovalRequester`] end-to-end.
///
/// The requester is gated on the connection negotiating `user_question.v1`:
/// when the feature is NOT negotiated this requester is never installed (the
/// task-local stays unset), so the `ask_user_question` tool degrades to its
/// structured-metadata fallback and the turn never hard-blocks.
pub(super) struct SessionUserQuestionRequester {
    pub(super) ws: Arc<dyn TurnConnection>,
    pub(super) ledger: Arc<UiProtocolLedger>,
    pub(super) contracts: Arc<UiProtocolContractStores>,
    /// #peer-awaiting-wake — held so a peer parking on a question can resolve
    /// its `peers/<slug>/originator` (via `state.profiles`) and WAKE the master.
    /// (The approval requester already holds `state`; this mirrors it.)
    pub(super) state: Arc<AppState>,
    /// #1842(b) — `peers/` under the RESOLVED runtime profile, for the
    /// closed-peer park gate. See [`UiProtocolApprovalRequester::peers_root`].
    pub(super) peers_root: PathBuf,
    pub(super) session_id: SessionKey,
    pub(super) turn_id: TurnId,
}

/// RAII drop-guard around the requester's wait on `response_rx`
/// (UPCR-2026-023, fix #2). If the `ask_user_question` tool's future is
/// dropped while it is parked on the answer — a per-tool timeout firing, a
/// turn interrupt aborting the task, a panic unwinding, or the connection
/// closing — this guard's `Drop` CANCELS the matching pending-question store
/// entry (resolving the waiter as cancelled and removing the entry) instead
/// of leaking it forever.
///
/// This closes the cancel-on-interrupt race codex flagged: the turn-interrupt
/// drain (`cancel_pending_for_turn`) only cancels entries that are visible at
/// drain time, so a question inserted AFTER the drain (the narrow window
/// between drain and the agent task actually stopping) would otherwise leak.
/// The guard makes cancellation robust regardless of drain timing because it
/// is keyed to the lifetime of the waiting future itself, not to a one-shot
/// sweep.
///
/// The guard is DISARMED on a clean resolution (`Answered`/`Cancelled`/wire
/// send failure), where the store entry has already moved out of `Pending`
/// and re-cancelling would be a no-op anyway. `cancel_pending_question` only
/// acts on a still-`Pending` entry, so an armed drop after a clean resolution
/// is harmless — disarming just skips the redundant lock.
pub(super) struct PendingQuestionWaiterGuard {
    pub(super) ledger: Arc<UiProtocolLedger>,
    pub(super) contracts: Arc<UiProtocolContractStores>,
    pub(super) session_id: SessionKey,
    pub(super) question_id: octos_ui_protocol::ui_protocol::QuestionId,
    pub(super) armed: bool,
}

impl PendingQuestionWaiterGuard {
    pub(super) fn new(
        contracts: Arc<UiProtocolContractStores>,
        ledger: Arc<UiProtocolLedger>,
        session_id: SessionKey,
        question_id: octos_ui_protocol::ui_protocol::QuestionId,
    ) -> Self {
        Self {
            contracts,
            ledger,
            session_id,
            question_id,
            armed: true,
        }
    }

    /// Mark the wait as resolved cleanly so the guard does not cancel on drop.
    pub(super) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PendingQuestionWaiterGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Some(event) = cancel_question_notification(
            &self.contracts.user_questions,
            &self.session_id,
            &self.question_id,
            user_question_cancelled_reasons::WAITER_DROPPED,
        ) {
            // Drop cannot await or block on a transport queue. Append once;
            // live subscribers and reconnect replay consume the same event.
            if let Err(error) = self.ledger.try_append_notification(event) {
                warn_ledger_failure("question cancellation", &error);
            }
        }
    }
}

#[async_trait::async_trait]
impl octos_agent::UserQuestionRequester for SessionUserQuestionRequester {
    async fn request_user_question(&self, request: UserQuestionRequest) -> UserQuestionOutcome {
        let question_id = octos_ui_protocol::ui_protocol::QuestionId::new();
        let event = UserQuestionRequestedEvent {
            session_id: self.session_id.clone(),
            topic: self.session_id.topic().map(ToOwned::to_owned),
            question_id: question_id.clone(),
            turn_id: self.turn_id.clone(),
            title: request.title,
            body: request.body,
            questions: request.questions,
        };

        // #1842(b) PRE-check — a CLOSED peer must never park (see the approval
        // requester for the full rationale). Fail closed exactly as the close
        // sweep does: `Cancelled`, with nothing registered.
        if peer_session_is_closed(&self.peers_root, &self.session_id) {
            tracing::debug!(
                target: "octos::ui_protocol::ws",
                session = %self.session_id,
                "refusing a question park for a CLOSED peer (fail-closed cancel)"
            );
            return UserQuestionOutcome::Cancelled;
        }

        // UPCR-2026-036 (OctoSense ADR 0004 G1): an external client's
        // question belongs to that client, like its approvals: the host and
        // every other connection neither see it nor answer it. Registered
        // before the question is pending or reaches the ledger.
        if self.ws.is_external() {
            crate::api::host_managed::register_external_prompt(
                &question_id.0.to_string(),
                self.ws.connection_id().0,
            );
        }
        let response_rx = self
            .contracts
            .user_questions
            .request_runtime_owned(event.clone(), Some(self.ws.connection_id().0));
        if self.ws.is_external() {
            self.contracts.user_questions.mark_external(&question_id);
        }

        // #2 — RAII drop-guard. Arm a guard keyed to THIS pending entry the
        // instant it is registered. If our future is dropped before a clean
        // resolution (per-tool timeout firing, turn interrupt aborting the
        // task, panic, connection close) the guard's `Drop` cancels the entry,
        // closing the cancel-on-interrupt race (an entry inserted after the
        // turn-interrupt drain would otherwise leak). We disarm it on every
        // clean exit path below.
        let mut waiter_guard = PendingQuestionWaiterGuard::new(
            self.contracts.clone(),
            self.ledger.clone(),
            self.session_id.clone(),
            question_id.clone(),
        );

        // #1842(b) POST-check — closes the check-then-park window (mirrors the
        // approval requester), before the wake and the wire send.
        if refuse_registered_question_park_for_closed_peer(
            &self.peers_root,
            self.contracts.as_ref(),
            &self.ledger,
            &self.session_id,
            &question_id,
        ) {
            waiter_guard.disarm();
            drop(response_rx);
            tracing::debug!(
                target: "octos::ui_protocol::ws",
                session = %self.session_id,
                question_id = %question_id.0,
                "peer closed while this question was registering; cancelled the park"
            );
            return UserQuestionOutcome::Cancelled;
        }

        // #peer-respond — a peer parking on a question is surfaced as
        // `awaiting_input` and answered via `peer_respond` PURELY through the
        // process-global pending store: `request_runtime` above registered this
        // `(question_id, session)` entry (with its full per-question options),
        // which peer_list / peer_respond read authoritatively. No peer-filesystem
        // write happens here, so an OPEN peer can never park invisibly — and a
        // CLOSED one never gets here at all (#1842 park gate above).

        // #peer-awaiting-wake — the peer is now GENUINELY parked (its pending
        // oneshot is registered by `request_runtime` above). WAKE its originator
        // (master) so an IDLE master is notified to answer via peer_list →
        // peer_respond. Unlike the approval requester there is no auto-resolve
        // short-circuit for questions — every question genuinely parks — so the
        // wake fires for each. No-op for a non-peer session or an unresolvable
        // originator. The enqueue does NOT block; we await `response_rx` below
        // exactly as before, and the woken master resolves it from a different
        // task.
        //
        // The shared peer conversation: a question asked in the PERSON's turn
        // of a host-owned app peer is theirs to answer in the app (the host
        // answers it on the peer's session), so it does not wake the system
        // agent.
        if !crate::peers::turn_origin::is_person_turn(&self.session_id, &self.turn_id) {
            wake_master_on_peer_awaiting_input(
                self.state.as_ref(),
                &self.session_id,
                &question_id.0.to_string(),
                PeerPendingKind::Question,
                &peer_pending_prompt_summary(&event.title, &event.body),
            );
        }

        // A detached server-owned turn can park for a reconnecting client:
        // its question is durable and remains answerable under normal scope
        // checks. Other delivery failures retain the fail-closed fallback.
        if let Err(err) = send_notification_durable_offloaded_budgeted(
            &self.ws,
            &self.ledger,
            UiNotification::UserQuestionRequested(event),
        )
        .await
            && !(self.ws.server_owns_turns()
                && matches!(err, SendError::Closed | SendError::FatalClosed))
        {
            // Explicit send-failure cancellation records the precise reason;
            // disarm the guard so its `Drop` does not also fire (a no-op on a
            // now-cancelled entry, but cleaner to skip).
            if let Some(event) = cancel_question_notification(
                &self.contracts.user_questions,
                &self.session_id,
                &question_id,
                user_question_cancelled_reasons::REQUEST_SEND_FAILED,
            ) {
                if let Err(error) = self.ledger.try_append_notification(event) {
                    warn_ledger_failure("question cancellation", &error);
                }
            }
            waiter_guard.disarm();
            tracing::warn!(
                target: "octos::ui_protocol::ws",
                error = ?err,
                "user_question/requested notification not delivered; degrading to fallback"
            );
            return UserQuestionOutcome::Unsupported;
        }

        // This is the await boundary: the turn stays paused until the client
        // answers via user_question/respond (resolves the oneshot) or the turn
        // is interrupted (cancel_pending_for_turn drops the sender → Err). If
        // OUR future is dropped here, `waiter_guard` cancels the entry.
        let outcome = match response_rx.await {
            Ok(answers) => {
                // Answered questions cannot later be cancelled. Release the
                // request-to-cancellation privacy marker on this known outcome.
                self.ledger
                    .forget_answered_external_question(&self.session_id, &question_id);
                UserQuestionOutcome::Answered(answers)
            }
            Err(_) => UserQuestionOutcome::Cancelled,
        };
        // Clean resolution — the store entry has already left `Pending`
        // (Answered) or its sender was dropped by the turn-interrupt drain
        // (Cancelled). Disarm so the guard does not re-cancel.
        waiter_guard.disarm();
        outcome
    }
}

pub(super) fn approval_event_from_tool_request(
    request: ToolApprovalRequest,
    session_id: SessionKey,
    approval_id: ApprovalId,
    turn_id: TurnId,
    features: ConnectionUiFeatures,
) -> ApprovalRequestedEvent {
    let mut event = ApprovalRequestedEvent::generic(
        session_id,
        approval_id,
        turn_id,
        request.tool_name,
        request.title,
        request.body,
    );

    // UPCR-2026-035: a host-routed app tool's approval always carries what
    // the host needs to render its own sheet (the owning app, the tool, the
    // exact arguments, the caller). It is only ever sent to the host.
    if let Some(details) = request.host_tool {
        event.approval_kind = Some(approval_kinds::HOST_TOOL.to_owned());
        event.risk = Some(details.risk.clone());
        event.typed_details = Some(ApprovalTypedDetails::host_tool(details));
        return event;
    }

    if features.typed_approvals {
        // Risk is derived from the tool manifest, not from the tool's own
        // payload — a malicious tool cannot self-attest as `low`. Default
        // `unspecified` makes "manifest didn't say" visible in the UI badge
        // instead of silently advertising `medium`. This applies to every
        // tool surface (shell, plugin, future MCP) — audit #715: previously
        // gated on `tool_name == "shell"`, leaving plugin approvals with no
        // risk classification on the wire even though manifest-driven gating
        // engaged server-side (PR #712).
        event.risk = Some(server_risk_for(&event.tool_name));

        // `bash` and `exec_command` are Codex-style aliases of `shell` (one
        // family in the tool registry) and gate the same commands, so a
        // client gets the same typed command details whichever one ran.
        if matches!(event.tool_name.as_str(), "shell" | "bash" | "exec_command") {
            let command = request.command;
            if command.is_some() || request.cwd.is_some() {
                event.approval_kind = Some(approval_kinds::COMMAND.to_owned());
                // `cwd` is path-shaped: sanitise before it lands in display
                // strings (typed_details, render hints).
                let safe_cwd = request.cwd.as_deref().map(sanitize_display_path);
                event.typed_details = Some(ApprovalTypedDetails::command(
                    ApprovalCommandDetails {
                        argv: Vec::new(),
                        command_line: command,
                        cwd: safe_cwd,
                        env_keys: Vec::new(),
                        tool_call_id: Some(request.tool_id),
                    },
                    None,
                ));
                event.render_hints = Some(ApprovalRenderHints {
                    default_decision: Some("deny".to_owned()),
                    primary_label: Some("Approve".to_owned()),
                    secondary_label: Some("Deny".to_owned()),
                    danger: Some(false),
                    monospace_fields: vec![
                        "typed_details.command.command_line".to_owned(),
                        "typed_details.command.cwd".to_owned(),
                    ],
                });
            }
        }
    }

    event
}

/// Resolve the manifest-declared risk for `tool_name`. Falls back to
/// `unspecified` when the registry has no entry.
pub(super) fn server_risk_for(tool_name: &str) -> String {
    octos_ui_protocol::ui_protocol::tool_approval_risk(tool_name)
}

#[cfg(test)]
mod appui_retry_context_pressure_tests {
    use super::*;
    use octos_core::ToolCall;

    #[test]
    fn appui_bridge_retry_strips_reasoning_and_persists_across_iteration_bounce() {
        let dir = tempfile::tempdir().expect("tempdir");
        let session_id = SessionKey::new("api", "test-appui-retry-reasoning");
        let runtime = Arc::new(ServerRuntime::default());
        let cm = Arc::new(StdMutex::new(ContextManager::new(
            session_id.0.clone(),
            None,
        )));
        let bridge = AppUiPromptContextBridge::new(
            runtime,
            session_id,
            dir.path().to_path_buf(),
            cm,
            false,
        );

        let mut messages = vec![
            Message::system("You are a coding assistant."),
            Message::user("Solve optimization problem."),
        ];
        for i in 0..3 {
            let call_id = format!("call_{i}");
            let mut assistant = Message::assistant("");
            assistant.reasoning_content = Some(format!("deep_thought_{i} ").repeat(1_500));
            assistant.tool_calls = Some(vec![ToolCall {
                id: call_id.clone(),
                name: "shell".to_string(),
                arguments: serde_json::json!({"command": "echo ok"}),
                metadata: None,
            }]);
            messages.push(assistant);
            let mut tool = Message::user("ok");
            tool.role = MessageRole::Tool;
            tool.tool_call_id = Some(call_id);
            messages.push(tool);
        }

        let make_req = |phase: PromptContextPhase, iteration: u32| PromptContextRequest {
            phase,
            iteration,
            provider_name: "oasp".to_string(),
            model_id: "DeepSeek-V4.1-Flash".to_string(),
            context_window: 110_464,
            cancel: None,
        };

        // 1. Normal TurnStart below 85% budget retains DeepSeek reasoning.
        let r_start = bridge
            .prepare_prompt(make_req(PromptContextPhase::TurnStart, 1), &mut messages)
            .expect("turn start");
        assert!(
            messages.iter().any(|m| m.reasoning_content.is_some()),
            "TurnStart below budget should preserve reasoning for EffortAndThinkingToggle model"
        );
        let tokens_before = r_start.token_estimate.expect("token estimate");

        // 2. Provider rejects with ContextOverflow -> Retry strips all reasoning.
        let r_retry = bridge
            .prepare_prompt(make_req(PromptContextPhase::Retry, 1), &mut messages)
            .expect("retry");
        assert!(
            messages.iter().all(|m| m.reasoning_content.is_none()),
            "Retry must strip all non-protected reasoning_content even below 85% heuristic budget"
        );
        assert!(r_retry.token_estimate.expect("retry tokens") < tokens_before);

        // 3. Simulate loop_runner's `Retry -> continue -> Iteration` bounce:
        //    Iteration MUST NOT restore the overflowing reasoning back into `messages`.
        let _r_mid = bridge
            .prepare_prompt(make_req(PromptContextPhase::Iteration, 2), &mut messages)
            .expect("iteration after retry");
        assert!(
            messages.iter().all(|m| m.reasoning_content.is_none()),
            "Iteration immediately following Retry must keep reasoning stripped"
        );

        // 4. Fresh TurnStart resets turn-local retry pressure cleanly.
        messages.push(Message::user("Next user turn."));
        let _r_next_turn = bridge
            .prepare_prompt(make_req(PromptContextPhase::TurnStart, 1), &mut messages)
            .expect("next turn start");
        assert!(
            messages.iter().any(|m| m.reasoning_content.is_some()),
            "next TurnStart should reset turn-local retry_pressure_level"
        );
    }
}

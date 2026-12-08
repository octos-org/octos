//! Host/autonomous peer staging, fleet coordination, host tools, and sub-provider mutations.

use super::*;

/// #2674 — the display identity of a profile's primary model (provider
/// family + model id, never credentials). `None` unless both halves are
/// configured.
pub(super) fn primary_model_identity(
    config: &crate::profiles::ProfileConfig,
) -> Option<(String, String)> {
    let provider = config.primary_provider()?.to_owned();
    let model = config.primary_model()?.to_owned();
    Some((provider, model))
}

/// UPCR-2026-034 — the effective model of a peer: its recorded lane's
/// provider/model, or the profile's primary identity (`{"lane": "primary"}`
/// alone when no primary is resolvable, #2674). Never carries credentials.
pub(super) fn peer_effective_model_json(
    lanes: &[crate::config::SubProviderConfig],
    lane: Option<&str>,
    primary: Option<&(String, String)>,
) -> Value {
    match lane.and_then(|lane| lanes.iter().rev().find(|sp| sp.key == lane)) {
        Some(sp) => json!({ "lane": sp.key, "provider": sp.provider, "model": sp.model }),
        None => match primary {
            Some((provider, model)) => {
                json!({ "lane": "primary", "provider": provider, "model": model })
            }
            None => json!({ "lane": "primary" }),
        },
    }
}

pub(super) fn host_peer_error(kind: &str, message: String) -> RpcError {
    RpcError::invalid_params(message).with_data(json!({ "kind": kind }))
}

/// The scoped profile id and its `peers/` root for a host call made on
/// behalf of `session_id`.
pub(super) fn session_peers_root(
    state: &Arc<AppState>,
    profile_id: Option<String>,
    session_id: &SessionKey,
    connection_profile_id: Option<&str>,
) -> Result<(String, PathBuf), RpcError> {
    let profile_id =
        raw_scoped_llm_profile_id(profile_id, Some(session_id), connection_profile_id)?;
    let (_, data_dir) = resolve_profile_data_dir(state, Some(&profile_id))?;
    Ok((profile_id, data_dir.join("peers")))
}

/// The host binding of a host-owned app peer; refuses any other peer.
fn require_host_binding(
    peers_root: &Path,
    slug: &str,
) -> Result<crate::peers::app_binding::PeerHostBinding, RpcError> {
    crate::peers::app_binding::read_peer_host_binding(peers_root, slug).ok_or_else(|| {
        host_peer_error(
            "peer_not_host_bound",
            format!("peer '{slug}' is not a host-owned app peer"),
        )
    })
}

/// UPCR-2026-034 — authorize a host call against a peer: the caller must be
/// the peer's recorded originator. Resolves a name or slug.
pub(super) fn authorize_host_peer_call(
    peers_root: &Path,
    peer: &str,
    caller: &SessionKey,
    host_token: Option<&str>,
) -> Result<String, RpcError> {
    let slug = resolve_peer_name_to_slug(peers_root, peer)
        .ok_or_else(|| host_peer_error("peer_not_found", format!("no peer named '{peer}'")))?;
    peer_send_input_authorized(peers_root, &slug, &caller.0).map_err(|_| {
        RpcError::permission_denied(format!(
            "only the session that owns peer '{peer}' may do this"
        ))
        .with_data(json!({ "kind": "peer_originator_mismatch" }))
    })?;
    // A host-owned app peer is controlled by the credential minted with it,
    // not by the (self-reported) originator session alone.
    if let Some(binding) = crate::peers::app_binding::read_peer_host_binding(peers_root, &slug) {
        if !crate::peers::app_binding::host_token_matches(&binding, host_token) {
            return Err(host_token_error(&slug));
        }
    }
    Ok(slug)
}

pub(super) fn host_token_error(slug: &str) -> RpcError {
    RpcError::permission_denied(format!(
        "peer '{slug}' is a host-owned app peer: present the host token it was created with"
    ))
    .with_data(json!({ "kind": "peer_host_token_mismatch" }))
}

/// UPCR-2026-034 — resume an existing host-owned app peer after checking
/// that the caller owns it and that its durable binding is unchanged.
#[allow(clippy::too_many_arguments)]
pub(super) fn resume_host_peer(
    peers_root: &Path,
    slug: &str,
    originator: &SessionKey,
    namespace: &str,
    workspace_root: &Path,
    requested_model: Option<&str>,
    lanes: &[crate::config::SubProviderConfig],
    primary: Option<(String, String)>,
    profile_id: &str,
    host_token: Option<&str>,
) -> Result<Value, RpcError> {
    let Some(dir) = staged_peer_dir(peers_root, slug) else {
        return Err(host_peer_error(
            "peer_not_found",
            format!("peer '{slug}' is not staged"),
        ));
    };
    let Some(binding) = crate::peers::app_binding::read_host_binding_in(&dir) else {
        return Err(host_peer_error(
            "peer_binding_mismatch",
            format!("peer '{slug}' exists but is not a host-owned app peer"),
        ));
    };
    peer_send_input_authorized(peers_root, slug, &originator.0).map_err(|_| {
        RpcError::permission_denied(format!("peer '{slug}' is owned by another session"))
            .with_data(json!({ "kind": "peer_originator_mismatch" }))
    })?;
    if !crate::peers::app_binding::host_token_matches(&binding, host_token) {
        return Err(host_token_error(slug));
    }
    if peer_is_closed(peers_root, slug) {
        return Err(host_peer_error(
            "peer_closed",
            format!("peer '{slug}' was closed; stage a new peer under a new name"),
        ));
    }
    if binding.memory_namespace != namespace || binding.cwd != workspace_root {
        return Err(host_peer_error(
            "peer_binding_mismatch",
            format!("peer '{slug}' is bound to a different workspace or memory namespace"),
        ));
    }
    let lane_keys: Vec<String> = lanes.iter().map(|sp| sp.key.clone()).collect();
    let model_note = match requested_model {
        Some(model) => record_peer_model_lane(peers_root, slug, Some(model), &lane_keys),
        None => None,
    };
    let lane = read_peer_model_lane(peers_root, slug);
    let entry = json!({
        "slug": slug,
        "topic": format!("peer-{slug}"),
        "brief_path": dir.join("brief.md").to_string_lossy(),
        "cwd": binding.cwd.to_string_lossy(),
        "worktree_branch": Value::Null,
        "profile_id": profile_id,
        "token_budget": Value::Null,
        "model": peer_effective_model_json(lanes, lane.as_deref(), primary.as_ref()),
        "model_note": model_note,
        "memory_namespace": binding.memory_namespace,
        "resumed": true,
    });
    let mut result = entry.as_object().cloned().unwrap_or_default();
    result.insert("peers".into(), Value::Array(vec![entry]));
    Ok(Value::Object(result))
}

/// Compute the canonical server-side peer session key for an autonomous peer
/// staged from `originating_session` under `profile_id` with `topic`.
pub(super) fn autonomous_peer_session_key(
    originating_session: &SessionKey,
    profile_id: &str,
    topic: &str,
) -> SessionKey {
    let base = originating_session.base_key();
    if originating_session.profile_id().is_some() {
        SessionKey(format!("{base}#{topic}"))
    } else if base.contains(':') {
        SessionKey(format!("{profile_id}:{base}#{topic}"))
    } else {
        SessionKey::with_profile_topic(profile_id, "api", base, topic)
    }
}

/// Outcome of trying to admit an autonomous peer kickoff turn under
/// `active_turns`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AutonomousPeerAdmission {
    /// Turn was inserted into `active_turns` and may start.
    Admitted,
    /// Another non-terminal turn is already active for this peer session.
    AlreadyRunning,
    /// Durable `peers/<slug>/closed` marker landed before admission; refuse start.
    Closed,
}

/// Atomically check both the durable close marker and active-turn occupancy
/// under `active_turns` before admitting an autonomous peer turn. Holding the
/// same `active_turns` lock as `peer_close`'s interrupt path eliminates the
/// TOCTOU race where kickoff could start a turn after `peer_close` wrote the
/// close marker and observed no active turn.
pub(super) async fn try_admit_autonomous_peer_turn(
    active_turns: &SharedActiveTurns,
    peers_root: &Path,
    slug: &str,
    peer_session: &SessionKey,
    turn: ActiveTurn,
) -> AutonomousPeerAdmission {
    let mut active = active_turns.lock().await;
    if peer_is_closed(peers_root, slug) {
        return AutonomousPeerAdmission::Closed;
    }
    let occupied = match active.get(peer_session) {
        Some(existing) => {
            let existing_state = existing.state.lock().await;
            !matches!(*existing_state, TurnState::Terminal(_))
        }
        None => false,
    };
    if occupied {
        return AutonomousPeerAdmission::AlreadyRunning;
    }
    active.insert(peer_session.clone(), turn);
    AutonomousPeerAdmission::Admitted
}

/// Open and start a staged peer session directly on the server via
/// `SessionRuntimeCache` + `run_standalone_turn`, emitting passive durable
/// `peer/updated` notifications to attached clients without requiring any
/// client-driven `session/open` + `turn/start` round-trip.
#[allow(clippy::too_many_arguments)]
pub(super) fn spawn_autonomous_peer_session(
    runtime_handle: &tokio::runtime::Handle,
    state: Arc<AppState>,
    ledger: Arc<UiProtocolLedger>,
    contracts: Arc<UiProtocolContractStores>,
    notify_ws: Arc<dyn TurnConnection>,
    originating_session: SessionKey,
    profile_id: String,
    slug: String,
    topic: String,
    brief: String,
    brief_path: String,
    cwd: PathBuf,
    worktree_branch: Option<String>,
) -> SessionKey {
    let peer_session_id = autonomous_peer_session_key(&originating_session, &profile_id, &topic);
    if peer_session_id.profile_id().is_none() {
        state
            .server_runtime()
            .session_open_profiles
            .record(peer_session_id.clone(), &profile_id);
    }
    let _ = state.server_runtime().session_workspaces.set_resolved(
        &profile_id,
        peer_session_id.clone(),
        cwd.clone(),
        Some(cwd.clone()),
        false,
    );
    register_peer_wire_session(&state, &peer_session_id);

    let peer_session_for_task = peer_session_id.clone();
    runtime_handle.spawn(async move {
        let emit_update = |status: &str, turn_id: Option<TurnId>, detail: Option<String>| {
            let _ = send_notification_durable(
                &notify_ws,
                &ledger,
                UiNotification::PeerUpdated(PeerUpdatedEvent {
                    session_id: originating_session.clone(),
                    peer_session_id: peer_session_for_task.clone(),
                    topic: topic.clone(),
                    slug: slug.clone(),
                    profile_id: profile_id.clone(),
                    status: status.to_owned(),
                    brief_path: brief_path.clone(),
                    cwd: cwd.to_string_lossy().into_owned(),
                    worktree_branch: worktree_branch.clone(),
                    turn_id,
                    detail,
                }),
            );
        };

        let profile_runtime = match ensure_session_profile_runtime(&state, Some(&profile_id)).await
        {
            Ok(Some(runtime)) => runtime,
            Ok(None) => {
                emit_update(
                    "staged",
                    None,
                    Some("profile runtime unavailable; peer staged without auto-start".to_owned()),
                );
                return;
            }
            Err(err) => {
                emit_update(
                    "failed",
                    None,
                    Some(format!(
                        "failed to resolve peer profile runtime: {}",
                        err.message
                    )),
                );
                return;
            }
        };

        let peers_root = profile_runtime.data_dir.join("peers");
        if peer_is_closed(&peers_root, &slug) {
            emit_update(
                "closed",
                None,
                Some("peer was closed before autonomous turn start".to_owned()),
            );
            return;
        }

        if let Err(err) = state
            .session_cache
            .get_or_init(
                &profile_runtime,
                peer_session_for_task.clone(),
                Some(cwd.clone()),
            )
            .await
        {
            emit_update(
                "failed",
                None,
                Some(format!("failed to materialize peer SessionRuntime: {err}")),
            );
            return;
        }

        let active_turns = state.server_runtime().active_turns.clone();
        let turn_id = TurnId::new();
        let admission =
            TurnAdmission::enter(state.server_runtime(), &peer_session_for_task, &turn_id);
        let (turn_state, interrupt_rx, steer_buffer, turn_cancel, start_tx, start_rx) = {
            let active = active_turns.lock().await;
            if peer_is_closed(&peers_root, &slug) {
                emit_update(
                    "closed",
                    None,
                    Some("peer was closed before autonomous turn start".to_owned()),
                );
                return;
            }
            let occupied = match active.get(&peer_session_for_task) {
                Some(existing) => {
                    let existing_state = existing.state.lock().await;
                    !matches!(*existing_state, TurnState::Terminal(_))
                }
                None => false,
            };
            if occupied {
                emit_update("running", None, None);
                return;
            }
            let turn_state = Arc::new(TokioMutex::new(TurnState::Active));
            let (interrupt_tx, interrupt_rx) = mpsc::channel::<()>(1);
            let interrupt_tx = Arc::new(TokioMutex::new(Some(interrupt_tx)));
            let steer_buffer: octos_agent::SharedSteerBuffer =
                Arc::new(octos_agent::SteerBuffer::default());
            let turn_cancel = tokio_util::sync::CancellationToken::new();
            let (start_tx, start_rx) = tokio::sync::oneshot::channel::<()>();
            (
                turn_state,
                (interrupt_tx, interrupt_rx),
                steer_buffer,
                turn_cancel,
                start_tx,
                start_rx,
            )
        };

        let (interrupt_tx, interrupt_rx) = interrupt_rx;
        let Some(background_work) =
            contracts
                .background_work
                .admit(&peer_session_for_task, &profile_id, &turn_id, None)
        else {
            emit_update(
                "staged",
                None,
                Some("peer background work admission declined".to_owned()),
            );
            return;
        };

        let (writer_tx, mut writer_rx) = mpsc::channel::<WsMessage>(WS_WRITER_CHANNEL_CAPACITY);
        tokio::spawn(async move { while writer_rx.recv().await.is_some() {} });
        let detached_ws = Arc::new(WsConnection::new_with_runtime(
            writer_tx,
            state.server_runtime().clone(),
        ));
        let params = TurnStartParams {
            session_id: peer_session_for_task.clone(),
            turn_id: turn_id.clone(),
            input: vec![InputItem::Text {
                text: brief.clone(),
            }],
            media: Vec::new(),
            topic: Some(topic.clone()),
            rewrite_for: None,
            reasoning_effort: None,
            tool_context: None,
            live_video: false,
            origin: None,
        };
        let features = ConnectionUiFeatures::stdio_defaults();
        let turn_state_for_task = turn_state.clone();
        let state_for_task = state.clone();
        let ledger_for_task = ledger.clone();
        let contracts_for_task = contracts.clone();
        let routed_profile_for_task = Some(profile_id.clone());
        let steer_for_task = steer_buffer.clone();
        let cancel_for_task = turn_cancel.clone();
        let turn_id_for_notify = turn_id.clone();
        let peer_session_for_done = peer_session_for_task.clone();
        let originating_for_done = originating_session.clone();
        let topic_for_done = topic.clone();
        let slug_for_done = slug.clone();
        let profile_for_done = profile_id.clone();
        let brief_path_for_done = brief_path.clone();
        let cwd_for_done = cwd.to_string_lossy().into_owned();
        let branch_for_done = worktree_branch.clone();
        let notify_ws_for_done = notify_ws.clone();
        let ledger_for_done = ledger.clone();

        let handle = tokio::spawn(async move {
            if start_rx.await.is_err() {
                return;
            }
            run_standalone_turn(
                detached_ws,
                state_for_task,
                ledger_for_task,
                contracts_for_task,
                background_work,
                features,
                params,
                brief,
                None,
                routed_profile_for_task,
                None,
                turn_state_for_task.clone(),
                interrupt_rx,
                Some(steer_for_task),
                true,
                None,
                None,
                None,
                true,
                None,
                None,
                false,
                None,
                cancel_for_task,
                None,
                false,
            )
            .await;
            let final_status = match &*turn_state_for_task.lock().await {
                TurnState::Terminal(TerminalReason::Completed) => "completed",
                _ => "failed",
            };
            let _ = send_notification_durable(
                &notify_ws_for_done,
                &ledger_for_done,
                UiNotification::PeerUpdated(PeerUpdatedEvent {
                    session_id: originating_for_done,
                    peer_session_id: peer_session_for_done,
                    topic: topic_for_done,
                    slug: slug_for_done,
                    profile_id: profile_for_done,
                    status: final_status.to_owned(),
                    brief_path: brief_path_for_done,
                    cwd: cwd_for_done,
                    worktree_branch: branch_for_done,
                    turn_id: Some(turn_id_for_notify),
                    detail: None,
                }),
            );
        });

        let active_turn = ActiveTurn {
            store: ledger.storage_session_id(&peer_session_for_task),
            dispatched_prompt: None,
            turn_id: turn_id.clone(),
            profile_id: profile_id.clone(),
            state: turn_state,
            interrupt_tx,
            steer: Some(steer_buffer),
            abort: handle.abort_handle(),
            turn_cancel,
            owner: None,
        };
        match try_admit_autonomous_peer_turn(
            &active_turns,
            &peers_root,
            &slug,
            &peer_session_for_task,
            active_turn,
        )
        .await
        {
            AutonomousPeerAdmission::Admitted => {}
            AutonomousPeerAdmission::AlreadyRunning => {
                handle.abort();
                emit_update("running", None, None);
                return;
            }
            AutonomousPeerAdmission::Closed => {
                handle.abort();
                emit_update(
                    "closed",
                    None,
                    Some("peer was closed before autonomous turn start".to_owned()),
                );
                return;
            }
        }
        let peer_wake = state
            .server_runtime()
            .register_autonomous_peer_waker(&peer_session_for_task);
        struct AutonomousPeerWakeCleanup {
            runtime: Arc<ServerRuntime>,
            session_id: SessionKey,
            waker: Arc<tokio::sync::Notify>,
        }
        impl Drop for AutonomousPeerWakeCleanup {
            fn drop(&mut self) {
                self.runtime
                    .unregister_autonomous_peer_waker(&self.session_id, &self.waker);
            }
        }
        let _wake_cleanup = AutonomousPeerWakeCleanup {
            runtime: state.server_runtime().clone(),
            session_id: peer_session_for_task.clone(),
            waker: peer_wake.clone(),
        };

        emit_update("started", Some(turn_id), None);
        let _ = start_tx.send(());
        drop(admission);
        let _ = handle.await;

        let connection_turns: SharedConnectionTurns = Arc::new(TokioMutex::new(HashMap::new()));
        let (drain_writer_tx, mut drain_writer_rx) =
            mpsc::channel::<WsMessage>(WS_WRITER_CHANNEL_CAPACITY);
        let drain_sink =
            tokio::spawn(async move { while drain_writer_rx.recv().await.is_some() {} });
        let drain_ws =
            WsConnection::new_with_runtime(drain_writer_tx, state.server_runtime().clone());
        let drain_features = ConnectionUiFeatures::stdio_defaults();
        loop {
            if state.server_runtime().autonomous_peers_shutting_down()
                || peer_is_closed(&peers_root, &slug)
                || !peer_target_is_current_wire(&peer_session_for_task)
            {
                break;
            }
            let spawned = maybe_spawn_appui_master_continuation_runner(
                &drain_ws,
                &state,
                &ledger,
                &contracts,
                &active_turns,
                &connection_turns,
                peer_session_for_task.clone(),
                peer_session_for_task.clone(),
                profile_id.clone(),
                drain_features,
            )
            .await;
            if spawned {
                if let Some(turn) = connection_turns.lock().await.remove(&peer_session_for_task) {
                    emit_update("started", Some(turn.turn_id.clone()), None);
                    turn.finished.await;
                    if !peer_is_closed(&peers_root, &slug) {
                        let final_status = match &*turn.state.lock().await {
                            TurnState::Terminal(TerminalReason::Completed) => "completed",
                            _ => "failed",
                        };
                        emit_update(final_status, Some(turn.turn_id), None);
                    }
                }
                continue;
            }
            tokio::select! {
                _ = peer_wake.notified() => {}
                _ = tokio::time::sleep(Duration::from_secs(2)) => {}
            }
        }
        drop(drain_ws);
        drain_sink.abort();
    });

    peer_session_id
}

/// `peer/prepare` (#1800): stage a peer-agent spin-off. Writes the durable
/// brief and (optionally) creates a fenced worktree; when `auto_start` is true
/// (non-host-owned peers), also opens and starts the peer session autonomously
/// on the server and emits `peer/updated`.
#[allow(clippy::too_many_arguments)]
pub(super) async fn raw_peer_prepare(
    ws: &WsConnection,
    state: &Arc<AppState>,
    ledger: &Arc<UiProtocolLedger>,
    contracts: &Arc<UiProtocolContractStores>,
    request: &RpcRequest<Value>,
    connection_profile_id: Option<&str>,
) -> Result<Value, RpcError> {
    stage_peers_for_prepare(
        state,
        Some((ws, ledger, contracts)),
        request,
        connection_profile_id,
    )
    .await
}

/// `peer/prepare` without a connection: a host workflow stages its own peers
/// and opens them itself, so `auto_start` is unavailable here.
pub(super) async fn stage_peers_for_prepare(
    state: &Arc<AppState>,
    auto_start_host: Option<(
        &WsConnection,
        &Arc<UiProtocolLedger>,
        &Arc<UiProtocolContractStores>,
    )>,
    request: &RpcRequest<Value>,
    connection_profile_id: Option<&str>,
) -> Result<Value, RpcError> {
    let params: RawPeerPrepareParams = parse_raw_params(request)?;
    let inputs = octos_core::task_inputs::parse_declared_inputs(params.inputs.as_ref())
        .map_err(RpcError::invalid_params)?;
    if !inputs.is_empty() && (params.memory_namespace.is_some() || params.resume) {
        return Err(RpcError::invalid_params(
            "declared inputs require an ordinary staged peer",
        ));
    }
    if let Some(run) = params.workflow_run.as_deref() {
        if run.is_empty()
            || run.len() > 128
            || !run
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        {
            return Err(RpcError::invalid_params("invalid workflow_run identifier"));
        }
    }
    let brief = params.brief.trim();
    if brief.is_empty() {
        return Err(RpcError::invalid_params("brief is required"));
    }
    if brief.len() > PEER_BRIEF_MAX_BYTES {
        return Err(RpcError::invalid_params(format!(
            "brief exceeds {PEER_BRIEF_MAX_BYTES} bytes — a brief is a task contract, keep the payload in the workspace"
        )));
    }
    let profile_id = raw_scoped_llm_profile_id(
        params.profile_id.clone(),
        params.session_id.as_ref(),
        connection_profile_id,
    )?;
    let (_, data_dir) = resolve_profile_data_dir(state, Some(&profile_id))?;

    // UPCR-2026-034 — a host-owned app peer: the host names the owning
    // system session, the app workspace and the memory namespace.
    let host_namespace = match params.memory_namespace.as_deref() {
        Some(raw) => Some(
            crate::runtime::memory_namespace::validate_memory_namespace(raw)
                .map_err(RpcError::invalid_params)?,
        ),
        None => None,
    };
    if params.resume && host_namespace.is_none() {
        return Err(RpcError::invalid_params(
            "resume is only for host-owned app peers: pass memory_namespace",
        ));
    }
    if host_namespace.is_some() {
        if params.session_id.is_none() {
            return Err(RpcError::invalid_params(
                "a host-owned app peer needs session_id: the system agent session that owns it",
            ));
        }
        if params.worktree {
            return Err(RpcError::invalid_params(
                "a host-owned app peer runs in its app workspace; worktree is not supported",
            ));
        }
        if params.n.unwrap_or(1) != 1 || params.names.as_ref().is_none_or(|names| names.len() != 1)
        {
            return Err(RpcError::invalid_params(
                "a host-owned app peer is staged alone, with exactly one name",
            ));
        }
    }
    let (model_lanes, model_primary) = profile_peer_model_view(state, &profile_id);
    let model_lane_keys: Vec<String> = model_lanes.iter().map(|sp| sp.key.clone()).collect();

    // Workspace root: explicit cwd (validated like a session open) beats the
    // calling session's root. A worktree needs SOME root; a plain peer does
    // too (its session open will carry it as cwd).
    // UPCR-2026-034 — a host-owned app peer without `cwd` gets a
    // KERNEL-provisioned workspace under the profile data dir, named by its
    // namespace. This is how a remote client (whose local paths mean nothing
    // here) obtains a scoped workspace instead of broadening access.
    let provisioned_cwd = match (host_namespace.as_deref(), params.cwd.as_deref()) {
        (Some(namespace), None) => {
            let dir = crate::runtime::memory_namespace::app_workspace_root(&data_dir, namespace);
            std::fs::create_dir_all(&dir).map_err(|err| {
                RpcError::internal_error(format!(
                    "failed to provision the app workspace {}: {err}",
                    dir.display()
                ))
            })?;
            Some(dir.to_string_lossy().into_owned())
        }
        _ => None,
    };
    let workspace_root = match params.cwd.as_deref().or(provisioned_cwd.as_deref()) {
        Some(cwd) => {
            let path = PathBuf::from(cwd);
            // dunce strips the `\\?\` prefix std canonicalize returns on
            // Windows — the prefixed form breaks `git clone` downstream.
            let canonical = dunce::canonicalize(&path).map_err(|err| {
                RpcError::invalid_params(format!("cwd {cwd} is not usable: {err}"))
            })?;
            if !canonical.is_dir() {
                return Err(RpcError::invalid_params(format!(
                    "cwd {cwd} is not a directory"
                )));
            }
            validate_session_workspace_path_safety(&canonical)?;
            canonical
        }
        None => {
            let Some(root) = params
                .session_id
                .as_ref()
                .and_then(|session_id| session_workspace_root_for_state(state, session_id))
            else {
                return Err(RpcError::invalid_params(
                    "no workspace root — pass cwd, or session_id of an open session",
                ));
            };
            root
        }
    };

    // Declared inputs and workflow result routing both act for an open owner,
    // in that owner's own workspace.
    let input_scope = if inputs.is_empty() && params.workflow_run.is_none() {
        None
    } else {
        if params.memory_namespace.is_some() || params.resume {
            return Err(RpcError::invalid_params(
                "workflow_run requires an ordinary staged peer",
            ));
        }
        let owner = params.session_id.as_ref().ok_or_else(|| {
            RpcError::invalid_params(
                "declared inputs and workflow_run require an open owning session",
            )
        })?;
        let owner_root = session_workspace_root_for_state(state, owner).ok_or_else(|| {
            RpcError::invalid_params("open the owning session before staging inputs or a workflow")
        })?;
        let owner_root = dunce::canonicalize(owner_root)
            .map_err(|_| RpcError::invalid_params("owning workspace is unavailable"))?;
        if dunce::canonicalize(&workspace_root).ok().as_ref() != Some(&owner_root) {
            return Err(RpcError::invalid_params(
                "stage inputs and workflow peers in the owning session's workspace",
            ));
        }
        let runtime =
            session_runtime_with_effective_permissions(state, owner, Some(&profile_id)).await?;
        let scope = runtime.agent.session_scope().cloned();
        if !inputs.is_empty() && scope.is_none() {
            return Err(RpcError::invalid_params(
                "owning session has no active input scope",
            ));
        }
        scope
    };
    let seed = params
        .title
        .as_deref()
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| {
            brief
                .split_whitespace()
                .take(6)
                .collect::<Vec<_>>()
                .join(" ")
        });
    let peers_root = data_dir.join("peers");
    let n = params.n.unwrap_or(1);
    if !(1..=8).contains(&n) {
        return Err(RpcError::invalid_params("n must be between 1 and 8"));
    }
    if params.token_budget == Some(0) {
        return Err(RpcError::invalid_params(
            "token_budget must be a positive integer",
        ));
    }

    // Peer NAMES (when supplied): exactly one per fleet member, each non-empty,
    // slug-derivable, and unique within the list (case-insensitive). Uniqueness
    // AGAINST existing peers is enforced per-member inside `stage_peer`
    // (`reserve_named_peer_dir`). Trimmed here so the stored name is canonical.
    let names: Option<Vec<String>> = match params.names.as_ref() {
        Some(names) => {
            if names.len() != n as usize {
                return Err(RpcError::invalid_params(format!(
                    "names must have exactly {n} entries (one per peer)"
                )));
            }
            // Same per-name bound as the `peer_handoff` tool: a name is a short
            // handle, not a payload.
            const PEER_PREPARE_NAME_MAX_CHARS: usize = 64;
            let mut trimmed = Vec::with_capacity(names.len());
            let mut seen = std::collections::HashSet::new();
            for name in names {
                let name = name.trim();
                if name.is_empty() {
                    return Err(RpcError::invalid_params("each peer name must be non-empty"));
                }
                if name.chars().count() > PEER_PREPARE_NAME_MAX_CHARS {
                    return Err(RpcError::invalid_params(format!(
                        "peer name '{name}' exceeds {PEER_PREPARE_NAME_MAX_CHARS} characters"
                    )));
                }
                if name_to_slug(name).is_none() {
                    return Err(RpcError::invalid_params(
                        "peer name cannot be blank".to_string(),
                    ));
                }
                if !seen.insert(name.to_lowercase()) {
                    return Err(RpcError::invalid_params(format!(
                        "duplicate peer name '{name}' in names"
                    )));
                }
                trimmed.push(name.to_owned());
            }
            Some(trimmed)
        }
        None => None,
    };

    // Host-bound staging is serialized per profile: the resume lookup, the
    // binding-conflict check below and the staging write form one critical
    // section, so two concurrent prepares on the same folder or namespace
    // cannot both pass the check (ADR 0004 review).
    let _host_staging = match host_namespace {
        Some(_) => Some(
            state
                .server_runtime()
                .host_peer_staging_lock(&peers_root)
                .lock_owned()
                .await,
        ),
        None => None,
    };
    let peers_root_for_host = peers_root.clone();
    if let (Some(namespace), true) = (host_namespace.as_deref(), params.resume) {
        let name = &names.as_ref().expect("validated above")[0];
        if let Some(slug) = resolve_peer_name_to_slug(&peers_root_for_host, name) {
            return resume_host_peer(
                &peers_root_for_host,
                &slug,
                params.session_id.as_ref().expect("validated above"),
                namespace,
                &workspace_root,
                params.model.as_deref(),
                &model_lanes,
                model_primary.clone(),
                &profile_id,
                params.host_token.as_deref(),
            );
        }
    }
    // A new host-owned app peer must not share state with another: its
    // namespace may not equal or nest with another app peer's (whose request
    // contexts live under it), its workspace may not nest with another's,
    // and it may not sit inside the kernel's memory stores.
    let mut minted_token = None;
    if let Some(namespace) = host_namespace.as_deref() {
        let stores = dunce::canonicalize(&data_dir)
            .unwrap_or_else(|_| data_dir.clone())
            .join(crate::runtime::memory_namespace::MEMORY_NAMESPACES_DIR);
        if workspace_root.starts_with(&stores) {
            return Err(host_peer_error(
                "peer_binding_conflict",
                "an app workspace cannot be inside the kernel's memory stores".to_owned(),
            ));
        }
        if let Some(conflict) = crate::peers::app_binding::binding_conflict(
            &peers_root,
            namespace,
            &workspace_root,
            None,
        ) {
            return Err(host_peer_error("peer_binding_conflict", conflict));
        }
        minted_token =
            Some(crate::peers::app_binding::mint_host_token().map_err(RpcError::internal_error)?);
    }
    let host_binding =
        host_namespace
            .as_ref()
            .map(|namespace| crate::peers::app_binding::PeerHostBinding {
                version: 1,
                cwd: workspace_root.clone(),
                memory_namespace: namespace.clone(),
                token_sha256: minted_token
                    .as_ref()
                    .map(|(_, digest)| digest.clone())
                    .unwrap_or_default(),
            });

    // Fleet staging is ALL-OR-NOTHING: each member goes through `stage_peer`
    // (reserve → optional worktree fence → atomic brief write; the failing
    // member rolls ITSELF back inside the helper), and any member failure
    // rolls back every previously staged member plus (best-effort) its
    // git-side leavings — so no slug or branch is burned by a half-staged
    // fleet. Git work is blocking; keep each member off the reactor.
    let mut staged: Vec<(String, PathBuf)> = Vec::new();
    let mut staged_members: Vec<(crate::peers::StagedPeer, Option<String>, Option<String>)> =
        Vec::new();
    for i in 0..n as usize {
        let member_peers_root = peers_root.clone();
        let member_workspace_root = workspace_root.clone();
        let member_seed = seed.clone();
        let member_name = names.as_ref().map(|names| names[i].clone());
        let member_brief = brief.to_owned();
        let member_worktree = params.worktree;
        let member_token_budget = params.token_budget;
        // codex #6 — the originating session owns this member; `stage_peer`
        // records it atomically BEFORE brief.md and rolls staging back on
        // failure. Absent session_id (profile-scoped prepare) = no owner.
        let member_profile_id = profile_id.clone();
        let member_originator = params
            .session_id
            .as_ref()
            .map(|session| session.to_string());
        let member_host_binding = host_binding.clone();
        let member_inputs = inputs.clone();
        let member_scope = input_scope.clone();
        let workflow_run = params.workflow_run.clone();
        let member = tokio::task::spawn_blocking(move || {
            crate::peers::stage_peer_with_inputs(
                &member_peers_root,
                &member_workspace_root,
                &member_seed,
                member_name.as_deref(),
                member_originator.as_deref(),
                Some(&member_profile_id),
                &member_brief,
                member_worktree,
                // peer/prepare RPC does not (yet) carry a goal context; the
                // peer_handoff tool path is the one that supports goal-scoped
                // handoffs. A fleet staged here runs goal-less, matching
                // today's behaviour.
                None,
                None,
                member_token_budget,
                member_host_binding.as_ref(),
                &member_inputs,
                member_scope,
                workflow_run.as_deref(),
            )
        })
        .await
        .map_err(|err| RpcError::internal_error(format!("worktree task failed: {err}")));
        let member = match member.and_then(|inner| inner) {
            Ok(member) => member,
            Err(err) => {
                // Outer-loop #4 (§4.2 fleet rollback): every ALREADY-staged
                // member holds a first-turn slot from `stage_peer` — release
                // them before the dirs go away, or the flocks leak until serve
                // exit (a 2-slot pool is exhausted by the second leak).
                for (staged_slug, staged_dir) in &staged {
                    release_staged_peer_build_cache_slot(
                        staged_dir.parent().unwrap_or(peers_root.as_path()),
                        staged_slug,
                    );
                }
                cleanup_staged_peers(&workspace_root, &staged).await;
                return Err(err);
            }
        };

        // Track the member for the fleet-level rollback: the reserved dir is
        // the brief's parent (`peers/<slug>`), same claim `stage_peer` made.
        staged.push((member.slug.clone(), peers_root.join(&member.slug)));
        // UPCR-2026-034 — `peer_handoff` model parity: record the lane the
        // caller named (an unknown lane is a truthful note, never a failure)
        // and report the EFFECTIVE model.
        let model_note = record_peer_model_lane(
            &peers_root,
            &member.slug,
            params.model.as_deref(),
            &model_lane_keys,
        );
        let lane = read_peer_model_lane(&peers_root, &member.slug);
        staged_members.push((member, model_note, lane));
    }

    // Spawn autonomous peer sessions ONLY after every fleet member has been
    // staged successfully so a later staging failure never leaves an earlier
    // member executing against a rolled-back staging directory.
    let mut entries: Vec<Value> = Vec::with_capacity(staged_members.len());
    for (member, model_note, lane) in staged_members {
        let auto_started_session = if params.auto_start == Some(true)
            && host_namespace.is_none()
            && let Some((ws, ledger, contracts)) = auto_start_host
        {
            let originating = params
                .session_id
                .clone()
                .unwrap_or_else(|| SessionKey::with_profile(&profile_id, "api", "peer-root"));
            let peer_session_id = spawn_autonomous_peer_session(
                &tokio::runtime::Handle::current(),
                state.clone(),
                ledger.clone(),
                contracts.clone(),
                Arc::new(ws.clone()),
                originating,
                profile_id.clone(),
                member.slug.clone(),
                member.topic.clone(),
                brief.to_owned(),
                member.brief_path.to_string_lossy().into_owned(),
                member.cwd.clone(),
                member.worktree_branch.clone(),
            );
            Some(peer_session_id)
        } else {
            None
        };
        let mut entry = json!({
            "slug": member.slug,
            "topic": member.topic,
            "brief_path": member.brief_path.to_string_lossy(),
            "cwd": member.cwd.to_string_lossy(),
            "worktree_branch": member.worktree_branch,
            "profile_id": profile_id.clone(),
            "token_budget": params.token_budget,
            "model": peer_effective_model_json(
                &model_lanes,
                lane.as_deref(),
                model_primary.as_ref(),
            ),
            "model_note": model_note,
            "memory_namespace": host_namespace.clone(),
            "resumed": false,
            "auto_started": auto_started_session.is_some(),
            "peer_session_id": auto_started_session,
            // Returned ONCE, at creation: the credential for every later
            // control call on this host-owned app peer.
            "host_token": minted_token.as_ref().map(|(token, _)| token.clone()),
        });
        if let Some(run) = &params.workflow_run {
            entry["workflow_run"] = json!(run);
        }
        entries.push(entry);
    }

    // Scalar fields mirror the FIRST peer (the n=1 shape older clients read);
    // `peers` carries the whole fleet.
    let mut result = entries[0].as_object().cloned().unwrap_or_default();
    result.insert("peers".into(), Value::Array(entries));
    Ok(Value::Object(result))
}

/// Roll back a half-staged peer fleet: unregister and remove every reserved
/// member, then best-effort `branch -D peer/<slug>` for each (a worktree that
/// WAS created for an earlier fleet member must not leak when a later member
/// fails; all are no-ops for members that never got one).
///
/// Each member is torn down through [`remove_peer_worktree`], which is scoped to
/// that member's own path — NOT the repo-global `git worktree prune` this used
/// to run, which also deleted the fence of any peer outside this fleet that
/// happened to be mid-`worktree add`.
pub(super) async fn cleanup_staged_peers(workspace_root: &Path, staged: &[(String, PathBuf)]) {
    if staged.is_empty() {
        return;
    }
    let root = workspace_root.to_path_buf();
    let dirs: Vec<PathBuf> = staged.iter().map(|(_, dir)| dir.clone()).collect();
    let branches: Vec<String> = staged
        .iter()
        .map(|(slug, _)| format!("peer/{slug}"))
        .collect();
    let _ = tokio::task::spawn_blocking(move || {
        for dir in &dirs {
            // Unregister BEFORE deleting: `git worktree remove` resolves by path.
            remove_peer_worktree(&root, dir);
            let _ = std::fs::remove_dir_all(dir);
        }
        for branch in &branches {
            let _ = std::process::Command::new("git")
                .arg("-C")
                .arg(&root)
                .args(["branch", "-D", branch])
                .output();
        }
    })
    .await;
}

#[derive(Debug, Deserialize)]
pub(super) struct RawPeerModelSetParams {
    /// The peer's originator (owning) session.
    pub(super) session_id: SessionKey,
    /// Peer name or slug.
    pub(super) peer: String,
    /// A configured `sub_provider` lane key; `null`/empty returns the peer to
    /// the profile's primary model.
    #[serde(default)]
    pub(super) model: Option<String>,
    #[serde(default)]
    pub(super) profile_id: Option<String>,
    /// Required for a host-owned app peer.
    #[serde(default)]
    pub(super) host_token: Option<String>,
}

/// UPCR-2026-034 `peer/model/set` — change an existing peer's model lane.
/// Originator-only. An unknown lane is REFUSED (nothing changes), unlike the
/// staging paths, because the caller asked for this change explicitly. The
/// lane is read at each turn start, so the change applies between turns;
/// the profile default and credentials are untouched.
pub(super) fn raw_peer_model_set(
    state: &Arc<AppState>,
    request: &RpcRequest<Value>,
    connection_profile_id: Option<&str>,
) -> Result<Value, RpcError> {
    let params: RawPeerModelSetParams = parse_raw_params(request)?;
    let (profile_id, peers_root) = session_peers_root(
        state,
        params.profile_id.clone(),
        &params.session_id,
        connection_profile_id,
    )?;
    let slug = authorize_host_peer_call(
        &peers_root,
        &params.peer,
        &params.session_id,
        params.host_token.as_deref(),
    )?;
    if peer_is_closed(&peers_root, &slug) {
        return Err(host_peer_error(
            "peer_closed",
            format!("peer '{slug}' is closed"),
        ));
    }
    let (lanes, primary) = profile_peer_model_view(state, &profile_id);
    let requested = params
        .model
        .as_deref()
        .map(str::trim)
        .filter(|lane| !lane.is_empty() && *lane != "primary");
    let dir = staged_peer_dir(&peers_root, &slug)
        .ok_or_else(|| host_peer_error("peer_not_found", format!("peer '{slug}' is not staged")))?;
    match requested {
        Some(lane) => {
            if !lanes.iter().any(|sp| sp.key == lane) {
                let available: Vec<&str> = lanes.iter().map(|sp| sp.key.as_str()).collect();
                return Err(RpcError::invalid_params(format!(
                    "model lane '{lane}' is not configured for this profile"
                ))
                .with_data(json!({ "kind": "peer_model_unknown", "available": available })));
            }
            peer_io::write_peer_file_atomic(&dir, "model", lane).map_err(|err| {
                RpcError::internal_error(format!("failed to record peer model lane: {err}"))
            })?;
        }
        None => {
            peer_io::write_peer_file_atomic(&dir, "model", "").map_err(|err| {
                RpcError::internal_error(format!("failed to clear peer model lane: {err}"))
            })?;
        }
    }
    let lane = read_peer_model_lane(&peers_root, &slug);
    Ok(json!({
        "slug": slug,
        "profile_id": profile_id,
        "model": peer_effective_model_json(&lanes, lane.as_deref(), primary.as_ref()),
        "applies": "next_turn",
    }))
}

#[derive(Debug, Deserialize)]
pub(super) struct RawPeerContextParams {
    /// The owning peer's originator session.
    pub(super) session_id: SessionKey,
    /// Peer name or slug.
    pub(super) peer: String,
    /// `[a-z0-9][a-z0-9-]{0,63}`, chosen by the host (one per client
    /// instance and generation).
    pub(super) context_id: String,
    /// Optional workspace, which must lie inside the peer's workspace.
    /// Defaults to `<peer cwd>/contexts/<context_id>`.
    #[serde(default)]
    pub(super) cwd: Option<String>,
    #[serde(default)]
    pub(super) profile_id: Option<String>,
    /// The host token of the owning app peer.
    #[serde(default)]
    pub(super) host_token: Option<String>,
    /// UPCR-2026-034 "Parallel person context with shared history":
    /// `{last_n?, max_bytes?}` opens the context as the person's lane of the
    /// peer, running in parallel with the peer's own session, each lane shown
    /// the other's recent turns read-only. Only the peer's host connection
    /// may set it. Fixed at creation: a re-open must restate it.
    #[serde(default)]
    pub(super) share_history: Option<crate::peers::shared_history::ShareHistoryParams>,
    /// UPCR-2026-034 "Read-only view of the peer's folder": `true` lets the
    /// context's turns READ the peer's folder (never another context's
    /// folder under `contexts/`), while writes stay fenced to the context's
    /// own folder. Only the peer's host connection may set it. Fixed at
    /// creation: a re-open must restate it.
    #[serde(default)]
    pub(super) read_parent: bool,
}

pub(super) fn host_peer_context_prelude(
    state: &Arc<AppState>,
    params: &RawPeerContextParams,
    connection_profile_id: Option<&str>,
) -> Result<
    (
        String,
        PathBuf,
        String,
        String,
        crate::peers::app_binding::PeerHostBinding,
    ),
    RpcError,
> {
    let (profile_id, peers_root) = session_peers_root(
        state,
        params.profile_id.clone(),
        &params.session_id,
        connection_profile_id,
    )?;
    let context_id = crate::peers::app_binding::validate_context_id(&params.context_id)
        .map_err(RpcError::invalid_params)?;
    let slug = authorize_host_peer_call(
        &peers_root,
        &params.peer,
        &params.session_id,
        params.host_token.as_deref(),
    )?;
    let binding = require_host_binding(&peers_root, &slug)?;
    Ok((profile_id, peers_root, slug, context_id, binding))
}

/// [`raw_peer_context_open`] from connection `caller` (`None`: a caller
/// with no connection, which may not set `share_history`).
pub(super) fn raw_peer_context_open_from(
    state: &Arc<AppState>,
    request: &RpcRequest<Value>,
    connection_profile_id: Option<&str>,
    caller: Option<&WsConnection>,
) -> Result<Value, RpcError> {
    use crate::peers::app_binding::{
        PeerContextBinding, context_memory_namespace, context_session_key, read_context_binding,
        write_context_binding,
    };
    let params: RawPeerContextParams = parse_raw_params(request)?;
    let (profile_id, peers_root, slug, context_id, peer) =
        host_peer_context_prelude(state, &params, connection_profile_id)?;
    if peer_is_closed(&peers_root, &slug) {
        return Err(host_peer_error(
            "peer_closed",
            format!("peer '{slug}' is closed"),
        ));
    }
    let share_history = params
        .share_history
        .as_ref()
        .map(|share| share.normalize().map_err(RpcError::invalid_params))
        .transpose()?;
    // Shared history makes the context the person's lane of the peer: only
    // the connection that holds the peer's route (its host) may ask for it.
    if share_history.is_some()
        && !caller.is_some_and(|ws| {
            !ws.is_external()
                && crate::peers::host_tools::host_route_connection(&peers_root, &slug)
                    == Some(ws.connection_id.0)
        })
    {
        return Err(host_peer_error(
            "share_history_host_only",
            "only the connection that registered the peer's tools may open a context with \
             share_history"
                .to_owned(),
        ));
    }
    // A read view of the peer's folder widens what the context's turns can
    // read: like shared history, only the peer's host may grant it.
    if params.read_parent
        && !caller.is_some_and(|ws| {
            !ws.is_external()
                && crate::peers::host_tools::host_route_connection(&peers_root, &slug)
                    == Some(ws.connection_id.0)
        })
    {
        return Err(host_peer_error(
            "read_parent_host_only",
            "only the connection that registered the peer's tools may open a context with \
             read_parent"
                .to_owned(),
        ));
    }
    let namespace = crate::runtime::memory_namespace::validate_memory_namespace(
        &context_memory_namespace(&peer.memory_namespace, &context_id),
    )
    .map_err(|err| host_peer_error("peer_context_namespace_too_long", err))?;
    // The peer's folder must still be exactly its bound (canonical) path: a
    // symlink swapped in for it would place every new context's folder at
    // the link's target.
    crate::peers::app_binding::verify_bound_dir(&peer.cwd)
        .map_err(|reason| host_peer_error("peer_workspace_changed", reason))?;
    let peer_root = peer.cwd.clone();
    let requested_cwd = match params.cwd.as_deref() {
        Some(cwd) => {
            let canonical = dunce::canonicalize(cwd).map_err(|err| {
                RpcError::invalid_params(format!("cwd {cwd} is not usable: {err}"))
            })?;
            if !canonical.is_dir() {
                return Err(RpcError::invalid_params(format!(
                    "cwd {cwd} is not a directory"
                )));
            }
            canonical
        }
        None => {
            let default = peer_root.join("contexts").join(&context_id);
            std::fs::create_dir_all(&default).map_err(|err| {
                RpcError::internal_error(format!(
                    "failed to create context workspace {}: {err}",
                    default.display()
                ))
            })?;
            dunce::canonicalize(&default).map_err(|err| {
                RpcError::internal_error(format!("context workspace is not usable: {err}"))
            })?
        }
    };
    // A context's workspace is its OWN folder `<peer>/contexts/<name>`: not
    // the peer's folder, not `contexts/` itself (every context's), not a
    // sibling of `contexts/`, and no other context's (open or closed).
    let contexts_root = {
        let raw = peer_root.join("contexts");
        std::fs::create_dir_all(&raw).map_err(|err| {
            RpcError::internal_error(format!(
                "failed to create the contexts folder {}: {err}",
                raw.display()
            ))
        })?;
        dunce::canonicalize(&raw)
            .map_err(|err| RpcError::internal_error(format!("contexts folder: {err}")))?
    };
    let escape = || {
        host_peer_error(
            "peer_context_workspace_escape",
            format!(
                "a request context's workspace must be its own folder {}/<name>",
                contexts_root.display()
            ),
        )
    };
    if requested_cwd.parent() != Some(contexts_root.as_path())
        || !crate::peers::app_binding::path_is_within(&peer_root, &requested_cwd)
    {
        return Err(escape());
    }
    let taken = crate::peers::app_binding::context_bindings(&peers_root, &slug)
        .into_iter()
        .any(|(other_id, other)| other_id != context_id && other.cwd == requested_cwd);
    if taken {
        return Err(escape());
    }
    validate_session_workspace_path_safety(&requested_cwd)?;
    let created = match read_context_binding(&peers_root, &slug, &context_id) {
        Some(existing) if existing.closed => {
            return Err(host_peer_error(
                "peer_context_closed",
                format!("request context '{context_id}' was closed; open a new context id"),
            ));
        }
        Some(existing) => {
            if params.cwd.is_some() && existing.cwd != requested_cwd {
                return Err(host_peer_error(
                    "peer_binding_mismatch",
                    format!("request context '{context_id}' is bound to another workspace"),
                ));
            }
            if existing.read_parent != params.read_parent {
                return Err(host_peer_error(
                    "peer_binding_mismatch",
                    format!(
                        "request context '{context_id}' was opened with read_parent: {}; open a \
                         new context id",
                        existing.read_parent
                    ),
                ));
            }
            if existing.share_history != share_history {
                return Err(host_peer_error(
                    "peer_binding_mismatch",
                    format!(
                        "request context '{context_id}' was opened with other share_history \
                         settings; open a new context id"
                    ),
                ));
            }
            false
        }
        None => {
            let peer_session = SessionKey(format!("{}#peer-{slug}", params.session_id.base_key()));
            let data_dir = peers_root
                .parent()
                .ok_or_else(|| RpcError::internal_error("missing peer data directory"))?;
            let initial_permission =
                crate::runtime::session_permissions::InitialPeerPermission::capture(
                    data_dir,
                    Some(&profile_id),
                    &peer_session,
                )
                .map_err(session_permission_error_to_rpc)?;
            write_context_binding(
                &peers_root,
                &slug,
                &context_id,
                &PeerContextBinding {
                    initial_permission: Some(initial_permission),
                    version: 1,
                    cwd: requested_cwd.clone(),
                    memory_namespace: namespace.clone(),
                    closed: false,
                    share_history,
                    read_parent: params.read_parent,
                },
            )
            .map_err(RpcError::internal_error)?;
            true
        }
    };
    let binding = read_context_binding(&peers_root, &slug, &context_id).ok_or_else(|| {
        RpcError::internal_error("request context binding vanished after it was written")
    })?;
    let session_id = context_session_key(&params.session_id, &slug, &context_id);
    let (lanes, primary) = profile_peer_model_view(state, &profile_id);
    let lane = read_peer_model_lane(&peers_root, &slug);
    Ok(json!({
        "session_id": session_id,
        "topic": session_id.topic(),
        "slug": slug,
        "context_id": context_id,
        "cwd": binding.cwd.to_string_lossy(),
        "memory_namespace": binding.memory_namespace,
        "model": peer_effective_model_json(&lanes, lane.as_deref(), primary.as_ref()),
        "profile_id": profile_id,
        "created": created,
        "share_history": binding.share_history,
        "read_parent": binding.read_parent,
    }))
}

/// UPCR-2026-034 `peer/context/close` — close a request context for good and
/// interrupt its in-flight turn. Idempotent. The transcript and workspace
/// stay on disk (the host decides retention); the session never runs again.
pub(super) async fn raw_peer_context_close(
    state: &Arc<AppState>,
    request: &RpcRequest<Value>,
    connection_profile_id: Option<&str>,
) -> Result<Value, RpcError> {
    use crate::peers::app_binding::{
        context_session_key, read_context_binding, write_context_binding,
    };
    let params: RawPeerContextParams = parse_raw_params(request)?;
    let (profile_id, peers_root, slug, context_id, _peer) =
        host_peer_context_prelude(state, &params, connection_profile_id)?;
    let Some(mut binding) = read_context_binding(&peers_root, &slug, &context_id) else {
        return Err(host_peer_error(
            "peer_context_not_found",
            format!("request context '{context_id}' of peer '{slug}' was never opened"),
        ));
    };
    let was_open = !binding.closed;
    if was_open {
        binding.closed = true;
        write_context_binding(&peers_root, &slug, &context_id, &binding)
            .map_err(RpcError::internal_error)?;
    }
    let session_id = context_session_key(&params.session_id, &slug, &context_id);
    // Marker first (refuses every later turn start), then abort the live turn.
    let interrupted = matches!(
        interrupt_active_turn_for_session(
            &state.server_runtime().active_turns,
            &session_id,
            InterruptOrigin::ContextClose,
        )
        .await,
        InterruptOutcome::Captured { .. }
    );
    // A closed context never runs again: release its memory stores.
    if let Some(data_dir) = peers_root.parent() {
        crate::runtime::memory_namespace::release_namespace_stores(
            data_dir,
            &binding.memory_namespace,
        )
        .await;
    }
    Ok(json!({
        "session_id": session_id,
        "slug": slug,
        "context_id": context_id,
        "profile_id": profile_id,
        "closed": true,
        "was_open": was_open,
        "interrupted": interrupted,
    }))
}

#[derive(Debug, Deserialize)]
pub(super) struct RawPeerToolsRegisterParams {
    /// The owning peer's originator session; without `peer`, the host session
    /// the set is registered on.
    pub(super) session_id: SessionKey,
    /// Peer name or slug. Omitted: register on the host session `session_id`
    /// itself (e.g. the system agent's conversation).
    #[serde(default)]
    pub(super) peer: Option<String>,
    #[serde(default)]
    pub(super) host_token: Option<String>,
    #[serde(default)]
    pub(super) profile_id: Option<String>,
    /// App tools: the entries of the app bundle's `tools.json`.
    #[serde(default)]
    pub(super) tools: Vec<crate::peers::host_tools::ToolInput>,
    /// The peer's kernel tools, exactly; omitted = its usual kernel tools.
    #[serde(default)]
    pub(super) generic_tools: Option<Vec<String>>,
    /// Optimistic concurrency: refuse unless the current version matches.
    #[serde(default)]
    pub(super) if_version: Option<u64>,
    #[serde(flatten)]
    pub(super) options: crate::peers::host_tools::ToolSetOptions,
}

/// The live scope of the peer session a `peer_send_input` declaration is for.
/// A cache miss is not a filesystem answer: the sender-side check is deferred
/// to the turn that owns the peer session.
pub(super) fn peer_send_input_scope(
    state: &AppState,
    profile: &Arc<crate::runtime::ProfileRuntime>,
    peers_root: &Path,
    identifier: &str,
) -> Option<Arc<octos_runtime_support::SessionScope>> {
    let slug = resolve_peer_name_to_slug(peers_root, identifier)?;
    let target = peer_wire_registry().resolve(&peer_wire_key(&profile.profile_id, &slug))?;
    state
        .session_cache
        .peek(profile, &target)?
        .agent
        .session_scope()
        .cloned()
}

/// One `peer_send_input` call of the session `origin_session` (its turn
/// `turn_id`) in profile `profile_id`: authorize it, then deliver the input.
/// A host-owned app peer's input goes to its host connection as `peer/input`
/// (UPCR-2026-035) and never runs as a kernel-internal turn; every other
/// peer's input takes the gateway inbox or the serve continuation queue.
pub(super) fn deliver_peer_send_input(
    server_runtime: &ServerRuntime,
    profile_id: &str,
    peers_root: &Path,
    origin_session: &str,
    turn_id: &TurnId,
    req: octos_ext_peers::PeerSendInputRequest,
    input_scope: Option<std::sync::Arc<octos_runtime_support::SessionScope>>,
    caller_connection: u64,
) -> Result<octos_ext_peers::PeerSendInputDelivery, String> {
    // Resolve the identifier (peer NAME or slug) to the actual
    // slug BEFORE any auth / path / wire op — names are the
    // primary address. Unknown identifier → a clear error.
    let slug = resolve_peer_name_to_slug(peers_root, &req.slug).ok_or_else(|| {
        format!(
            "no peer named '{ident}' — check the name (or slug) with peer_list",
            ident = req.slug
        )
    })?;
    // The resolved slug is a real staged dir name; keep the
    // guard as defense-in-depth (guards BOTH delivery paths).
    if !peer_slug_is_safe(&slug) {
        return Err(format!("invalid peer slug '{slug}'"));
    }
    // #436 P1 #6 — authorize before any delivery path: only the
    // peer's recorded originator may inject.
    peer_send_input_authorized(peers_root, &slug, origin_session)?;
    // Issue #3494: for a HOST-OWNED app peer the originator STRING alone
    // authorizes nothing — any external client can adopt the originator
    // base key. The caller must be the peer's CURRENT host connection
    // (`host_route_connection`): the route dies on disconnect and a stale
    // or spoofed caller fails here before anything is recorded or queued.
    if crate::peers::app_binding::peer_is_host_owned(peers_root, &slug) {
        let Some(route_connection) =
            crate::peers::host_tools::host_route_connection(peers_root, &slug)
        else {
            return Err(format!(
                "peer '{slug}' has no live host connection; input cannot be delivered"
            ));
        };
        if route_connection != caller_connection {
            return Err(format!(
                "peer '{slug}' accepts input only from its current host connection"
            ));
        }
    }
    // A closed peer (retired via peer_close) refuses input on
    // BOTH delivery paths — check here, before the Path 1
    // fast-path inbox send, not just the continuation queue.
    if peer_is_closed(peers_root, &slug) {
        return Err(format!("peer '{slug}' is closed and cannot receive input"));
    }
    // UPCR-2026-RBC0874AA — the files the message's task declares are checked
    // against the peer's working directory before anything is recorded or
    // queued: a required one that is not there refuses the send, with every
    // input's state, while the sender can still fix the declaration. Only the
    // serve continuation queue carries a declaration to the turn that runs
    // the message; the other two routes say so instead of sending it bare.
    let message_inputs = if req.inputs.is_empty() {
        None
    } else {
        if crate::peers::app_binding::peer_is_host_owned(peers_root, &slug) {
            return Err(format!(
                "peer '{slug}' is run by its host app, which starts the peer's turns itself; \
                 declared inputs cannot be delivered to it — name the files in the message"
            ));
        }
        let key = peer_wire_key(profile_id, &slug);
        if crate::session_actor::peer_inbox_registry()
            .lock()
            .unwrap()
            .contains_key(&key)
        {
            return Err(format!(
                "peer session '{slug}' is served by the gateway, which does not deliver \
                 declared inputs — name the files in the message"
            ));
        }
        let dir = staged_peer_dir(peers_root, &slug).ok_or_else(|| {
            format!("peer '{slug}' no longer exists (its staged directory was removed)")
        })?;
        crate::peers::first_inputs::check_for_message(&dir, &req.inputs, input_scope.as_deref())?
    };
    invalidate_peer_lifetime_for_input(peers_root, &slug)
        .map_err(|error| format!("cannot persist peer input lifetime: {error}"))?;
    // UPCR-2026-035: a host-owned app peer's input goes to its host
    // connection, which starts the peer's turn itself (host-driven: the
    // peer's tools, the app's approvals). No kernel-internal turn, and no
    // delivery at all while the app is not connected.
    if crate::peers::app_binding::peer_is_host_owned(peers_root, &slug) {
        let delivery = crate::peers::host_tools::deliver_peer_input(
            peers_root,
            &slug,
            &peer_send_input_occurrence_id(origin_session, turn_id, &req.occurrence_id),
            &req.message,
        )?;
        if delivery == crate::peers::host_tools::PeerInputDelivery::AlreadySent {
            return Ok(octos_ext_peers::PeerSendInputDelivery::AlreadyQueued);
        }
        if let Some(dir) = staged_peer_dir(peers_root, &slug) {
            crate::peers::record_peer_brief(&dir, &req.message);
        }
        return Ok(octos_ext_peers::PeerSendInputDelivery::Queued);
    }
    // Record the instruction as a numbered round (#2026), once,
    // BEFORE the path split so BOTH delivery routes (gateway
    // in-process inbox and serve continuation queue) capture it.
    // `peer_send_input` lands in the peer's RUNNING session,
    // which is not persisted, so without this the instruction
    // that drove round N is unrecoverable after the fact.
    // Anchored on the REAL staged dir so a swapped `<slug>`
    // symlink cannot redirect the write; best-effort, so losing
    // the audit copy never fails the injection itself.
    if let Some(dir) = staged_peer_dir(peers_root, &slug) {
        crate::peers::record_peer_brief(&dir, &req.message);
    }
    let key = peer_wire_key(profile_id, &slug);

    // Path 1: gateway in-process inbox (fast, direct).
    let inbox_tx = crate::session_actor::peer_inbox_registry()
        .lock()
        .unwrap()
        .get(&key)
        .cloned();
    if let Some(tx) = inbox_tx {
        let inbound = InboundMessage {
            channel: String::new(),
            sender_id: String::new(),
            chat_id: String::new(),
            content: req.message,
            timestamp: chrono::Utc::now(),
            media: vec![],
            metadata: serde_json::json!({"origin": "peer_send_input"}),
            message_id: None,
            origin: MessageOrigin::Synthetic,
        };
        let actor_msg = crate::session_actor::ActorMessage::Inbound {
            message: inbound,
            image_media: vec![],
            attachment_media: vec![],
            attachment_prompt: None,
        };
        return tx
            .try_send(actor_msg)
            .map(|()| octos_ext_peers::PeerSendInputDelivery::Queued)
            .map_err(|e| format!("peer session '{slug}' inbox is full or closed: {e}"));
    }

    // Path 2: serve continuation queue.
    let Some(target) = peer_wire_registry().resolve(&key) else {
        return Err(format!(
            "peer session '{slug}' is not open — the user must open \
                 the staged peer session before it can receive input"
        ));
    };
    // A deleted peer must not silently swallow injections into a
    // queue nothing will drain: require the staged dir to exist,
    // anchored (O_NOFOLLOW|O_DIRECTORY) so a symlink swapped in
    // for the removed `<slug>` can't spoof the gate (#1824).
    if !peer_io::peer_dir_exists(&peers_root.join(&slug)) {
        return Err(format!(
            "peer '{slug}' no longer exists (its staged directory was removed)"
        ));
    }
    // #436 P1 #3/#4 — enqueue keyed on the unique occurrence id
    // (distinct calls never collapse) and map the REAL delivery
    // status to the result: a durable-persist failure is an
    // error, not a false success ack; Queued/Duplicate are ok.
    let unchecked = message_inputs
        .as_ref()
        .is_some_and(|inputs| !inputs.checked);
    default_agent_orchestrator()
        .enqueue_peer_send_input_continuation(
            &target,
            profile_id,
            &slug,
            &peer_send_input_occurrence_id(origin_session, turn_id, &req.occurrence_id),
            &req.message,
            message_inputs.map(|inputs| inputs.encoded),
        )
        .into_callback_result(&slug)
        .map(|delivery| {
            server_runtime.notify_autonomous_peer(&target);
            match delivery {
                // Say so when nothing looked at the files the message declares.
                octos_ext_peers::PeerSendInputDelivery::Queued if unchecked => {
                    octos_ext_peers::PeerSendInputDelivery::QueuedUnchecked
                }
                delivery => delivery,
            }
        })
}

/// The wait of a `peer_send_input` call of `origin_session` (turn `turn_id`)
/// for the host's answer to the `peer/input` it sent: a `peer/input/reject`
/// fails the call with the reason. Inputs that did not go to a host have no
/// answer to wait for.
pub(super) fn peer_send_input_answer_callback(
    origin_session: String,
    turn_id: TurnId,
    wait: std::time::Duration,
) -> octos_ext_peers::PeerSendInputAnswerCallback {
    Arc::new(move |req: octos_ext_peers::PeerSendInputRequest| {
        let input_id = peer_send_input_occurrence_id(&origin_session, &turn_id, &req.occurrence_id);
        Box::pin(async move {
            crate::peers::host_tools::await_peer_input_answer(&input_id, wait)
                .await
                .map(|rejection| octos_ext_peers::PeerSendInputRefusal(rejection.describe()))
        })
    })
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawPeerInputRejectParams {
    pub(super) session_id: SessionKey,
    pub(super) peer: String,
    #[serde(default)]
    pub(super) host_token: Option<String>,
    #[serde(default)]
    pub(super) profile_id: Option<String>,
    pub(super) input_id: String,
    pub(super) reason: String,
    #[serde(default)]
    pub(super) message: Option<String>,
}

/// `peer/input/reject` — the host refuses a `peer/input` it received (the
/// account is signed out, the person has not granted consent, the peer is
/// busy, …), so the system agent learns why the peer did not act.
pub(super) fn raw_peer_input_reject(
    connection: u64,
    state: &Arc<AppState>,
    request: &RpcRequest<Value>,
    connection_profile_id: Option<&str>,
) -> Result<Value, RpcError> {
    use crate::peers::host_tools::{PeerInputRejection, reject_peer_input};
    let params: RawPeerInputRejectParams = parse_raw_params(request)?;
    let (_, peers_root) = session_peers_root(
        state,
        params.profile_id.clone(),
        &params.session_id,
        connection_profile_id,
    )?;
    let slug = authorize_host_peer_call(
        &peers_root,
        &params.peer,
        &params.session_id,
        params.host_token.as_deref(),
    )?;
    require_host_binding(&peers_root, &slug)?;
    let rejection = PeerInputRejection::parse(&params.reason, params.message)
        .map_err(|message| host_peer_error("peer_input_reject_invalid", message))?;
    let delivery = reject_peer_input(&peers_root, &slug, &params.input_id, connection, rejection)
        .map_err(|err| host_peer_error(err.kind, err.message))?;
    Ok(json!({
        "input_id": params.input_id,
        "rejected": true,
        "reported_to": delivery.as_str(),
    }))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawPeerToolsUnregisterParams {
    pub(super) session_id: SessionKey,
    pub(super) peer: String,
    #[serde(default)]
    pub(super) host_token: Option<String>,
    #[serde(default)]
    pub(super) profile_id: Option<String>,
}

/// `peer/tools/unregister` — the host releases a host-owned app peer it no
/// longer serves (the app closed, or its agent was turned off) while its
/// connection stays open for other apps. The peer's route is dropped and its
/// calls in flight end `host_gone`, exactly as if its connection had closed:
/// the system agent's later `peer_send_input` fails ("not connected") instead
/// of being accepted with nobody to run it. Host token and a non-external
/// connection required; idempotent; `peer/tools/register` restores it.
pub(super) fn raw_peer_tools_unregister(
    ws: &WsConnection,
    state: &Arc<AppState>,
    request: &RpcRequest<Value>,
    connection_profile_id: Option<&str>,
) -> Result<Value, RpcError> {
    if ws.is_external() {
        return Err(external_host_tools_denied(&request.method));
    }
    let params: RawPeerToolsUnregisterParams = parse_raw_params(request)?;
    let (profile_id, peers_root) = session_peers_root(
        state,
        params.profile_id.clone(),
        &params.session_id,
        connection_profile_id,
    )?;
    let slug = authorize_host_peer_call(
        &peers_root,
        &params.peer,
        &params.session_id,
        params.host_token.as_deref(),
    )?;
    require_host_binding(&peers_root, &slug)?;
    // Route-ownership gate (#2660): only the owning connection may release
    // the route — a shared host token cannot unregister another
    // connection's route out from under it.
    if let Some(owner) = crate::peers::host_tools::host_route_connection(&peers_root, &slug) {
        if owner != ws.connection_id.0 {
            return Err(host_peer_error(
                "peer_route_not_owner",
                format!(
                    "peer '{slug}' is routed to another connection of its host; unregister it there"
                ),
            ));
        }
    }
    let unregistered = crate::peers::host_tools::unregister_peer_route(&peers_root, &slug);
    Ok(json!({
        "slug": slug,
        "profile_id": profile_id,
        "unregistered": unregistered,
    }))
}

/// The connection a turn counts as driven by for a host peer's tools
/// (UPCR-2026-035). A kernel-internal continuation (a peer_send_input
/// injection, a background result) is nobody's turn: it never gets a host
/// peer's tools, whichever connection it happens to run on; the host drives
/// the peer's runs itself. An external client of a host-managed server is
/// never a peer's host either (UPCR-2026-036).
/// The host's rosters for one serve turn of `session_id`, applied to its
/// finished registry (after the profile policy):
///
/// 1. #2605: the host session's durable kernel tool list narrows every turn
///    on the session (before any app tool is added: it names kernel tools);
/// 2. UPCR-2026-035: a host-owned app peer's (or request context's) set;
/// 3. UPCR-2026-035: a host session's live set (its app tools, and its
///    `generic_tools`, which narrow too).
pub(super) fn apply_turn_host_tool_rosters(
    registry: &mut octos_agent::ToolRegistry,
    data_dir: &Path,
    session_id: &SessionKey,
    turn_id: &str,
    turn_connection: Option<u64>,
) {
    crate::peers::session_tool_list::retain_session_tool_list(registry, data_dir, session_id);
    let peers_root = data_dir.join("peers");
    let resolved = crate::peers::host_tools::resolve_session_host_tools(&peers_root, session_id);
    crate::peers::host_tools::apply_session_host_tools(
        registry,
        &resolved,
        &peers_root,
        session_id,
        turn_id,
        turn_connection,
    );
    // A host SESSION tool set (e.g. the system agent calling the app tools
    // the host granted it): only the host's own turns on it.
    crate::peers::host_tools::apply_session_owned_host_tools(
        registry,
        &peers_root,
        session_id,
        turn_id,
        turn_connection,
    );
}

pub(super) fn host_tools_turn_connection(
    ws: &dyn TurnConnection,
    internal_continuation: bool,
) -> Option<u64> {
    (!internal_continuation && !ws.is_external()).then_some(ws.connection_id().0)
}

/// An external client's `peer/tools/register` or `peer/tool/result`.
pub(super) fn external_host_tools_denied(method: &str) -> RpcError {
    RpcError::permission_denied(format!(
        "{method} is not available to external clients of a host-managed server"
    ))
    .with_data(json!({ "kind": crate::api::host_managed::EXTERNAL_METHOD_DENIED }))
}

/// The host credential for a host SESSION (not a peer): a host token of an
/// app peer that `session` itself originated. Only the host that prepared
/// the session's app peers holds one. A `peer-`/`peerctx-` session is never
/// a host session (its tools are the peer's).
pub(super) fn authorize_host_session_call(
    peers_root: &Path,
    session: &SessionKey,
    host_token: Option<&str>,
    host_connection: bool,
) -> Result<(), RpcError> {
    if session.topic().is_some_and(|topic| {
        topic.starts_with("peer-")
            || topic.starts_with(crate::peers::app_binding::PEER_CONTEXT_TOPIC_PREFIX)
    }) {
        return Err(RpcError::invalid_params(
            "an app peer's session takes its tools from its peer: name the peer".to_owned(),
        )
        .with_data(json!({ "kind": "peer_tools_invalid" })));
    }
    // The host's own connection (OctoSense#146) needs no app peer's token.
    if host_connection {
        return Ok(());
    }
    let proven = crate::peers::app_binding::host_bound_peers(peers_root)
        .into_iter()
        .any(|(slug, binding)| {
            peer_send_input_authorized(peers_root, &slug, &session.0).is_ok()
                && crate::peers::app_binding::host_token_matches(&binding, host_token)
        });
    if proven {
        Ok(())
    } else {
        Err(RpcError::permission_denied(format!(
            "registering tools on session '{}' needs the host token of an app peer that \
             session prepared",
            session.0
        ))
        .with_data(json!({ "kind": "peer_host_token_mismatch" })))
    }
}

/// `peer/tools/register` without `peer`: the tool set of the host session
/// `session_id` (e.g. the system agent calling the app tools the host granted
/// it). Lives as long as this connection; only this connection's turns on the
/// session get the tools, and every call is routed back to it.
pub(super) fn raw_session_tools_register(
    ws: &WsConnection,
    peers_root: &Path,
    profile_id: &str,
    params: RawPeerToolsRegisterParams,
    host_connection: bool,
) -> Result<Value, RpcError> {
    use crate::peers::host_tools::{
        SessionRegisterError, build_session_tool_set, register_session_tool_set,
    };
    authorize_host_session_call(
        peers_root,
        &params.session_id,
        params.host_token.as_deref(),
        host_connection,
    )?;
    // Route-ownership gate (#2660): the session's tool route belongs to the
    // connection that registered it — another live connection registering
    // would silently take over the session's kernel-tool surface (the same
    // gate session/tool_list/set carries).
    if let Some(owner) =
        crate::peers::host_tools::session_set_connection(peers_root, &params.session_id)
    {
        if owner != ws.connection_id.0 {
            return Err(host_peer_error(
                "peer_route_not_owner",
                format!(
                    "session '{}' has its tool route on another connection of its host",
                    params.session_id
                ),
            ));
        }
    }
    let set = build_session_tool_set(params.tools, params.generic_tools, params.options)
        .map_err(|err| host_peer_error("peer_tools_invalid", err))?;
    let route_ws = ws.clone();
    let (previous, version) = register_session_tool_set(
        peers_root,
        &params.session_id,
        ws.connection_id.0,
        Arc::new(move |method, params| {
            send_raw_notification_ephemeral(&route_ws, method, params).is_ok()
        }),
        set.clone(),
        params.if_version,
    )
    .map_err(|SessionRegisterError::VersionConflict(current)| {
        host_peer_error(
            "peer_tools_version_conflict",
            format!("the tool set is at version {current}"),
        )
        .with_data(json!({
            "kind": "peer_tools_version_conflict",
            "current_version": current,
        }))
    })?;
    Ok(json!({
        "session_id": params.session_id,
        "profile_id": profile_id,
        "version": version,
        "previous_version": previous,
        "tools": registered_tools_json(&set),
        "generic_tools": set.generic_tools,
        "call_timeout_ms": set.call_timeout_ms,
        "approval_ttl_secs": set.approval_ttl_secs,
        "max_result_bytes": set.max_result_bytes,
        "applies": "next_turn",
    }))
}

/// #2605 — who may set or read a host session's durable kernel tool list:
/// never an external connection; the host's own connection (the `serve
/// --stdio` pipe, or a host-token connection of `serve --host-managed`)
/// needs nothing more; elsewhere the
/// holder of the host token of an app peer that `session` prepared (as for a
/// host session tool set). An app peer's session or request context is
/// refused: its kernel tools come from its peer's `generic_tools`.
pub(super) fn authorize_session_tool_list_call(
    ws: &WsConnection,
    state: &Arc<AppState>,
    method: &str,
    peers_root: &Path,
    session: &SessionKey,
    host_token: Option<&str>,
) -> Result<(), RpcError> {
    if ws.is_external() {
        return Err(external_host_tools_denied(method));
    }
    if !crate::peers::session_tool_list::session_is_eligible(session) {
        return Err(RpcError::invalid_params(
            "an app peer's session takes its kernel tools from its peer's generic_tools \
             (peer/tools/register)"
                .to_owned(),
        )
        .with_data(json!({ "kind": "session_tool_list_invalid" })));
    }
    // The host's own connection, as for a host session tool set: the private
    // `serve --stdio` pipe, or (not external) a host-token connection of
    // `serve --host-managed`.
    let host_connection = ws.is_stdio() || state.host_managed.is_some();
    authorize_host_session_call(peers_root, session, host_token, host_connection)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawSessionToolListParams {
    pub(super) session_id: SessionKey,
    #[serde(default)]
    pub(super) host_token: Option<String>,
    #[serde(default)]
    pub(super) profile_id: Option<String>,
    /// `set` only: the exact kernel tool names (`[]` keeps none); `null`
    /// clears the list. Required on `set` (checked on the raw params, so a
    /// misspelt key never clears a list).
    #[serde(default)]
    pub(super) generic_tools: Option<Vec<String>>,
    /// `set` only: refuse unless the list is at this version.
    #[serde(default)]
    pub(super) if_version: Option<u64>,
}

pub(super) fn session_tool_list_scope(
    state: &Arc<AppState>,
    params: &RawSessionToolListParams,
    connection_profile_id: Option<&str>,
) -> Result<(String, PathBuf), RpcError> {
    let profile_id = raw_scoped_llm_profile_id(
        params.profile_id.clone(),
        Some(&params.session_id),
        connection_profile_id,
    )?;
    let (_, data_dir) = resolve_profile_data_dir(state, Some(&profile_id))?;
    Ok((profile_id, data_dir))
}

/// #2605 `session/tool_list/set` — set (or with `generic_tools: null` clear)
/// the durable, exact kernel tool list of the host session `session_id`.
pub(super) fn raw_session_tool_list_set(
    ws: &WsConnection,
    state: &Arc<AppState>,
    request: &RpcRequest<Value>,
    connection_profile_id: Option<&str>,
) -> Result<Value, RpcError> {
    use crate::peers::session_tool_list::{
        SetSessionToolListError, normalize_tool_list, set_session_tool_list,
    };
    if ws.is_external() {
        return Err(external_host_tools_denied(&request.method));
    }
    if request.params.get("generic_tools").is_none() {
        return Err(RpcError::invalid_params(
            "generic_tools is required: a list of kernel tool names, or null to clear".to_owned(),
        )
        .with_data(json!({ "kind": "session_tool_list_invalid" })));
    }
    let params: RawSessionToolListParams = parse_raw_params(request)?;
    let (profile_id, data_dir) = session_tool_list_scope(state, &params, connection_profile_id)?;
    authorize_session_tool_list_call(
        ws,
        state,
        &request.method,
        &data_dir.join("peers"),
        &params.session_id,
        params.host_token.as_deref(),
    )?;
    // Route-ownership gate (#2660): the session's tool route belongs to the
    // connection that declared it — another live connection re-declaring
    // would silently take over the session's kernel-tool surface.
    if let Some(owner) = crate::peers::host_tools::session_set_connection(
        &data_dir.join("peers"),
        &params.session_id,
    ) {
        if owner != ws.connection_id.0 {
            return Err(RpcError::permission_denied(format!(
                "session '{}' has its tool route on another connection of its host",
                params.session_id
            ))
            .with_data(json!({ "kind": "peer_route_not_owner" })));
        }
    }
    let generic_tools = params
        .generic_tools
        .map(normalize_tool_list)
        .transpose()
        .map_err(|err| {
            RpcError::invalid_params(err).with_data(json!({ "kind": "session_tool_list_invalid" }))
        })?;
    let (previous, list) = set_session_tool_list(
        &data_dir,
        &params.session_id,
        generic_tools,
        params.if_version,
    )
    .map_err(|err| match err {
        SetSessionToolListError::VersionConflict(current) => {
            RpcError::invalid_params(format!("the session's tool list is at version {current}"))
                .with_data(json!({
                    "kind": "session_tool_list_version_conflict",
                    "current_version": current,
                }))
        }
        SetSessionToolListError::NotEligible => RpcError::invalid_params(
            "an app peer's session takes its kernel tools from its peer".to_owned(),
        )
        .with_data(json!({ "kind": "session_tool_list_invalid" })),
        SetSessionToolListError::Io(message) => RpcError::internal_error(message),
    })?;
    Ok(json!({
        "session_id": params.session_id,
        "profile_id": profile_id,
        "version": list.version,
        "previous_version": previous,
        "generic_tools": list.generic_tools,
        "applies": "next_turn",
    }))
}

/// #2605 `session/tool_list/get` — the host reads the durable list back.
pub(super) fn raw_session_tool_list_get(
    ws: &WsConnection,
    state: &Arc<AppState>,
    request: &RpcRequest<Value>,
    connection_profile_id: Option<&str>,
) -> Result<Value, RpcError> {
    use crate::peers::session_tool_list::{StoredSessionToolList, read_session_tool_list};
    if ws.is_external() {
        return Err(external_host_tools_denied(&request.method));
    }
    let params: RawSessionToolListParams = parse_raw_params(request)?;
    let (profile_id, data_dir) = session_tool_list_scope(state, &params, connection_profile_id)?;
    authorize_session_tool_list_call(
        ws,
        state,
        &request.method,
        &data_dir.join("peers"),
        &params.session_id,
        params.host_token.as_deref(),
    )?;
    let stored = read_session_tool_list(&data_dir, &params.session_id);
    let status = match &stored {
        StoredSessionToolList::None => "none",
        StoredSessionToolList::Set(list) if list.generic_tools.is_none() => "cleared",
        StoredSessionToolList::Set(_) => "set",
        StoredSessionToolList::Unreadable => "unreadable",
    };
    Ok(json!({
        "session_id": params.session_id,
        "profile_id": profile_id,
        "version": stored.version(),
        "status": status,
        // What every turn keeps: `null` = the usual roster; an unreadable
        // list keeps nothing (fail closed).
        "generic_tools": stored.allowed(),
    }))
}

pub(super) fn registered_tools_json(set: &crate::peers::host_tools::PeerHostToolSet) -> Vec<Value> {
    set.tools
        .iter()
        .map(|tool| {
            json!({
                "name": tool.name,
                "app": tool.owner_app(),
                "model_name": tool.model_name,
                "risk": tool.risk.as_str(),
                "background": tool.background,
                "outward": tool.outward,
                "confirm": tool.confirm.as_str(),
            })
        })
        .collect()
}

/// UPCR-2026-035 `peer/tools/register` — declare (replace) a host-owned app
/// peer's tool set (or a host session's) and route its app tool calls to THIS
/// connection.
pub(super) fn raw_peer_tools_register(
    ws: &WsConnection,
    state: &Arc<AppState>,
    request: &RpcRequest<Value>,
    connection_profile_id: Option<&str>,
) -> Result<Value, RpcError> {
    use crate::peers::host_tools::{
        StoredToolSet, build_tool_set, read_tool_set, registration_lock, set_host_route,
        write_tool_set,
    };
    if ws.is_external() {
        return Err(external_host_tools_denied(&request.method));
    }
    let params: RawPeerToolsRegisterParams = parse_raw_params(request)?;
    let (profile_id, peers_root) = session_peers_root(
        state,
        params.profile_id.clone(),
        &params.session_id,
        connection_profile_id,
    )?;
    let Some(peer) = params.peer.clone() else {
        // The host's own connection: the private `serve --stdio` pipe, or a
        // host-token connection of `serve --host-managed` (an external one
        // was refused above).
        let host_connection = ws.is_stdio() || state.host_managed.is_some();
        return raw_session_tools_register(ws, &peers_root, &profile_id, params, host_connection);
    };
    let slug = authorize_host_peer_call(
        &peers_root,
        &peer,
        &params.session_id,
        params.host_token.as_deref(),
    )?;
    // Route-ownership gate (#2660): refuse to take over a live route another
    // connection still owns — a leaked or stolen host token cannot silently
    // redirect another consumer's tool traffic. Release there (unregister)
    // or purge first.
    if let Some(owner) = crate::peers::host_tools::host_route_connection(&peers_root, &slug) {
        if owner != ws.connection_id.0 {
            return Err(host_peer_error(
                "peer_route_not_owner",
                format!(
                    "peer '{slug}' is routed to another connection of its host; unregister it there"
                ),
            ));
        }
    }
    require_host_binding(&peers_root, &slug)?;
    if peer_is_closed(&peers_root, &slug) {
        return Err(host_peer_error(
            "peer_closed",
            format!("peer '{slug}' is closed"),
        ));
    }
    let mut set = build_tool_set(params.tools, params.generic_tools, params.options)
        .map_err(|err| host_peer_error("peer_tools_invalid", err))?;
    let lock = registration_lock(&peers_root, &slug);
    let _guard = lock.lock().unwrap_or_else(|p| p.into_inner());
    let current = match read_tool_set(&peers_root, &slug) {
        StoredToolSet::Registered(existing) => existing.version,
        StoredToolSet::None | StoredToolSet::Unreadable => 0,
    };
    if let Some(expected) = params.if_version {
        if expected != current {
            return Err(host_peer_error(
                "peer_tools_version_conflict",
                format!("the tool set is at version {current}, not {expected}"),
            )
            .with_data(json!({
                "kind": "peer_tools_version_conflict",
                "current_version": current,
            })));
        }
    }
    set.version = current + 1;
    write_tool_set(&peers_root, &slug, &set).map_err(RpcError::internal_error)?;
    let route_ws = ws.clone();
    set_host_route(
        &peers_root,
        &slug,
        ws.connection_id.0,
        Arc::new(move |method, params| {
            send_raw_notification_ephemeral(&route_ws, method, params).is_ok()
        }),
    );
    let tools = registered_tools_json(&set);
    Ok(json!({
        "slug": slug,
        "profile_id": profile_id,
        "version": set.version,
        "previous_version": current,
        "tools": tools,
        "generic_tools": set.generic_tools,
        "call_timeout_ms": set.call_timeout_ms,
        "approval_ttl_secs": set.approval_ttl_secs,
        "max_result_bytes": set.max_result_bytes,
        "applies": "next_turn",
    }))
}

#[derive(Debug, Deserialize)]
pub(super) struct RawPeerToolResultParams {
    pub(super) session_id: SessionKey,
    /// Omitted for a call of a host SESSION tool set.
    #[serde(default)]
    pub(super) peer: Option<String>,
    #[serde(default)]
    pub(super) host_token: Option<String>,
    #[serde(default)]
    pub(super) profile_id: Option<String>,
    pub(super) call_id: String,
    #[serde(default)]
    pub(super) ok: bool,
    /// `"awaiting_confirmation"`: the app is asking the person; not a result.
    #[serde(default)]
    pub(super) status: Option<String>,
    #[serde(default)]
    pub(super) data: Option<Value>,
    /// `{kind?, message}` or a string.
    #[serde(default)]
    pub(super) error: Option<Value>,
}

/// Longest error message a host may hand the model.
pub(super) const PEER_TOOL_ERROR_MESSAGE_MAX_BYTES: usize = 4 * 1024;

/// UPCR-2026-035 `peer/tool/result` — the host answers one `peer/tool/call`.
pub(super) fn raw_peer_tool_result(
    connection: u64,
    state: &Arc<AppState>,
    request: &RpcRequest<Value>,
    connection_profile_id: Option<&str>,
) -> Result<Value, RpcError> {
    use crate::peers::host_tools::{CompleteCall, HostReply, complete_host_call};
    let params: RawPeerToolResultParams = parse_raw_params(request)?;
    let (_, peers_root) = session_peers_root(
        state,
        params.profile_id.clone(),
        &params.session_id,
        connection_profile_id,
    )?;
    let host = match params.peer.as_deref() {
        Some(peer) => {
            let slug = authorize_host_peer_call(
                &peers_root,
                peer,
                &params.session_id,
                params.host_token.as_deref(),
            )?;
            require_host_binding(&peers_root, &slug)?;
            crate::peers::host_tools::ToolHost::Peer(slug)
        }
        None => {
            // The connection that registered the session's set answers its
            // calls without a token (only it is sent them).
            let registrant =
                crate::peers::host_tools::session_set_connection(&peers_root, &params.session_id)
                    == Some(connection);
            authorize_host_session_call(
                &peers_root,
                &params.session_id,
                params.host_token.as_deref(),
                registrant,
            )?;
            crate::peers::host_tools::ToolHost::Session(params.session_id.clone())
        }
    };
    let outcome = if params.status.as_deref() == Some("awaiting_confirmation") {
        None
    } else if let Some(status) = params.status.as_deref() {
        return Err(RpcError::invalid_params(format!(
            "unknown status '{status}' (only \"awaiting_confirmation\")"
        )));
    } else if params.ok {
        Some(octos_agent::HostToolCallOutcome::Ok(
            params.data.unwrap_or(Value::Null),
        ))
    } else {
        let (kind, message) = match params.error {
            Some(Value::Object(error)) => (
                error
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("error")
                    .to_owned(),
                error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("the app reported an error")
                    .to_owned(),
            ),
            Some(Value::String(message)) => ("error".to_owned(), message),
            _ => ("error".to_owned(), "the app reported an error".to_owned()),
        };
        let (message, _) = crate::peers::capped_utf8(message, PEER_TOOL_ERROR_MESSAGE_MAX_BYTES);
        // A host error kind is `host:<kind>` with `[a-z0-9_]{1,32}`, so it can
        // never pose as a kernel outcome (`outcome_unknown`, `timeout`, …).
        let kind = if !kind.is_empty()
            && kind.len() <= 32
            && kind
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        {
            format!("host:{kind}")
        } else {
            "host:error".to_owned()
        };
        Some(octos_agent::HostToolCallOutcome::Error { kind, message })
    };
    let reply = match outcome {
        Some(outcome) => HostReply::Final(outcome),
        None => HostReply::AwaitingConfirmation,
    };
    let status = complete_host_call(&peers_root, &host, &params.call_id, connection, reply)
        .map_err(|err| host_peer_error(err.kind, err.message))?;
    Ok(match status {
        CompleteCall::Accepted => json!({ "call_id": params.call_id, "accepted": true }),
        CompleteCall::Acknowledged => json!({
            "call_id": params.call_id,
            "accepted": true,
            "awaiting_confirmation": true,
        }),
        CompleteCall::TooLarge { bytes, max } => json!({
            "call_id": params.call_id,
            "accepted": true,
            "result_too_large": { "bytes": bytes, "max": max },
        }),
    })
}

/// #peer-model — select the `sub_provider` for a lane KEY. LAST match wins,
/// mirroring `ProviderRouter::register_with_full_meta` (last-registered wins),
/// so a profile with duplicate lane keys runs a peer on the SAME model a
/// pipeline sub-provider lane would resolve to.
pub(super) fn select_peer_lane<'a>(
    config: &'a crate::config::Config,
    lane: &str,
) -> Option<&'a crate::config::SubProviderConfig> {
    config.sub_providers.iter().rev().find(|sp| sp.key == lane)
}

/// #peer-model — derive the per-lane [`crate::config::Config`] for building a
/// lane provider. The lane's `api_key_env` is applied UNCONDITIONALLY (even
/// when `None`): a lane that omits its own key must CLEAR the primary's
/// `api_key_env` and fall back to its OWN provider's default env var (e.g.
/// `ANTHROPIC_API_KEY`), never borrow the primary provider's credential.
pub(super) fn lane_provider_config(
    config: &crate::config::Config,
    sp: &crate::config::SubProviderConfig,
) -> crate::config::Config {
    let mut c = config.clone();
    c.api_key_env = sp.api_key_env.clone();
    c
}

/// #peer-model — build the LLM provider for a named model LANE from the
/// profile config, mirroring `build_sub_provider_router`'s per-lane
/// construction: select the lane's `sub_provider` (last-wins), build via
/// `create_provider_with_api_type` with the lane's own credential, and wrap in
/// `RetryProvider`. Returns `None` (caller falls back to the primary model)
/// when no lane matches or the provider fails to build.
pub(super) fn build_peer_lane_provider(
    config: &crate::config::Config,
    lane: &str,
) -> Option<Arc<dyn octos_llm::LlmProvider>> {
    let Some(sp) = select_peer_lane(config, lane) else {
        tracing::warn!(
            lane,
            "peer model lane not found among the profile's sub_providers — using the primary model"
        );
        return None;
    };
    let sp_config = lane_provider_config(config, sp);
    match octos_services::provider_factory::create_provider_with_api_type(
        &sp.provider,
        &sp_config,
        sp.model.clone(),
        sp.base_url.clone(),
        sp.api_type.as_deref(),
    ) {
        Ok(p) => {
            let provider: Arc<dyn octos_llm::LlmProvider> =
                Arc::new(octos_llm::RetryProvider::new(p));
            Some(provider)
        }
        Err(err) => {
            tracing::warn!(
                lane,
                provider = %sp.provider,
                error = %err,
                "failed to build peer model lane provider — using the primary model"
            );
            None
        }
    }
}

/// #peer-model — resolve the model-lane provider for `slug` under `peers_root`
/// using `config`: read the recorded lane key, then build its provider. `None`
/// at any missing step so the caller falls back to the primary model. Split
/// out of [`peer_lane_provider_for`] so the lane read + selection + build is
/// unit-testable without a full `SessionRuntime`.
pub(super) fn resolve_peer_lane_provider(
    peers_root: &Path,
    slug: &str,
    config: &crate::config::Config,
) -> Option<Arc<dyn octos_llm::LlmProvider>> {
    let lane = read_peer_model_lane(peers_root, slug)?;
    build_peer_lane_provider(config, &lane)
}

/// #peer-model — the per-peer model LANE resolver used by the WS turn path.
/// When THIS session is a peer whose staging recorded a `peers/<slug>/model`
/// lane matching a configured `sub_provider`, run the peer's turns on THAT
/// provider instead of the profile's primary. Returns `None` — so the caller
/// falls back to the primary model — for a non-peer session, a peer with no
/// recorded lane, an unmatched lane key, or a lane whose provider fails to
/// build. The peer STAYS on the master's profile (blackboard, ownership,
/// `peer_gather`, synthesis all keyed to the master's profile unchanged); only
/// the model-within-the-profile differs.
pub(super) fn peer_lane_provider_for(
    session_id: &SessionKey,
    session_runtime: &crate::runtime::SessionRuntime,
) -> Option<Arc<dyn octos_llm::LlmProvider>> {
    // UPCR-2026-034 — a request context runs on its owning peer's lane.
    let slug = match peer_slug_and_profile(session_id) {
        Some((_profile_id, slug)) => slug,
        None => {
            let (slug, _context) =
                crate::peers::app_binding::parse_context_topic(session_id.topic()?)?;
            if !peer_slug_is_safe(slug) {
                return None;
            }
            slug
        }
    };
    let peers_root = session_runtime.profile.data_dir.join("peers");
    resolve_peer_lane_provider(&peers_root, slug, &session_runtime.profile.config)
}

/// Keep turns, automatic compaction and manual compaction on the same model,
/// endpoint, credentials and context window. Request contexts inherit their
/// owning peer's lane; missing or unbuildable lanes use the profile primary.
pub(super) fn session_llm_provider_for(
    session_id: &SessionKey,
    session_runtime: &crate::runtime::SessionRuntime,
) -> Arc<dyn octos_llm::LlmProvider> {
    peer_lane_provider_for(session_id, session_runtime)
        .unwrap_or_else(|| session_runtime.profile.llm.clone())
}

/// Outcome of a peer awaiting-input WAKE attempt — a test-visible summary of
/// whether (and why) the master was notified. `Woke`/`AlreadyQueued` mean a peer
/// genuinely parked; the rest are the fail-closed no-wake reasons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PeerAwaitingWakeOutcome {
    /// A wake continuation was newly enqueued on the master (originator).
    Woke,
    /// #27g/#1967 — the peer was CLOSED before this park landed: both the
    /// wake AND the escalation row are suppressed at the gate.
    PeerClosed,
    /// The wake collapsed onto an already-queued wake for the SAME park (same
    /// pending id) — the master is already scheduled to handle it.
    AlreadyQueued,
    /// The parking session is not a peer session (topic is not `peer-<slug>`),
    /// so there is no master to notify — a non-peer park never wakes anyone.
    NotPeer,
    /// The peer is not staged / not resolvable under `peers/` — no wake.
    NoStagedPeer,
    /// The peer has no recorded `originator` (master). Fail-closed: no wake.
    NoOriginator,
    /// The recorded `originator` is present but not a LEGITIMATE master session
    /// — wrong/absent profile, or itself a peer session (a peer can never answer
    /// via `peer_respond` under the depth-1 guard). Fail-closed: no wake, so a
    /// malformed/hostile originator can never strand a continuation on the wrong
    /// or an unanswerable session.
    InvalidOriginator,
    /// ADR 0007 — a host-owned app peer parked on a tool APPROVAL. That is the
    /// person's decision, made in the app's own UI; the owning system agent is
    /// never asked (and `peer_respond` refuses it). Questions still wake.
    HostOwnedApproval,
}

/// Short, single-line summary of what a peer is blocked on, for the wake nudge.
/// Collapses all whitespace and caps length — the master reads the AUTHORITATIVE
/// parked set via `peer_list`, so this is only a hint (and peer-supplied
/// title/body is untrusted display text that must not blow up the prompt).
pub(super) fn peer_awaiting_wake_prompt_summary(prompt: &str) -> String {
    const WAKE_PROMPT_SUMMARY_CAP: usize = 160;
    let one_line = prompt.split_whitespace().collect::<Vec<_>>().join(" ");
    capped_utf8(one_line, WAKE_PROMPT_SUMMARY_CAP).0
}

/// #peer-awaiting-wake CORE — enqueue an AUTONOMOUS master continuation that
/// WAKES the peer's originator (master) the moment the peer PARKS on an
/// approval/question (becomes genuinely `awaiting_input`). Resolves the peer's
/// slug/profile from `peer_session`, reads the recorded `originator` from
/// `peers/<slug>/originator` (the SAME source `peer_send_input`/`peer_respond`
/// authorize against — symlink-safe via [`staged_peer_dir`]), VALIDATES it is a
/// legitimate master session (right profile, not itself a peer), and pushes ONE
/// [`PEER_AWAITING_INPUT_EXTERNAL_KIND`] continuation onto that master through
/// the SAME scheduler `peer_fleet_synthesis` uses. Filesystem-only +
/// `AppState`-free, so it is unit-testable with a tempdir.
///
/// The enqueue is a quick, non-blocking scheduler push: the caller (a park-point
/// requester) awaits its own oneshot as normal, and the woken master resolves it
/// from a DIFFERENT task via `peer_respond`. The scheduler's `is_idle_eligible`
/// gate (checked at drain) means the wake never fires while the MASTER itself is
/// mid-turn or blocked on its own input/approval.
pub(super) fn enqueue_peer_awaiting_input_wake(
    peers_root: &Path,
    peer_session: &SessionKey,
    pending_id: &str,
    park_kind: PeerPendingKind,
    prompt: &str,
) -> PeerAwaitingWakeOutcome {
    // ONLY a peer session parks a peer. A non-peer (e.g. the master's OWN)
    // session parking must never wake anyone.
    let Some((profile_id, slug)) = peer_slug_and_profile(peer_session) else {
        return PeerAwaitingWakeOutcome::NotPeer;
    };
    // Route the originator read through `staged_peer_dir` so a hostile/stray
    // `peers/<slug>` symlink can never redirect the read outside `peers_root`.
    let Some(peer_dir) = staged_peer_dir(peers_root, slug) else {
        return PeerAwaitingWakeOutcome::NoStagedPeer;
    };
    // ADR 0007 — never ask the system agent to answer a host-owned app peer's
    // tool approval: the person answers it in the app.
    if park_kind == PeerPendingKind::Approval
        && crate::peers::app_binding::peer_is_host_owned(peers_root, slug)
    {
        return PeerAwaitingWakeOutcome::HostOwnedApproval;
    }
    let Some(master) =
        peer_io::read_peer_file(&peer_dir, "originator", peer_io::PEER_FILE_READ_CAP_SMALL)
    else {
        return PeerAwaitingWakeOutcome::NoOriginator;
    };
    let master = master.trim();
    if master.is_empty() {
        return PeerAwaitingWakeOutcome::NoOriginator;
    }
    let master_key = SessionKey(master.to_owned());
    // VALIDATE the recorded originator is a legitimate MASTER session before
    // targeting a wake at it — never trust the string blindly. `peer/prepare`
    // writes its supplied `session_id` verbatim as the `originator`, so it can be
    // malformed, wrong-profile, or itself a PEER session. Treat it as an
    // authorization locator (exactly as `peer_respond`/`peer_send_input` do), not
    // a blind target: require a profile that EQUALS the peer's (peers run under
    // their master's profile) AND a topic that is NOT a peer topic — a peer can
    // NEVER answer via `peer_respond` (depth-1 guard), so a wake aimed at one
    // would strand the blocked peer, and a wrong-profile/garbage value would
    // strand a continuation on the wrong or a nonexistent session. Any failure →
    // skip silently, exactly like a missing originator (the peer just emits no
    // wake). The `peer-` prefix is checked on the RAW topic (not
    // `peer_slug_and_profile`, which also gates slug safety) so even a malformed
    // `peer-<unsafe>` originator topic is rejected.
    if master_key.profile_id() != Some(profile_id)
        || master_key
            .topic()
            .is_some_and(|topic| topic.starts_with("peer-"))
    {
        return PeerAwaitingWakeOutcome::InvalidOriginator;
    }
    let summary = peer_awaiting_wake_prompt_summary(prompt);
    let outcome = default_agent_orchestrator().enqueue_peer_awaiting_input_continuation(
        &master_key,
        profile_id,
        slug,
        pending_id,
        park_kind.as_str(),
        &summary,
    );
    if outcome.is_duplicate() {
        PeerAwaitingWakeOutcome::AlreadyQueued
    } else {
        tracing::debug!(
            master = %master_key,
            profile = profile_id,
            slug,
            kind = park_kind.as_str(),
            "peer parked on input — enqueued autonomous wake on master",
        );
        PeerAwaitingWakeOutcome::Woke
    }
}

/// Resolve the peer's profile `data_dir` from `state.profiles` and delegate.
/// The thin `AppState` seam over [`wake_master_and_record_park_escalation`]
/// that the park-point requesters call. No-op for a non-peer session or an
/// unregistered profile.
pub(super) fn wake_master_on_peer_awaiting_input(
    state: &AppState,
    peer_session: &SessionKey,
    pending_id: &str,
    park_kind: PeerPendingKind,
    prompt: &str,
) {
    let Some((profile_id, _slug)) = peer_slug_and_profile(peer_session) else {
        return;
    };
    let Some(runtime) = resolve_session_profile_runtime(state, Some(profile_id)) else {
        return;
    };
    wake_master_and_record_park_escalation(
        &runtime.data_dir,
        peer_session,
        pending_id,
        park_kind,
        prompt,
    );
}

/// The `AppState`-free body of [`wake_master_on_peer_awaiting_input`] (split
/// out in the #1967 codex round so the park-time effects are unit-testable
/// with a tempdir `data_dir`): enqueue the awaiting-input wake on the peer's
/// originator, then persist the park as a durable `Escalation` row when the
/// peer carries a goal context.
pub(super) fn wake_master_and_record_park_escalation(
    data_dir: &Path,
    peer_session: &SessionKey,
    pending_id: &str,
    park_kind: PeerPendingKind,
    prompt: &str,
) -> PeerAwaitingWakeOutcome {
    let Some((profile_id, slug)) = peer_slug_and_profile(peer_session) else {
        return PeerAwaitingWakeOutcome::NotPeer;
    };
    let peers_root = data_dir.join("peers");
    // #1967 codex round — a park must never wake the master for a CLOSED peer:
    // by then the `closed` marker is durable, `peer_respond` refuses the peer,
    // and peer_close's ledger resolve has ALREADY run, so a wake would point the
    // master at an unanswerable peer and a fresh escalation row would sit
    // orphaned `open` forever. Since #1842 the requester's own [`peer_session_is_closed`]
    // refuses such a park outright (this is the belt to that suspenders — the
    // gate reads the SAME durable marker, and both must stay fail-closed).
    if peer_is_closed(&peers_root, slug) {
        tracing::debug!(
            slug,
            profile = profile_id,
            kind = park_kind.as_str(),
            "peer parked after close — suppressing master wake and escalation row"
        );
        // #27g — the caller (and the #1967 test) observes WHY: a closed
        // peer's park is suppressed at the gate, before any wake/escalation.
        return PeerAwaitingWakeOutcome::PeerClosed;
    }
    let wake_outcome =
        enqueue_peer_awaiting_input_wake(&peers_root, peer_session, pending_id, park_kind, prompt);

    // Peer-agent-based goal: when the peer that is parking carries a goal
    // context (its staged `goal` file), persist this escalation as a durable
    // `Escalation` row in the goal's ledger. This is the WIRE for the
    // `append_escalation` method added to `sqlite_ledger` — previously the
    // code path existed but no caller invoked it, so a peer escalation never
    // landed in the goal's durable history.
    //
    // Best-effort: a ledger write failure must NOT block the wake above
    // (which is the primary mechanism the master uses to learn about the
    // escalation). The ledger is the long-term history; the wake is the
    // immediate signal.
    let Some(peer_dir) = staged_peer_dir(&peers_root, slug) else {
        return wake_outcome;
    };
    let Some(goal_body) =
        peer_io::read_peer_file(&peer_dir, "goal", peer_io::PEER_FILE_READ_CAP_SMALL)
    else {
        return wake_outcome;
    };
    let mut lines = goal_body.lines();
    let goal_id = lines.next().map(str::trim).filter(|s| !s.is_empty());
    let task_id = lines.next().map(str::trim).filter(|s| !s.is_empty());
    let Some(goal_id) = goal_id else {
        return wake_outcome;
    };
    let Some(originator) =
        peer_io::read_peer_file(&peer_dir, "originator", peer_io::PEER_FILE_READ_CAP_SMALL)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    else {
        return wake_outcome;
    };
    let kind_str = match park_kind {
        PeerPendingKind::Approval => "approval",
        PeerPendingKind::Question => "question",
    };
    if let Err(err) = default_agent_orchestrator().model_goal_record_peer_escalation(
        data_dir,
        goal_id,
        profile_id,
        &originator,
        slug,
        task_id,
        &format!("[{kind_str}] {prompt}"),
    ) {
        tracing::warn!(
            ?err,
            slug,
            goal_id,
            originator,
            kind = kind_str,
            "peer-goal: failed to record escalation to goal ledger (wake already enqueued)"
        );
    } else {
        tracing::info!(
            slug,
            goal_id,
            originator,
            kind = kind_str,
            "peer-goal: recorded escalation to goal ledger"
        );
    }
    wake_outcome
}

pub(super) fn build_cache_turn_owner(
    session: &SessionKey,
    turn: &TurnId,
    state: &TokioMutex<TurnState>,
) -> BuildCacheTurnOwner {
    BuildCacheTurnOwner {
        session: session.clone(),
        turn: turn.clone(),
        generation: std::ptr::from_ref(state) as usize,
    }
}

/// Exact turn ownership also applies when a terminal has no resolved peers root.
pub(super) fn release_peer_build_cache_slot(
    peers_root: Option<&std::path::Path>,
    session_id: &SessionKey,
    turn_id: &TurnId,
    turn_state: &TokioMutex<TurnState>,
    outcome: crate::build_cache::pool::SlotOutcome,
) {
    let Some(slug) = session_id
        .topic()
        .and_then(|topic| topic.strip_prefix("peer-"))
    else {
        return;
    };
    let owner = build_cache_turn_owner(session_id, turn_id, turn_state);
    if let Some(root) = peers_root {
        build_cache_slot_registry().release_owned(
            &build_cache_slot_registry_key(root, slug),
            &owner,
            outcome,
        );
    } else {
        build_cache_slot_registry().release_for_slug(slug, &owner, outcome);
    }
}

/// Captured before the task is spawned, so an abort before its first poll also
/// releases the dispatch reservation. The strong state reference pins the
/// generation address until this guard drops; a stale guard cannot close a
/// replacement even when its client-supplied session and turn IDs are reused.
pub(super) struct BuildCacheTurnReservation(
    pub(super) BuildCacheTurnOwner,
    pub(super) Arc<TokioMutex<TurnState>>,
);
impl Drop for BuildCacheTurnReservation {
    fn drop(&mut self) {
        release_peer_build_cache_slot(
            None,
            &self.0.session,
            &self.0.turn,
            &self.1,
            crate::build_cache::pool::SlotOutcome::Cancelled,
        );
    }
}

pub(super) fn reserve_peer_build_cache_turn(
    state: &AppState,
    session_id: &SessionKey,
    turn_id: &TurnId,
    turn_state: &Arc<TokioMutex<TurnState>>,
    routed_profile: Option<&str>,
) -> Result<BuildCacheTurnReservation, RpcError> {
    let owner = build_cache_turn_owner(session_id, turn_id, turn_state);
    if let Some(slug) = session_id
        .topic()
        .and_then(|topic| topic.strip_prefix("peer-"))
        && let Some(runtime) =
            resolve_session_profile_runtime(state, session_id.profile_id().or(routed_profile))
    {
        let key = build_cache_slot_registry_key(&runtime.data_dir.join("peers"), slug);
        build_cache_slot_registry().reserve_staged(&key, &owner)?;
    }
    Ok(BuildCacheTurnReservation(owner, turn_state.clone()))
}

/// #1801 v2: peer sessions leave a durable result on the blackboard — a
/// `result.md` beside the brief, overwritten on every turn terminal (latest
/// state). Files, not connection state: `/gather`, the future mailbox, and
/// post-mortems all survive client crashes, reconnects, and limit outages.
/// Only a session whose topic is `peer-<slug>` AND whose staged dir exists
/// gets a write — an unstaged `peer-` topic must not create directories.
///
/// #438 persistent peer sessions: peer sessions are persistent by design —
/// they survive turn completion and only close on WebSocket disconnect
/// (FIX-06 `evict_session` at connection-close hook, line 27850). There is
/// no per-turn auto-close. The TUI keeps the session alive across multiple
/// turns; this function is called at every turn terminal to update the
/// blackboard with the latest result (and a versioned historical copy).
///
/// #1965 — `tokens_consumed` is the turn's accumulated token spend (the same
/// `final_tokens_consumed` total the master goal accountants charge from).
/// When the peer is goal-bound, the finding write below charges it against
/// the master goal's shared budget pool. #1969 — both COMPLETED and
/// ERRORED/rate-limited turns now carry real usage: the agent loop attaches
/// the turn total to the bailed error (`PartialTurnUsage`) and the `error`
/// arm folds it into `final_tokens_consumed`, so a peer that burned tokens
/// before failing charges its real spend. INTERRUPTED turns do not reach this
/// writer; the caller charges their tracked partial spend separately before
/// emitting the interrupt terminal.
pub(super) fn write_peer_result_if_peer_session(
    state: &Arc<AppState>,
    session_id: &SessionKey,
    turn_id: &TurnId,
    outcome: TurnTerminalOutcome,
    content: &str,
    tokens_consumed: u64,
    lifetime_turn: Option<&PeerLifetimeTurn>,
) {
    // UPCR-2026-035: a request context's turn is charged to the owning
    // peer's budget (#2500). A plain context writes no blackboard result; a
    // context with shared history (the person's lane, UPCR-2026-034) leaves
    // its round on the peer's blackboard, labelled with its origin, so the
    // system agent sees it through `peer_gather`.
    if session_id.topic().is_some_and(|topic| {
        topic.starts_with(crate::peers::app_binding::PEER_CONTEXT_TOPIC_PREFIX)
    }) {
        if let (Some(slug), Some(runtime)) = (
            crate::peers::budget_peer_slug(session_id),
            resolve_session_profile_runtime(state, session_id.profile_id()),
        ) {
            let peers_root = runtime.data_dir.join("peers");
            if let Err(error) =
                charge_peer_token_budget(&peers_root, slug, &turn_id.0.to_string(), tokens_consumed)
            {
                tracing::warn!(slug, %error, "failed to charge a request context's turn to its peer's budget");
            }
            write_sharing_context_round(&peers_root, session_id, turn_id, outcome, content);
        }
        return;
    }
    let Some(slug) = session_id
        .topic()
        .and_then(|topic| topic.strip_prefix("peer-"))
    else {
        return;
    };
    let Some(profile_id) = session_id.profile_id() else {
        return;
    };
    let Some(runtime) = resolve_session_profile_runtime(state, Some(profile_id)) else {
        return;
    };
    // Only write under a REAL staged (non-symlink, safe-slug, brief.md) dir so
    // a hostile `peer-<slug>` topic / symlinked entry cannot redirect the
    // result-file writes outside `peers/`.
    let Some(peer_dir) = staged_peer_dir(&runtime.data_dir.join("peers"), slug) else {
        return;
    };
    // UPCR-2026-RBC0874AA — the turn's requests are made: if the endpoint
    // refused image parts and they went out without an optional declared
    // image, the report that called it delivered is corrected.
    crate::peers::first_inputs::record_dropped_images(&peer_dir, &turn_id.0.to_string());
    if let Err(error) = charge_peer_token_budget(
        &runtime.data_dir.join("peers"),
        slug,
        &turn_id.0.to_string(),
        tokens_consumed,
    ) {
        tracing::warn!(slug, %error, "failed to charge peer token budget");
    }
    // No redundant `peer_dir.is_dir()` here — `staged_peer_dir` already proved a
    // real non-symlink dir, and every write below re-anchors on the dir fd.
    const PEER_RESULT_MAX_BYTES: usize = 256 * 1024;
    let mut body = content;
    let mut truncated = "";
    if body.len() > PEER_RESULT_MAX_BYTES {
        let mut cut = PEER_RESULT_MAX_BYTES;
        while cut > 0 && !body.is_char_boundary(cut) {
            cut -= 1;
        }
        body = &body[..cut];
        truncated = "\n\n[truncated]";
    }
    let updated_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    let outcome_str = match outcome {
        TurnTerminalOutcome::Completed => "completed",
        TurnTerminalOutcome::Errored => "errored",
        TurnTerminalOutcome::Interrupted => "interrupted",
        TurnTerminalOutcome::RateLimited => "rate_limited",
    };

    // The runtime TurnId is the join key to model/lifecycle ledger events.
    // The count below is only a file ordinal: failed writes can skip a real
    // runtime turn without incrementing this count. Never infer an ID from it.
    // #435: versioned result files prevent silent overwrite when a persistent
    // peer runs multiple turns. Count existing result-*.md files to determine
    // the turn number so the caller doesn't need to track state.
    //
    // UPCR-2026-034: a host-owned peer's person lane (a context with shared
    // history) publishes rounds here too, concurrently with this session:
    // numbering, the versioned file, `result.md` and the `turns.txt` line are
    // one critical section under the peer's publish lock.
    let publish_lock = crate::peers::peer_round_publish_lock(&peer_dir);
    let publish_guard = publish_lock.lock().unwrap_or_else(|p| p.into_inner());
    let turn_count = count_peer_result_versions(&peer_dir) + 1;

    // The shared peer conversation: a host-owned peer's turn names who spoke
    // (`origin: person | system_agent | app`), so `peer_gather` shows it.
    let origin = crate::peers::turn_origin::turn_origin(session_id, turn_id);
    let origin_line = origin
        .as_ref()
        .map(|origin| format!("origin: {}\n", origin.kind.as_str()))
        .unwrap_or_default();
    let text = format!(
        "---\nslug: {slug}\noutcome: {outcome_str}\nupdated_unix: {updated_unix}\nturn: {turn_count}\nturn_id: {}\n{origin_line}---\n\n{body}{truncated}\n",
        turn_id.0
    );

    // Failure authority does not depend on the best-effort result write.
    if outcome != TurnTerminalOutcome::Completed
        && let Some(token) = lifetime_turn
        && let Err(err) = finish_peer_lifetime_turn(token, "", false, false)
    {
        tracing::warn!(?err, slug, "failed to record peer lifetime failure");
    }

    // Backward-compatible latest copy — peer_gather reads this path. Written
    // through the fd-anchored atomic writer (openat/renameat under the pinned
    // peer dir fd) so a parent swap cannot redirect it (#1824).
    //
    // #27f (R3) — SINGLE-WRITER ownership: if the PEER has already written
    // its own final `result.md` (it marks ownership with a
    // `.result-owner: peer` sidecar leaf), the runtime MUST NOT overwrite
    // it. Live case (s2-zai-lane, 2026-08-26): the peer's completed
    // hand-written result was clobbered by this runtime frontmatter copy.
    // The versioned `result-{turn}.md` below still records this turn's
    // view, so no history is lost — only the "latest" pointer keeps the
    // peer's authoritative final word. Ownership scheme chosen over flock:
    // the peer side writes via plain shell tools (no portable advisory-lock
    // handshake), while a sidecar leaf is a one-line `touch` that the peer
    // guidance already encourages; fail-open (sidecar absent ⇒ runtime
    // writes, preserving the pre-27f behavior for peers that don't opt in).
    let peer_owns_result = peer_io::read_peer_file(
        &peer_dir,
        ".result-owner",
        peer_io::PEER_FILE_READ_CAP_SMALL,
    )
    // #27h-r1 — the OWNERSHIP JUDGMENT is the single shared implementation
    // in octos-agent (`result_md_owner_content_is_peer`); this side keeps
    // only its #1824-safe fd-anchored read, so the judgment can never
    // drift between the peer-result writer and the budget checkpoint.
    .map(|owner| octos_agent::result_md_owner_content_is_peer(&owner))
    .unwrap_or(false);
    let latest_result = if peer_owns_result {
        tracing::info!(
            slug,
            turn = turn_count,
            "peer owns result.md; keeping the peer's authoritative final version"
        );
        peer_io::read_peer_file(&peer_dir, "result.md", peer_io::PEER_FILE_READ_CAP_LARGE)
    } else {
        match peer_io::write_peer_file_atomic(&peer_dir, "result.md", &text) {
            Ok(()) => Some(text.clone()),
            Err(err) => {
                tracing::warn!(?err, slug, "failed to write peer result");
                None
            }
        }
    };
    if let (Some(result), Some(token)) = (latest_result, lifetime_turn) {
        // The claim guard is still held. Only the authoritative durable bytes
        // can certify this lifetime idle, whether peer- or runtime-authored.
        let queued =
            default_agent_orchestrator().has_pending_peer_send_input_for_peer(profile_id, slug);
        if let Err(err) = finish_peer_lifetime_turn(
            token,
            &result,
            outcome == TurnTerminalOutcome::Completed,
            queued,
        ) {
            tracing::warn!(?err, slug, "failed to settle peer lifetime receipt");
        }
    }

    // Versioned copy — historical record for multi-turn persistent peers.
    let versioned_leaf = format!("result-{turn_count}.md");
    if let Err(err) = peer_io::write_peer_file_atomic(&peer_dir, &versioned_leaf, &text) {
        tracing::warn!(
            ?err,
            slug,
            turn_count,
            "failed to write versioned peer result"
        );
    }

    // Append to the turn index so peer_list and dashboard can discover
    // historical results without globbing. fd-anchored append (O_NOFOLLOW +
    // regular-file only) so a symlinked/FIFO `turns.txt` is refused (#1824).
    let index_line = format!("{turn_count} {outcome_str} {updated_unix}\n");
    if let Err(err) = peer_io::append_peer_line(&peer_dir, "turns.txt", &index_line) {
        tracing::warn!(?err, slug, turn_count, "failed to append to turns.txt");
    }
    drop(publish_guard);
    // A person's turn is the app's own conversation, not work the system
    // agent handed off: it must not re-arm the fleet synthesis on its own.
    if origin
        .is_some_and(|origin| origin.kind == octos_ui_protocol::ui_protocol::TurnOriginKind::Person)
    {
        absorb_person_round_into_fleet_marks(&runtime.data_dir.join("peers"), &peer_dir, slug);
    }

    // Publish this turn's commits to the workspace repo NOW, not only on close.
    //
    // A peer's fence branch lives in its own clone, so until it is fetched back
    // the work is invisible from the workspace — `git branch` does not list it
    // and it reads as though the peer produced nothing. Collecting only on close
    // meant a peer that was never closed (the common case: peers usually just
    // finish) kept its deliverable stranded in the clone. Live soak showed
    // exactly that: the closed peer's branch landed, the un-closed peer's did
    // not, despite both having committed.
    //
    // Here is the right moment — the peer has just finished a turn, so whatever
    // it committed exists. Best-effort and idempotent: the fetch is a forced
    // refspec, so re-running it per turn simply fast-forwards.
    collect_peer_branch(&peer_dir, slug);

    // Peer-agent-based goal: if this peer was staged under a goal context
    // (the `goal` file the master wrote at handoff), persist this turn's
    // outcome as a durable Finding row in the goal's ledger and surface a
    // completion event the keeper can see on its next `goal_get`. This is
    // the WRITE half of the peer-goal ledger association (the READ half is
    // `model_goal_peer_findings`, which scans live `result.md` files — the
    // ledger row survives across restarts even when result.md is later
    // overwritten by a subsequent turn).
    if let Some(goal_body) =
        peer_io::read_peer_file(&peer_dir, "goal", peer_io::PEER_FILE_READ_CAP_SMALL)
    {
        let mut lines = goal_body.lines();
        let goal_id = lines.next().map(str::trim).filter(|s| !s.is_empty());
        let task_id = lines.next().map(str::trim).filter(|s| !s.is_empty());
        if let Some(goal_id) = goal_id {
            // Read the peer's originator session (written by `stage_peer`
            // at handoff) so the ledger write can enforce the goal-binding
            // check: the goal record must be OWNED by the same session that
            // staged this peer. A peer without an originator file (legacy
            // peer/prepare path) cannot bind to a goal — refuse the write.
            let originator =
                peer_io::read_peer_file(&peer_dir, "originator", peer_io::PEER_FILE_READ_CAP_SMALL)
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty());
            let Some(originator) = originator else {
                tracing::warn!(
                    slug,
                    goal_id,
                    "peer-goal: peer has goal context but no originator; \
                     refusing to record finding (cannot verify goal binding)"
                );
                return;
            };
            // Best-effort: a ledger write failure must NOT fail the peer's
            // turn (the result.md is already written above and is the
            // authoritative output). We log and continue.
            //
            // #1965 — `tokens_consumed` charges the master goal's budget
            // inside the recorder (it already holds the ownership-checked
            // goal record) and lands as the Finding row's real `cost_tokens`.
            // The returned `goal_still_active` is the POST-charge status:
            // it gates the goal-progress wake below so a budget-crossing
            // peer cannot queue one more uncharged master turn past the cap.
            let content_summary = peer_finding_assertion(outcome_str, body);
            let goal_still_active = match default_agent_orchestrator()
                .model_goal_record_peer_finding(
                    &runtime.data_dir,
                    goal_id,
                    profile_id,
                    &originator,
                    slug,
                    task_id,
                    &content_summary,
                    tokens_consumed,
                ) {
                Err(err) => {
                    tracing::warn!(
                        ?err,
                        slug,
                        goal_id,
                        "peer-goal: failed to record peer finding to goal ledger"
                    );
                    // Recording failed → the post-charge status is unknown;
                    // keep the wake (pre-#1965 behaviour) so the master still
                    // learns of the peer result.
                    true
                }
                Ok((_, goal_still_active)) => {
                    tracing::info!(
                        slug,
                        goal_id,
                        task_id,
                        outcome = outcome_str,
                        "peer-goal: recorded finding to goal ledger"
                    );
                    emit_finding_recorded_event(&runtime.data_dir, goal_id, slug, &content_summary);
                    goal_still_active
                }
            };

            // Peer-agent-based goal: wake the master session so it sees the
            // new finding on its next turn WITHOUT having to poll `goal_get`.
            // The wake is a peer-staged event the master's session loop
            // consumes; it carries the goal_id + peer slug + outcome so the
            // master can decide whether to `goal_get` for details, dispatch
            // more tasks, or mark the goal complete.
            //
            // Best-effort: if the wake channel is unavailable (e.g. master
            // session is offline), the ledger row above is still durable —
            // the master will see the finding on its next `goal_get`.
            //
            // #1965 codex round — gated on the goal still being ACTIVE after
            // the charge above. This External "goal_progress" wake bypasses
            // goal-status scheduling and is not goal-accounted, so an ungated
            // wake right after the charge flipped the goal to
            // `budget_limited` would queue exactly the post-budget master
            // turn the flip exists to stop. The wrap-up continuation the flip
            // enqueued carries the reorientation instead; still-active goals
            // wake exactly as before.
            if goal_still_active {
                tracing::info!(
                    slug,
                    goal_id,
                    task_id,
                    originator,
                    outcome = outcome_str,
                    "peer-goal: waking master session"
                );
                // Enqueue the wake as an awaiting-input note on the master
                // session. This is the same mechanism used for peer parking /
                // approval wakes — it surfaces as a system message on the
                // master's next turn.
                // The WAKE is a notification, not evidence — the master reads
                // the durable finding for detail — so a short bound is right
                // here. Marked all the same, so the master can tell a complete
                // short report from an abridged long one.
                let content_summary =
                    octos_core::truncated_utf8(body, MAX_PEER_WAKE_SUMMARY_CHARS, " …[truncated]");
                if let Err(err) = enqueue_goal_progress_wake(
                    &runtime.data_dir,
                    &originator,
                    goal_id,
                    slug,
                    turn_count,
                    outcome_str,
                    &content_summary,
                    profile_id,
                ) {
                    tracing::warn!(
                        ?err,
                        slug,
                        goal_id,
                        originator,
                        "peer-goal: failed to enqueue master wake (ledger row is still durable)"
                    );
                }
            } else {
                tracing::info!(
                    slug,
                    goal_id,
                    originator,
                    "peer-goal: goal no longer active after charge; skipping \
                     goal-progress wake (the wrap-up continuation reorients \
                     the master)"
                );
            }
        }
    }
}

/// Enqueue a wake note for the master session when a goal-scoped peer
/// completes a turn. The note is appended to the master's session-scoped
/// `inbox/` file so the next master turn sees it as a system message.
/// Returns `Err` if the inbox directory cannot be created or the note
/// cannot be appended (best-effort — the caller logs and continues).
///
/// The filename is a SHA-256 hash of the session id (first 32 hex chars)
/// so two distinct sessions cannot collide on a sanitized name (the
/// lossy-replacement bug codex flagged: `a:b`, `a/b`, `a.b` would all
/// map to `a_b.notes`). Hashing is collision-resistant per the hash
/// function's guarantees and stable across restarts.
#[allow(clippy::too_many_arguments)]
pub(super) fn enqueue_goal_progress_wake(
    data_dir: &std::path::Path,
    originator_session: &str,
    goal_id: &str,
    peer_slug: &str,
    turn_count: u32,
    outcome: &str,
    content_summary: &str,
    profile_id: &str,
) -> Result<(), String> {
    let safe_session = hash_session_for_inbox(originator_session);
    let inbox_dir = data_dir.join("inbox");
    std::fs::create_dir_all(&inbox_dir)
        .map_err(|e| format!("failed to create inbox dir {}: {e}", inbox_dir.display()))?;
    let note_path = inbox_dir.join(format!("{safe_session}.notes"));
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let message = format!(
        "[peer-goal] peer `{peer_slug}` completed turn {turn_count} with outcome `{outcome}` for goal `{goal_id}`"
    );
    let line = format!("{timestamp} {message}\n");
    // flock (shared) on a STABLE lockfile before appending: the reader takes
    // an exclusive lock on the SAME lockfile before renaming `.notes`, so
    // this shared lock serializes us with the reader — our append lands
    // BEFORE the reader's rename (captured in this batch) or AFTER (lands
    // in the fresh file). Using a separate `.lock` file (not `.notes`
    // itself) is the load-bearing choice: `.notes` is renamed away by the
    // reader, but the lockfile persists across renames, so the lock always
    // refers to a stable inode (codex v12 issue #1944-1).
    //
    // BLOCKING lock (not try_lock): a writer that loses the race waits for
    // the reader to finish its rename+read, then appends to the fresh
    // `.notes`. This is the complete fix codex v12 flagged — try_lock
    // ignoring failure is not full serialization.
    // NOTE: std::fs::File::lock_shared/unlock are stable since Rust 1.89,
    // but the workspace MSRV is 1.85. Use fs2::FileExt (supports 1.85).
    // Clippy flags fs2::FileExt as unused because std has the same methods
    // on the current toolchain, but we need the 1.85-compatible versions.
    #[allow(unused_imports)]
    use fs2::FileExt as _;
    let lock_path = data_dir.join("inbox").join(format!("{safe_session}.lock"));
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&lock_path)
        .map_err(|e| format!("failed to open wake lock {}: {e}", lock_path.display()))?;
    // fs2::FileExt::lock_shared (supports MSRV 1.85; std::fs::File::lock_shared is 1.89+)
    #[allow(clippy::incompatible_msrv)]
    lock_file
        .lock_shared()
        .map_err(|e| format!("failed to lock wake note {}: {e}", lock_path.display()))?;
    let result = (|| {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&note_path)
            .map_err(|e| format!("failed to open wake note {}: {e}", note_path.display()))?;
        use std::io::Write as _;
        let mut file = file;
        file.write_all(line.as_bytes())
            .map_err(|e| format!("failed to append wake note {}: {e}", note_path.display()))
    })();
    // fs2::FileExt::unlock (supports MSRV 1.85; std::fs::File::unlock is 1.89+)
    #[allow(clippy::incompatible_msrv)]
    let _ = lock_file.unlock();
    // Durable note is written; now ALSO enqueue a REAL master continuation
    // so the master's actor loop fires immediately (codex PR review #2:
    // previously this was only an append, not a true wake). Best-effort:
    // if the continuation enqueue fails (e.g. master session offline), the
    // durable note above is still readable on the master's next turn.
    let master_key = SessionKey(originator_session.to_owned());
    let _ = default_agent_orchestrator().enqueue_goal_progress_continuation(
        &master_key,
        profile_id,
        goal_id,
        peer_slug,
        turn_count,
        outcome,
        content_summary,
    );
    result
}

/// Read and CLEAR the pending goal-progress notes for `session_id`. Returns
/// `Some(rendered)` if any notes were pending, else `None`.
///
/// # Atomicity
///
/// The file is consumed by RENAMING it to a unique archive name FIRST,
/// then reading the archived copy. This avoids the read-then-truncate race
/// where a peer appending between our read and our truncate would have its
/// note silently erased. After the rename, the original path no longer
/// exists, so any peer appending gets a fresh empty file (O_CREAT) and no
/// note is lost.
///
/// # Durability
///
/// The rendered string is returned to the caller, which embeds it in the
/// agent's system prompt. If the turn crashes after rename but before the
/// model consumes the prompt, the notes ARE lost from this inbox path —
/// but the underlying findings remain durably recorded in the goal ledger
/// (visible on the next `goal_get`), so the wake is an optimization, not
/// the source of truth. A stronger guarantee (atomic queue with
/// acknowledge-after-delivery) is deferred.
///
/// # Size bound
///
/// The archived file is read with a 64 KiB cap. An archive larger than
/// that is RENAMED ASIDE (not returned, not deleted) so it stops growing
/// and a future operator can inspect it — the consumer is not permanently
/// wedged, it just skips this batch.
pub(super) fn read_and_clear_goal_progress_notes(
    data_dir: &std::path::Path,
    session_id: &str,
) -> Option<String> {
    let safe_session = hash_session_for_inbox(session_id);
    let note_path = data_dir.join("inbox").join(format!("{safe_session}.notes"));
    // Step 1 (O_NOFOLLOW): open the `.notes` leaf directly, refusing a
    // symlink. We then `fstat` the OPENED HANDLE (not the path) to confirm
    // a regular file. This closes the TOCTOU window where a hostile actor
    // swaps `.notes` to a symlink between our metadata check and our open
    // (codex v11 issue #1944-3). On Unix we use O_NOFOLLOW; on other
    // platforms we re-verify after open via `symlink_metadata` (best-effort).
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt as _;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&note_path)
            .ok()?
    };
    #[cfg(not(unix))]
    let file = {
        // Best-effort on non-Unix: refuse the path if it's a symlink, then
        // open normally. Still TOCTOU-prone (the check and open are not
        // atomic), but no worse than before.
        let meta = std::fs::symlink_metadata(&note_path).ok()?;
        if meta.file_type().is_symlink() {
            return None;
        }
        std::fs::File::open(&note_path).ok()?
    };
    // fstat the OPEN handle — a regular file required. If the leaf was
    // swapped to a symlink AFTER our open (impossible with O_NOFOLLOW, but
    // possible on non-Unix), the fstat would still show the original
    // regular file we opened (POSIX open-fd semantics).
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    drop(file);
    // flock (exclusive) on a STABLE lockfile BEFORE renaming. This is the
    // load-bearing serialization: any writer holding the shared lock on
    // the same lockfile finishes their append BEFORE we proceed, so a
    // writer that opened `.notes` before our rename cannot append through
    // the stale fd after we've read+deleted the archive (codex v12 issue
    // #1944-1). Using a separate `.lock` file (not `.notes` itself) means
    // the lock refers to a stable inode across renames.
    //
    // BLOCKING lock: a reader that loses the race waits for the writer to
    // finish their append, then proceeds with the rename. This is the
    // complete fix codex v12 flagged — try_lock ignoring failure is not
    // full serialization.
    use fs2::FileExt as _;
    let lock_path = data_dir.join("inbox").join(format!("{safe_session}.lock"));
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&lock_path)
        .ok()?;
    // fs2::FileExt::lock_exclusive (supports MSRV 1.85; std::fs::File::lock_exclusive is 1.89+)
    #[allow(clippy::incompatible_msrv)]
    lock_file.lock_exclusive().ok()?;
    // Hold the lock for the ENTIRE rename + read + delete sequence. We
    // release it explicitly at the end (or on early return via the guard).
    struct LockGuard<'a>(&'a std::fs::File);
    impl Drop for LockGuard<'_> {
        fn drop(&mut self) {
            // fs2::FileExt::unlock (supports MSRV 1.85; std::fs::File::unlock is 1.89+)
            #[allow(clippy::incompatible_msrv)]
            let _ = self.0.unlock();
        }
    }
    let _guard = LockGuard(&lock_file);
    // Step 2: rename the live file to a unique archive name. From this
    // point on, any peer appending to the original path creates a NEW
    // empty file — our read below cannot race with concurrent appends
    // (they are blocked on the shared lock until we release the exclusive
    // one, at which point they append to the fresh `.notes`).
    // Archive name uses UUIDv7 (time-ordered, 128-bit, no collision) so
    // two renames within the same nanosecond cannot collide (codex v11
    // issue #1944-4).
    let archive_path = data_dir
        .join("inbox")
        .join(format!("{safe_session}.{}.archive", uuid::Uuid::now_v7()));
    std::fs::rename(&note_path, &archive_path).ok()?;
    // Step 3: read the archived copy with a 64 KiB cap. The metadata
    // precheck above only bounds the FILE SIZE AT RENAME TIME — a
    // pre-opened writer could still have enlarged the archive after our
    // rename. We bound the ACTUAL read via `take(CAP + 1)`: if we read
    // more than CAP bytes, the archive is oversized and we skip it (the
    // consumer is not wedged, future batches still drain).
    //
    // O_NOFOLLOW on the archive open too: a hostile actor who could
    // predict our UUID (they cannot — UUIDv7 is 122 bits of entropy)
    // might have planted a symlink. Cheap defense-in-depth.
    const CAP: u64 = 64 * 1024;
    let archive_meta = std::fs::symlink_metadata(&archive_path).ok()?;
    if archive_meta.len() > CAP {
        let oversize_path = archive_path.with_extension("oversize");
        let _ = std::fs::rename(&archive_path, &oversize_path);
        return None;
    }
    use std::io::Read as _;
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt as _;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&archive_path)
            .ok()?
    };
    #[cfg(not(unix))]
    let file = std::fs::File::open(&archive_path).ok()?;
    // NOTE: no flock needed here — the reader holds the exclusive lockfile
    // from BEFORE the rename, so any writer that could have opened `.notes`
    // before the rename is blocked on the shared lock and cannot append
    // through the stale fd until we release. The archive's contents are
    // frozen by the rename + our exclusive lock.
    let mut bounded = (&file).take(CAP + 1);
    let mut buf = Vec::new();
    bounded.read_to_end(&mut buf).ok()?;
    if buf.len() as u64 > CAP {
        // Archive grew past CAP between the metadata check and the read —
        // skip it (rename aside, don't process). This is the OOM defense
        // codex v11 flagged.
        let oversize_path = archive_path.with_extension("oversize");
        let _ = std::fs::rename(&archive_path, &oversize_path);
        return None;
    }
    let body = String::from_utf8(buf).ok()?;
    // Step 4: best-effort delete the archive now that we have it in memory.
    // Failure leaves a stale .archive file (operator cleanup), never a
    // duplicate delivery (the original .notes path is gone).
    let _ = std::fs::remove_file(&archive_path);
    if body.trim().is_empty() {
        return None;
    }
    // Render each `timestamp message` line as a markdown bullet.
    let mut rendered = String::from("### Goal progress from peers\n\n");
    for line in body.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let msg = line.split_once(' ').map(|x| x.1).unwrap_or(line);
        rendered.push_str(&format!("- {msg}\n"));
    }
    Some(rendered)
}

/// Stable, collision-resistant filename-safe hash of a session id.
///
/// Relocated to [`crate::autonomy::hash_session_for_inbox`] so the (no longer
/// `api`-gated) monitor-notes channel derives its filenames from the SAME
/// hash; re-exported here so this module's call sites keep working.
pub(crate) use crate::autonomy::hash_session_for_inbox;

// `capped_utf8` moved to `crate::peers` alongside its peer-side callers
// (`peer_pending_prompt_summary`, `read_peer_blackboard`, `compose_peer_list_text`);
// picked back up here through the `crate::peers::*` glob at the top of this file.

#[derive(Debug, Default, Deserialize)]
pub(super) struct RawPeerGatherParams {
    /// Restrict to these slugs; omitted = every staged peer.
    #[serde(default)]
    pub(super) slugs: Option<Vec<String>>,
    #[serde(default)]
    pub(super) session_id: Option<SessionKey>,
    #[serde(default)]
    pub(super) profile_id: Option<String>,
}

/// `peer/gather` (#1801 v2): the profile's peer blackboard — per staged peer
/// its brief + latest result file (if any turn has terminated). Read-only.
pub(super) fn raw_peer_gather(
    state: &Arc<AppState>,
    request: &RpcRequest<Value>,
    connection_profile_id: Option<&str>,
) -> Result<Value, RpcError> {
    let params: RawPeerGatherParams = parse_optional_raw_params(request)?;
    let profile_id = raw_scoped_llm_profile_id(
        params.profile_id.clone(),
        params.session_id.as_ref(),
        connection_profile_id,
    )?;
    let (_, data_dir) = resolve_profile_data_dir(state, Some(&profile_id))?;
    let peers_root = data_dir.join("peers");
    let peers: Vec<Value> =
        read_peer_blackboard_with_profile(&peers_root, params.slugs.as_deref(), &profile_id)
            .into_iter()
            .map(|row| {
                json!({
                    "slug": row.slug,
                    "name": row.name,
                    "topic": format!("peer-{}", row.slug),
                    "brief": row.brief,
                    "brief_truncated": row.brief_truncated,
                    "result": row.result,
                    "result_truncated": row.result_truncated,
                    "result_updated_unix": row.result_updated_unix,
                    "has_worktree": row.has_worktree,
                    "closed": row.closed,
                    "turn_history": row.turn_history.as_ref().map(|history| {
                        history.iter().map(|(count, outcome, ts)| {
                            json!({
                                "turn": count,
                                "outcome": outcome,
                                "updated_unix": ts,
                            })
                        }).collect::<Vec<_>>()
                    }),
                    // task-evo-peer-turn-status — the execution facet fields
                    // (same derivation as the CLI rows; see
                    // docs/peer-status-interface.json).
                    "execution": row.execution_facet.execution,
                    "last_outcome": row.execution_facet.last_outcome,
                    "round": row.execution_facet.round,
                    "rounds_delivered": row.execution_facet.rounds_delivered,
                    "master_session_id": row.execution_facet.master_session_id,
                    // T-0454: the staging session that originated this peer
                    // (null when no valid `originator` record). NOT a trusted
                    // lifetime projection — UI regrouping attribution only.
                    "originator": row.originator,
                    "task_id": row.execution_facet.task_id,
                    "generation": row.execution_facet.generation,
                    "turn_id": row.execution_facet.turn_id,
                })
            })
            .collect();
    Ok(json!({ "profile_id": profile_id, "peers": peers }))
}

/// Total cap (bytes) on the composed `peer_gather` TOOL output — the model
/// reads this inline in its context, so the whole blackboard view is
/// bounded even when every peer maxes its per-field caps.
pub(super) const PEER_GATHER_TOOL_OUTPUT_CAP: usize = 48 * 1024;

/// Brief preview length (chars) in the composed `peer_gather` tool text.
/// The brief is the model's OWN task contract restated back to it — a
/// header-line reminder, not the payload; the result is the payload.
pub(super) const PEER_GATHER_TOOL_BRIEF_PREVIEW_CHARS: usize = 200;

/// Compose the plain-text blackboard view the `peer_gather` tool returns:
/// one section per peer (done = a result file exists; peers write results
/// when their turns end), total output capped at
/// [`PEER_GATHER_TOOL_OUTPUT_CAP`] by truncating evenly across peers with a
/// note steering the model to per-slug reads.
pub(super) fn compose_peer_gather_text_with_truncation(
    rows: &[PeerBlackboardRow],
) -> (String, bool) {
    if rows.is_empty() {
        return ("No peers staged for this profile.".to_owned(), false);
    }
    let mut sections: Vec<String> = rows
        .iter()
        .map(|row| {
            let execution = &row.execution_facet;
            let status = if row.closed {
                "closed"
            } else {
                match execution.execution {
                    "running" => "running",
                    "queued" => "queued",
                    "idle" if row.result.is_some() => "done",
                    "idle" => "idle",
                    "failed" => "failed",
                    "closed" => "closed",
                    _ if row.result.is_some() => "result available; execution unknown",
                    _ => "unknown",
                }
            };
            let brief_preview: String = row
                .brief
                .chars()
                .take(PEER_GATHER_TOOL_BRIEF_PREVIEW_CHARS)
                .collect();
            let body = match row.result.as_deref() {
                Some(result) => format!("Latest delivered result (historical):\n{result}"),
                None => "(no delivered result recorded)".to_owned(),
            };
            let prior_result_note = if row.result.is_some()
                && matches!(execution.execution, "queued" | "running")
            {
                format!(
                    "\nThe current turn is {}; the result below is from an earlier turn.",
                    execution.execution
                )
            } else {
                String::new()
            };
            // Address by NAME; annotate the slug when it differs so the model
            // can still pass slugs to a targeted peer_gather.
            let header = if row.name == row.slug {
                format!("## peer {} ({status})", row.slug)
            } else {
                format!("## peer {} [{}] ({status})", row.name, row.slug)
            };
            format!(
                "{header}\nCurrent execution: exec={} round={} rounds_delivered={}{prior_result_note}\nBrief: {brief_preview}\n\n{body}\n",
                execution.execution, execution.round, execution.rounds_delivered
            )
        })
        .collect();
    let joined_len =
        sections.iter().map(String::len).sum::<usize>() + sections.len().saturating_sub(1);
    if joined_len <= PEER_GATHER_TOOL_OUTPUT_CAP {
        return (sections.join("\n"), false);
    }
    // Over budget: split the cap evenly across peers (the tui's compose
    // approach, simplified) so one verbose peer cannot crowd out the rest.
    const NOTE: &str = "[peer blackboard exceeds the gather budget; each peer below is \
                        truncated evenly — pass slugs to read specific peers in full]\n\n";
    const MARKER: &str = "\n[truncated]\n";
    let budget = PEER_GATHER_TOOL_OUTPUT_CAP.saturating_sub(NOTE.len() + sections.len());
    let per_peer = budget / sections.len();
    for section in &mut sections {
        if section.len() > per_peer {
            let (capped, _) = capped_utf8(
                std::mem::take(section),
                per_peer.saturating_sub(MARKER.len()),
            );
            *section = capped;
            section.push_str(MARKER);
        }
    }
    (format!("{NOTE}{}", sections.join("\n")), true)
}

/// #1801 v3 fan-in: `peer_gather` is registered for EVERY serve session —
/// INCLUDING `peer-` topics. Deliberate contrast with
/// [`peer_handoff_allowed_for_session`]: peers reading sibling results off
/// the blackboard is collaboration, and the tool is read-only, so there is
/// no recursion hazard for a depth guard to contain. The predicate exists
/// (rather than inlining `true` at the wiring site) to keep that policy
/// decision explicit at the same seam the handoff depth guard uses — and
/// locked by the same tests.
pub(super) fn peer_gather_allowed_for_session(_session_id: &SessionKey) -> bool {
    true
}

/// #1801 v3 fan-in: build the `peer_gather` read callback for ONE turn of
/// the serve/WS path. The profile's `peers/` root is resolved at wiring
/// time (exactly like `build_peer_handoff_callback`); the callback reads
/// the blackboard through the SAME row reader the `peer/gather` RPC uses
/// ([`read_peer_blackboard`]) and composes plain text for the model.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct GatheredPeerResult {
    pub(super) round: u32,
    pub(super) digest: String,
}

pub(super) type GatheredPeerResults = Arc<StdMutex<HashMap<String, GatheredPeerResult>>>;

// Distinct from .synthesized: that cursor means QUEUED, not successfully read
// and answered. Keep no peer output or prompt text in this durable receipt.
#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct PeerConsumptionRecord {
    pub(super) version: u32,
    pub(super) results: HashMap<String, GatheredPeerResult>,
}

pub(super) fn peer_consumption_leaf(master: &SessionKey) -> String {
    format!(".consumed-{}", octos_core::safe_filename(&master.0))
}

pub(super) fn read_peer_consumption(
    peers_root: &Path,
    master: &SessionKey,
) -> PeerConsumptionRecord {
    peer_io::read_peer_file(peers_root, &peer_consumption_leaf(master), 256 * 1024)
        .and_then(|body| serde_json::from_str::<PeerConsumptionRecord>(&body).ok())
        .filter(|record| record.version == 1)
        .unwrap_or_default()
}

pub(super) fn gathered_peer_result(slug: &str, result: &str) -> Option<GatheredPeerResult> {
    use sha2::{Digest, Sha256};
    // Parse the writer's header from the SAME bytes returned by gather. The
    // version file and turns.txt are published later and may still name N-1.
    let (header, _) = result.split_once("\n---\n\n")?;
    let mut lines = header.lines();
    if lines.next()? != "---" || lines.next()? != format!("slug: {slug}") {
        return None;
    }
    if !matches!(
        lines.next()?,
        "outcome: completed"
            | "outcome: errored"
            | "outcome: interrupted"
            | "outcome: rate_limited"
    ) {
        return None;
    }
    lines
        .next()?
        .strip_prefix("updated_unix: ")?
        .parse::<u64>()
        .ok()?;
    let round = lines.next()?.strip_prefix("turn: ")?.parse::<u32>().ok()?;
    // The writer appends bookkeeping keys after `turn:` — `turn_id:` is
    // always present (#2627), host-owned conversation turns add `origin:`
    // (#2626), and a person context's round adds `context:` (UPCR-2026-034).
    // Unknown keys still fail, so foreign frontmatter is not mistaken for a
    // writer receipt; the receipt's identity is the whole-body digest, so
    // the bookkeeping values need no validation.
    for line in lines {
        if !line.starts_with("turn_id: ")
            && !line.starts_with("origin: ")
            && !line.starts_with("context: ")
        {
            return None;
        }
    }
    if round == 0 {
        return None;
    }
    Some(GatheredPeerResult {
        round,
        digest: format!("{:x}", Sha256::digest(result.as_bytes())),
    })
}

pub(super) fn current_peer_result(peers_root: &Path, slug: &str) -> Option<GatheredPeerResult> {
    let dir = staged_peer_dir(peers_root, slug)?;
    let body = peer_io::read_peer_file(&dir, "result.md", peer_io::PEER_FILE_READ_CAP_LARGE)?;
    gathered_peer_result(slug, &body)
}

pub(super) fn peer_result_was_consumed(
    peers_root: &Path,
    slug: &str,
    consumed: &PeerConsumptionRecord,
) -> bool {
    consumed
        .results
        .get(slug)
        .is_some_and(|receipt| current_peer_result(peers_root, slug).as_ref() == Some(receipt))
}

pub(super) fn commit_gathered_peer_results(
    runtime: &ServerRuntime,
    peers_root: &Path,
    master: &SessionKey,
    gathered: &GatheredPeerResults,
    terminal: &TurnState,
    done: &Value,
) -> std::io::Result<()> {
    if !matches!(terminal, TurnState::Terminal(TerminalReason::Completed))
        || build_turn_session_result_from_done(done).is_none()
        || done
            .get("content")
            .and_then(Value::as_str)
            .is_none_or(|text| text.trim().is_empty())
        || master
            .topic()
            .is_some_and(|topic| topic.starts_with("peer-"))
    {
        return Ok(());
    }
    let gathered = gathered
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    if gathered.is_empty() {
        return Ok(());
    }
    // Serialized merge + atomic file replacement: a concurrent terminal may
    // acknowledge a different peer/round, but must never erase that receipt.
    let _guard = runtime
        .peer_consumption_write_lock
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let mut record = read_peer_consumption(peers_root, master);
    let mut changed = false;
    for (slug, receipt) in gathered {
        let Some(dir) = staged_peer_dir(peers_root, &slug) else {
            continue;
        };
        if peer_io::peer_regular_file_exists(&dir, "closed")
            || peer_io::read_peer_file(&dir, "originator", peer_io::PEER_FILE_READ_CAP_SMALL)
                .is_none_or(|owner| owner.trim() != master.0)
        {
            continue;
        }
        if record
            .results
            .get(&slug)
            .is_none_or(|old| old.round <= receipt.round)
            // A re-staged slug can restart at round 1. Only allow a lower
            // receipt when its exact gathered bytes are STILL current; an
            // older turn settling after a newer result must not roll it back.
            || current_peer_result(peers_root, &slug).as_ref() == Some(&receipt)
        {
            record.results.insert(slug, receipt);
            changed = true;
        }
    }
    if !changed {
        return Ok(());
    }
    record.version = 1;
    let body = serde_json::to_string(&record).map_err(std::io::Error::other)?;
    if body.len() > 256 * 1024 {
        return Err(std::io::Error::other(
            "peer consumption record exceeds size limit",
        ));
    }
    peer_io::write_peer_file_atomic(peers_root, &peer_consumption_leaf(master), &body)
}

/// OUP-prepared peers need not have a supervised task id. Bind this turn to
/// the staged directory's durable UUID as well as the peer's recorded owner.
/// A purge followed by a re-stage under the same slug starts a new lifetime.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct PeerCheckpointHandoff {
    pub(crate) slug: String,
    pub(crate) stage_id: uuid::Uuid,
    pub(crate) task_id: Option<String>,
    pub(crate) master: SessionKey,
    pub(crate) workspace: PathBuf,
}

impl PeerCheckpointHandoff {
    pub(crate) fn read(
        dir: &Path,
        profile: &str,
        slug: &str,
        initialize: Option<&std::sync::MutexGuard<'_, ()>>,
    ) -> Option<Self> {
        if dir
            .join(crate::peers::app_binding::HOST_BINDING_LEAF)
            .symlink_metadata()
            .is_ok()
            || peer_io::read_peer_control_file(dir, "closed", peer_io::PEER_FILE_READ_CAP_SMALL)
                .ok()?
                .is_some()
        {
            return None;
        }
        let owner = peer_io::read_peer_file(dir, "originator", peer_io::PEER_FILE_READ_CAP_SMALL)?;
        let master = SessionKey(owner.trim().to_owned());
        if master.profile_id() != Some(profile)
            || master.chat_id().is_empty()
            || master.0.chars().any(char::is_control)
            || master.topic().is_some_and(|topic| {
                topic.starts_with("peer-")
                    || topic.starts_with(crate::peers::app_binding::PEER_CONTEXT_TOPIC_PREFIX)
            })
        {
            return None;
        }
        let task_id = match peer_io::read_peer_identity_file(dir, "lifetime.json") {
            peer_io::PeerFileRead::Missing => None, // peer/prepare has no supervised task record.
            peer_io::PeerFileRead::Valid(_) => {
                Some(crate::peers::trusted_lifetime_projection(dir, profile, slug)?.task_id)
            }
            peer_io::PeerFileRead::Invalid(_) => return None,
        };
        let workspace = PathBuf::from(peer_io::read_peer_file(
            dir,
            "workspace-root",
            peer_io::PEER_FILE_READ_CAP_SMALL,
        )?);
        if !workspace.is_absolute() {
            return None;
        }
        let stage_id = match peer_io::read_peer_control_file(dir, "checkpoint-stage-id", 64).ok()? {
            Some(id) => uuid::Uuid::parse_str(&id).ok()?,
            None => {
                let guard = initialize?;
                let id = uuid::Uuid::new_v4();
                peer_io::write_peer_file_durable_locked(
                    dir,
                    "checkpoint-stage-id",
                    &id.to_string(),
                    guard,
                )
                .ok()?;
                id
            }
        };
        Some(Self {
            slug: slug.to_owned(),
            stage_id,
            task_id,
            master,
            workspace,
        })
    }

    pub(crate) fn capture(
        root: &Path,
        profile: &str,
        session: &SessionKey,
        caller_workspace: &Path,
    ) -> Option<Self> {
        let (peer_profile, slug) = crate::peers::peer_slug_and_profile(session)?;
        if peer_profile != profile
            || crate::peers::peer_trusted_session(profile, slug).as_ref() != Some(session)
        {
            return None;
        }
        let dir = staged_peer_dir(root, slug)?;
        let lock = peer_io::mutation_lock(&dir);
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let binding = Self::read(&dir, profile, slug, Some(&guard))?;
        let cwd = match peer_io::read_peer_file(&dir, "workspace-mode", 64)?.as_str() {
            "shared" => binding.workspace.clone(),
            "fenced" => dir.join("wt"),
            _ => return None,
        };
        (dunce::canonicalize(cwd).ok()? == dunce::canonicalize(caller_workspace).ok()?)
            .then_some(binding)
    }

    pub(crate) fn master_has_staged_workspace(
        &self,
        runtime: &ServerRuntime,
        profile: &str,
    ) -> bool {
        // session/open can retain the Windows verbatim prefix while peer/prepare
        // records the DOS spelling. Both paths already passed admission checks.
        session_workspace_root_for_profile(runtime, Some(profile), &self.master)
            .is_some_and(|active| dunce::simplified(&active) == dunce::simplified(&self.workspace))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn publish(
        &self,
        runtime: &ServerRuntime,
        orchestrator: &InProcessAgentOrchestrator,
        root: &Path,
        session: &SessionKey,
        turn: &str,
        message: &str,
        handoff_id: &str,
    ) -> Result<String, String> {
        use crate::autonomy::agent_orchestrator::PeerSendInputEnqueueOutcome;
        if message.trim().is_empty() || message.len() > 8192 {
            return Err("Checkpoint must contain 1..8192 UTF-8 bytes".into());
        }
        let (profile, slug) =
            crate::peers::peer_slug_and_profile(session).ok_or("Caller is not a staged peer")?;
        if slug != self.slug {
            return Err("Caller is not the publishing peer".into());
        }
        let dir = staged_peer_dir(root, &self.slug).ok_or("Peer is no longer staged")?;
        let lock = peer_io::mutation_lock(&dir);
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let wire = crate::peers::peer_wire_registry()
            .by_key
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if wire.get(&crate::peers::peer_wire_key(profile, &self.slug)) != Some(session)
            || Self::read(&dir, profile, &self.slug, None).as_ref() != Some(self)
        {
            return Err("Staged peer or supervisor binding changed".into());
        }
        if self.task_id.is_some()
            && !crate::peers::trusted_lifetime_projection(&dir, profile, slug).is_some_and(
                |lifetime| {
                    lifetime.turn_id.as_deref() == Some(turn)
                        && matches!(
                            lifetime.phase,
                            crate::peers::LifetimePhase::Running
                                | crate::peers::LifetimePhase::Pending
                        )
                },
            )
        {
            return Err("Publishing turn no longer owns the supervised peer".into());
        }
        let target = orchestrator.scoped_goal_key(&self.master);
        if !self.master_has_staged_workspace(runtime, profile) {
            return Err("Supervisor must open the staged workspace to receive this handoff".into());
        }
        let checkpoint = json!({"version":1, "session":session, "turn_id":turn, "message":message,
            "handoff_id":handoff_id, "is_completion":false});
        let envelope = json!({"publication":self, "checkpoint":checkpoint});
        match orchestrator.enqueue_peer_checkpoint_handoff(
            &target,
            profile,
            self.stage_id,
            handoff_id,
            envelope.to_string(),
            || {
                peer_io::write_peer_file_durable_locked(
                    &dir,
                    "checkpoint.json",
                    &checkpoint.to_string(),
                    &guard,
                )
            },
        ) {
            PeerSendInputEnqueueOutcome::Queued => Ok(format!(
                "Checkpoint published. Supervisor handoff {handoff_id} queued."
            )),
            PeerSendInputEnqueueOutcome::Duplicate => Ok(format!(
                "Supervisor handoff {handoff_id} was already accepted."
            )),
            PeerSendInputEnqueueOutcome::PersistFailed => Err(format!(
                "Could not durably publish supervisor handoff {handoff_id}. Retry the same ID."
            )),
        }
    }
}

pub(super) fn publish_peer_checkpoint(
    peers_root: &Path,
    profile_id: &str,
    session: &SessionKey,
    turn_id: &str,
    message: &str,
) -> Result<String, String> {
    let slug = session
        .topic()
        .and_then(|t| t.strip_prefix("peer-"))
        .ok_or_else(|| "Only a staged peer can publish its own checkpoint".to_owned())?;
    if peer_trusted_session(profile_id, slug).as_ref() != Some(session) {
        return Err("Peer checkpoint rejected: session is no longer the active peer".into());
    }
    let dir = staged_peer_dir(peers_root, slug).ok_or_else(|| "Peer is not staged".to_owned())?;
    if peer_io::peer_regular_file_exists(&dir, "closed") {
        return Err("Peer is closed".into());
    }
    if message.trim().is_empty() || message.len() > 8192 {
        return Err("Checkpoint must contain 1..8192 UTF-8 bytes".into());
    }
    let body = serde_json::to_string(&serde_json::json!({"version":1,"session":session.0,
        "turn_id":turn_id,"message":message,"is_completion":false}))
    .map_err(|e| e.to_string())?;
    peer_io::write_peer_file_atomic(&dir, "checkpoint.json", &body).map_err(|e| e.to_string())?;
    Ok(format!(
        "Checkpoint published for {slug}. Work is not marked complete; supervisor/peers can read it with peer_gather."
    ))
}

pub(super) fn build_peer_gather_callback_for_turn(
    peers_root: PathBuf,
    consumption: Option<(SessionKey, GatheredPeerResults)>,
    profile_id: String,
) -> octos_ext_peers::PeerGatherCallback {
    Arc::new(move |idents: Option<Vec<String>>| {
        // The model may pass peer NAMES or slugs; resolve each to a slug for
        // the blackboard filter (an unresolved identifier matches nothing).
        let slugs = idents.map(|idents| {
            idents
                .iter()
                .filter_map(|ident| resolve_peer_name_to_slug(&peers_root, ident))
                .collect::<Vec<_>>()
        });
        // task-evo-peer-turn-status — the gather tool reads under the
        // CALLER'S profile so non-default profiles' valid lifetimes are not
        // demoted to unknown by an "octos" default (outer-loop review).
        let rows = read_peer_blackboard_with_profile(&peers_root, slugs.as_deref(), &profile_id);
        let (mut output, mut output_truncated) = compose_peer_gather_text_with_truncation(&rows);
        for row in &rows {
            if row.closed {
                continue;
            }
            let checkpoint = staged_peer_dir(&peers_root, &row.slug)
                .and_then(|dir| peer_io::read_peer_file(&dir, "checkpoint.json", 16 * 1024))
                .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok());
            if let Some(c) = checkpoint.filter(|c| {
                c["version"] == 1
                    && c["is_completion"] == false
                    && peer_trusted_session(&profile_id, &row.slug)
                        .is_some_and(|s| c["session"] == s.0)
            }) {
                let scope = match row.execution_facet.turn_id.as_deref() {
                    Some(turn) if c["turn_id"] == turn => "current turn",
                    Some(_) => "previous turn; not evidence the current task is done",
                    None => "turn freshness unverified",
                };
                output.push_str(&format!(
                    "\n### peer {} intermediate checkpoint (turn {}; {}; not completion)\n{}\n",
                    row.slug,
                    c["turn_id"],
                    scope,
                    c["message"].as_str().unwrap_or("")
                ));
            }
        }
        if output.len() > PEER_GATHER_TOOL_OUTPUT_CAP {
            output = capped_utf8(output, PEER_GATHER_TOOL_OUTPUT_CAP - 100).0;
            output.push_str(
                "\n[truncated; gather specific slugs to read full checkpoints and results]\n",
            );
            output_truncated = true;
        }
        // A budget-capped gather is not proof the model saw every result.
        if !output_truncated
            && let Some((master, gathered)) = consumption.as_ref()
            && !master
                .topic()
                .is_some_and(|topic| topic.starts_with("peer-"))
        {
            let mut gathered = gathered.lock().unwrap_or_else(|error| error.into_inner());
            for row in &rows {
                if row.result_truncated || row.closed {
                    continue;
                }
                let Some(receipt) = row
                    .result
                    .as_deref()
                    .and_then(|body| gathered_peer_result(&row.slug, body))
                else {
                    continue;
                };
                let Some(dir) = staged_peer_dir(&peers_root, &row.slug) else {
                    continue;
                };
                if peer_io::read_peer_file(&dir, "originator", peer_io::PEER_FILE_READ_CAP_SMALL)
                    .is_some_and(|owner| owner.trim() == master.0)
                    && gathered
                        .get(&row.slug)
                        .is_none_or(|old| old.round <= receipt.round)
                {
                    gathered.insert(row.slug.clone(), receipt);
                }
            }
        }
        Ok(output)
    })
}

/// `peer_list` is read-only like `peer_gather` — registered for EVERY serve
/// session (INCLUDING `peer-` topics). Mirrors
/// [`peer_gather_allowed_for_session`]: a read-only index has no recursion
/// hazard for a depth guard to contain, so the predicate is `true`, kept
/// explicit at the wiring seam.
pub(super) fn peer_list_allowed_for_session(_session_id: &SessionKey) -> bool {
    true
}

/// Bounded wait for a closed peer's in-flight turn to reach its terminal state
/// before `close_authorized_peer` collects and deletes `wt/`. Matches
/// [`INTERRUPT_ACK_TIMEOUT`] so `peer_close` cannot hang forever on a wedged turn.
pub(super) const PEER_CLOSE_ABORT_TIMEOUT: Duration = INTERRUPT_ACK_TIMEOUT;

async fn await_peer_turn_terminal_until(
    active_turns: &SharedActiveTurns,
    peer_session: &SessionKey,
    deadline: tokio::time::Instant,
) -> bool {
    loop {
        let terminal = {
            let registry = active_turns.lock().await;
            match registry.get(peer_session) {
                None => true,
                Some(active) => matches!(*active.state.lock().await, TurnState::Terminal(_)),
            }
        };
        if terminal {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// #1842(a) — on peer close, ABORT the peer's IN-FLIGHT turn and AWAIT its
/// termination (bounded by `timeout`) BEFORE collecting and deleting `wt/`.
///
/// Cancelling the prompt a peer is parked on ([`cancel_peer_pending_on_close`])
/// releases that ONE oneshot but leaves the turn running, so a closed peer could
/// park AGAIN right after the sweep — or reopen under a fresh wire and park —
/// into a prompt `peer_list` hides (closed peers are filtered) and
/// `peer_respond` refuses (closed check). That park then survives until the
/// connection tears down.
///
/// The abort rides the `interrupt_tx` path (`Active` → `Interrupting` + a signal
/// on the per-turn channel) via the SAME [`capture_turn_interrupt`] routine
/// `turn/interrupt` uses. That is the only signal `run_standalone_turn` honors:
/// it breaks the progress loop and calls `agent_task.abort()` on the INNER agent
/// task, cancels the session's `spawn_only` background tasks, and drains the
/// turn's pending approvals before emitting exactly one terminal event. A prior
/// reverted attempt fired the registry's `abort: AbortHandle` instead — that
/// targets the OUTER turn wrapper's `JoinHandle`, which merely DETACHES the
/// inner agent task rather than aborting it, leaving the parked oneshot's waiter
/// alive.
///
/// Runs `on_signaled` right after capturing the interrupt (so any parked
/// approval/question oneshot is cancelled immediately) and before waiting on
/// the turn's terminal acknowledgement. Must run BEFORE wire eviction — that
/// removes the slug→session mapping this resolves through. Returns `true` when
/// no turn was running or the interrupted turn reached its terminal state within
/// `timeout`, and `false` if `timeout` elapsed while the turn was still running.
pub(super) async fn interrupt_closed_peer_turn(
    active_turns: &SharedActiveTurns,
    profile_id: &str,
    slug: &str,
    timeout: Duration,
    on_signaled: impl FnOnce(),
) -> bool {
    let Some(peer_session) = peer_trusted_session(profile_id, slug) else {
        on_signaled();
        return true;
    };
    let outcome =
        interrupt_active_turn_for_session(active_turns, &peer_session, InterruptOrigin::PeerClose)
            .await;
    // Cancel pending prompts immediately after signaling interrupt so a parked
    // peer unblocks before we wait for its terminal acknowledgement.
    on_signaled();

    let deadline = tokio::time::Instant::now() + timeout;
    let stopped = match outcome {
        InterruptOutcome::Unknown
        | InterruptOutcome::AlreadyTerminal(_)
        | InterruptOutcome::Mismatch
        | InterruptOutcome::NotOwner => true,
        InterruptOutcome::Captured { ack_rx } => {
            match tokio::time::timeout(timeout, ack_rx).await {
                Ok(Ok(())) => true,
                Ok(Err(_)) => {
                    await_peer_turn_terminal_until(active_turns, &peer_session, deadline).await
                }
                Err(_) => false,
            }
        }
        InterruptOutcome::AlreadyInterrupting => {
            await_peer_turn_terminal_until(active_turns, &peer_session, deadline).await
        }
    };
    tracing::debug!(
        slug = %slug,
        session = %peer_session,
        stopped,
        "peer_close awaited closed peer's in-flight turn abort"
    );
    stopped
}

/// #P1-2 — on peer close, CANCEL every pending approval/question the peer is
/// parked on, so a peer retired while `awaiting_input` does not wedge its
/// in-flight turn forever. It reads the AUTHORITATIVE store (not any filesystem
/// scan), so a missing/corrupt marker can never let a live entry escape
/// cancellation. Cancelling drops the store entry's oneshot sender, so the peer
/// requester's `await` errs → fail-closed (Deny / Cancelled). Uses the peer's
/// TRUSTED session key from the wire registry (#P1-1); when the peer is not open
/// (no wire) there is no live oneshot, so this is a no-op. Emits
/// the matching durable cancellation notification for each prompt. Best-effort.
///
/// This sweep is one of THREE layers that make a close final (#1842); on its own
/// it only covers the prompts visible at sweep time. The other two:
/// [`interrupt_closed_peer_turn`] stops the peer's in-flight turn so it cannot
/// reach another park point, and [`peer_session_is_closed`] refuses any park by a closed
/// `(profile, slug)` — including one that lands in the window between this sweep
/// and the wire eviction, or one from a peer reopened under a fresh wire.
pub(super) fn cancel_peer_pending_on_close(
    contracts: &UiProtocolContractStores,
    profile_id: &str,
    slug: &str,
    emit_cancelled: &dyn Fn(UiNotification),
) {
    let Some(session) = peer_trusted_session(profile_id, slug) else {
        return;
    };
    for event in contracts.approvals.pending_for_session(&session) {
        if let Some(cancelled) = contracts.approvals.cancel_pending_approval(
            &session,
            &event.approval_id,
            &event.turn_id,
            APPROVAL_CANCELLED_REASON_PEER_CLOSED,
        ) {
            emit_cancelled(UiNotification::ApprovalCancelled(ApprovalCancelledEvent {
                session_id: session.clone(),
                topic: session.topic().map(ToOwned::to_owned),
                approval_id: cancelled.approval_id,
                turn_id: cancelled.turn_id,
                reason: APPROVAL_CANCELLED_REASON_PEER_CLOSED.to_owned(),
            }));
        }
    }
    for event in contracts.user_questions.pending_for_session(&session) {
        if let Some(cancelled) = cancel_question_notification(
            &contracts.user_questions,
            &session,
            &event.question_id,
            user_question_cancelled_reasons::PEER_CLOSED,
        ) {
            emit_cancelled(cancelled);
        }
    }
}

/// Build the `peer_close` callback for ONE turn of the serve/WS path. Closing
/// RETIRES a peer the caller created: authorize (originator-only, the SAME
/// check `peer_send_input` uses), write the durable `closed` marker so
/// `peer_list` / `peer_gather` report it closed and `peer_send_input` refuses
/// it, ABORT its in-flight turn (#1842), cancel any pending approval/question it
/// is parked on (#P1-2), and evict the live wire if the peer is open. A close
/// STOPS the peer rather than letting its turn finish — a peer left running past
/// its close can park on a prompt `peer_list` hides and `peer_respond` refuses.
/// Result files stay readable.
#[allow(clippy::too_many_arguments)]
pub(super) fn build_peer_close_callback(
    server_runtime: Arc<ServerRuntime>,
    peers_root: PathBuf,
    origin_session: String,
    profile_id: String,
    contracts: Arc<UiProtocolContractStores>,
    emit_closed: Arc<dyn Fn(PeerClosedEvent) + Send + Sync>,
    emit_cancelled: Arc<dyn Fn(UiNotification) + Send + Sync>,
) -> octos_ext_peers::PeerCloseCallback {
    Arc::new(move |ident: String| {
        let server_runtime = server_runtime.clone();
        let peers_root = peers_root.clone();
        let origin_session = origin_session.clone();
        let profile_id = profile_id.clone();
        let contracts = contracts.clone();
        let emit_closed = emit_closed.clone();
        let emit_cancelled = emit_cancelled.clone();
        Box::pin(async move {
            // Resolve the identifier (peer NAME or slug) to the actual slug BEFORE
            // any auth / path / wire op — names are the primary address.
            let slug = resolve_peer_name_to_slug(&peers_root, &ident).ok_or_else(|| {
                format!("no peer named '{ident}' — check the name (or slug) with peer_list")
            })?;
            // The resolved slug is a real staged dir name; keep the guard as
            // defense-in-depth (an unsafe slug could escape peers/ or mis-key the
            // live wire, leaving it un-evicted).
            if !peer_slug_is_safe(&slug) {
                return Err(format!("invalid peer slug '{slug}'"));
            }
            // #436 P1 #6 — originator-only, fail-closed. Reuses the exact check
            // that gates `peer_send_input`, so only the session that staged the
            // peer may retire it.
            peer_send_input_authorized(&peers_root, &slug, &origin_session)?;
            // A host-owned app peer's lifetime belongs to its host app (ADR 0004,
            // UPCR-2026-034): the app resumes it by its binding, and a close is
            // permanent — the app could then neither resume it (`peer_closed`)
            // nor stage a replacement on the same folder
            // (`peer_binding_conflict`). The system agent is its recorded
            // originator, so the originator check above does not stop its model;
            // refuse here, before any marker, queue or wire change.
            if crate::peers::app_binding::peer_is_host_owned(&peers_root, &slug) {
                return Err(format!(
                    "peer '{slug}' belongs to its host app, which owns its lifetime; \
                     peer_close cannot close it (the app closes or purges it itself)"
                ));
            }
            // Resolve the REAL staged dir (safe slug, NOT a symlink, has brief.md)
            // and write ONLY under it — a deleted or symlinked peer cannot be
            // closed, so the marker can never land outside `peers/`.
            let Some(peer_dir) = staged_peer_dir(&peers_root, &slug) else {
                return Err(format!(
                    "peer '{slug}' no longer exists (its staged directory was removed)"
                ));
            };
            close_authorized_peer(
                &server_runtime,
                &peers_root,
                &peer_dir,
                &slug,
                &origin_session,
                &profile_id,
                &contracts,
                &|event| emit_closed(event),
                &|event| emit_cancelled(event),
            )
            .await?;
            Ok(format!(
                "peer '{slug}' closed — it will receive no further input"
            ))
        })
    })
}

/// Close peer `slug` for good, the caller already authorized as its
/// originator: the durable `closed` marker first, then the queue, the
/// in-flight turn (awaited with a bounded timeout before collecting/reclaiming
/// `wt/`), pending prompts, the escalation row, the fleet synthesis
/// marker, the wire and the build-cache slot, and finally `peer/closed`.
/// Shared by `peer_close` and `peer/purge` (#2604).
#[allow(clippy::too_many_arguments)]
pub(super) async fn close_authorized_peer(
    server_runtime: &ServerRuntime,
    peers_root: &Path,
    peer_dir: &Path,
    slug: &str,
    origin_session: &str,
    profile_id: &str,
    contracts: &UiProtocolContractStores,
    emit_closed: &(dyn Fn(PeerClosedEvent) + Sync),
    emit_cancelled: &(dyn Fn(UiNotification) + Sync),
) -> Result<(), String> {
    close_authorized_peer_with_abort_timeout(
        server_runtime,
        peers_root,
        peer_dir,
        slug,
        origin_session,
        profile_id,
        contracts,
        emit_closed,
        emit_cancelled,
        PEER_CLOSE_ABORT_TIMEOUT,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
/// Purge-mode close: writes the durable close marker, cancels queued
/// `peer_send_input` continuations, resolves open goal escalations, resets
/// fleet synthesis, evicts the live wire, releases the build-cache slot, and
/// emits `peer/closed` — while leaving host-call failure (`peer_purged`),
/// root-turn stop/wait (`interrupted`), and directory removal to `peer/purge`.
#[allow(clippy::too_many_arguments)]
pub(super) async fn close_authorized_peer_for_purge(
    server_runtime: &ServerRuntime,
    peers_root: &Path,
    peer_dir: &Path,
    slug: &str,
    origin_session: &str,
    profile_id: &str,
    contracts: &UiProtocolContractStores,
    emit_closed: &(dyn Fn(PeerClosedEvent) + Sync),
    emit_cancelled: &(dyn Fn(UiNotification) + Sync),
) -> Result<(), String> {
    close_authorized_peer_inner(
        server_runtime,
        peers_root,
        peer_dir,
        slug,
        origin_session,
        profile_id,
        contracts,
        emit_closed,
        emit_cancelled,
        PEER_CLOSE_ABORT_TIMEOUT,
        false,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn close_authorized_peer_with_abort_timeout(
    server_runtime: &ServerRuntime,
    peers_root: &Path,
    peer_dir: &Path,
    slug: &str,
    origin_session: &str,
    profile_id: &str,
    contracts: &UiProtocolContractStores,
    emit_closed: &(dyn Fn(PeerClosedEvent) + Sync),
    emit_cancelled: &(dyn Fn(UiNotification) + Sync),
    abort_timeout: Duration,
) -> Result<(), String> {
    close_authorized_peer_inner(
        server_runtime,
        peers_root,
        peer_dir,
        slug,
        origin_session,
        profile_id,
        contracts,
        emit_closed,
        emit_cancelled,
        abort_timeout,
        true,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn close_authorized_peer_inner(
    server_runtime: &ServerRuntime,
    peers_root: &Path,
    peer_dir: &Path,
    slug: &str,
    origin_session: &str,
    profile_id: &str,
    contracts: &UiProtocolContractStores,
    emit_closed: &(dyn Fn(PeerClosedEvent) + Sync),
    emit_cancelled: &(dyn Fn(UiNotification) + Sync),
    abort_timeout: Duration,
    stop_turn_and_reclaim: bool,
) -> Result<(), String> {
    // Durable close marker FIRST, written atomically (same helper as the
    // brief / originator / result files). The body records the closing
    // session id and a unix timestamp for post-mortems; its mere existence
    // is the signal that `read_peer_blackboard` reads back as `closed`.
    // Writing the marker before evicting the wire means a marker-write
    // failure leaves the peer fully OPEN — never partially closed (wire
    // gone but no marker, which would silently drop input).
    let now_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    let body = format!("{origin_session}\n{now_unix}\n");
    if let Err(err) = peer_io::write_peer_file_atomic(peer_dir, "closed", &body) {
        return Err(format!(
            "failed to write close marker for peer '{slug}': {err}"
        ));
    }
    // #436 leak fix — the marker now refuses NEW sends; actively CANCEL +
    // tombstone any injection queued for this peer BEFORE the close so
    // nothing stays stranded in the durable queue (the drain gates skip a
    // closed target without ever popping/capping/tombstoning it).
    let cancelled = default_agent_orchestrator()
        .cancel_peer_send_input_continuations_for_peer(profile_id, slug);
    if cancelled > 0 {
        tracing::debug!(
            slug = %slug,
            cancelled,
            "cancelled pending peer_send_input injections on peer close"
        );
    }
    // #1842(a) + #P1-2 — ABORT the peer's in-flight turn through the interrupt
    // path `run_standalone_turn` honors, cancel any pending approval/question
    // it is parked on (from the authoritative store) so a parked turn releases
    // immediately fail-closed, and AWAIT turn termination (bounded by
    // `abort_timeout`) BEFORE collecting and reclaiming `wt/` so a running turn
    // cannot race the fetch or mutate the checkout being removed. Ordered after
    // the durable marker (which already refuses any new park, #1842(b), and any
    // new autonomous kickoff admission) and before the wire eviction (which
    // removes the slug→session mapping both resolve through).
    if stop_turn_and_reclaim {
        let turn_stopped = interrupt_closed_peer_turn(
            &server_runtime.active_turns,
            profile_id,
            slug,
            abort_timeout,
            || {
                cancel_peer_pending_on_close(contracts, profile_id, slug, emit_cancelled);
            },
        )
        .await;
        // The fence branch lives in the peer's own clone, so pull it into the
        // workspace repo now that the peer is stopped — otherwise its work is
        // invisible from the workspace and looks like it never happened.
        // Reclaim the peer's standalone `wt/` clone ONLY when the peer turn has
        // stopped, collection succeeded, and the worktree is clean so uncommitted
        // or unfetched commits are never permanently destroyed and a wedged live
        // turn never loses its working directory out from under it.
        if turn_stopped {
            let peer_dir_for_reclaim = peer_dir.to_path_buf();
            let slug_for_reclaim = slug.to_owned();
            if let Err(err) = tokio::task::spawn_blocking(move || {
                if collect_peer_branch(&peer_dir_for_reclaim, &slug_for_reclaim) {
                    crate::peers::remove_peer_clone_checkout(&peer_dir_for_reclaim);
                }
            })
            .await
            {
                tracing::warn!(
                    slug = %slug,
                    error = %err,
                    "peer_close join error while collecting/reclaiming peer wt/ clone"
                );
            }
        } else {
            tracing::warn!(
                slug = %slug,
                timeout_ms = abort_timeout.as_millis() as u64,
                "peer_close timed out waiting for peer turn abort; retaining wt/ clone"
            );
        }
    }
    // #1967 — the cancel above released the live oneshot, but the
    // escalation row written at park time
    // (`model_goal_record_peer_escalation`) is DURABLE: with the peer now
    // closed, `peer_respond` refuses it, so nothing would ever flip the
    // row off `open` — a permanent phantom on the master's goal_get
    // escalation surface. Resolve it bulk-by-peer (the depth-1 peer has
    // at most one open escalation, and every open row of a closed peer is
    // by definition abandoned). Best-effort: a goal-less peer / missing
    // ledger is a benign Ok(0), and a ledger failure must never fail the
    // close (the marker is already durable). Offloaded via `spawn_blocking` so
    // SQLite `GoalLedger` I/O never blocks the async Tokio worker thread.
    let goal_id = peer_io::read_peer_file(peer_dir, "goal", peer_io::PEER_FILE_READ_CAP_SMALL)
        .and_then(|body| body.lines().next().map(|l| l.trim().to_owned()))
        .filter(|s| !s.is_empty());
    if let (Some(goal_id), Some(data_dir)) = (goal_id, peers_root.parent()) {
        let data_dir = data_dir.to_path_buf();
        let goal_id_for_blocking = goal_id.clone();
        let slug_for_blocking = slug.to_owned();
        let origin_for_blocking = origin_session.to_owned();
        match tokio::task::spawn_blocking(move || {
            default_agent_orchestrator().model_goal_resolve_peer_escalation(
                &data_dir,
                &goal_id_for_blocking,
                &slug_for_blocking,
                "[closed] peer closed before answering",
                &origin_for_blocking,
            )
        })
        .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(err)) => {
                tracing::warn!(
                    slug = %slug,
                    goal_id = %goal_id,
                    error = %err,
                    "peer-goal: failed to resolve open escalation on peer close (close proceeds)"
                );
            }
            Err(err) => {
                tracing::warn!(
                    slug = %slug,
                    goal_id = %goal_id,
                    error = %err,
                    "peer-goal: join error resolving open escalation on peer close (close proceeds)"
                );
            }
        }
    }
    // Peer-fleet auto-synthesis RESET — the close marker now excludes this
    // peer from the master's owned fleet. If it was the LAST owned peer, the
    // fleet is fully retired: drop the `.synthesized` marker so a genuinely
    // fresh fleet (spawned later under the same master) synthesizes once.
    // No-op while any owned peer remains. `origin_session` is the master
    // (the authorized originator).
    reset_peer_fleet_synthesis_if_cleared(server_runtime, peers_root, origin_session);
    // Marker durable + queue cleared; now evict the live wire if the peer
    // is open so a still-connected peer stops being an injection target
    // immediately (the marker already covers the offline / reconnect case).
    let key = peer_wire_key(profile_id, slug);
    if let Some(wire) = peer_wire_registry().resolve(&key) {
        evict_peer_wire_session(&wire);
        server_runtime.close_autonomous_peer_waker(&wire);
    }
    // Outer-loop #4 (§4.2): safety-net slot release (Retired). The
    // PRIMARY release is the per-turn terminal; a peer whose last turn
    // already finished finds nothing here (registry take → None), but a
    // peer closed WITH a turn in flight — or one staged and never booted —
    // would otherwise hold its flock until serve exit. Idempotent.
    release_staged_peer_build_cache_slot(peers_root, slug);
    // Close succeeded (marker durable, queue cleared, wire evicted). Emit
    // the durable `peer/closed` so the client tears down the peer pane it
    // opened. Mirrors the `peer/staged` emit — routing keys off the
    // ORIGINATING session; `topic` (`peer-<slug>`) is the closed peer's.
    emit_closed(PeerClosedEvent {
        session_id: SessionKey(origin_session.to_owned()),
        topic: format!("peer-{slug}"),
        slug: slug.to_owned(),
        profile_id: profile_id.to_owned(),
    });
    Ok(())
}

/// Mailbox nudge (#1801 v3 fan-in): slugs named in the ready-note before the
/// rest fold into "+N more".
pub(super) const PEER_RESULTS_NOTE_MAX_SLUGS: usize = 4;

/// Mailbox nudge (#1801 v3 fan-in): one compact turn-start line telling the
/// model that peers IT handed off have NEW results on the blackboard, so it
/// gathers without being asked. A peer is "ready" when its
/// `peers/<slug>/originator` matches this session AND `result.md`'s mtime is
/// newer than the `.notified` stamp (which stores the mtime the last note
/// covered) — so each result overwrite nudges at most once, and a result
/// that advances re-nudges. Stamps are written here, at injection time.
///
/// Cheap by construction — this runs every turn: `None` without any IO for
/// peer sessions and when the peers dir doesn't exist; otherwise one dir
/// listing + stats, with the tiny `originator`/`.notified` reads only for
/// dirs that have a result file at all. Never reads briefs or results.
///
/// Peer sessions are the WORKERS: they can gather on demand (the tool IS
/// registered there) but are never nudged — the note belongs to the
/// originating conversation that will synthesize.
/// The peer notes a turn of `session_id` starts with: finished peer results
/// and refusals of its `peer_send_input` that arrived after the call had
/// returned (#2618). Reading them advances their "already told" cursors, so
/// an EXTERNAL client's turn (UPCR-2026-036, which cannot act on peers and
/// has no peer tools) neither gets them nor consumes them: the system
/// agent's own next turn still does.
pub(super) fn peer_turn_start_notes(
    peers_root: &Path,
    session_id: &SessionKey,
    external: bool,
) -> Vec<(ContextEventKind, &'static str, String)> {
    let mut notes = Vec::new();
    if external {
        return notes;
    }
    if let Some(note) = peer_results_ready_note(peers_root, session_id) {
        notes.push((
            ContextEventKind::PeerResultsReady,
            "peer-results-ready",
            note,
        ));
    }
    if let Some(note) = crate::peers::host_tools::peer_input_rejections_note(peers_root, session_id)
    {
        notes.push((
            ContextEventKind::PeerResultsReady,
            "peer-input-rejected",
            note,
        ));
    }
    notes
}

pub(super) fn peer_results_ready_note(
    peers_root: &Path,
    session_id: &SessionKey,
) -> Option<String> {
    if session_id
        .topic()
        .is_some_and(|topic| topic.starts_with("peer-"))
    {
        return None;
    }
    let read_dir = std::fs::read_dir(peers_root).ok()?;
    // No `is_dir()` pre-filter — it follows symlinks. `staged_peer_dir` gates
    // each entry so a symlinked peer can't redirect the `.notified` write or
    // the result/originator reads outside `peers/`.
    let mut dirs: Vec<_> = read_dir.flatten().collect();
    dirs.sort_by_key(|entry| entry.file_name());
    let session = session_id.to_string();
    // (slug, peer dir, result mtime) per ready peer. The peer dir is carried so
    // the `.notified` stamp write below anchors on it (never a bare path).
    let mut ready: Vec<(String, PathBuf, u64)> = Vec::new();
    for entry in dirs {
        let slug = entry.file_name().to_string_lossy().into_owned();
        let Some(dir) = staged_peer_dir(peers_root, &slug) else {
            continue;
        };
        if peer_io::peer_regular_file_exists(&dir, "workflow-run") {
            continue;
        }
        // Stat-first (anchored mtime): no result file means nothing to
        // announce, skip before touching any other file.
        let Some(result_mtime) = peer_io::peer_file_mtime(&dir, "result.md")
            .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|elapsed| elapsed.as_secs())
        else {
            continue;
        };
        // The `.notified` freshness stamp is per-slug — a FIFO here would park
        // this ready-note path, and a leaf swap could feed a bogus cursor; read
        // it through the anchored no-follow/regular-file helper (#1824).
        let covered = peer_io::read_peer_file(&dir, ".notified", peer_io::PEER_FILE_READ_CAP_SMALL)
            .and_then(|stamp| stamp.trim().parse::<u64>().ok());
        if covered.is_some_and(|covered| covered >= result_mtime) {
            continue;
        }
        let Some(originator) =
            peer_io::read_peer_file(&dir, "originator", peer_io::PEER_FILE_READ_CAP_SMALL)
        else {
            continue;
        };
        if originator.trim() != session {
            continue;
        }
        ready.push((slug, dir, result_mtime));
    }
    if ready.is_empty() {
        return None;
    }
    // Stamp EVERY peer the note covers — the "+N more" ones included: the
    // note tells the model results are ready and `peer_gather` reads them
    // all. Best-effort; a failed stamp only risks one repeat nudge.
    for (_, dir, result_mtime) in &ready {
        if let Err(err) =
            peer_io::write_peer_file_atomic(dir, ".notified", &result_mtime.to_string())
        {
            tracing::warn!(?err, "failed to write peer .notified stamp");
        }
    }
    let mut list = ready
        .iter()
        .take(PEER_RESULTS_NOTE_MAX_SLUGS)
        .map(|(slug, _, _)| slug.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let more = ready.len().saturating_sub(PEER_RESULTS_NOTE_MAX_SLUGS);
    if more > 0 {
        list.push_str(&format!(" +{more} more"));
    }
    Some(format!(
        "[peer results ready: {list} — use peer_gather to read them when relevant]"
    ))
}

/// One peer of a master's fleet, as read off the blackboard by
/// [`collect_owned_peer_results`]. A named struct rather than a tuple so the
/// compiler enumerates every call site when a field is added.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct OwnedPeer {
    pub(super) slug: String,
    /// True when this peer has a `result.md` on the blackboard.
    pub(super) has_result: bool,
    /// Which round of work this peer has DELIVERED: its count of versioned
    /// `result-<n>.md` files, floored at 1 whenever a bare `result.md` exists
    /// (pre-#435 peers wrote no versioned file and would otherwise read as
    /// round 0 forever, and so never synthesize). `0` means no result yet.
    pub(super) round: u32,
}

/// Peer-fleet auto-synthesis — one owned peer's readiness inputs for the
/// [`evaluate_peer_fleet_synthesis`] decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct OwnedPeerState {
    /// True when this peer has a `result.md` on the blackboard. A peer with no
    /// result yet is NOT done, so it BLOCKS synthesis (the fleet isn't complete).
    pub(super) has_result: bool,
    /// True when this peer is NOT settled: it has a live (non-terminal) turn in
    /// flight OR a queued/just-claimed `peer_send_input` follow-up that has not
    /// run yet. Either BLOCKS synthesis so a stale result isn't synthesized
    /// while a fresher one is (about to be) produced.
    pub(super) mid_turn: bool,
    /// Which round of work this peer has DELIVERED — see [`OwnedPeer::round`].
    pub(super) round: u32,
    /// The highest round of this peer the master has ALREADY summarized, read
    /// from the per-master stamp (#2024). `0` when this peer has never been
    /// summarized. A peer whose `round` exceeds this has fresh work.
    pub(super) synthesized_round: u32,
}

/// Peer-fleet auto-synthesis — the decision for one evaluation of a master's
/// fleet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FleetSynthesisDecision {
    /// Fire ONE synthesis turn and CREATE the per-master `.synthesized`
    /// existence marker so the fleet never synthesizes again while it lives.
    Fire,
    /// Do nothing.
    Hold,
    /// The master's owned fleet is fully CLEARED (zero owned peers): remove the
    /// `.synthesized` marker (if present) so a later, freshly-spawned fleet can
    /// fire once. Never a synthesis.
    ClearStamp,
}

/// Peer-fleet auto-synthesis — decide whether a master's peer fleet warrants an
/// AUTONOMOUS synthesis turn.
///
/// #2024: the stamp used to be a bare EXISTENCE marker, so once a fleet had
/// been summarized it could never synthesize again while any owned peer lived —
/// a master that put its fleet through a second round of work got no second
/// write-up unless every peer was closed first. The stamp now records WHICH
/// round of each peer was summarized, so "exactly once" is per ROUND rather
/// than per fleet: a peer that delivers work past its recorded mark re-arms the
/// gate, and a fleet with nothing new still holds.
///
/// Decision:
/// - zero owned peers → [`ClearStamp`](FleetSynthesisDecision::ClearStamp) when
///   a stamp exists (tidy-up for a future fresh fleet), else `Hold`.
/// - master busy, or any owned peer not settled / not done → `Hold`.
/// - no owned peer has a round past its recorded mark → `Hold` (nothing new to
///   write up).
/// - otherwise (≥1 owned peer, idle, all settled + done, ≥1 fresh round)
///   → `Fire`.
///
/// Note the ordering: the settled/done preconditions are checked BEFORE the
/// freshness test, so one peer's fresh round never fires a synthesis while a
/// sibling is still mid-turn.
///
/// Pure + input-driven so the whole fire/reset/idle/settled matrix is
/// unit-testable without the filesystem, the wire registry, or a live turn.
pub(super) fn evaluate_peer_fleet_synthesis(
    peers: &[OwnedPeerState],
    stamp_exists: bool,
    master_idle: bool,
) -> FleetSynthesisDecision {
    // Fleet fully cleared → drop the marker so a fresh fleet starts clean.
    // Checked FIRST and independent of idle: a retired fleet resets regardless.
    if peers.is_empty() {
        return if stamp_exists {
            FleetSynthesisDecision::ClearStamp
        } else {
            FleetSynthesisDecision::Hold
        };
    }
    // Never fire onto a busy master. The continuation drain re-checks
    // idle-eligibility before firing; gating here keeps the decision
    // self-contained and avoids advancing the marks for an unfired wave.
    if !master_idle {
        return FleetSynthesisDecision::Hold;
    }
    // Every owned peer must be DONE (has a result) and SETTLED (not mid-turn).
    for peer in peers {
        if peer.mid_turn || !peer.has_result {
            return FleetSynthesisDecision::Hold;
        }
    }
    // #2024: fire only when there is something NEW to write up. A peer with no
    // recorded mark reads as `synthesized_round == 0`, so a fresh fleet's first
    // completed round fires exactly as before.
    if peers.iter().any(|peer| peer.round > peer.synthesized_round) {
        FleetSynthesisDecision::Fire
    } else {
        FleetSynthesisDecision::Hold
    }
}

/// Per-master `.synthesized` stamp path under `peers/`. Keyed by a
/// `safe_filename` of the master's originator session string (which may carry
/// `:`/`#`/path chars) so it is one safe, injective filename. Colocated with
/// the per-slug peer dirs but never mistaken for one: it is a hidden FILE, and
/// the fleet scan only accepts real dirs carrying `brief.md` (via
/// [`staged_peer_dir`]), so it is skipped.
pub(super) fn peer_fleet_synthesized_stamp_path(peers_root: &Path, master: &str) -> PathBuf {
    peers_root.join(format!(
        ".synthesized-{}",
        octos_core::safe_filename(master)
    ))
}

/// True when the per-master `.synthesized` stamp file is present, in EITHER
/// format. Only used for the `ClearStamp` tidy-up decision; the fire decision
/// reads the marks (see [`read_peer_fleet_synthesis_marks`]).
pub(super) fn peer_fleet_synthesized_stamp_exists(peers_root: &Path, master: &str) -> bool {
    peer_fleet_synthesized_stamp_path(peers_root, master).exists()
}

/// First line of a #2024-format stamp. Its presence is what distinguishes the
/// new per-round record from the pre-#2024 bare-timestamp existence marker, so
/// it must never change without a version bump.
pub(super) const PEER_FLEET_MARKS_HEADER: &str = "octos-peer-fleet-marks v1";

/// Refuse to parse an implausibly large stamp rather than read it into memory.
/// A stamp holds one short line per owned peer, and the fleet scan itself is
/// capped, so anything past this is corruption or a hostile write.
pub(super) const PEER_FLEET_MARKS_READ_CAP: u64 = 256 * 1024;

/// What the per-master `.synthesized` stamp says about work already written up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum FleetSynthesisMarks {
    /// No stamp on disk — nothing has been summarized.
    None,
    /// A pre-#2024 stamp: a bare unix timestamp with no per-peer rounds. It
    /// proves the fleet WAS summarized but not at which rounds, so every
    /// currently-owned peer is read as already covered AT ITS CURRENT ROUND.
    /// That makes the upgrade silent — an already-summarized fleet does not
    /// re-fire — while a genuinely new round still re-arms the gate.
    Legacy,
    /// Per-slug highest round already summarized.
    Rounds(HashMap<String, u32>),
}

/// The highest round of `slug` already summarized, given `marks`.
///
/// `current_round` is only consulted for [`FleetSynthesisMarks::Legacy`], where
/// it IS the answer (see the variant's docs). For `Rounds`, a slug absent from
/// the record reads as `0` — an unrecorded peer is unsummarized, NOT
/// covered-at-current — so a peer added after the last synthesis fires.
pub(super) fn synthesized_round_for(
    marks: &FleetSynthesisMarks,
    slug: &str,
    current_round: u32,
) -> u32 {
    match marks {
        FleetSynthesisMarks::None => 0,
        FleetSynthesisMarks::Legacy => current_round,
        FleetSynthesisMarks::Rounds(rounds) => rounds.get(slug).copied().unwrap_or(0),
    }
}

/// Read the per-master stamp. Any unreadable / oversized / header-less file is
/// treated as [`Legacy`](FleetSynthesisMarks::Legacy) rather than `None`:
/// fail-closed, because mistaking a real stamp for "nothing summarized" would
/// re-synthesize a fleet that was already written up.
pub(super) fn read_peer_fleet_synthesis_marks(
    peers_root: &Path,
    master: &str,
) -> FleetSynthesisMarks {
    let path = peer_fleet_synthesized_stamp_path(peers_root, master);
    let Ok(meta) = std::fs::metadata(&path) else {
        return FleetSynthesisMarks::None;
    };
    if !meta.is_file() || meta.len() > PEER_FLEET_MARKS_READ_CAP {
        return FleetSynthesisMarks::Legacy;
    }
    let Ok(body) = std::fs::read_to_string(&path) else {
        return FleetSynthesisMarks::Legacy;
    };
    let mut lines = body.lines();
    if lines.next().map(str::trim) != Some(PEER_FLEET_MARKS_HEADER) {
        return FleetSynthesisMarks::Legacy;
    }
    let mut rounds = HashMap::new();
    for line in lines {
        // `<round> <slug>` — round FIRST so a slug containing spaces (peer dir
        // names are not guaranteed space-free) survives the split intact.
        let Some((round, slug)) = line.trim_end_matches(['\r', '\n']).split_once(' ') else {
            continue;
        };
        let (Ok(round), false) = (round.parse::<u32>(), slug.is_empty()) else {
            continue;
        };
        // Keep the HIGHEST on a duplicated slug: a lower mark would re-fire
        // work that was already summarized.
        rounds
            .entry(slug.to_owned())
            .and_modify(|existing: &mut u32| *existing = (*existing).max(round))
            .or_insert(round);
    }
    FleetSynthesisMarks::Rounds(rounds)
}

/// Write the per-master stamp, replacing any previous record wholesale so a
/// peer dropped from the fleet does not linger. Atomic — a torn stamp would
/// read as `Legacy` and silently freeze the gate.
pub(super) fn write_peer_fleet_synthesis_marks(
    peers_root: &Path,
    master: &str,
    marks: &[(String, u32)],
) -> std::io::Result<()> {
    let mut body = String::with_capacity(PEER_FLEET_MARKS_HEADER.len() + 1 + marks.len() * 24);
    body.push_str(PEER_FLEET_MARKS_HEADER);
    body.push('\n');
    for (slug, round) in marks {
        // A newline in a slug would forge extra records. Peer slugs come from
        // directory names via `staged_peer_dir`, so this is belt-and-braces.
        if slug.is_empty() || slug.contains(['\n', '\r']) {
            continue;
        }
        body.push_str(&format!("{round} {slug}\n"));
    }
    crate::memory_consolidate::apply::atomic_write(
        &peer_fleet_synthesized_stamp_path(peers_root, master),
        &body,
    )
    .map_err(|err| std::io::Error::other(err.to_string()))
}

/// octos#2026 review (BH3GEI) — when a peer is REOPENED, record its current
/// round as already-synthesized for its master, so the fleet gate does NOT
/// fire a fresh autonomous synthesis over results that were committed BEFORE
/// the close (closing the last peer resets the stamp). Existing records are
/// kept and never downgraded; a `Legacy` stamp already covers every peer at
/// its current round, so it is left alone. Called BEFORE the close marker is
/// cleared: a failed stamp write fails the reopen fail-closed rather than
/// letting the old results re-fire.
pub(crate) fn mark_reopened_peer_synthesized_through(
    peers_root: &Path,
    master: &str,
    slug: &str,
    peer_dir: &Path,
) -> Result<(), String> {
    // alan0x review: use the FLEET READER's delivered-round calculation, not
    // just the numbered-version count — a legacy peer with only the bare
    // `result.md` delivers round 1 even though it has no `result-<n>.md`.
    let has_result = peer_io::peer_regular_file_exists(peer_dir, "result.md");
    let round = if has_result {
        current_peer_result(peers_root, slug)
            .map(|result| result.round)
            .unwrap_or_else(|| crate::peers::count_peer_result_versions(peer_dir).max(1))
    } else {
        0
    };
    if round == 0 {
        return Ok(());
    }
    match read_peer_fleet_synthesis_marks(peers_root, master) {
        FleetSynthesisMarks::Legacy => Ok(()),
        FleetSynthesisMarks::None | FleetSynthesisMarks::Rounds(_) => {
            let mut marks = match read_peer_fleet_synthesis_marks(peers_root, master) {
                FleetSynthesisMarks::Rounds(rounds) => rounds,
                _ => HashMap::new(),
            };
            let entry = marks.entry(slug.to_owned()).or_insert(0);
            *entry = (*entry).max(round);
            let ordered: Vec<(String, u32)> = marks.into_iter().collect();
            write_peer_fleet_synthesis_marks(peers_root, master, &ordered)
                .map_err(|err| format!("failed to preserve synthesis marks on reopen: {err}"))
        }
    }
}

/// Remove the per-master `.synthesized` marker (best-effort). Absent is not an
/// error. Used to RESET a fully-cleared fleet so a fresh one can fire once.
pub(super) fn remove_peer_fleet_synthesized_stamp(peers_root: &Path, master: &str) {
    match std::fs::remove_file(peer_fleet_synthesized_stamp_path(peers_root, master)) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            tracing::warn!(?err, "failed to remove peer fleet .synthesized stamp");
        }
    }
}

/// Peer-fleet auto-synthesis RESET — remove the per-master `.synthesized` marker
/// when the master's owned fleet has been fully CLEARED (every peer closed /
/// removed), so a genuinely fresh fleet fires once later. Called from
/// `peer_close` after the close marker lands (the just-closed peer is now
/// excluded from the owned scan). No-op while any owned peer remains — the
/// marker persists for the life of the fleet.
///
/// FAIL-CLOSED: a `peers/` scan failure (`None`) can't prove the fleet is empty,
/// so it does NOT reset — a spurious reset would let an already-synthesized
/// fleet re-fire. A failed marker REMOVAL is only logged: a stale marker lingers
/// until the NEXT successful reset (not permanently).
pub(super) fn reset_peer_fleet_synthesis_if_cleared(
    runtime: &ServerRuntime,
    peers_root: &Path,
    master: &str,
) {
    if master.is_empty() {
        return;
    }
    // Only a genuinely-read EMPTY owned set resets. `None` (scan error) or any
    // remaining owned peer leaves the marker in place.
    if collect_owned_peer_results(peers_root, master).is_none_or(|owned| !owned.is_empty()) {
        return;
    }
    remove_peer_fleet_synthesized_stamp(peers_root, master);
    let _guard = runtime
        .peer_consumption_write_lock
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let consumed_path = peers_root.join(peer_consumption_leaf(&SessionKey(master.to_owned())));
    if let Err(error) = std::fs::remove_file(consumed_path)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(?error, "failed to clear retired peer consumption receipts");
    }
    // Bug 1 — also drop the scheduler's recent-claim guard entry for this
    // master's STABLE per-master synthesis key. Without this, a fresh fleet
    // completing within `RECENT_CLAIM_GUARD_WINDOW` would have its Fire enqueue
    // rejected as a duplicate of the just-claimed prior synthesis, leaving the
    // fresh fleet marked-but-unsynthesized. The disk marker and the in-memory
    // guard are cleared together so the next legitimate fire is not suppressed.
    default_agent_orchestrator().clear_peer_fleet_synthesis_claim(&SessionKey(master.to_owned()));
}

/// UPCR-2026-034, the parallel person context with shared history: a turn
/// of a context opened with `share_history` publishes a round on the owning
/// peer's blackboard (`result-<n>.md`, `result.md`, `turns.txt`), with
/// `origin:` (person unless the host said app) and `context: <id>` in its
/// frontmatter, so the system agent sees the person's conversation through
/// `peer_gather`. Numbered under the peer's publish lock (the peer's own
/// session publishes concurrently). A person's round alone never fires a
/// fleet synthesis. No-op for any other session.
pub(super) fn write_sharing_context_round(
    peers_root: &Path,
    session_id: &SessionKey,
    turn_id: &TurnId,
    outcome: TurnTerminalOutcome,
    content: &str,
) {
    use octos_ui_protocol::ui_protocol::TurnOriginKind;
    let Some((slug, context_id)) = session_id
        .topic()
        .and_then(crate::peers::app_binding::parse_context_topic)
    else {
        return;
    };
    let sharing = crate::peers::app_binding::read_context_binding(peers_root, slug, context_id)
        .is_some_and(|binding| binding.share_history.is_some());
    if !sharing || !crate::peers::app_binding::peer_is_host_owned(peers_root, slug) {
        return;
    }
    let Some(peer_dir) = staged_peer_dir(peers_root, slug) else {
        return;
    };
    const PEER_RESULT_MAX_BYTES: usize = 256 * 1024;
    let (body, truncated) = crate::peers::capped_utf8(content.to_owned(), PEER_RESULT_MAX_BYTES);
    let truncated = if truncated { "\n\n[truncated]" } else { "" };
    let updated_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    let outcome_str = match outcome {
        TurnTerminalOutcome::Completed => "completed",
        TurnTerminalOutcome::Errored => "errored",
        TurnTerminalOutcome::Interrupted => "interrupted",
        TurnTerminalOutcome::RateLimited => "rate_limited",
    };
    let origin = crate::peers::turn_origin::turn_origin(session_id, turn_id)
        .map(|origin| origin.kind)
        .unwrap_or(TurnOriginKind::Person);
    {
        let publish_lock = crate::peers::peer_round_publish_lock(&peer_dir);
        let _publish = publish_lock.lock().unwrap_or_else(|p| p.into_inner());
        let round = count_peer_result_versions(&peer_dir) + 1;
        let text = format!(
            "---\nslug: {slug}\noutcome: {outcome_str}\nupdated_unix: {updated_unix}\nturn: {round}\nturn_id: {}\norigin: {}\ncontext: {context_id}\n---\n\n{body}{truncated}\n",
            turn_id.0,
            origin.as_str(),
        );
        if let Err(err) =
            peer_io::write_peer_file_atomic(&peer_dir, &format!("result-{round}.md"), &text)
        {
            tracing::warn!(
                ?err,
                slug,
                round,
                "failed to write a person context's round"
            );
            return;
        }
        // The peer's own hand-written final word keeps the latest pointer
        // (#27f); the versioned copy above still records this round.
        let peer_owns_result = peer_io::read_peer_file(
            &peer_dir,
            ".result-owner",
            peer_io::PEER_FILE_READ_CAP_SMALL,
        )
        .map(|owner| octos_agent::result_md_owner_content_is_peer(&owner))
        .unwrap_or(false);
        if !peer_owns_result
            && let Err(err) = peer_io::write_peer_file_atomic(&peer_dir, "result.md", &text)
        {
            tracing::warn!(
                ?err,
                slug,
                round,
                "failed to write a person context's result"
            );
        }
        if let Err(err) = peer_io::append_peer_line(
            &peer_dir,
            "turns.txt",
            &format!("{round} {outcome_str} {updated_unix}\n"),
        ) {
            tracing::warn!(?err, slug, round, "failed to append to turns.txt");
        }
    }
    if origin == TurnOriginKind::Person {
        absorb_person_round_into_fleet_marks(peers_root, &peer_dir, slug);
    }
}

/// The shared peer conversation: a PERSON's turn on a host-owned app peer
/// delivers a round (`result-<n>.md`) like any peer-session turn, and the
/// system agent sees it through `peer_gather` (labelled `origin: person`).
/// It is not work the system agent handed off, so on its own it must not
/// fire a fleet synthesis (an autonomous system-agent turn after every chat
/// message). When the peer had nothing unsummarized before this round, the
/// round is recorded as already covered; when a system-agent or app round is
/// still owed, the marks are left alone and the owed synthesis (which then
/// also covers this round) fires as before. Best-effort, like the marks.
pub(super) fn absorb_person_round_into_fleet_marks(peers_root: &Path, peer_dir: &Path, slug: &str) {
    let Some(master) =
        peer_io::read_peer_file(peer_dir, "originator", peer_io::PEER_FILE_READ_CAP_SMALL)
    else {
        return;
    };
    let master = master.trim();
    if master.is_empty() {
        return;
    }
    let Some((_, peer)) = read_owned_peer_entry(peers_root, slug.to_owned()) else {
        return;
    };
    let mut rounds = match read_peer_fleet_synthesis_marks(peers_root, master) {
        // A legacy stamp already reads every current round as covered.
        FleetSynthesisMarks::Legacy => return,
        FleetSynthesisMarks::None => HashMap::new(),
        FleetSynthesisMarks::Rounds(rounds) => rounds,
    };
    let covered = rounds.get(slug).copied().unwrap_or(0);
    if peer.round == 0 || covered >= peer.round || covered + 1 < peer.round {
        return;
    }
    rounds.insert(slug.to_owned(), peer.round);
    let mut marks: Vec<(String, u32)> = rounds.into_iter().collect();
    marks.sort();
    if let Err(error) = write_peer_fleet_synthesis_marks(peers_root, master, &marks) {
        tracing::warn!(%error, slug, "failed to record a person's round as covered");
    }
}

/// Enumerate every peer OWNED by `master` under `peers_root`, each paired with
/// whether it has a `result.md`. "Owned" = a REAL staged peer (non-symlink dir
/// carrying `brief.md`, via [`staged_peer_dir`]) whose `originator` file equals
/// `master`. CLOSED peers (retired via `peer_close`) are EXCLUDED — a retired
/// peer neither blocks nor keeps the fleet alive. Symlink-safe throughout;
/// filesystem-only + wire-registry-free, so it is unit-testable with a tempdir.
///
/// Returns `None` when the `peers/` directory cannot be READ (missing /
/// permission) — distinct from `Some(vec![])` for a genuinely-empty directory.
/// The caller MUST treat `None` as "can't determine this pass" and fail closed
/// (never reset the marker, never fire), so a transient scan error is never
/// mistaken for a cleared fleet.
pub(super) fn collect_owned_peer_results(
    peers_root: &Path,
    master: &str,
) -> Option<Vec<OwnedPeer>> {
    let read_dir = std::fs::read_dir(peers_root).ok()?;
    let mut owned = Vec::new();
    for entry in read_dir.flatten() {
        let slug = entry.file_name().to_string_lossy().into_owned();
        let Some((originator, peer)) = read_owned_peer_entry(peers_root, slug) else {
            continue;
        };
        // Originator gate — only peers THIS master staged.
        if originator != master {
            continue;
        }
        owned.push(peer);
    }
    Some(owned)
}

/// Read ONE `peers/<slug>` entry as `(originating master, fleet inputs)`, or
/// `None` when it is not a live owned peer.
///
/// Single definition of "owned", shared by the per-master scan
/// ([`collect_owned_peer_results`]) and the boot-time all-fleets scan
/// ([`collect_peer_fleets_by_master`]) so the two can never disagree about
/// which peers a fleet has — a divergence would let the boot sweep judge a
/// fleet against a different membership than the turn-terminal edges do.
pub(super) fn read_owned_peer_entry(
    peers_root: &Path,
    slug: String,
) -> Option<(String, OwnedPeer)> {
    // Route through `staged_peer_dir`: a symlinked / unsafe slug is never
    // followed, and the `.synthesized-*` stamp files (not dirs) are skipped.
    let dir = staged_peer_dir(peers_root, &slug)?;
    // Retired peer: neither blocks nor keeps the fleet alive. A workflow-owned
    // peer delivers to its workflow, not to conversational master synthesis.
    if peer_io::peer_regular_file_exists(&dir, "closed")
        || peer_io::peer_regular_file_exists(&dir, "workflow-run")
    {
        return None;
    }
    // After the atomic owner-before-brief write in `stage_peer`, a visible
    // (brief.md) member always has a readable originator, so a member of a
    // master's fleet is never silently dropped from the ownership scan.
    let originator =
        peer_io::read_peer_file(&dir, "originator", peer_io::PEER_FILE_READ_CAP_SMALL)?;
    let has_result = peer_io::peer_regular_file_exists(&dir, "result.md");
    // #2024: how many rounds this peer has DELIVERED. Versioned results
    // (`result-<n>.md`) have existed since #435, but a peer whose result
    // predates them has only the bare `result.md` — floor it at 1 so it
    // can still exceed a mark of 0 and synthesize at all.
    let round = if has_result {
        current_peer_result(peers_root, &slug)
            .map(|result| result.round)
            .unwrap_or_else(|| crate::peers::count_peer_result_versions(&dir).max(1))
    } else {
        0
    };
    Some((
        originator.trim().to_owned(),
        OwnedPeer {
            slug,
            has_result,
            round,
        },
    ))
}

/// Every live peer under `peers_root`, grouped by the master that staged it.
///
/// The inverse of [`collect_owned_peer_results`], which needs the master up
/// front. The boot sweep (#2033) has no master to start from — nothing is
/// terminating, there is no session in hand — so it discovers the fleets from
/// the directory itself, in ONE scan rather than one scan per candidate master.
///
/// Same fail-closed contract: `None` when `peers/` cannot be READ, so a
/// transient scan error is never mistaken for "no fleets".
pub(super) fn collect_peer_fleets_by_master(
    peers_root: &Path,
) -> Option<HashMap<String, Vec<OwnedPeer>>> {
    let read_dir = std::fs::read_dir(peers_root).ok()?;
    let mut fleets: HashMap<String, Vec<OwnedPeer>> = HashMap::new();
    for entry in read_dir.flatten() {
        let slug = entry.file_name().to_string_lossy().into_owned();
        let Some((originator, peer)) = read_owned_peer_entry(peers_root, slug) else {
            continue;
        };
        // An empty originator names no master; it can never be evaluated.
        if originator.is_empty() {
            continue;
        }
        fleets.entry(originator).or_default().push(peer);
    }
    Some(fleets)
}

/// Peer-fleet auto-synthesis hook. Called at a PEER session's turn terminal
/// (right after its `result.md` is written): resolve the owning master from
/// this peer's `originator`, and — when the master's WHOLE fleet is complete,
/// settled, the master is idle, and the fleet has not already been synthesized
/// — enqueue ONE autonomous synthesis continuation on the master session. The
/// continuation drain (per-connection tick + connection-independent global
/// drain) turns it into a fired master turn; `due_loop_targets`'
/// pending-continuation sweep surfaces the master even without an active
/// goal/loop.
///
/// EXACTLY ONCE PER ROUND (#2024): the per-master `.synthesized` stamp records
/// the highest round of each peer already summarized. On fire the marks are
/// ADVANCED FIRST (atomically); the continuation is enqueued ONLY if that write
/// succeeds, so no synthesis fires without a durable record. A peer that
/// delivers a round past its mark — or a peer with no mark at all — re-arms the
/// gate; a fleet with nothing new holds. The stamp is dropped when the fleet is
/// fully retired (see [`reset_peer_fleet_synthesis_if_cleared`], called from
/// `peer_close`), so a later fresh fleet starts from a clean record.
///
/// Before #2024 the stamp was a bare existence marker, which made the unit
/// "once per FLEET": a master that put its peers through a second round got no
/// second write-up unless every peer was closed first.
///
/// LOOP SAFETY: this fires ONLY on a `peer-<slug>` session's terminal. The
/// synthesis turn runs on the MASTER session (not a peer), and `peer_gather`
/// only READS `result.md` files — it never writes one — so the synthesis turn
/// cannot produce a peer terminal and cannot re-trigger itself.
///
/// No-op for a non-peer session, an unstaged peer, a peer with no recorded
/// originator, a busy master, an already-synthesized fleet, or an incomplete
/// fleet.
pub(super) async fn maybe_enqueue_peer_fleet_synthesis(
    state: &Arc<AppState>,
    peer_session: &SessionKey,
) {
    let Some((profile_id, finished_slug)) = peer_slug_and_profile(peer_session) else {
        return;
    };
    let Some(runtime) = resolve_session_profile_runtime(state, Some(profile_id)) else {
        return;
    };
    let peers_root = runtime.data_dir.join("peers");
    // Resolve the owning master from THIS peer's originator (symlink-safe).
    let Some(finished_dir) = staged_peer_dir(&peers_root, finished_slug) else {
        return;
    };
    let Some(master) = peer_io::read_peer_file(
        &finished_dir,
        "originator",
        peer_io::PEER_FILE_READ_CAP_SMALL,
    ) else {
        return;
    };
    let master = master.trim().to_owned();
    if master.is_empty() {
        return;
    }
    evaluate_and_enqueue_fleet_synthesis(
        state.server_runtime(),
        profile_id,
        &peers_root,
        &master,
        peer_session,
    )
    .await;
}

/// #2003 — the MASTER-idle edge.
///
/// The fleet gate used to be evaluated ONLY when a peer's turn terminated, and
/// a `Hold` was discarded with nothing rescheduled. So a fleet whose LAST peer
/// landed while the master happened to be busy (live turn or pending approval)
/// was never synthesized: every peer was terminal, so no further peer event
/// could ever fire, and no other trigger recomputed the decision. That is the
/// "master just stopped" report — five peers all wrote `result.md` and the
/// master sat idle forever.
///
/// Clearing a wedged in-flight marker (#2004/#2014) does NOT fix it, because
/// clearing the wedge does not re-run the gate. The lost `Fire` has to be
/// recomputed, and the master finishing a turn is exactly the edge on which the
/// input that forced `Hold` (`master_idle == false`) becomes true.
///
/// Safe to call on every turn terminal: the decision is pure over
/// `(peers, stamp_exists, master_idle)` and exactly-once via the
/// `.synthesized-<master>` stamp, so a redundant evaluation is a no-op.
pub(super) async fn maybe_enqueue_peer_fleet_synthesis_for_master(
    state: &Arc<AppState>,
    master_session: &SessionKey,
    runtime_profile_id: &str,
) {
    // Peer terminals are already handled by the peer-terminal path above;
    // this hook is only for a session acting as a MASTER.
    if peer_slug_and_profile(master_session).is_some() {
        return;
    }
    // The turn's resolved runtime is authoritative. TUI session keys may be
    // bare: deriving the profile only from the key stranded unread peer work
    // whenever the last peer landed while that master was busy.
    let profile_id = runtime_profile_id;
    let Some(runtime) = resolve_session_profile_runtime(state, Some(profile_id)) else {
        return;
    };
    let peers_root = runtime.data_dir.join("peers");
    // Cheap early-out so an ordinary session with no fleet does not pay for a
    // `peers/` scan on every single turn terminal.
    if !peers_root.is_dir() {
        return;
    }
    evaluate_and_enqueue_fleet_synthesis(
        state.server_runtime(),
        profile_id,
        &peers_root,
        &master_session.0,
        master_session,
    )
    .await;
}

/// Shared fleet-readiness evaluation, reached from BOTH the peer-terminal edge
/// and the master-idle edge. `exclude_session` is the session whose turn is
/// terminating right now: its turn is still marked Active at this hook (the
/// terminal transition runs just after), so it must not count against
/// idle/settled or the gate can never fire on its own edge.
pub(super) async fn evaluate_and_enqueue_fleet_synthesis(
    runtime: &ServerRuntime,
    profile_id: &str,
    peers_root: &Path,
    master: &str,
    exclude_session: &SessionKey,
) {
    let master_key = SessionKey(master.to_owned());

    // One lock: sessions with a live (non-terminal) turn. Exclude the session
    // whose turn is terminating right now — it is still marked Active at this
    // hook (the terminal transition runs just after). On the peer edge its
    // result is already on the blackboard, so it counts as DONE, not mid-turn;
    // on the master edge (#2003) excluding it is what lets `master_idle` become
    // true on the very edge the master goes idle.
    let active_turns = runtime.active_turns.clone();
    let mut running = active_turn_sessions(&active_turns).await;
    running.remove(exclude_session);

    // Master idle-eligibility, mirroring the drain's gate inputs: no in-flight
    // turn AND no pending approval. (The drain re-checks this before firing.)
    let master_idle = !running.contains(&master_key)
        && runtime
            .contracts
            .approvals
            .pending_for_session(&master_key)
            .is_empty();

    // Build the fleet's readiness inputs + the OWNED slug list (used to scope
    // the synthesis gather). A peer is NOT settled if it has a live turn OR a
    // queued/just-claimed `peer_send_input` follow-up.
    //
    // FAIL-CLOSED (Bug 2): a `peers/` scan failure returns `None`; do nothing
    // this pass (no fire, no reset) rather than mistake an unreadable dir for a
    // cleared fleet.
    let orchestrator = default_agent_orchestrator();
    let Some(owned) = collect_owned_peer_results(peers_root, master) else {
        return;
    };
    // #2024: what this master has already written up, per peer. Read ONCE for
    // the whole fleet so every peer is judged against the same snapshot.
    let marks = read_peer_fleet_synthesis_marks(peers_root, master);
    let consumed = read_peer_consumption(peers_root, &master_key);
    let mut owned_slugs: Vec<String> = Vec::with_capacity(owned.len());
    // The marks to persist if this evaluation fires: each peer AT THE ROUND
    // this pass observed, so the write can never claim a round the synthesis
    // did not actually cover.
    let mut fired_marks: Vec<(String, u32)> = Vec::with_capacity(owned.len());
    let peers: Vec<OwnedPeerState> = owned
        .into_iter()
        .map(|peer| {
            let OwnedPeer {
                slug,
                has_result,
                round,
            } = peer;
            // Resolve the wire session ONCE; reuse it for both the active-turn
            // check and the in-flight-injection check.
            let wire_session = peer_wire_registry().resolve(&peer_wire_key(profile_id, &slug));
            let active_mid_turn = wire_session
                .as_ref()
                .is_some_and(|session| running.contains(session));
            // A peer is NOT settled if it has a `peer_send_input` that is QUEUED
            // or was just CLAIMED (popped by the drain, turn not yet active).
            // The active-turn snapshot above and the pending queue are separate
            // reads; the recent-claim check closes the pop-vs-snapshot window.
            let inflight_injection =
                orchestrator.peer_has_inflight_send_input(profile_id, &slug, wire_session.as_ref());
            let synthesized_round = if peer_result_was_consumed(peers_root, &slug, &consumed) {
                round.max(synthesized_round_for(&marks, &slug, round))
            } else {
                synthesized_round_for(&marks, &slug, round)
            };
            fired_marks.push((slug.clone(), round.max(synthesized_round)));
            owned_slugs.push(slug);
            OwnedPeerState {
                has_result,
                mid_turn: active_mid_turn || inflight_injection,
                round,
                synthesized_round,
            }
        })
        .collect();

    let stamp_exists = peer_fleet_synthesized_stamp_exists(peers_root, master);
    match evaluate_peer_fleet_synthesis(&peers, stamp_exists, master_idle) {
        FleetSynthesisDecision::Hold => {}
        // Defensive: a peer-terminal eval always includes the just-terminated
        // peer, so the owned set is non-empty here; the real reset runs on
        // `peer_close`. Handle it anyway so the decision contract is honored —
        // drop the disk marker AND the recent-claim guard together (Bug 1).
        FleetSynthesisDecision::ClearStamp => {
            remove_peer_fleet_synthesized_stamp(peers_root, master);
            orchestrator.clear_peer_fleet_synthesis_claim(&master_key);
        }
        FleetSynthesisDecision::Fire => {
            // ENQUEUE FIRST, advance the marks only if it actually queued.
            //
            // The synthesis continuation's dedupe key is STABLE PER MASTER
            // (`external/<kind>/<master>`), so a second synthesis lands as a
            // duplicate whenever the first is still pending or was claimed
            // inside `RECENT_CLAIM_GUARD_WINDOW`. Advancing the marks before
            // knowing that would record "round N summarized" for a turn that
            // never ran, and nothing would ever retry it — the #2024 gate fix
            // alone would then still lose the second synthesis, silently.
            //
            // Holding the marks back makes it self-healing instead: the gate
            // still reads Fire on the next edge, and the round-1 synthesis
            // turn's OWN terminal is that edge (the master-idle re-evaluation
            // added in #2018), by which point the guard window has moved on.
            //
            // The inverted order is safe here precisely because the queue is
            // in-memory: a crash between enqueue and mark-write loses the
            // continuation too, so re-firing on restart is correct, not double
            // work. Concurrent terminals are safe as well — the dedupe key
            // collapses the paired enqueue, and the marks write is an atomic
            // whole-record replace of the same observed rounds.
            let outcome = orchestrator.enqueue_peer_fleet_synthesis_continuation(
                &master_key,
                profile_id,
                &owned_slugs,
                peers.len(),
            );
            if outcome.queued().is_none() {
                tracing::debug!(
                    master = %master_key,
                    profile = profile_id,
                    "peer fleet synthesis deduped against an in-flight synthesis; \
                     marks NOT advanced so the next terminal retries"
                );
                return;
            }
            if let Err(err) = write_peer_fleet_synthesis_marks(peers_root, master, &fired_marks) {
                // The turn IS queued; only the record failed. Log loudly — the
                // cost is a repeated synthesis, not a lost one.
                tracing::warn!(
                    ?err,
                    master = %master_key,
                    "peer fleet synthesis: marks write failed AFTER enqueuing; \
                     this fleet may synthesize again"
                );
            }
            tracing::debug!(
                master = %master_key,
                profile = profile_id,
                peers = peers.len(),
                "peer fleet complete — enqueued ONE autonomous synthesis turn on master"
            );
        }
    }
}

/// True when `master`'s fleet has a peer whose DELIVERED round is past what the
/// stamp records as summarized — i.e. a synthesis is OWED for this fleet.
///
/// Deliberately the freshness half of [`evaluate_peer_fleet_synthesis`] and
/// nothing else: it is a cheap pre-filter, not a second gate. Idle/settled/done
/// are re-decided by the real evaluation, which is the only thing allowed to
/// fire. A [`Legacy`](FleetSynthesisMarks::Legacy) record reads every peer as
/// covered at its current round, so an unparseable stamp is never owed — the
/// same fail-closed posture the gate takes.
pub(super) fn peer_fleet_synthesis_is_owed(
    marks: &FleetSynthesisMarks,
    peers: &[OwnedPeer],
) -> bool {
    peers
        .iter()
        .any(|peer| peer.round > synthesized_round_for(marks, &peer.slug, peer.round))
}

/// The `exclude_session` the BOOT sweep passes to the shared evaluation.
///
/// Every other caller is a session whose turn is terminating right now and so
/// must not count against idle/settled. At boot NOTHING is terminating, so
/// nothing may be excluded. A session key is always `<profile>:<channel>:<id>`,
/// so the empty key can never name a real session and removing it from the
/// live-turn set is a guaranteed no-op — which is exactly the intent.
pub(super) fn boot_sweep_exclude_session() -> SessionKey {
    SessionKey(String::new())
}

/// #2033 — BOOT-TIME evaluation of owed peer-fleet synthesis, for one profile.
/// Returns how many fleets were evaluated (i.e. how many were owed).
///
/// The synthesis gate is EDGE-triggered: [`evaluate_and_enqueue_fleet_synthesis`]
/// is reached from exactly two edges, a PEER turn terminal and a MASTER turn
/// terminal. That is sound *within* a process — a deduped enqueue deliberately
/// holds the marks back (#2024) and the in-flight continuation's own terminal is
/// the guaranteed retry edge. A process restart is what has no edge at all: when
/// the owed round's retry edge was still in the future at the moment the process
/// died, the new process has nothing that recomputes the gate.
///
/// Observed live (mini5 soak, #2033): a peer's round-2 terminal landed while a
/// round-1 synthesis was in flight, so the enqueue deduped and the marks stayed
/// at round 1; the serve was killed before that continuation reached terminal.
/// After the restart the master session sat for 220s with the round still
/// unsynthesized, and one trivial master turn advanced it in 3s. The peer's last
/// round of work is written up only if the user happens to type again — on a
/// quiet fleet, never.
///
/// This is the missing boot edge, and it is the boot-resume precedent already
/// applied to restart-stranded fleet-kernel fleets
/// ([`crate::autonomy::fleet_wake::enqueue_fleet_boot_resume_wakes`]) and to
/// persisted monitors: recompute at startup what only an event would otherwise
/// recompute.
///
/// BOUNDED, not a poll. One `peers/` scan per profile at startup, then the real
/// evaluation ONLY for fleets whose delivered round is past their recorded mark.
/// Fleets with nothing new pay a mark read and no more, and the turn-terminal
/// edges are untouched — no tick, no re-arm-on-dedupe, no per-tick scan.
///
/// Enqueue-only: the continuation is drained by the same
/// `spawn_global_master_continuation_drain` / per-connection tick as any other,
/// under the same workspace-known gate. So a master session that has not been
/// opened this process run defers until it is — which is the observed case
/// (the user opens the master, then waits), and it fires on the next drain tick
/// instead of never.
pub async fn enqueue_boot_owed_peer_fleet_synthesis(
    runtime: &ServerRuntime,
    profile_id: &str,
    peers_root: &Path,
) -> usize {
    // Cheap early-out: a profile that has never staged a peer has no fleets.
    if !peers_root.is_dir() {
        return 0;
    }
    // FAIL-CLOSED, as everywhere else on this path: an unreadable `peers/` is
    // "can't determine", not "no fleets".
    let Some(fleets) = collect_peer_fleets_by_master(peers_root) else {
        tracing::warn!(
            profile = profile_id,
            peers_root = %peers_root.display(),
            "boot peer-fleet synthesis sweep: peers/ unreadable; skipping this profile"
        );
        return 0;
    };
    let exclude = boot_sweep_exclude_session();
    let mut evaluated = 0usize;
    for (master, peers) in fleets {
        let marks = read_peer_fleet_synthesis_marks(peers_root, &master);
        if !peer_fleet_synthesis_is_owed(&marks, &peers) {
            continue;
        }
        evaluated += 1;
        // Hand off to the SAME evaluation the two turn-terminal edges use — it
        // re-reads the fleet, re-checks master-idle/settled, and owns the
        // exactly-once marks write. The boot sweep only decides WHO to look at.
        evaluate_and_enqueue_fleet_synthesis(runtime, profile_id, peers_root, &master, &exclude)
            .await;
    }
    if evaluated > 0 {
        tracing::info!(
            profile = profile_id,
            fleets = evaluated,
            "boot peer-fleet synthesis sweep: re-evaluated fleets whose last round was \
             left unsynthesized when the previous process exited"
        );
    }
    evaluated
}

/// `profile/sub_providers/upsert`: add or replace one lane by `key`.
pub(super) async fn raw_profile_sub_providers_upsert(
    state: &Arc<AppState>,
    request: &RpcRequest<Value>,
    connection_profile_id: Option<&str>,
) -> Result<Value, RpcError> {
    let params: RawProfileSubProvidersUpsertParams = parse_raw_params(request)?;
    let profile_id =
        raw_scoped_llm_profile_id(params.profile_id.clone(), None, connection_profile_id)?;

    let key = nonempty(Some(params.sub_provider.key))
        .ok_or_else(|| RpcError::invalid_params("sub_provider.key is required"))?;
    let provider = nonempty(params.sub_provider.provider)
        .ok_or_else(|| RpcError::invalid_params("sub_provider.provider is required"))?;
    let api_key_env = nonempty(params.sub_provider.api_key_env);
    let pasted_secret = secret_from_value(params.api_key);
    // A pasted secret with no target env var used to be silently DROPPED, after
    // which the lane fell back to ambient/primary credentials — potentially a
    // DIFFERENT provider's key. Reject instead of losing the secret / sending the
    // wrong key.
    if pasted_secret.is_some() && api_key_env.is_none() {
        return Err(RpcError::invalid_params(
            "sub_provider.api_key_env is required when an api_key is supplied",
        ));
    }
    let entry = crate::config::SubProviderConfig {
        key: key.clone(),
        provider,
        model: nonempty(params.sub_provider.model),
        api_key_env: api_key_env.clone(),
        base_url: nonempty(params.sub_provider.base_url),
        description: nonempty(params.sub_provider.description),
        default_context_window: params.sub_provider.default_context_window,
        max_output_tokens: params.sub_provider.max_output_tokens,
        api_type: nonempty(params.sub_provider.api_type),
    };

    // Serialize the read-modify-write so a concurrent lane add isn't lost.
    let _guard = state
        .server_runtime()
        .sub_providers_mutation_lock
        .lock()
        .await;
    let store = profile_store(state)?;
    let mut profile = store
        .get(&profile_id)
        .map_err(|err| RpcError::internal_error(format!("failed to read profile: {err}")))?
        .unwrap_or_else(|| default_profile(&profile_id));

    // Issue #3494: the pasted key is persisted ONLY as a scoped keychain
    // marker — never the raw value in the 0600 profile JSON. Masked/no-op
    // pasted values keep the existing secret; there is no plaintext
    // fallback (unsupported host / failed store write = typed error and
    // the profile is untouched).
    let mut secret_guard: Option<rpc_profile_secrets::ScopedSecretGuard> = None;
    if let (Some(env), Some(secret)) = (api_key_env.as_ref(), pasted_secret) {
        let (stored, guard) = rpc_profile_secrets::persist_pasted_key_as_marker(
            &mut profile.config.env_vars,
            env,
            &secret,
            &profile_id,
        )?;
        if stored {
            secret_guard = guard;
        }
    }

    if let Some(existing) = profile
        .config
        .sub_providers
        .iter_mut()
        .find(|sp| sp.key == key)
    {
        *existing = entry;
    } else {
        profile.config.sub_providers.push(entry);
    }

    // A relocate failure is a failure exit too — restore the just-stored
    // secret so the unchanged profile's marker keeps resolving to the old one.
    if let Err((_, msg)) = crate::api::admin::relocate_keychain_backed_secrets(
        &mut profile.config.env_vars,
        &profile_id,
    ) {
        let mut message = msg;
        if let Some(guard) = secret_guard.take() {
            if let Err(restore_error) = guard.restore_now() {
                message = format!(
                    "{message}; failed to restore the credential store entry: {restore_error}"
                );
            }
        }
        return Err(RpcError::invalid_params(message));
    }
    profile.updated_at = Utc::now();
    if let Err(err) = store.save_with_merge(&mut profile) {
        let mut message = format!("failed to save profile: {err}");
        if let Some(guard) = secret_guard.take() {
            if let Err(restore_error) = guard.restore_now() {
                message = format!(
                    "{message}; failed to restore the credential store entry: {restore_error}"
                );
            }
        }
        return Err(RpcError::internal_error(message));
    }
    if let Some(guard) = secret_guard.take() {
        guard.disarm();
    }
    // A LIVE runtime is NOT rebuilt here — the isolated research router is built
    // at ProfileRuntime bootstrap, so a pinned solo profile needs a restart to
    // pick up the change. The result carries `restart_required` so the client
    // never claims the change is live. This only bootstraps when none exists yet.
    if let Err(error) = ensure_session_profile_runtime(state, Some(&profile_id)).await {
        tracing::warn!(
            profile_id = %profile_id,
            error = %error.message,
            "profile/sub_providers/upsert saved but runtime bootstrap is not ready yet",
        );
    }
    Ok(sub_providers_mutation_result(
        state,
        &profile_id,
        Some(&profile),
        true,
    ))
}

/// `profile/sub_providers/remove`: drop the lane with this `key`.
pub(super) async fn raw_profile_sub_providers_remove(
    state: &Arc<AppState>,
    request: &RpcRequest<Value>,
    connection_profile_id: Option<&str>,
) -> Result<Value, RpcError> {
    let params: RawProfileSubProvidersRemoveParams = parse_raw_params(request)?;
    let profile_id =
        raw_scoped_llm_profile_id(params.profile_id.clone(), None, connection_profile_id)?;
    let key =
        nonempty(Some(params.key)).ok_or_else(|| RpcError::invalid_params("key is required"))?;
    // Serialize against concurrent lane mutations (see upsert / the lock doc).
    let _guard = state
        .server_runtime()
        .sub_providers_mutation_lock
        .lock()
        .await;
    let store = profile_store(state)?;
    let Some(mut profile) = store
        .get(&profile_id)
        .map_err(|err| RpcError::internal_error(format!("failed to read profile: {err}")))?
    else {
        return Ok(sub_providers_mutation_result(
            state,
            &profile_id,
            None,
            false,
        ));
    };
    let before = profile.config.sub_providers.len();
    profile.config.sub_providers.retain(|sp| sp.key != key);
    let applied = profile.config.sub_providers.len() != before;
    if !applied {
        return Ok(sub_providers_mutation_result(
            state,
            &profile_id,
            Some(&profile),
            false,
        ));
    }
    profile.updated_at = Utc::now();
    store
        .save_with_merge(&mut profile)
        .map_err(|err| RpcError::internal_error(format!("failed to save profile: {err}")))?;
    if let Err(error) = ensure_session_profile_runtime(state, Some(&profile_id)).await {
        tracing::warn!(
            profile_id = %profile_id,
            error = %error.message,
            "profile/sub_providers/remove saved but runtime bootstrap is not ready yet",
        );
    }
    Ok(sub_providers_mutation_result(
        state,
        &profile_id,
        Some(&profile),
        true,
    ))
}

pub(super) fn profile_llm_test_result(
    state: &AppState,
    profile_id: &str,
    profile: Option<&crate::profiles::UserProfile>,
    applied: bool,
    message: &str,
    error: Option<String>,
) -> Value {
    let mut result = profile_llm_mutation_result(state, profile_id, profile, applied);
    if let Value::Object(ref mut object) = result {
        object.insert("message".into(), Value::String(message.to_owned()));
        if let Some(error) = error {
            object.insert("error".into(), Value::String(error));
        }
    }
    result
}

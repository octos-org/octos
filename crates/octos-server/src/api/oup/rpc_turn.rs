//! Turn/review/voice admission, `turn/steer`, continuation drains, approvals, and task RPCs.

use super::*;

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_review_start(
    ws: &WsConnection,
    state: &Arc<AppState>,
    ledger: &Arc<UiProtocolLedger>,
    contracts: &Arc<UiProtocolContractStores>,
    active_turns: &SharedActiveTurns,
    connection_turns: &SharedConnectionTurns,
    connection_profile_id: Option<&str>,
    features: ConnectionUiFeatures,
    id: String,
    request: &RpcRequest<Value>,
) {
    if !features.review_start_available() {
        let _ = send_rpc_error(
            ws,
            Some(id),
            RpcError::method_not_supported(APPUI_METHOD_REVIEW_START),
        );
        return;
    }

    let params: RawReviewStartParams = or_reply!(ws, id, parse_raw_params(request));
    // UPCR-2026-031: a client-chosen review turn id is being admitted from
    // here until the registry insert below.
    let _admission = params
        .turn_id
        .as_ref()
        .map(|turn_id| TurnAdmission::enter(state.server_runtime(), &params.session_id, turn_id));
    let scoped_profile_id = match validate_session_scope(
        state.server_runtime(),
        &params.session_id,
        params.profile_id.as_deref(),
        connection_profile_id,
    ) {
        Ok(profile_id) => profile_id,
        Err(error) => {
            send_scope_error(ws, id, error);
            return;
        }
    };
    let active_profile_id = params
        .session_id
        .profile_id()
        .map(ToOwned::to_owned)
        .or(scoped_profile_id)
        .or_else(|| connection_profile_id.map(ToOwned::to_owned));
    if let Some(profile_id) = active_profile_id.as_deref() {
        if let Err(error) = ensure_known_profile(state, profile_id) {
            let _ = send_rpc_error(ws, Some(id), error);
            return;
        }
    }
    let review_profile_runtime =
        match ensure_session_profile_runtime(state, active_profile_id.as_deref()).await {
            Ok(Some(runtime)) => runtime,
            Ok(None) => {
                let _ = send_rpc_error(
                    ws,
                    Some(id),
                    runtime_unavailable_error(profile_runtime_unavailable_message(
                        state,
                        active_profile_id.as_deref().unwrap_or("<unset>"),
                    )),
                );
                return;
            }
            Err(error) => {
                let _ = send_rpc_error(ws, Some(id), error);
                return;
            }
        };
    let accepted_agent_count =
        expected_review_agent_count_for_profile(Some(review_profile_runtime.as_ref()));

    let turn_id = params.turn_id.clone().unwrap_or_default();
    let session_id = params.session_id.clone();
    let turn_state = Arc::new(TokioMutex::new(TurnState::Active));
    let (interrupt_tx, interrupt_rx) = mpsc::channel::<()>(1);
    let interrupt_tx = Arc::new(TokioMutex::new(Some(interrupt_tx)));
    let (start_tx, start_rx) = tokio::sync::oneshot::channel();
    let ws_for_turn = ws.clone();
    let state_for_turn = state.clone();
    let ledger_for_turn = ledger.clone();
    let contracts_for_turn = contracts.clone();
    let turn_state_for_task = turn_state.clone();
    let profile_for_turn = active_profile_id.clone();
    // Stamp for the ActiveTurn registry — see the generic admission's twin.
    let profile_for_stamp = session_id
        .profile_id()
        .map(ToOwned::to_owned)
        .or_else(|| active_profile_id.clone())
        .unwrap_or_else(|| MAIN_PROFILE_ID.to_owned());
    let turn_id_for_task = turn_id.clone();

    let handle = tokio::spawn(async move {
        if start_rx.await.is_err() {
            return;
        }
        run_native_code_review_turn(
            ws_for_turn,
            state_for_turn,
            ledger_for_turn,
            contracts_for_turn,
            features,
            params,
            turn_id_for_task,
            profile_for_turn,
            turn_state_for_task,
            interrupt_rx,
        )
        .await;
    });

    // `None` => admitted. `Some(refusal)` => refused; an occupied session
    // carries the id of the turn that actually holds it. The id is captured in the SAME
    // lock scope that makes the decision (never by re-acquiring the registry
    // afterwards, which could name a different turn) and it costs no new
    // await under the lock — it is a clone of a field already in hand.
    let occupied_by = {
        let mut active = active_turns.lock().await;
        let occupied = turn_admission_refusal(
            state.server_runtime(),
            &active,
            &session_id,
            &turn_id,
            state.host_managed.is_some(),
        )
        .await;
        if occupied.is_none() {
            // Client-supplied turn ids carry no uniqueness guarantee — a
            // reused id must not inherit a prior turn's `session/btw` draft.
            btw_live_draft_clear(state.server_runtime(), &session_id, &turn_id);
            active.insert(
                session_id.clone(),
                ActiveTurn {
                    store: ledger.storage_session_id(&session_id),
                    dispatched_prompt: None,
                    turn_id: turn_id.clone(),
                    profile_id: profile_for_stamp.clone(),
                    state: turn_state.clone(),
                    interrupt_tx,
                    // Review turns are non-steerable (codex
                    // `ActiveTurnNotSteerable` for the Review turn kind).
                    steer: None,
                    abort: handle.abort_handle(),
                    turn_cancel: tokio_util::sync::CancellationToken::new(),
                    owner: Some(ws.connection_id()),
                },
            );
        }
        occupied
    };
    if let Some(refusal) = occupied_by {
        handle.abort();
        let _ = send_rpc_error(ws, Some(id), refusal.into_error(ws.is_external()));
        return;
    }

    let abort = handle.abort_handle();
    connection_turns.lock().await.insert(
        session_id.clone(),
        ConnectionTurn {
            turn_id: turn_id.clone(),
            state: turn_state.clone(),
            finished: async move {
                let _ = handle.await;
            }
            .boxed()
            .shared(),
        },
    );
    if send_rpc_result(
        ws,
        id,
        json!({
            "accepted": true,
            "session_id": session_id,
            "turn_id": turn_id,
            "workflow": "code_review",
            "backend": "native",
            "agent_count": accepted_agent_count,
        }),
    )
    .is_err()
    {
        abort.abort();
        return;
    }
    let _ = start_tx.send(());
}

// Turn-start threads the full dispatch context (connection, stores, turn
// registries, caller and routed profile scope, negotiated features) straight
// through to `handle_turn_start_with_accept`; the wide signature is the
// adapter boundary, not a missing struct.
#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_turn_start(
    ws: &WsConnection,
    state: &Arc<AppState>,
    ledger: &Arc<UiProtocolLedger>,
    contracts: &Arc<UiProtocolContractStores>,
    active_turns: &SharedActiveTurns,
    connection_turns: &SharedConnectionTurns,
    connection_profile_id: Option<&str>,
    routed_profile_id: Option<&str>,
    features: ConnectionUiFeatures,
    id: String,
    params: TurnStartParams,
) -> bool {
    handle_turn_start_with_accept(
        ws,
        state,
        ledger,
        contracts,
        active_turns,
        connection_turns,
        connection_profile_id,
        routed_profile_id,
        features,
        id,
        params,
        json!({ "accepted": true }),
        None,
    )
    .await
}

pub(super) fn voice_media_paths(media: &[FileRef]) -> Vec<String> {
    media
        .iter()
        .filter(|file| file.mime.starts_with("audio/") || octos_bus::media::is_audio(&file.path))
        .map(|file| file.path.clone())
        .collect()
}

pub(super) fn voice_session_with_topic(session_id: &SessionKey, topic: Option<&str>) -> SessionKey {
    string_session_with_optional_topic(&session_id.0, topic)
}

pub(super) async fn resolve_voice_admission_runtime(
    state: &Arc<AppState>,
    session_id: &SessionKey,
    connection_profile_id: Option<&str>,
) -> Result<Arc<crate::runtime::SessionRuntime>, RpcError> {
    let open_binding_profile = state
        .server_runtime()
        .session_open_profiles
        .lookup(session_id);
    let active_profile_id = session_id
        .profile_id()
        .or(connection_profile_id)
        // #2162: a raw id on an unscoped connection — the profile the
        // session's `session/open` resolved under.
        .or(open_binding_profile.as_deref());
    if let Some(profile_id) = active_profile_id {
        ensure_known_profile(state, profile_id)?;
    }
    let profile_runtime = ensure_session_profile_runtime(state, active_profile_id)
        .await?
        .ok_or_else(|| {
            runtime_unavailable_error(profile_runtime_unavailable_message(
                state,
                active_profile_id.unwrap_or("<unset>"),
            ))
        })?;
    let workspace_profile_id = workspace_profile_scope(active_profile_id, session_id);
    let hint = state
        .server_runtime()
        .session_workspaces
        .runtime_hint(&workspace_profile_id, session_id);
    let permissions_epoch = state.session_cache.session_generation(session_id);
    let permissions =
        effective_permissions_for_session(state, session_id, active_profile_id).await?;
    state
        .session_cache
        .get_or_init_with_permissions(
            &profile_runtime,
            session_id.clone(),
            hint,
            permissions,
            permissions_epoch,
        )
        .await
        .map_err(|error| runtime_unavailable_error(error.to_string()))
}

pub(super) async fn handle_voice_admit(
    ws: &WsConnection,
    state: &Arc<AppState>,
    contracts: &Arc<UiProtocolContractStores>,
    connection_profile_id: Option<&str>,
    id: String,
    request: &RpcRequest<Value>,
) {
    let params: RawVoiceAdmitParams = or_reply!(ws, id, parse_raw_params(request));
    if params.request_id.trim().is_empty() {
        let _ = send_rpc_error(
            ws,
            Some(id),
            RpcError::invalid_params("voice/admit requires a non-empty request_id"),
        );
        return;
    }
    let session_id = voice_session_with_topic(&params.session_id, params.topic.as_deref());
    if let Err(error) = validate_session_scope(
        state.server_runtime(),
        &session_id,
        None,
        connection_profile_id,
    ) {
        send_scope_error(ws, id, error);
        return;
    }
    // UPCR-2026-035: the admission only provisions the commit that starts
    // the turn, so a registered host peer's session is admitted by its host
    // connection only — the same confinement as the turn start it leads to.
    if let Some(refused) = refuse_foreign_host_turn_control(state, &session_id, ws, "voice/admit") {
        let _ = send_rpc_error(ws, Some(id), refused);
        return;
    }
    let audio_paths = voice_media_paths(&params.media);
    if audio_paths.is_empty() {
        let _ = send_rpc_error(
            ws,
            Some(id),
            RpcError::invalid_params("voice/admit requires at least one audio file"),
        );
        return;
    }
    let session_runtime =
        match resolve_voice_admission_runtime(state, &session_id, connection_profile_id).await {
            Ok(runtime) => runtime,
            Err(error) => {
                let _ = send_rpc_error(ws, Some(id), error);
                return;
            }
        };
    let materialized = octos_bus::file_handle::materialize_turn_uploads(
        &session_runtime.workspace_root,
        Some(session_runtime.profile.profile_id.as_str()),
        &audio_paths,
    );
    let asr_media = materialized
        .iter()
        .map(|path| {
            let path = Path::new(path);
            if path.is_absolute() {
                path.to_string_lossy().into_owned()
            } else {
                session_runtime
                    .workspace_root
                    .join(path)
                    .to_string_lossy()
                    .into_owned()
            }
        })
        .collect::<Vec<_>>();
    let asr_language = match crate::profiles::effective_profile_asr_language(
        state.profile_store.as_deref(),
        Some(&session_runtime.profile.profile_id),
        session_runtime.profile.voice.asr_language.as_deref(),
    ) {
        Ok(language) => language,
        Err(error) => {
            let _ = send_rpc_error(ws, Some(id), runtime_unavailable_error(error.to_string()));
            return;
        }
    };
    let outcome =
        crate::api::voice_turn::transcribe_audio_media(&asr_media, asr_language.as_deref()).await;
    match outcome.status() {
        VoiceAsrStatus::Speech => {
            let transcript = outcome.accepted_transcripts.join("\n");
            let issued = contracts.voice_admissions.issue(
                params.request_id,
                session_id,
                params.turn_id.clone(),
                audio_paths,
                transcript.clone(),
            );
            let _ = send_rpc_result(
                ws,
                id,
                json!({
                    "status": "speech",
                    "admission_id": issued.admission_id,
                    "turn_id": params.turn_id,
                    "transcript": issued.transcript,
                }),
            );
        }
        VoiceAsrStatus::NoSpeech => {
            let _ = send_rpc_result(
                ws,
                id,
                json!({
                    "status": "no_speech",
                    "turn_id": params.turn_id,
                    "reject_reasons": outcome.reject_reasons,
                }),
            );
        }
        VoiceAsrStatus::Failed | VoiceAsrStatus::NoAudio => {
            let error = RpcError::internal_error("voice ASR preflight failed").with_data(json!({
                "kind": "voice_asr_unavailable",
                "failed_count": outcome.failed_count,
            }));
            let _ = send_rpc_error(ws, Some(id), error);
        }
    }
}

pub(super) async fn await_superseded_turn(
    active_turns: &SharedActiveTurns,
    session_id: &SessionKey,
    turn_id: &TurnId,
) -> Result<(), RpcError> {
    let params = TurnInterruptParams {
        session_id: session_id.clone(),
        turn_id: turn_id.clone(),
    };
    match decide_interrupt(active_turns, &params).await {
        InterruptOutcome::Unknown | InterruptOutcome::AlreadyTerminal(_) => Ok(()),
        InterruptOutcome::Mismatch | InterruptOutcome::NotOwner => Err(RpcError::invalid_request(
            "the superseded turn is not the active turn for this session",
        )),
        InterruptOutcome::Captured { ack_rx } => {
            match tokio::time::timeout(INTERRUPT_ACK_TIMEOUT, ack_rx).await {
                Ok(Ok(())) => Ok(()),
                _ => Err(RpcError::internal_error(
                    "timed out while interrupting the superseded voice turn",
                )),
            }
        }
        InterruptOutcome::AlreadyInterrupting => {
            let wait = async {
                loop {
                    let terminal = {
                        let active = active_turns.lock().await;
                        let Some(active) = active.get(session_id) else {
                            return;
                        };
                        if active.turn_id != *turn_id {
                            return;
                        }
                        matches!(*active.state.lock().await, TurnState::Terminal(_))
                    };
                    if terminal {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            };
            tokio::time::timeout(INTERRUPT_ACK_TIMEOUT, wait)
                .await
                .map_err(|_| {
                    RpcError::internal_error(
                        "timed out while waiting for the superseded voice turn",
                    )
                })
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_voice_commit_admission(
    ws: &WsConnection,
    state: &Arc<AppState>,
    ledger: &Arc<UiProtocolLedger>,
    contracts: &Arc<UiProtocolContractStores>,
    active_turns: &SharedActiveTurns,
    connection_turns: &SharedConnectionTurns,
    connection_profile_id: Option<&str>,
    features: ConnectionUiFeatures,
    id: String,
    request: &RpcRequest<Value>,
) {
    let mut params: RawVoiceCommitAdmissionParams = or_reply!(ws, id, parse_raw_params(request));
    let session_id =
        voice_session_with_topic(&params.turn.session_id, params.turn.topic.as_deref());
    if let Err(error) = validate_session_scope(
        state.server_runtime(),
        &session_id,
        None,
        connection_profile_id,
    ) {
        send_scope_error(ws, id, error);
        return;
    }
    let audio_paths = voice_media_paths(&params.turn.media);
    let claim = match contracts.voice_admissions.claim(
        &params.admission_id,
        &session_id,
        &params.turn.turn_id,
        &audio_paths,
    ) {
        Ok(claim) => claim,
        Err(error) => {
            let _ = send_rpc_error(ws, Some(id), RpcError::invalid_request(error.message()));
            return;
        }
    };
    if claim == VoiceAdmissionClaim::AlreadyCommitted {
        let _ = send_rpc_result(
            ws,
            id,
            json!({
                "accepted": true,
                "committed": true,
                "idempotent": true,
                "turn_id": params.turn.turn_id,
            }),
        );
        return;
    }
    // UPCR-2026-035 (#2623): the commit starts the turn, so a registered
    // host peer's session is committed by its host connection only. Placed
    // after the idempotent short-circuit above, so a retry of an
    // already-committed admission stays idempotent; the `turn/interrupt`
    // semantics of `supersedes_turn_id` are covered by the same check. The
    // claim is released so a refused caller cannot hold the admission
    // against the host's own retry. A foreign caller may therefore see an
    // admission-shaped error (unknown, expired, mismatched) before the
    // confinement error — that is the price of keeping the idempotent
    // re-entry on every committed admission, and it starts nothing.
    if let Some(refused) =
        refuse_foreign_host_turn_control(state, &session_id, ws, "voice/commit_admission")
    {
        contracts
            .voice_admissions
            .release(&params.admission_id, &params.turn.turn_id);
        let _ = send_rpc_error(ws, Some(id), refused);
        return;
    }
    if let Some(superseded) = params.supersedes_turn_id.as_ref() {
        let superseded = await_superseded_turn(active_turns, &session_id, superseded).await;
        if let Err(error) = superseded {
            contracts
                .voice_admissions
                .release(&params.admission_id, &params.turn.turn_id);
            let _ = send_rpc_error(ws, Some(id), error);
            return;
        }
    }
    params.turn.session_id = session_id;
    params.turn.topic = None;
    let VoiceAdmissionClaim::Start(transcript) = claim else {
        unreachable!("already-committed voice admission returned above")
    };
    let admission_id = params.admission_id.clone();
    let turn_id = params.turn.turn_id.clone();
    let started = handle_turn_start_with_accept(
        ws,
        state,
        ledger,
        contracts,
        active_turns,
        connection_turns,
        connection_profile_id,
        None,
        features,
        id,
        params.turn,
        json!({ "accepted": true, "committed": true, "turn_id": turn_id }),
        Some(PreAdmittedVoice { transcript }),
    )
    .await;
    if started {
        contracts.voice_admissions.finalize(&admission_id, &turn_id);
    } else {
        contracts.voice_admissions.release(&admission_id, &turn_id);
    }
}

/// `handle_turn_start` body with a caller-chosen accept payload.
///
/// The lifecycle (admission → registry insert → accept reply → `start_tx`)
/// is shared verbatim between `turn/start` (accept = `{"accepted": true}`)
/// and the `turn/steer` no-active-turn fallback (accept =
/// `{"turn_id": ..., "steered": false}`) — codex parity: `Op::UserInput`
/// falls back from `steer_input` to `spawn_task(RegularTask)` through the
/// SAME submission path (`handlers.rs:220-266`); only the RPC result shape
/// differs on the app-server surface.
#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_turn_start_with_accept(
    ws: &WsConnection,
    state: &Arc<AppState>,
    ledger: &Arc<UiProtocolLedger>,
    contracts: &Arc<UiProtocolContractStores>,
    active_turns: &SharedActiveTurns,
    connection_turns: &SharedConnectionTurns,
    connection_profile_id: Option<&str>,
    routed_profile_id: Option<&str>,
    features: ConnectionUiFeatures,
    id: String,
    params: TurnStartParams,
    accept_result: Value,
    pre_admitted_voice: Option<PreAdmittedVoice>,
) -> bool {
    if let Err(error) = crate::api::team_scope::authorize_session_workspace(
        state,
        ws.notification_identity.as_ref(),
        connection_profile_id.or(routed_profile_id),
        &params.session_id,
        crate::api::team_auth::TeamAction::Run,
    ) {
        let _ = send_rpc_error(ws, Some(id), error);
        return false;
    }
    let start = SessionTurnService::new(state, ledger)
        .start_turn(
            ws,
            contracts,
            active_turns,
            connection_turns,
            connection_profile_id,
            routed_profile_id,
            features,
            params,
            pre_admitted_voice,
        )
        .await;
    let admitted = match start.outcome {
        Ok(admitted) => admitted,
        Err(refused) => {
            refused.send(ws, id);
            return false;
        }
    };
    // Lifecycle reply: if the client cannot receive the accept, abort the
    // freshly-inserted turn — running an unaccepted turn would be a leak.
    if send_rpc_result(ws, id, accept_result).is_err() {
        admitted.abandon(active_turns, connection_turns).await;
        return false;
    }
    admitted.start();
    true
}

/// The host-owned peer `slug` of `session_id`'s topic (`peer-<slug>`), and
/// its profile's peers root, when the session is a peer's own session.
pub(super) fn peer_input_session(
    state: &Arc<AppState>,
    session_id: &SessionKey,
) -> Option<(PathBuf, String)> {
    let slug = session_id
        .topic()
        .and_then(|topic| topic.strip_prefix("peer-"))
        .filter(|slug| peer_slug_is_safe(slug))?;
    let runtime = resolve_session_profile_runtime(state, session_id.profile_id())?;
    Some((runtime.data_dir.join("peers"), slug.to_owned()))
}

/// Refuse (without answering anything) a `turn/start` whose turn id belongs
/// to a `peer/input` the host already refused.
pub(super) fn check_peer_input_turn(
    state: &Arc<AppState>,
    session_id: &SessionKey,
    turn_id: &TurnId,
) -> Result<(), RpcError> {
    let Some((peers_root, slug)) = peer_input_session(state, session_id) else {
        return Ok(());
    };
    crate::peers::host_tools::check_peer_input_turn(&peers_root, &slug, &turn_id.0.to_string())
        .map_err(|err| host_peer_error(err.kind, err.message))
}

/// A `turn/start` on a host-owned peer's own session with a turn id the
/// kernel handed out in `peer/input` answers that input (UPCR-2026-035) once
/// it is ADMITTED; if the host refused the input (`peer/input/reject`), the
/// turn id is released and the start is refused.
pub(super) fn claim_peer_input_turn(
    state: &Arc<AppState>,
    session_id: &SessionKey,
    turn_id: &TurnId,
) -> Result<(), RpcError> {
    let Some((peers_root, slug)) = peer_input_session(state, session_id) else {
        return Ok(());
    };
    crate::peers::host_tools::start_peer_input_turn(&peers_root, &slug, &turn_id.0.to_string())
        .map_err(|err| host_peer_error(err.kind, err.message))
}

/// Test seam: lets a test hold a real `turn/start` inside its admission
/// window (after the marker is set, before the registry insert).
/// `turn_id` -> (reached, release) for [`turn_admission_test_pause`].
#[cfg(any(test, feature = "test-util"))]
pub(crate) type TurnAdmissionTestPauses = std::sync::Mutex<
    std::collections::HashMap<String, (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
>;

#[cfg(any(test, feature = "test-util"))]
pub(crate) static TURN_ADMISSION_TEST_PAUSES: std::sync::LazyLock<TurnAdmissionTestPauses> =
    std::sync::LazyLock::new(Default::default);

#[cfg(any(test, feature = "test-util"))]
pub(super) async fn turn_admission_test_pause(turn_id: &TurnId) {
    let pause = TURN_ADMISSION_TEST_PAUSES
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(&turn_id.0.to_string());
    if let Some((reached, release)) = pause {
        reached.notify_one();
        release.notified().await;
    }
}

/// RAII marker for one in-flight `turn/start` admission (`turn/start`,
/// `review/start`, goal continuations), keyed `(session_id, turn_id)` inside
/// the owning [`ServerRuntime`].
pub(crate) struct TurnAdmission {
    pub(super) admissions: Arc<StdMutex<HashMap<(String, String), usize>>>,
    pub(super) key: (String, String),
}

impl TurnAdmission {
    pub(crate) fn enter(
        runtime: &ServerRuntime,
        session_id: &SessionKey,
        turn_id: &TurnId,
    ) -> Self {
        let key = (session_id.0.clone(), turn_id.0.to_string());
        let admissions = Arc::clone(&runtime.turn_admissions);
        *admissions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .entry(key.clone())
            .or_default() += 1;
        Self { admissions, key }
    }

    pub(crate) fn in_progress(
        runtime: &ServerRuntime,
        session_id: &SessionKey,
        turn_id: &TurnId,
    ) -> bool {
        let admissions = runtime
            .turn_admissions
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if admissions.is_empty() {
            return false;
        }
        admissions.contains_key(&(session_id.0.clone(), turn_id.0.to_string()))
    }
}

impl Drop for TurnAdmission {
    fn drop(&mut self) {
        let mut admissions = self.admissions.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(count) = admissions.get_mut(&self.key) {
            *count -= 1;
            if *count == 0 {
                admissions.remove(&self.key);
            }
        }
    }
}

/// Outcome of the `turn/steer` registry decision (computed under the
/// active-turns registry lock — see [`handle_turn_steer`]).
pub(super) enum TurnSteerDecision {
    /// Input pushed into the ACTIVE turn's pending buffer. `interrupting`
    /// records that the turn was already winding down at acceptance
    /// (task-turn-interrupt-steer-correlation-logs) — such input is likely
    /// to be returned as `turn/steer_dropped` rather than drained.
    Steered { turn_id: TurnId, interrupting: bool },
    /// `expected_turn_id` was present and does not name the active turn
    /// (codex `ExpectedTurnMismatch`). Carries the actual active id for the
    /// error message.
    Mismatch(TurnId),
    /// A live turn exists but registered no steer buffer (code review / M9
    /// fixture turns) — codex `ActiveTurnNotSteerable`.
    NotSteerable,
    /// `octos serve --host-managed`: an external connection named a session
    /// whose turn another connection owns.
    NotOwner,
    /// No live turn — fall back to the ordinary `turn/start` path (codex
    /// `NoActiveTurn` → `spawn_task(RegularTask)`).
    NoActiveTurn,
}

/// `turn/steer` — mid-turn prompt injection into the active turn (see the
/// [`APPUI_METHOD_TURN_STEER`] doc for the full contract).
///
/// The steer-vs-fallback decision and the buffer push happen atomically
/// under the active-turns registry lock, closing the turn-end race the
/// codex report calls out (§5): natural completion flips the per-turn
/// state to `Terminal` before the registry entry is considered dead, and a
/// non-terminal entry's buffer is still drained by the live loop (an
/// EndTurn with a pending steer runs another round instead of returning).
/// Steering never touches the interrupt channel.
#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_turn_steer(
    ws: &WsConnection,
    state: &Arc<AppState>,
    ledger: &Arc<UiProtocolLedger>,
    contracts: &Arc<UiProtocolContractStores>,
    active_turns: &SharedActiveTurns,
    connection_turns: &SharedConnectionTurns,
    connection_profile_id: Option<&str>,
    features: ConnectionUiFeatures,
    id: String,
    request: &RpcRequest<Value>,
) {
    let params: RawTurnSteerParams = or_reply!(ws, id, parse_raw_params(request));
    if params.require_active && params.expected_turn_id.is_none() {
        let _ = send_rpc_error(
            ws,
            Some(id),
            RpcError::invalid_params("require_active needs expected_turn_id"),
        );
        return;
    }
    if let Err(error) = validate_session_scope(
        state.server_runtime(),
        &params.session_id,
        None,
        connection_profile_id,
    ) {
        send_scope_error(ws, id, error);
        return;
    }
    if let Some(error) =
        refuse_foreign_host_turn_control(state, &params.session_id, ws, "turn/steer")
    {
        let _ = send_rpc_error(ws, Some(id), error);
        return;
    }
    let Some(prompt) = prompt_text(&params.input) else {
        let _ = send_rpc_error(
            ws,
            Some(id),
            RpcError::invalid_params("turn/steer requires at least one text input item"),
        );
        return;
    };

    // `octos serve --host-managed`: an external connection steers only turns
    // it started, judged under the same lock as the push.
    let required_owner = ws.is_external().then(|| ws.connection_id());
    let decision = {
        let active = active_turns.lock().await;
        match active.get(&params.session_id) {
            Some(existing) => {
                // A `Terminal` entry is a finished turn kept only so late
                // `turn/interrupt`s see `terminal_state` — for steering it
                // counts as "no active turn" (same predicate `turn/start`'s
                // admission uses for `occupied`). `Interrupting` still
                // counts as live: the client asked to stop, and a raced
                // steer behaves like the codex loop-exit race (buffered,
                // possibly dropped at turn end — logged, never mis-routed).
                // task-return-unconsumed-steer-inputs: hold the turn-state
                // guard across check AND push. `try_emit_terminal` settles
                // the steer buffer right after it flips the state to
                // `Terminal` (under this same lock) and BEFORE the terminal
                // frame — so any input accepted here is either drained by
                // the loop, or returned by that settlement; nothing can slip
                // in between the settlement and the terminal frame.
                let state = existing.state.lock().await;
                let terminal = matches!(*state, TurnState::Terminal(_));
                // task-turn-interrupt-steer-correlation-logs: input accepted
                // while the turn is already winding down is the case that
                // ends up returned as turn/steer_dropped.
                let interrupting = matches!(*state, TurnState::Interrupting { .. });
                if terminal {
                    TurnSteerDecision::NoActiveTurn
                } else if required_owner.is_some_and(|owner| existing.owner != Some(owner)) {
                    TurnSteerDecision::NotOwner
                } else if params
                    .expected_turn_id
                    .as_ref()
                    .is_some_and(|expected| *expected != existing.turn_id)
                {
                    TurnSteerDecision::Mismatch(existing.turn_id.clone())
                } else {
                    match existing.steer.as_ref() {
                        Some(buffer) => {
                            // Push while still holding the registry lock so
                            // the accept below can never name a turn that a
                            // concurrent admission already replaced.
                            buffer.push(prompt.clone());
                            TurnSteerDecision::Steered {
                                turn_id: existing.turn_id.clone(),
                                interrupting,
                            }
                        }
                        None => TurnSteerDecision::NotSteerable,
                    }
                }
            }
            None => TurnSteerDecision::NoActiveTurn,
        }
    };

    match decision {
        TurnSteerDecision::Steered {
            turn_id,
            interrupting,
        } => {
            crate::turn_trace::log_steer_accepted(&params.session_id, &turn_id, interrupting);
            let _ = send_rpc_result(ws, id, json!({ "turn_id": turn_id, "steered": true }));
        }
        TurnSteerDecision::Mismatch(active_turn_id) => {
            let _ = send_rpc_error(
                ws,
                Some(id),
                RpcError::invalid_params(format!(
                    "expected_turn_id does not match the active turn ({})",
                    active_turn_id.0
                )),
            );
        }
        TurnSteerDecision::NotOwner => {
            let _ = send_rpc_error(
                ws,
                Some(id),
                crate::api::host_managed::external_turn_denied("turn/steer"),
            );
        }
        TurnSteerDecision::NotSteerable => {
            let _ = send_rpc_error(
                ws,
                Some(id),
                RpcError::invalid_request("the active turn does not accept steering"),
            );
        }
        TurnSteerDecision::NoActiveTurn => {
            if params.require_active {
                let _ = send_rpc_error(
                    ws,
                    Some(id),
                    RpcError::invalid_request("the expected turn is no longer active"),
                );
                return;
            }
            // Codex fallback (`handlers.rs:233-265`): no active turn — the
            // input is NOT dropped; it starts an ordinary turn through the
            // full `turn/start` admission path (scope re-validation,
            // runtime gate, occupied-race rejection, registry insert). The
            // accept payload is the steer shape: the NEW server-minted id
            // plus `steered: false`. A concurrent admission winning the
            // race surfaces the standard "a turn is already running"
            // rejection — the caller retries as a steer.
            let new_turn_id = TurnId::new();
            let start_params = TurnStartParams {
                session_id: params.session_id,
                turn_id: new_turn_id.clone(),
                input: params.input,
                media: Vec::new(),
                topic: None,
                rewrite_for: None,
                reasoning_effort: None,
                tool_context: None,
                live_video: false,
                origin: None,
            };
            let _ = handle_turn_start_with_accept(
                ws,
                state,
                ledger,
                contracts,
                active_turns,
                connection_turns,
                connection_profile_id,
                // Raw surface carries no routed profile; the session key /
                // connection scope dominate resolution (same stance as
                // `review/start` on this surface).
                None,
                features,
                id,
                start_params,
                json!({ "turn_id": new_turn_id, "steered": false }),
                None,
            )
            .await;
        }
    }
}

pub(super) async fn peer_synthesis_was_consumed(
    state: &AppState,
    continuation: &QueuedMasterContinuation,
    active: &HashMap<SessionKey, ActiveTurn>,
) -> bool {
    use crate::autonomy::agent_orchestrator::{
        PEER_FLEET_SYNTHESIS_EXTERNAL_KIND, PEER_FLEET_SYNTHESIS_META_PEER_COUNT,
        PEER_FLEET_SYNTHESIS_META_SLUGS,
    };
    if !matches!(&continuation.reason, MasterContinuationReason::External(kind) if kind == PEER_FLEET_SYNTHESIS_EXTERNAL_KIND)
    {
        return false;
    }
    let Some(runtime) =
        resolve_session_profile_runtime(state, Some(continuation.profile_id.as_str()))
    else {
        return false;
    };
    let root = runtime.data_dir.join("peers");
    let master = SessionKey(continuation.session_id.as_str().to_owned());
    let Some(slugs) = continuation.metadata.get(PEER_FLEET_SYNTHESIS_META_SLUGS) else {
        return false;
    };
    let slugs: std::collections::HashSet<_> = slugs.split(',').collect();
    if slugs.is_empty()
        || slugs.contains("")
        || continuation
            .metadata
            .get(PEER_FLEET_SYNTHESIS_META_PEER_COUNT)
            .and_then(|count| count.parse::<usize>().ok())
            != Some(slugs.len())
    {
        return false;
    }
    let Some(owned) = collect_owned_peer_results(&root, &master.0) else {
        return false;
    };
    // Do not retire a wake if the fleet has expanded with unseen work. The
    // exact requested peers below must still have authoritative ownership;
    // closed members are allowed only with the explicit owner-close marker.
    if owned.iter().any(|peer| !slugs.contains(peer.slug.as_str())) {
        return false;
    }
    let consumed = read_peer_consumption(&root, &master);
    for slug in slugs {
        let Some(dir) = staged_peer_dir(&root, slug) else {
            return false;
        };
        if peer_io::read_peer_file(&dir, "originator", peer_io::PEER_FILE_READ_CAP_SMALL)
            .is_none_or(|owner| owner.trim() != master.0)
        {
            return false;
        }
        if let Some(closed) =
            peer_io::read_peer_file(&dir, "closed", peer_io::PEER_FILE_READ_CAP_SMALL)
        {
            if closed.lines().next() == Some(master.0.as_str()) {
                continue;
            }
            return false;
        }
        let wire =
            peer_wire_registry().resolve(&peer_wire_key(continuation.profile_id.as_str(), slug));
        if let Some(turn) = wire.as_ref().and_then(|wire| active.get(wire))
            && !matches!(*turn.state.lock().await, TurnState::Terminal(_))
        {
            return false;
        }
        if default_agent_orchestrator().peer_has_inflight_send_input(
            continuation.profile_id.as_str(),
            slug,
            wire.as_ref(),
        ) || !peer_result_was_consumed(&root, slug, &consumed)
        {
            return false;
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn maybe_spawn_appui_master_continuation_runner(
    ws: &WsConnection,
    state: &Arc<AppState>,
    ledger: &Arc<UiProtocolLedger>,
    contracts: &Arc<UiProtocolContractStores>,
    active_turns: &SharedActiveTurns,
    connection_turns: &SharedConnectionTurns,
    // The PLAIN WIRE session id: the turn runs, the ledger/runtime resolve, and
    // the active-turn/connection bookkeeping key on this.
    session_id: SessionKey,
    // #1666 residue — the goal STORE identity (cwd-scoped for AppUI folders,
    // == `session_id` for loops / gateway sessions). The continuation queue,
    // the goal in-flight set, and the post-turn goal accountant all key on
    // THIS; a scoped goal enqueued its continuation under this key and must be
    // drained + charged under it. For unscoped targets it equals `session_id`,
    // so the loop/gateway path is byte-identical to before.
    goal_storage_key: SessionKey,
    profile_id: String,
    features: ConnectionUiFeatures,
) -> bool {
    let mut active = active_turns.lock().await;
    if turn_commit::publishing(state.server_runtime(), &session_id)
        || session_worktree::blocking_turns(&session_id)
        || snapshot_toggle::blocking_turns(state.server_runtime(), &session_id)
    {
        return false;
    }
    let occupied = match active.get(&session_id) {
        Some(existing) => {
            let existing_state = existing.state.lock().await;
            !matches!(*existing_state, TurnState::Terminal(_))
        }
        None => false,
    };
    if occupied {
        return false;
    }
    let turn_id = TurnId::new();
    // An old ingress socket may still tick after another request retired its
    // generation. It must not claim fresh work and later abort it at teardown.
    let Some(background_work) =
        contracts
            .background_work
            .admit(&session_id, &profile_id, &turn_id, ws.ingress_generation)
    else {
        return false;
    };
    let runtime_state = MasterContinuationRuntimeState::idle()
        .with_workflow_activities()
        .with_approval_pending(
            !contracts
                .approvals
                .pending_for_session(&session_id)
                .is_empty(),
        );
    // #2066 round 3 (codex fix 2) — ATOMIC drain-and-claim, the same
    // primitive the session actor uses: the in-flight claim and the pop
    // happen under ONE state lock, so this path can never pop a one-shot it
    // does not own. The round-2 shape (separate occupancy check → pop →
    // claim inside the spawned task) could pop an item, lose the claim race
    // to another dispatcher, and complete the popped item UNEXECUTED — for a
    // latched GoalWrapUp that meant permanently dropping the wrap-up
    // (`wrap_up_emitted` never re-mints on a budget_limited goal). A held
    // marker now drains NOTHING here (cross-subsystem occupancy, #1529,
    // subsumed: the claim check is inside the same lock as the pop), and the
    // returned guard travels into the spawned turn, released on every exit.
    let (mut drained, claim_guard) = default_agent_orchestrator()
        .drain_and_claim_ready_continuation_for_session(
            &goal_storage_key,
            &profile_id,
            runtime_state,
            1,
        );
    let Some(continuation) = drained.pop() else {
        // Nothing owned: nothing was popped, nothing to complete. The guard
        // (if any) drops here and releases immediately.
        return false;
    };
    let scheduler = default_agent_orchestrator();
    if let Err(reason) = crate::api::team_revocation::authorize_profile_workspace_run(
        state,
        &profile_id,
        &session_id,
    ) {
        tracing::info!(
            session_id = %session_id,
            profile_id = %profile_id,
            reason,
            "skipping queued continuation due to revoked or read-only team workspace grant"
        );
        scheduler.mark_continuation_completed(&continuation, Some(reason.to_owned()));
        return false;
    }
    let activity = match workflow_activity::PeerActivity::from_item(&continuation) {
        Ok(activity) => activity,
        Err(error) => {
            tracing::error!(%error, "invalid durable workflow activity");
            scheduler.mark_continuation_completed(
                &continuation,
                Some(format!("invalid_workflow_activity: {error}")),
            );
            return false;
        }
    };
    if let Some(activity) = &activity {
        let decision = resolve_session_profile_runtime(state, Some(&profile_id))
            .ok_or_else(|| eyre::eyre!("workflow profile unavailable"))
            .and_then(|runtime| {
                activity.preflight(
                    &workflow_activity::WorkflowDir {
                        runtime: state.server_runtime(),
                        path: &runtime.data_dir,
                    },
                    &continuation,
                    scheduler,
                )
            });
        match decision {
            Ok(None) => (),
            Ok(Some(reason)) => {
                scheduler.mark_continuation_completed(&continuation, Some(reason.to_owned()));
                drop(claim_guard);
                scheduler.signal_pending(&goal_storage_key, &profile_id);
                return false;
            }
            Err(error) => {
                tracing::error!(%error, "unable to reconcile durable workflow event");
                scheduler.reinsert_peer_continuation(continuation);
                return false;
            }
        }
    }
    if matches!(&continuation.reason, MasterContinuationReason::External(kind)
        if kind == crate::autonomy::agent_orchestrator::PEER_CHECKPOINT_HANDOFF_KIND)
    {
        let binding = continuation
            .metadata
            .get("envelope")
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .and_then(|envelope| {
                serde_json::from_value::<PeerCheckpointHandoff>(envelope["publication"].clone())
                    .ok()
            });
        let current = binding.as_ref().is_some_and(|binding| {
            binding.master == session_id
                && session_workspace_root_for_profile(
                    state.server_runtime(),
                    Some(&profile_id),
                    &session_id,
                )
                .as_ref()
                    == Some(&binding.workspace)
                && resolve_session_profile_runtime(state, Some(&profile_id))
                    .and_then(|runtime| {
                        staged_peer_dir(&runtime.data_dir.join("peers"), &binding.slug)
                    })
                    .and_then(|dir| {
                        PeerCheckpointHandoff::read(&dir, &profile_id, &binding.slug, None)
                    })
                    .as_ref()
                    == Some(binding)
        });
        if !current {
            scheduler.mark_continuation_completed(
                &continuation,
                Some("retired_peer_handoff_binding_changed".to_owned()),
            );
            return false;
        }
    }
    if peer_synthesis_was_consumed(state, &continuation, &active).await {
        default_agent_orchestrator().mark_continuation_completed(
            &continuation,
            Some("retired_peer_results_consumed_or_explicitly_closed".to_owned()),
        );
        return false;
    }

    // #436 FIX 5 — a peer retired via peer_close (durable `closed` marker) has
    // its continuation RETIRED, not reinserted: it was already popped by the
    // drain above, so tombstone it (record completed) so a restart never
    // replays it and it does not strand. A reopened closed peer IS the current
    // wire, so only the marker check catches an injection queued around the
    // close. No-op for non-peer targets (never "closed").
    if peer_target_is_closed(state, &session_id) {
        default_agent_orchestrator()
            .mark_continuation_completed(&continuation, Some("retired_peer_closed".to_owned()));
        return false;
    }
    // #436 P1 #4 — re-check peer freshness AFTER the pop (the pre-pop gate in
    // the global drain is stale under a concurrent reopen). If this peer wire
    // is no longer the slug's CURRENT registered wire, do NOT dispatch under
    // the obsolete wire: RE-INSERT the injection so a reopen's retarget re-homes
    // it (or the next tick redrains it once it is current again).
    if !peer_target_is_current_wire(&session_id) {
        default_agent_orchestrator().reinsert_peer_continuation(continuation);
        return false;
    }

    // KNOWN LIMITATION (#436, accepted — best-effort single-user delivery).
    // The freshness re-check above is NOT atomic with the dispatch below. A peer
    // close+reopen that lands in the window between that check and the turn
    // start can leave us dispatching under a wire that just went obsolete:
    // the injection is delivered to the closing session (lost to the freshly
    // reopened peer) or, if the process crashes mid-window before the turn's
    // durable record completes, replayed on restart (duplicated). Closing this
    // fully would require an atomic claim-and-dispatch spanning the wire
    // registry, the continuation scheduler, and the turn spawn — disproportionate
    // for a best-effort, single-user channel. An occasional lost/dup peer message
    // under a concurrent close-reopen race is within the delivery semantics
    // documented on `peer_send_input_authorized`. The window is small but NOT
    // instantaneous: after this check the dispatch below builds the turn params,
    // spawns the turn task (which awaits `start_rx`), briefly locks
    // `connection_turns` to register the turn, then sends on `start_tx` to release
    // it — a reopen interleaving anywhere in there is the race. It is narrow in
    // practice (a peer close+reopen must land against a ~2s drain cadence and a
    // multi-second human close+reopen) but nothing enforces a minimum gap, so it
    // is a real accepted edge, not an impossibility. (The dup-on-restart case
    // additionally requires a durable supervisor store; in pure in-memory serve
    // the same race can only drop, never dup.)

    // M15-F5 (#44), Codex P2: a scheduled loop fire (self-paced / fixed /
    // maintenance) or goal continuation reaches the runtime here, NOT through
    // the manual `loop/fire_now` RPC. Emit the `loop/fired` notification so
    // the scheduled fire is on the wire and in the ledger.
    if let Some(notification) = scheduled_loop_fired_notification(
        &session_id,
        &profile_id,
        &continuation.reason,
        continuation.loop_id.as_ref().map(|id| id.as_str()),
    ) {
        let _ = send_notification_durable(ws, ledger, notification);
    }
    // #1977 blocker 8 — emit `monitor/fired` when a monitor wake drains, so a
    // negotiated UI sees the event live (the capability filter gates it to
    // connections that requested `coding.monitor_runtime.v1`). The wake itself
    // is delivered by the continuation turn + notes injection regardless; this
    // is the UI-liveness signal.
    if let Some(notification) = monitor_fired_notification(&session_id, &profile_id, &continuation)
    {
        let _ = send_notification_durable(ws, ledger, notification);
    }

    // UPCR-2026-031: admitted from here until the registry insert below.
    let _admission = TurnAdmission::enter(state.server_runtime(), &session_id, &turn_id);
    let turn_state = Arc::new(TokioMutex::new(TurnState::Active));
    let (interrupt_tx, interrupt_rx) = mpsc::channel::<()>(1);
    let interrupt_tx = Arc::new(TokioMutex::new(Some(interrupt_tx)));
    let turn_state_for_task = turn_state.clone();
    let (start_tx, start_rx) = tokio::sync::oneshot::channel();
    // Continuation turns run the ordinary agent loop, so they are steerable
    // like any regular turn (codex steers every RegularTask).
    let steer_buffer: octos_agent::SharedSteerBuffer =
        Arc::new(octos_agent::SteerBuffer::default());
    let steer_buffer_for_turn = steer_buffer.clone();

    let ws_for_turn = ws.clone();
    let state_for_turn = state.clone();
    let ledger_for_turn = ledger.clone();
    let contracts_for_turn = contracts.clone();
    let params = TurnStartParams {
        session_id: session_id.clone(),
        turn_id: turn_id.clone(),
        input: vec![InputItem::Text {
            text: master_continuation_prompt(&continuation),
        }],
        media: Vec::new(),
        topic: None,
        rewrite_for: None,
        reasoning_effort: None,
        tool_context: None,
        live_video: false,
        origin: None,
    };
    let prompt = prompt_text(&params.input).unwrap_or_default();
    let routed_profile_id = Some(profile_id.clone());
    // #1128 codex P1 re-review #2: capture the loop_id (if any) BEFORE
    // we consume the continuation into the spawned task. The actual
    // self-paced rescheduling is now done INSIDE `run_standalone_turn`
    // where the per-session `SessionRuntime.sessions` manager is in
    // scope; an earlier shape read from `state.sessions` (AppState's
    // legacy session manager) and never saw the just-persisted
    // assistant reply, so self-paced loops fired through AppUI still
    // stopped after one fire.
    let loop_id_for_self_paced = match continuation.reason {
        MasterContinuationReason::LoopFire => continuation
            .loop_id
            .as_ref()
            .map(|id| id.as_str().to_owned()),
        _ => None,
    };
    // #1133 — when the master continuation runner is draining a
    // GoalContinue, capture the profile id BEFORE the spawn move so
    // `run_standalone_turn` can fold the post-turn token spend +
    // sentinel detection back into the goal record. Reasons other
    // than `GoalContinue` pass `None` (the post-accountant is a no-op
    // for them).
    let goal_context_for_appui = match continuation.reason {
        // #1695 — GoalWrapUp included: the wrap-up turn's tokens (easily
        // 100K+) must land in `tokens_used` on this path too. The gateway
        // session-actor accountant already charges wrap-up turns; without
        // this the two paths disagree and the WS wrap-up spend vanishes.
        MasterContinuationReason::GoalContinue | MasterContinuationReason::GoalWrapUp => {
            Some(GoalContinuationContext {
                profile_id: continuation.profile_id.as_str().to_owned(),
                // The continuation carries the cwd-scoped goal store key it was
                // enqueued under; the post-turn accountant must charge THAT
                // record, not the plain wire id.
                goal_session_key: SessionKey(continuation.session_id.as_str().to_owned()),
                bound_goal_id: continuation
                    .goal_id
                    .as_ref()
                    .map(|goal_id| goal_id.as_str().to_owned()),
                claim_generation: claim_guard.as_ref().map(|guard| guard.generation()),
            })
        }
        _ => None,
    };
    // #436 — a `peer_send_input` continuation's prompt is a real user turn:
    // persist it as a `UserMessage` (transcript + durable history) rather than
    // skipping it like a system-internal continuation. OLP-CTRL 回合 3: a
    // STEER continuation is likewise a real user turn (its prompt IS the
    // steer, a standalone role=user message body) — persist it the same way
    // so the steer lands as a UserMessage, never a prompt appendix.
    //
    // UPCR-2026-RF506E103: a workspace peer message is recorded too, as a row
    // attributed to the sending agent — a record of another agent's input,
    // never something this session's user typed. Without the row the reply it
    // caused has no visible cause, in the transcript or in later model context.
    let prompt_attribution = match &continuation.reason {
        MasterContinuationReason::External(kind) if kind == workspace_team::MESSAGE_KIND => Some(
            postturn_context_batch::PromptAttribution::workspace_peer_message(
                continuation
                    .metadata
                    .get("envelope")
                    .map(String::as_str)
                    .unwrap_or_default(),
            ),
        ),
        _ => None,
    };
    let persist_peer_input_prompt = prompt_attribution.is_some()
        || matches!(
            &continuation.reason,
            MasterContinuationReason::External(kind)
                if kind == crate::autonomy::agent_orchestrator::PEER_SEND_INPUT_EXTERNAL_KIND
                    || kind == crate::autonomy::agent_orchestrator::STEER_EXTERNAL_KIND
        );
    let requires_message_dispatch = persist_peer_input_prompt
        || matches!(
            &continuation.reason,
            MasterContinuationReason::External(kind) if kind == workspace_team::MESSAGE_KIND
                || kind == crate::autonomy::agent_orchestrator::PEER_CHECKPOINT_HANDOFF_KIND
                || kind == crate::autonomy::agent_orchestrator::CRON_FIRE_EXTERNAL_KIND
        );
    let cache_reservation = match reserve_peer_build_cache_turn(
        state,
        &session_id,
        &turn_id,
        &turn_state,
        routed_profile_id.as_deref(),
    ) {
        Ok(reservation) => reservation,
        Err(error) => {
            tracing::warn!(%error.message, "build-cache continuation admission refused");
            return false;
        }
    };
    // UPCR-2026-R4946304A (T-0241): same per-turn token contract as the
    // interactive turn-start path.
    let turn_cancel = tokio_util::sync::CancellationToken::new();
    let turn_cancel_for_agent = turn_cancel.clone();
    let wake_session = goal_storage_key.clone();
    let wake_profile = profile_id.clone();
    let handle = tokio::spawn(async move {
        let _cache_reservation = cache_reservation;
        if start_rx.await.is_err() {
            return;
        }
        let cron_admission =
            notification_rpc::start_cron_run(&state_for_turn, &params, &continuation);
        if cron_admission != Some(true) {
            *turn_state_for_task.lock().await = TurnState::Terminal(TerminalReason::Completed);
            if cron_admission.is_none() {
                default_agent_orchestrator().reinsert_peer_continuation(continuation);
            } else {
                default_agent_orchestrator().mark_continuation_completed(&continuation, None);
            }
            return;
        }
        let _notification_watch = notification_rpc::watch_continuation(
            &ws_for_turn,
            &state_for_turn,
            &ledger_for_turn,
            &contracts_for_turn,
            &params,
            &continuation,
        );
        info!(
            session = %params.session_id,
            continuation_id = continuation.id.as_u64(),
            reason = master_continuation_reason_name(&continuation.reason),
            "draining queued master continuation into AppUI turn runtime"
        );
        // #1140 codex P2 follow-up: stamp the goal's
        // `last_continued_at_ms` AT DISPATCH so the scheduler tick
        // (which can fire every ~2s) doesn't re-select this goal
        // while the turn is still in flight. We use
        // `record_goal_dispatch_timestamp_only` which ONLY touches
        // the timestamp — counter increments are reserved for the
        // post-turn `record_goal_turn` call below (which runs with
        // real token usage).
        //
        // #1140 codex P2 re-review #3/#4: the in-flight claim keeps
        // `due_loop_targets`'s goal sweep + the enqueue paths off this
        // session until the post-turn accountant finishes, and the RAII
        // guard clears it on every exit (abort, early terminal, panic).
        //
        // #2066 round 3 (codex fix 2) — the claim is no longer taken here:
        // it was taken ATOMICALLY WITH THE POP by
        // `drain_and_claim_ready_continuation_for_session` and travels into
        // this task. Claim-failure therefore pops nothing and completes
        // nothing (the round-2 try-claim-in-task shape popped first and
        // completed the item UNEXECUTED on claim failure — permanently
        // dropping a latched GoalWrapUp). Held for EVERY continuation
        // reason, matching the session actor's claim semantics.
        //
        // The post-claim goal RECHECK stays: with the claim held, a
        // gone/mismatched goal is genuinely cleared/replaced (not a racing
        // dispatcher), so completing the popped item is correct — launching
        // the drained prompt would run a turn for a deleted goal. The abort
        // stamps the internal turn slot Terminal (no wire event was emitted
        // for this turn yet — the client never saw it) so the session's
        // `active_turns` slot frees for the next dispatch.
        let _in_flight_guard = claim_guard;
        if let Some(ref ctx) = goal_context_for_appui {
            let session_key = SessionKey(continuation.session_id.as_str().to_owned());
            if !default_agent_orchestrator().goal_dispatch_target_matches(
                &session_key,
                &ctx.profile_id,
                ctx.bound_goal_id.as_deref(),
            ) {
                info!(
                    session = %params.session_id,
                    continuation_id = continuation.id.as_u64(),
                    "goal was cleared/replaced between drain and launch; \
                     aborting this turn"
                );
                *turn_state_for_task.lock().await = TurnState::Terminal(TerminalReason::Completed);
                default_agent_orchestrator().mark_continuation_completed(
                    &continuation,
                    Some("goal_removed_before_launch".to_owned()),
                );
                // The claim guard drops here, releasing the slot.
                return;
            }
            default_agent_orchestrator()
                .record_goal_dispatch_timestamp_only(&session_key, &ctx.profile_id);
        }
        // #436 P1 #2 — for a peer_send_input injection, track whether the turn
        // actually dispatched the agent, so an UNDELIVERED injection (e.g. a
        // failed `TurnStarted`) is NOT marked completed and stays durable for
        // retry/replay. `None` for every other continuation kind (unchanged).
        let turn_dispatched = requires_message_dispatch
            .then(|| std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)));
        let physical_turn = params.turn_id.0.to_string();
        let cron_spend_ctx = matches!(
            &continuation.reason,
            MasterContinuationReason::External(kind)
                if kind == crate::autonomy::agent_orchestrator::CRON_FIRE_EXTERNAL_KIND
        )
        .then(|| {
            continuation
                .metadata
                .get(crate::autonomy::agent_orchestrator::CRON_FIRE_META_JOB_ID)
                .map(|jid| (jid.clone(), continuation.profile_id.as_str().to_owned()))
        })
        .flatten();
        let turn_fut = run_standalone_turn(
            Arc::new(ws_for_turn),
            state_for_turn,
            ledger_for_turn,
            contracts_for_turn,
            background_work,
            features,
            params,
            prompt,
            None,
            routed_profile_id,
            None,
            turn_state_for_task.clone(),
            interrupt_rx,
            Some(steer_buffer_for_turn),
            true,
            loop_id_for_self_paced,
            goal_context_for_appui,
            // #1650 — master continuations carry their accounting via
            // `goal_context` (a `GoalContinue` charges through
            // `record_goal_turn`); the interactive binding is never used.
            None,
            // #436 — persist a peer_send_input injection as a UserMessage.
            persist_peer_input_prompt,
            prompt_attribution,
            turn_dispatched.clone(),
            // OLP-CTRL 回合 4 (消费权归一): only a STEER continuation's
            // turn may consume the reviewer-notes sidecar.
            matches!(
                &continuation.reason,
                MasterContinuationReason::External(kind)
                    if kind == crate::autonomy::agent_orchestrator::STEER_EXTERNAL_KIND
            ),
            // #8c ② — thread the exact steer line for per-line consumption.
            if matches!(
                &continuation.reason,
                MasterContinuationReason::External(kind)
                    if kind == crate::autonomy::agent_orchestrator::STEER_EXTERNAL_KIND
            ) {
                let ts = continuation
                    .metadata
                    .get(crate::autonomy::agent_orchestrator::STEER_META_ENQUEUED_TS)
                    .cloned()
                    .unwrap_or_else(|| "0".to_owned());
                let text = continuation
                    .metadata
                    .get(crate::autonomy::agent_orchestrator::STEER_META_TEXT)
                    .cloned()
                    .unwrap_or_default();
                Some((ts, text))
            } else {
                None
            },
            turn_cancel_for_agent,
            // The files a `peer_send_input` message's task declared.
            continuation
                .metadata
                .get(crate::autonomy::agent_orchestrator::PEER_SEND_INPUT_META_INPUTS)
                .cloned(),
            continuation.metadata.contains_key("cron_mailbox"),
        );
        crate::api::team_spend::with_cron_job_context(cron_spend_ctx, turn_fut).await;
        // #436 P1 #2 — keep an undelivered peer injection durable; every other
        // continuation keeps its unconditional completion. `None` (non-peer)
        // counts as dispatched so the rule is a no-op there.
        let agent_dispatched = turn_dispatched
            .as_ref()
            .is_none_or(|flag| flag.load(std::sync::atomic::Ordering::Acquire));
        let workflow_interrupted = activity.is_some()
            && matches!(
                *turn_state_for_task.lock().await,
                TurnState::Terminal(TerminalReason::Interrupted) | TurnState::Interrupting { .. }
            );
        if workflow_interrupted
            || continuation_may_complete(requires_message_dispatch, agent_dispatched)
        {
            if let Some(activity) = activity {
                use octos_workflows::activity::WorkerExit;
                let exit = match *turn_state_for_task.lock().await {
                    TurnState::Terminal(TerminalReason::Completed) => WorkerExit::Returned,
                    TurnState::Terminal(TerminalReason::Interrupted)
                    | TurnState::Interrupting { .. } => WorkerExit::Interrupted,
                    _ => WorkerExit::Failed,
                };
                let returned = workflow_activity::WorkerReturn {
                    exit,
                    turn_id: physical_turn,
                };
                match activity.record_exit(&continuation, scheduler, &returned) {
                    Ok(()) => scheduler.mark_continuation_completed(
                        &continuation,
                        Some("workflow_worker_exit_durable".into()),
                    ),
                    Err(error) => {
                        tracing::error!(%error, "unable to persist workflow worker exit");
                        let mut pending = continuation;
                        pending.metadata.insert(
                            workflow_activity::UNSAVED_EXIT.into(),
                            serde_json::to_string(&returned).expect("worker exit serializes"),
                        );
                        scheduler.reinsert_peer_continuation(pending);
                    }
                }
                drop(_in_flight_guard);
                scheduler.signal_pending(&wake_session, &wake_profile);
                return;
            }
            default_agent_orchestrator().mark_continuation_completed(
                &continuation,
                Some("processed_by_appui_turn_runtime".to_owned()),
            );
        } else {
            // #436 P1 #2 — the injection never reached the agent (e.g. a failed
            // `TurnStarted`). Keep the durable record AND re-insert it so it is
            // retried LIVE on the next tick (and re-homed by a reopen's
            // retarget) — not stranded until a server restart's durable replay.
            tracing::warn!(
                continuation_id = continuation.id.as_u64(),
                "peer_send_input turn did not dispatch the agent; re-queuing the \
                 injection for live retry"
            );
            default_agent_orchestrator().reinsert_peer_continuation(continuation);
        }
        drop(_in_flight_guard);
        if agent_dispatched {
            scheduler.signal_pending(&wake_session, &wake_profile);
        }
    });

    btw_live_draft_clear(state.server_runtime(), &session_id, &turn_id);
    active.insert(
        session_id.clone(),
        ActiveTurn {
            store: ledger.storage_session_id(&session_id),
            dispatched_prompt: None,
            turn_id: turn_id.clone(),
            profile_id: profile_id.clone(),
            state: turn_state.clone(),
            interrupt_tx,
            steer: Some(steer_buffer),
            abort: handle.abort_handle(),
            turn_cancel: turn_cancel.clone(),
            owner: None,
        },
    );
    drop(active);

    connection_turns.lock().await.insert(
        session_id,
        ConnectionTurn {
            turn_id: turn_id.clone(),
            state: turn_state.clone(),
            finished: async move {
                let _ = handle.await;
            }
            .boxed()
            .shared(),
        },
    );
    let _ = start_tx.send(());
    true
}

/// #436 P1 #2 — decide whether THIS connection's per-connection continuation
/// drain may run a due target. A peer session's turn streams live deltas
/// EPHEMERALLY to the running connection's socket, so a non-owning same-profile
/// connection (e.g. the master) draining a peer continuation would render the
/// peer's turn on the WRONG client. Restrict a peer target to the connection
/// that has the peer session open; a peer whose client is elsewhere or
/// disconnected is left for its OWN connection or the connection-independent
/// global drain (detached socket → delivered via the peer's durable session
/// forwarder). Non-peer targets (goal/loop/child) are unchanged — any
/// same-profile connection may drain them, as before.
pub(super) fn peer_target_deliverable_on_connection(
    wire_key: &SessionKey,
    open_sessions: &std::collections::HashSet<SessionKey>,
) -> bool {
    let is_peer = wire_key
        .topic()
        .is_some_and(|topic| topic.starts_with("peer-"));
    !is_peer || open_sessions.contains(wire_key)
}

/// #436 P1 #3 — a peer continuation is only run by the connection-independent
/// global drain when its target session is the slug's CURRENT registered wire.
/// A closed peer (evicted from the registry) or an obsolete wire (superseded by
/// a reopen the global drain raced) is skipped, so the injection is never run
/// under a dead/obsolete session — it is re-homed and delivered when the peer
/// reopens. Non-peer targets always pass.
pub(super) fn peer_target_is_current_wire(wire_key: &SessionKey) -> bool {
    let Some((profile_id, slug)) = peer_slug_and_profile(wire_key) else {
        return true;
    };
    peer_wire_registry()
        .resolve(&peer_wire_key(profile_id, slug))
        .as_ref()
        == Some(wire_key)
}

/// #436 — a peer retired via `peer_close` must never be dispatched, even for an
/// injection queued just before the close and re-homed onto the reopened wire:
/// `peer_target_is_current_wire` sees only the registry (a reopened peer IS
/// current), not the durable `closed` marker. This checks the marker so a
/// closed peer's continuation is RETIRED by the drain gates (FIX 5 — popped +
/// tombstoned, never reinserted), so it cannot strand. Non-peer (goal/loop)
/// targets and unresolvable profiles are never "closed".
pub(super) fn peer_target_is_closed(state: &Arc<AppState>, wire_key: &SessionKey) -> bool {
    let Some((profile_id, slug)) = peer_slug_and_profile(wire_key) else {
        return false;
    };
    resolve_session_profile_runtime(state, Some(profile_id))
        .is_some_and(|runtime| peer_is_closed(&runtime.data_dir.join("peers"), slug))
}

/// #436 P1 #2 — decide whether a drained continuation may be marked completed.
/// A `peer_send_input` injection that did NOT dispatch the agent (its turn
/// aborted before processing — e.g. a failed `TurnStarted` delivery) must stay
/// durable for retry/replay, so it is NOT completed. Every other continuation
/// (and a peer injection that DID dispatch) completes normally.
pub(super) fn continuation_may_complete(is_peer_injection: bool, agent_dispatched: bool) -> bool {
    !is_peer_injection || agent_dispatched
}

// The drain needs the dispatch stores, turn registries, this connection's
// open-session set, and negotiated features as separate inputs — a flat
// per-request dependency list, not a missing struct.
#[allow(clippy::too_many_arguments)]
pub(super) async fn drain_appui_due_master_continuations(
    ready_target: Option<(SessionKey, String)>,
    ws: &WsConnection,
    state: &Arc<AppState>,
    ledger: &Arc<UiProtocolLedger>,
    contracts: &Arc<UiProtocolContractStores>,
    active_turns: &SharedActiveTurns,
    connection_turns: &SharedConnectionTurns,
    profile_filter: Option<&str>,
    // #436 P1 #2 — the sessions THIS connection has open (live_forwarders
    // snapshot); a peer continuation is only drained here when its session is
    // in this set, so its live output reaches the peer's own client.
    open_sessions: &std::collections::HashSet<SessionKey>,
    restrict_to_open_sessions: bool,
    features: ConnectionUiFeatures,
) {
    let orchestrator = default_agent_orchestrator();
    let targets = match ready_target {
        Some((key, profile)) if profile_filter.is_none_or(|p| p == profile) => vec![(key, profile)],
        Some(_) => return,
        None => orchestrator.due_loop_targets(profile_filter, 8),
    };
    for (storage_key, profile_id) in targets {
        // #1666 residue — a scoped goal target fires only for the currently
        // active folder of its wire id (a backgrounded folder's goal is
        // skipped until it is re-opened), so a stale-cwd continuation can never
        // run against the wrong workspace. Unscoped targets (loops, gateway)
        // always pass. The turn dispatches on the plain WIRE id while the goal
        // record/queue/accountant stay on the scoped `storage_key`.
        if !orchestrator.goal_target_is_dispatchable(&storage_key) {
            continue;
        }
        let wire_key = wire_key_from_goal_key(&storage_key);
        if restrict_to_open_sessions && !open_sessions.contains(&wire_key) {
            continue;
        }
        // #436 P1 #2 — never run another client's peer turn on this connection.
        let is_workspace_member = resolve_session_profile_runtime(state, Some(&profile_id))
            .and_then(|runtime| {
                session_workspace_root_for_profile(
                    state.server_runtime(),
                    Some(&profile_id),
                    &wire_key,
                )
                .and_then(|workspace| {
                    state
                        .ui_protocol
                        .workspace_teams
                        .get(&runtime.data_dir, &workspace, &wire_key)
                        .ok()
                })
            })
            .is_some();
        if (is_workspace_member && !open_sessions.contains(&wire_key))
            || !peer_target_deliverable_on_connection(&wire_key, open_sessions)
        {
            continue;
        }
        let _ = maybe_spawn_appui_master_continuation_runner(
            ws,
            state,
            ledger,
            contracts,
            active_turns,
            connection_turns,
            wire_key,
            storage_key,
            profile_id,
            features,
        )
        .await;
    }
}

/// The `turn/start` collision refusal, typed.
///
/// Two UI Protocol clients (the TUI and the browser client) can attach to one
/// `octos serve` and open the SAME session; the process-global active-turn
/// registry admits only one turn per session and the loser lands here. The
/// human message is FROZEN — existing clients and tests match on it verbatim
/// — so the machine-readable half rides in `data`, reusing the same
/// `kind: "turn_in_progress"` discriminator the `session/rollback` guard
/// already emits rather than inventing a second vocabulary word for the same
/// condition. `turn_id` names the turn that actually holds the session, so a
/// client can address it (`turn/interrupt`, or just "the other window is busy
/// on turn X") instead of guessing.
///
/// `octos serve --host-managed` (UPCR-2026-036): an external connection gets
/// the refusal without `turn_id`. The session it collided with may be the
/// host's, and a host turn's id is not the external client's to address.
pub(super) fn turn_in_progress_refusal(running_turn_id: Option<&TurnId>) -> RpcError {
    let data = match running_turn_id {
        Some(turn_id) => json!({ "kind": "turn_in_progress", "turn_id": turn_id }),
        None => json!({ "kind": "turn_in_progress" }),
    };
    RpcError::invalid_request("a turn is already running for this session").with_data(data)
}

/// `data.kind` of a `turn/start` refused because its client-chosen `turn_id`
/// names a turn still running in another session (`octos serve
/// --host-managed`, UPCR-2026-036).
pub(crate) const TURN_ID_IN_USE: &str = "turn_id_in_use";

/// Why a turn admission (`turn/start`, `review/start`) was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum TurnAdmissionRefusal {
    /// The session already runs this turn.
    Occupied(TurnId),
    /// The turn id is live in another session.
    TurnIdInUse,
    PublishingLocalCommit,
    WorktreeTransitionInProgress,
    SnapshotConfigureInProgress,
}

impl TurnAdmissionRefusal {
    pub(super) fn into_error(self, external: bool) -> RpcError {
        match self {
            Self::PublishingLocalCommit => {
                RpcError::invalid_request("A local commit is being reviewed or published")
                    .with_data(json!({"kind":"turn_commit_in_progress"}))
            }
            Self::WorktreeTransitionInProgress => {
                RpcError::invalid_request("A session worktree handoff or cleanup is in progress")
                    .with_data(json!({"kind":"worktree_transition_in_progress"}))
            }
            Self::SnapshotConfigureInProgress => RpcError::invalid_request(
                "Workspace snapshots are being configured; wait for initial snapshot to finish",
            )
            .with_data(json!({"kind":"snapshot_configure_in_progress"})),
            Self::Occupied(running) => turn_in_progress_refusal((!external).then_some(&running)),
            Self::TurnIdInUse => RpcError::invalid_request(
                "turn_id is already in use by a running turn; choose a fresh turn_id",
            )
            .with_data(json!({ "kind": TURN_ID_IN_USE })),
        }
    }
}

/// Decide a turn admission under the active-turn registry lock. A session
/// holds one live (non-`Terminal`) turn. With `unique_turn_ids` (`octos serve
/// --host-managed`) a live turn id also may not be reused in ANY session:
/// client-chosen ids are not unique, and a reused id must never make one
/// client's turn look like another's.
pub(super) async fn turn_admission_refusal(
    runtime: &ServerRuntime,
    active: &HashMap<SessionKey, ActiveTurn>,
    session_id: &SessionKey,
    turn_id: &TurnId,
    unique_turn_ids: bool,
) -> Option<TurnAdmissionRefusal> {
    if turn_commit::publishing(runtime, session_id) {
        return Some(TurnAdmissionRefusal::PublishingLocalCommit);
    }
    if session_worktree::blocking_turns(session_id) {
        return Some(TurnAdmissionRefusal::WorktreeTransitionInProgress);
    }
    if snapshot_toggle::blocking_turns(runtime, session_id) {
        return Some(TurnAdmissionRefusal::SnapshotConfigureInProgress);
    }
    if let Some(existing) = active.get(session_id) {
        let existing_state = existing.state.lock().await;
        // T-0241: an entry whose turn was CLAIMED by the connection-abort
        // path (`Interrupting` with origin `ConnectionClosed`) is being torn
        // down on a dead transport — its graceful wind-down (tool grace +
        // persist, up to seconds) must not block the next `turn/start` with
        // `turn_in_progress`. The entry STAYS reserved (cleanup keeps its
        // `registered.matches` identity guard, so a reused id can never
        // hijack a newer turn); admission simply replaces it. A client-
        // visible interrupt (`turn/interrupt`) keeps the old refusal so the
        // interrupt ack semantics are unchanged.
        let replaceable = matches!(*existing_state, TurnState::Terminal(_))
            || matches!(
                &*existing_state,
                TurnState::Interrupting {
                    origin: InterruptOrigin::ConnectionClosed,
                    ..
                }
            );
        if !replaceable {
            return Some(TurnAdmissionRefusal::Occupied(existing.turn_id.clone()));
        }
    }
    if unique_turn_ids {
        for (other_session, other) in active {
            if other_session == session_id || other.turn_id != *turn_id {
                continue;
            }
            if !matches!(*other.state.lock().await, TurnState::Terminal(_)) {
                return Some(TurnAdmissionRefusal::TurnIdInUse);
            }
        }
    }
    None
}

/// Snapshot of sessions that currently have an in-flight (non-terminal) turn in
/// the process-global active-turns registry. One lock acquisition; used to feed
/// the whole-job orchestration status without re-locking per session.
/// T-0988: does `session_id` have an in-flight turn? Public sibling of
/// [`active_turn_sessions`] that hides the private entry type.
pub(crate) async fn session_has_active_turn(state: &AppState, session_id: &SessionKey) -> bool {
    active_turn_sessions(&state.server_runtime().active_turns)
        .await
        .contains(session_id)
}

pub(super) async fn active_turn_sessions(
    active_turns: &SharedActiveTurns,
) -> std::collections::HashSet<SessionKey> {
    let mut sessions = std::collections::HashSet::new();
    let active = active_turns.lock().await;
    for (session_id, turn) in active.iter() {
        if !matches!(&*turn.state.lock().await, TurnState::Terminal(_)) {
            sessions.insert(session_id.clone());
        }
    }
    sessions
}

/// Compute + emit `session/orchestration` updates for the whole-job indicator.
///
/// The "active orchestration" set is the union of: sessions with an in-flight
/// turn, sessions with a non-terminal sub-agent, and sessions with a queued
/// master continuation. For each such session we emit a status carrying
/// `active:true` + counts + a coarse phase; a session that drops out of the set
/// gets one final `active:false`. Emissions are deduped per connection via
/// `last` (only changes go on the wire). The client keeps its job indicator
/// live across the sub-agent-complete → master-re-entry gap because such a
/// session stays in the set (pending continuation) even with no running turn.
pub(super) async fn emit_session_orchestration_updates(
    ws: &WsConnection,
    ledger: &Arc<UiProtocolLedger>,
    active_turns: &SharedActiveTurns,
    last: &mut std::collections::HashMap<SessionKey, SessionOrchestrationEvent>,
) {
    // Scope to THIS connection's open/subscribed sessions so we don't (a) emit
    // another profile's session status to a connection that never opened it
    // (cross-profile leak) or (b) have every connection re-emit for every active
    // session (the redundant N× the per-connection design otherwise produces).
    // A session enters `live_forwarders` only via a scope-validated
    // `session/open`, so this is the connection's authorized session set.
    let subscribed: std::collections::HashSet<SessionKey> = ws.open_wire_ids();
    if subscribed.is_empty() {
        // Still drain `last` to idle so a connection that closed its sessions
        // doesn't leave a stale active indicator on its own dedup map.
        last.clear();
        return;
    }
    let turn_sessions = active_turn_sessions(active_turns).await;
    let orchestrator = default_agent_orchestrator();
    let mut candidates = orchestrator.sessions_with_active_orchestration();
    candidates.extend(turn_sessions.iter().cloned());
    candidates
        .retain(|session_id| subscribed.contains(session_id) && !ledger.ambiguous(session_id));

    let mut current: std::collections::HashMap<SessionKey, SessionOrchestrationEvent> =
        std::collections::HashMap::new();
    for session_id in &candidates {
        let (running_agents, pending_continuations) =
            orchestrator.session_orchestration_counts(session_id);
        let turn_active = turn_sessions.contains(session_id);
        // A candidate is here because at least one of these holds; if a stale
        // continuation cleared between set-build and count, skip it.
        if !turn_active && running_agents == 0 && pending_continuations == 0 {
            continue;
        }
        let phase = if turn_active && running_agents > 0 {
            "orchestrating"
        } else if turn_active {
            "working"
        } else if pending_continuations > 0 {
            "re-entering"
        } else {
            "orchestrating"
        };
        current.insert(
            session_id.clone(),
            SessionOrchestrationEvent {
                session_id: session_id.clone(),
                active: true,
                running_agents,
                pending_continuations,
                phase: Some(phase.to_owned()),
            },
        );
    }

    // Sessions that just went idle: emit one terminal active:false.
    for (session_id, previous) in last.iter() {
        if previous.active && !current.contains_key(session_id) {
            let _ = send_notification_durable(
                ws,
                ledger,
                UiNotification::SessionOrchestration(SessionOrchestrationEvent {
                    session_id: session_id.clone(),
                    active: false,
                    running_agents: 0,
                    pending_continuations: 0,
                    phase: None,
                }),
            );
        }
    }
    // New / changed active sessions.
    for (session_id, event) in &current {
        if last.get(session_id) != Some(event) {
            let _ = send_notification_durable(
                ws,
                ledger,
                UiNotification::SessionOrchestration(event.clone()),
            );
        }
    }
    *last = current;
}

/// #2019 — bound on the human-sink queue. Producers (`try_send`) never block:
/// a full queue drops the event, bumps a metric, and logs. Generous enough
/// that only a genuinely pathological burst reaches it, and the per-origin cap
/// in `autonomy::human_events` already emits a VISIBLE marker long before.
pub(super) const BACKGROUND_ACTIVITY_QUEUE_CAPACITY: usize = 512;

/// #2019 — install the process-global HUMAN sink for background events that
/// today only wake the model, and spawn its drain task.
///
/// Monitor event lines (#1977) and claimed fleet outbox events already exist,
/// are already durable, and already have producers — with exactly ONE
/// consumer, the model. This adds the second consumer, the user, WITHOUT
/// touching how or when the model is woken.
///
/// Shape:
/// - Producers call the sync, non-blocking
///   [`crate::autonomy::human_events::emit_background_activity`], which caps
///   per origin and hands the event to the installed sink.
/// - The sink is a bounded-channel `try_send`. A full queue DROPS and logs; it
///   must never stall a watcher task or the outbox consumer.
/// - The drain task appends each event to the durable per-session ledger via
///   [`send_notification_durable`] over a DETACHED connection, mirroring
///   `PeerStaged`. The append (ring + disk + `publish_live`) is
///   connection-independent, so a client disconnected mid-loop replays the
///   stream by cursor on reconnect instead of losing its middle; connected
///   clients receive it on their session's live forwarder, which applies their
///   own `event.background_activity.v1` capability filter.
///
/// Nothing here is routed back into model context.
pub fn spawn_background_activity_sink(state: Arc<AppState>) {
    let (tx, mut rx) = mpsc::channel::<octos_ui_protocol::ui_protocol::BackgroundActivityEvent>(
        BACKGROUND_ACTIVITY_QUEUE_CAPACITY,
    );
    // Best-effort, non-blocking producer side. `try_send` is the whole
    // contract: a producer must never await, block, or fail on the human sink.
    crate::autonomy::human_events::set_background_activity_sink(std::sync::Arc::new(
        move |event: octos_ui_protocol::ui_protocol::BackgroundActivityEvent| {
            if let Err(err) = tx.try_send(event) {
                metrics::counter!("ws.background_activity.drop").increment(1);
                tracing::debug!(
                    target: "octos::ui_protocol::ws",
                    reason = %err,
                    "background activity dropped: human sink queue full or closed"
                );
                // #2021 — a drop must leave a VISIBLE, DURABLE gap. The producer
                // only increments an in-memory counter (no IO); the DRAIN
                // persists it below, so slow storage never stalls the emitter
                // and drops noted before the ledger exists are still counted.
                crate::autonomy::human_events::note_human_sink_drop(err.into_inner());
            }
        },
    ));
    tokio::spawn(async move {
        // Detached connection: there is no live peer. Outbound frames are
        // discarded by a drain task (the durable record is the ledger); keep
        // the receiver alive so sends never backpressure-fail.
        let (writer_tx, mut writer_rx) = mpsc::channel::<WsMessage>(WS_WRITER_CHANNEL_CAPACITY);
        tokio::spawn(async move { while writer_rx.recv().await.is_some() {} });
        let ws = WsConnection::new_with_runtime(writer_tx, state.server_runtime().clone());
        let ledger = event_ledger(&state).await;
        info!("background activity human sink started (#2019)");
        // Persist buffered drop markers after every drained event AND on a
        // timer (a fully idle stream still gets its gap recorded). A session's
        // count is cleared only after its marker append succeeded.
        let mut flush_tick = tokio::time::interval(std::time::Duration::from_secs(5));
        loop {
            tokio::select! {
                event = rx.recv() => {
                    match event {
                        Some(event) => {
                            let _ = send_notification_durable(
                                &ws,
                                &ledger,
                                UiNotification::BackgroundActivity(event),
                            );
                        }
                        None => {
                            crate::autonomy::human_events::flush_human_sink_drops(&ledger, std::time::Instant::now());
                            return;
                        }
                    }
                }
                _ = flush_tick.tick() => {}
            }
            crate::autonomy::human_events::flush_human_sink_drops(
                &ledger,
                std::time::Instant::now(),
            );
        }
    });
}

/// #2080 — install the process-global `monitor/expired` sink and spawn its
/// drain task. The producers (the reconcile sweep's expiry pass and the
/// watcher's own deadline report, both in
/// [`crate::autonomy::agent_orchestrator`]) run connection-independently, so
/// — exactly like the `background/activity` human sink above — the sink is a
/// bounded-channel `try_send` and the drain appends each event to the durable
/// per-session ledger via [`send_notification_durable`] over a DETACHED
/// connection. Connected clients receive the frame on their session's live
/// forwarder; disconnected clients replay it by cursor on reconnect. Both
/// boundaries apply the receiver's own `coding.monitor_runtime.v1` capability
/// gate and profile-scope filter.
pub fn spawn_monitor_expired_sink(state: Arc<AppState>) {
    let (tx, mut rx) = mpsc::channel::<octos_ui_protocol::ui_protocol::MonitorExpiredEvent>(
        BACKGROUND_ACTIVITY_QUEUE_CAPACITY,
    );
    // Best-effort, non-blocking producer side — one caller is a watcher task.
    crate::autonomy::agent_orchestrator::set_monitor_expired_sink(std::sync::Arc::new(
        move |event: octos_ui_protocol::ui_protocol::MonitorExpiredEvent| {
            if let Err(err) = tx.try_send(event) {
                metrics::counter!("ws.monitor_expired.drop").increment(1);
                tracing::debug!(
                    target: "octos::ui_protocol::ws",
                    reason = %err,
                    "monitor/expired dropped: sink queue full or closed"
                );
            }
        },
    ));
    tokio::spawn(async move {
        // Detached connection: there is no live peer. Outbound frames are
        // discarded by a drain task (the durable record is the ledger); keep
        // the receiver alive so sends never backpressure-fail.
        let (writer_tx, mut writer_rx) = mpsc::channel::<WsMessage>(WS_WRITER_CHANNEL_CAPACITY);
        tokio::spawn(async move { while writer_rx.recv().await.is_some() {} });
        let ws = WsConnection::new_with_runtime(writer_tx, state.server_runtime().clone());
        let ledger = event_ledger(&state).await;
        info!("monitor/expired sink started (#2080)");
        while let Some(event) = rx.recv().await {
            let _ = send_notification_durable(&ws, &ledger, UiNotification::MonitorExpired(event));
        }
    });
}

/// Cadence for the server-level (connection-independent) master-continuation
/// drain. Deliberately slower than the per-connection `appui_continuation_tick`
/// (2s) so a live ws/stdio client almost always wins the race and renders the
/// re-entry turn on its own connection; this loop is the safety net that drains
/// queued continuations when NO client is connected.
pub(super) const GLOBAL_MASTER_CONTINUATION_DRAIN_INTERVAL_SECS: u64 = 5;

/// Spawn a server-level background task that drains due master continuations
/// regardless of whether any ws/stdio client is connected.
///
/// The AppUI re-entry path (`appui_continuation_tick` ->
/// `drain_appui_due_master_continuations`) runs ONLY inside a live connection's
/// handler loop. So when a sub-agent finishes while the user's TUI is
/// disconnected — or after a serve restart re-loads the persisted queue — the
/// `ChildCompleted` / `ScatterJoinComplete` / `GoalContinue` / `LoopFire`
/// continuation sits in the scheduler with nothing to drain it until a client
/// reconnects. This loop closes that gap (mini5 soak gap #1).
///
/// It reuses the exact same drain primitive as the per-connection tick and
/// shares the process-global `active_turns_registry()`, so the scheduler's
/// atomic pop + the per-session active-turn guard prevent any double-run when a
/// client IS connected: whoever pops the continuation first wins, the other
/// side finds it gone / the session occupied. Turn events persist to the
/// durable ledger, so connected clients receive them live via their session's
/// live forwarder and disconnected clients replay them on reconnect.
///
/// `profile_filter = None` so it sweeps every profile (each per-connection tick
/// scopes to its own profile; the safety net must cover all of them).
pub fn spawn_global_master_continuation_drain(state: Arc<AppState>) {
    tokio::spawn(async move {
        // Detached connection: there is no live peer. Outbound frames are
        // discarded by a drain task (the durable record is the ledger); keep
        // the receiver alive so sends never backpressure-fail and mark the
        // connection dead.
        let (writer_tx, mut writer_rx) = mpsc::channel::<WsMessage>(WS_WRITER_CHANNEL_CAPACITY);
        tokio::spawn(async move { while writer_rx.recv().await.is_some() {} });
        let ws = WsConnection::new_with_runtime(writer_tx, state.server_runtime().clone());
        let active_turns = Arc::clone(&state.server_runtime().active_turns);
        let connection_turns: SharedConnectionTurns =
            Arc::new(tokio::sync::Mutex::new(HashMap::new()));
        let contracts = Arc::clone(&state.server_runtime().contracts);
        let ledger = event_ledger(&state).await;
        let features = ConnectionUiFeatures::stdio_defaults();
        let mut last_empty_warn_ms: i64 = 0;
        let mut tick = tokio::time::interval(Duration::from_secs(
            GLOBAL_MASTER_CONTINUATION_DRAIN_INTERVAL_SECS,
        ));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // First tick fires immediately; skip it so we don't race the serve's
        // own startup wiring before any session can exist.
        tick.tick().await;
        info!(
            interval_secs = GLOBAL_MASTER_CONTINUATION_DRAIN_INTERVAL_SECS,
            "global master-continuation drain loop started (connection-independent)"
        );
        loop {
            tick.tick().await;

            // #1977 — MonitorRuntime reconcile pass. This is BOTH the boot
            // re-arm (the first tick after a serve restart spawns a fresh
            // watcher for every persisted `active` monitor — the loop
            // boot-re-arm precedent, #1879) AND the self-heal (a watcher
            // whose task died is respawned; a paused/expired/deleted
            // monitor's watcher is torn down). It also expires overdue
            // non-persistent monitors with a durable note. Pure convergence,
            // so running it every tick is idempotent. The child PROCESS never
            // survives a restart — only the spec does — so a fresh watcher +
            // fresh child is spawned here; a stale child from the prior
            // lifetime was reaped on shutdown (`kill_on_drop`) or orphaned to
            // init with its pipe reader gone (it can no longer wake anything).
            {
                let desired = default_agent_orchestrator().monitor_reconcile_pass();
                let sink: std::sync::Arc<dyn crate::autonomy::monitor_runtime::MonitorSink> =
                    std::sync::Arc::new(
                        crate::autonomy::agent_orchestrator::OrchestratorMonitorSink,
                    );
                crate::autonomy::monitor_runtime::monitor_process_runtime()
                    .reconcile(desired, sink);
            }

            // OLP-CTRL 首航第二/四回合 整改 (cross-process steer wake):
            // sweep the instance inbox for unconsumed `.reviewer-notes`
            // sidecars and enqueue a steer continuation per addressed
            // session — the `octos steer` CLI only writes FILES. 回合 4:
            // the inbox root MUST be the SAME resolution the steer CLI
            // uses — the profile runtime's data_dir (what
            // ProfileStore::resolve_data_dir yields), NOT the sessions
            // manager's data_dir (which pointed at a different tree and
            // made read_dir fail silently for 5 minutes). The sweep logs
            // a throttled trace every pass (even 0 sidecars) and WARNs on
            // a read_dir failure — silence here was the blind spot.
            // 回合 5 (收官): sweep EVERY profile's data_dir — a steer may
            // target any profile's session, and gating on
            // `profiles.get(MAIN_PROFILE_ID)` was a dead door
            // (MAIN_PROFILE_ID is "_main" while the runtime profile is
            // "octos", so the sweep was never invoked). An EMPTY profiles
            // table is itself a trace-worthy condition (throttled WARN) —
            // the r4 no-silence rule applies to the call gate too.
            if state.profiles.is_empty() {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0);
                if now.saturating_sub(last_empty_warn_ms) >= 60_000 {
                    last_empty_warn_ms = now;
                    tracing::warn!(
                        "steer inbox sweep: AppState has NO profiles registered; \
                         steer wake cannot run for any session"
                    );
                }
            }
            for (profile_id, profile_runtime) in state.profiles.entries() {
                let sweep_data_dir = profile_runtime.data_dir.clone();
                default_agent_orchestrator().steer_inbox_sweep(&sweep_data_dir, &profile_id);
            }

            // codex P2 (reap): this loop never closes, so the per-connection
            // cleanup path (`abort_connection_turns` on socket close) never runs
            // for the turns we spawn. Without this, every disconnected session
            // we drain would leave a Terminal active-turn entry behind forever.
            // Drop our own entries once their turn has reached Terminal.
            {
                let mut conns = connection_turns.lock().await;
                if !conns.is_empty() {
                    let mut active = active_turns.lock().await;
                    let mut finished: Vec<SessionKey> = Vec::new();
                    for (session, registered) in conns.iter() {
                        match active.get(session) {
                            Some(existing) if registered.matches(existing) => {
                                if matches!(&*existing.state.lock().await, TurnState::Terminal(_)) {
                                    finished.push(session.clone());
                                }
                            }
                            // Replaced by a newer turn (or already gone): our
                            // mapping is stale, drop it.
                            _ => finished.push(session.clone()),
                        }
                    }
                    for session in finished {
                        if let Some(existing) = active.get(&session) {
                            if conns
                                .get(&session)
                                .is_some_and(|registered| registered.matches(existing))
                            {
                                active.remove(&session);
                            }
                        }
                        conns.remove(&session);
                    }
                }
            }

            // Drive the drain ourselves (rather than
            // `drain_appui_due_master_continuations`) so we can gate each
            // target on a known workspace.
            //
            // codex P1 + P2 (rounds 2-4): only run a headless turn for a session
            // whose workspace is already established in-memory (opened this
            // process run). A continuation rehydrated across a serve restart has
            // no `session_workspaces()` entry yet; running it blind would
            // bootstrap the profile-default workspace and could run tools in the
            // wrong repo for a custom-cwd session — so such targets must be
            // deferred to reconnect (session/open repopulates the workspace).
            //
            // The gate is pushed INTO `due_loop_targets_with_filter` so it is
            // applied BEFORE the `max_items` limit: a bounded `DRAIN_SPAWN_CAP`
            // window returns up to N *runnable* targets (bounded result +
            // allocation), and deferred (workspace-unknown) sessions at the head
            // of the queue can neither fill the window (starving runnable ones)
            // nor force an unbounded per-tick scan/allocation under the
            // orchestrator mutex.
            // Request more RUNNABLE candidates than we will spawn so a
            // candidate that can't advance this tick (already-active/occupied
            // turn, or nothing drainable → `maybe_spawn` returns false) does not
            // consume the per-tick spawn budget and skip runnable sessions
            // behind it (codex round-5). Only SUCCESSFUL spawns count toward the
            // cap. The window stays bounded (<= DRAIN_CANDIDATE_WINDOW); a
            // session is "occupied" only while it holds an in-flight turn, so
            // more than DRAIN_CANDIDATE_WINDOW simultaneously-occupied runnable
            // sessions is not operationally reachable on a single serve.
            const DRAIN_SPAWN_CAP: usize = 8;
            const DRAIN_CANDIDATE_WINDOW: usize = 64;
            // PR 4b — rehydration pre-pass: BEFORE the two workspace/scope gates,
            // re-seed the in-memory maps a HEADLESS keeper (fleet outbox → keeper
            // continuation, no live client) never got from a `session/open` after
            // a serve restart. Each candidate PAIRS the workspace root and the cwd
            // scope from the SAME pending continuation (codex round 2) so a wire's
            // Gate A workspace and Gate D scope can never come from two different
            // continuations (which would admit one folder's continuation and run
            // it in another's). Both seeds key under the `wire_key_from_goal_key`
            // form the gates probe and never overwrite an established entry.
            //   (1) `session_workspaces()` clears the workspace-known gate below;
            //       `run_standalone_turn` later reads the same entry as its
            //       `workspace_hint`.
            //   (2) `goal_scopes` (scoped keepers only) clears the SECOND gate
            //       (`goal_target_is_dispatchable`, Gate D), which would otherwise
            //       surface a scoped keeper yet `continue` it SILENTLY.
            // Rolling-downgrade note: an old v2 binary that REWRITES the fleet
            // record erases the unknown `controller_workspace_root` (the keeper
            // then loses headless rehydration) — acceptable for v1's
            // single-active-serve model; not a concern within one binary version.
            reseed_fleet_keeper_candidates(
                &state.server_runtime().session_workspaces,
                default_agent_orchestrator(),
                default_agent_orchestrator().pending_fleet_keeper_seeds(),
            );
            // #1666 residue — a goal target is cwd-scoped (`<wire>\u{0}~cwd-…`)
            // while `session_workspaces` is keyed by the plain wire id, so
            // the workspace-known gate must strip the scope before probing.
            let runnable = |session: &SessionKey, profile_id: &str| {
                state
                    .server_runtime()
                    .session_workspaces
                    .get(profile_id, &wire_key_from_goal_key(session))
                    .is_some()
            };
            let orchestrator = default_agent_orchestrator();
            let due = orchestrator.due_loop_targets_with_filter(
                None,
                DRAIN_CANDIDATE_WINDOW,
                Some(&runnable),
            );
            let mut advanced = 0usize;
            for (storage_key, profile_id) in due {
                if advanced >= DRAIN_SPAWN_CAP {
                    break;
                }
                // Only fire a scoped goal for the currently-active folder of
                // its wire id (see `goal_target_is_dispatchable`); dispatch on
                // the plain WIRE id, account on the scoped `storage_key`.
                if !orchestrator.goal_target_is_dispatchable(&storage_key) {
                    continue;
                }
                let wire_key = wire_key_from_goal_key(&storage_key);
                // #436 FIX 5 — a peer retired via peer_close has its pending
                // injections RETIRED (cancelled + tombstoned) here rather than
                // skipped: a bare skip never pops them, so they would strand in
                // the durable queue. Pop + tombstone the whole set for the
                // closed peer, then move on.
                if peer_target_is_closed(&state, &wire_key) {
                    if let Some((closed_profile, closed_slug)) = peer_slug_and_profile(&wire_key) {
                        orchestrator.cancel_peer_send_input_continuations_for_peer(
                            closed_profile,
                            closed_slug,
                        );
                    }
                    continue;
                }
                // #436 P1 #3 — never run a peer injection under an obsolete
                // wire (superseded by a reopen); it is delivered when the peer
                // reopens (which re-homes it to the current wire).
                if !peer_target_is_current_wire(&wire_key) {
                    continue;
                }
                if maybe_spawn_appui_master_continuation_runner(
                    &ws,
                    &state,
                    &ledger,
                    &contracts,
                    &active_turns,
                    &connection_turns,
                    wire_key,
                    storage_key,
                    profile_id,
                    features,
                )
                .await
                {
                    advanced += 1;
                }
            }
            if advanced > 0 {
                info!(
                    advanced,
                    "global master-continuation drain (connection-independent)"
                );
            }
        }
    });
}

#[allow(clippy::too_many_arguments)] // Independent transport registries plus connection profile scope.
pub(super) async fn handle_turn_interrupt(
    ws: &WsConnection,
    state: &Arc<AppState>,
    ledger: &Arc<UiProtocolLedger>,
    active_turns: &SharedActiveTurns,
    // FIX-06 + FIX-08: kept on the signature so callers don't need to know
    // whether this handler currently evicts scopes / drains approvals itself.
    // The actual eviction + pending-approval cancel happens when
    // `run_standalone_turn` observes the interrupt: it calls
    // `cancel_pending_for_turn` (FIX-08) before `try_emit_terminal`
    // (FIX-03) and `evict_turn` (FIX-06) on exit. Centralising both there
    // guarantees a single happens-before edge: agent abort → cancel
    // notifications → terminal `turn/error code=interrupted`, all on the
    // same task that owned the turn.
    _contracts: &Arc<UiProtocolContractStores>,
    connection_profile_id: Option<&str>,
    id: String,
    params: TurnInterruptParams,
) {
    match SessionTurnService::new(state, ledger)
        .interrupt(ws, active_turns, connection_profile_id, params)
        .await
    {
        Ok(result) => {
            let _ = send_typed_interrupt_result(ws, id, result);
        }
        Err(error) => {
            let _ = send_rpc_error(ws, Some(id), error);
        }
    }
}

/// Serialize a typed `TurnInterruptResult` and dispatch via `send_rpc_result`.
///
/// Falls back to a hand-built minimal result if serialization fails. The
/// fallback path should be unreachable in practice — `TurnInterruptResult`
/// has no field that can fail to serialize — but keeping the call infallible
/// on the wire avoids leaving the caller without a response on a defensive
/// path.
pub(super) fn send_typed_interrupt_result(
    ws: &WsConnection,
    id: String,
    result: TurnInterruptResult,
) -> Result<(), SendError> {
    let value = serde_json::to_value(&result)
        .unwrap_or_else(|_| json!({ "interrupted": result.interrupted }));
    send_rpc_result(ws, id, value)
}

#[derive(Debug)]
pub(super) enum InterruptOutcome {
    Unknown,
    Mismatch,
    /// `octos serve --host-managed`: the turn belongs to another connection.
    NotOwner,
    AlreadyTerminal(TerminalReason),
    AlreadyInterrupting,
    Captured {
        ack_rx: oneshot::Receiver<()>,
    },
}

pub(super) async fn decide_interrupt(
    active_turns: &SharedActiveTurns,
    params: &TurnInterruptParams,
) -> InterruptOutcome {
    decide_interrupt_as(active_turns, params, None).await
}

/// [`decide_interrupt`] for a caller that may interrupt only turns it owns
/// (`required_owner`: an external connection of `octos serve --host-managed`).
/// Ownership is judged in the same registry lock scope as the id match, so a
/// turn replaced in between can never be interrupted on another's behalf.
pub(super) async fn decide_interrupt_as(
    active_turns: &SharedActiveTurns,
    params: &TurnInterruptParams,
    required_owner: Option<ConnectionId>,
) -> InterruptOutcome {
    let registry = active_turns.lock().await;
    let Some(active) = registry.get(&params.session_id) else {
        return InterruptOutcome::Unknown;
    };
    if required_owner.is_some_and(|owner| active.owner != Some(owner)) {
        return InterruptOutcome::NotOwner;
    }
    if active.turn_id != params.turn_id {
        return InterruptOutcome::Mismatch;
    }

    let state_arc = active.state.clone();
    let interrupt_tx_arc = active.interrupt_tx.clone();
    drop(registry);
    capture_turn_interrupt(state_arc, interrupt_tx_arc, InterruptOrigin::Client).await
}

/// #1842(a) — interrupt WHATEVER turn is currently in flight for `session_id`,
/// with no `turn_id` to match against. The cross-session seam `peer_close` uses:
/// the master retiring a peer knows the peer's trusted wire session but not the
/// id of the turn it happens to be running.
///
/// Deliberately the SAME [`capture_turn_interrupt`] routine `turn/interrupt`
/// runs — one state-lock dance, not a second divergent copy — so a peer-close
/// abort and a client interrupt are indistinguishable to the turn task and the
/// exactly-one-terminal-event invariant holds for both.
pub(super) async fn interrupt_active_turn_for_session(
    active_turns: &SharedActiveTurns,
    session_id: &SessionKey,
    origin: InterruptOrigin,
) -> InterruptOutcome {
    let registry = active_turns.lock().await;
    let Some(active) = registry.get(session_id) else {
        return InterruptOutcome::Unknown;
    };
    let state_arc = active.state.clone();
    let interrupt_tx_arc = active.interrupt_tx.clone();
    drop(registry);
    capture_turn_interrupt(state_arc, interrupt_tx_arc, origin).await
}

/// The interrupt CAPTURE routine shared by `turn/interrupt` and the #1842(a)
/// peer-close abort.
///
/// The lock boundary: hold the per-turn state mutex across the read and the
/// write. This is what closes the original TOCTOU window — natural completion
/// inside `run_standalone_turn` is gated on this same mutex via
/// `try_emit_terminal`, so the two paths can't both transition `Active` → a
/// terminal state.
/// The origin captured when this turn was interrupted.
///
/// Read BEFORE `try_emit_terminal`, which takes the same state lock. Defaults
/// to `Client` for any non-`Interrupting` state: the only callers are on the
/// interrupt path, so a race that already moved the state is reported as the
/// common case rather than mislabelled `PeerClose`.
pub(super) async fn captured_interrupt_origin(
    state: &Arc<TokioMutex<TurnState>>,
) -> InterruptOrigin {
    match &*state.lock().await {
        TurnState::Interrupting { origin, .. } => *origin,
        _ => InterruptOrigin::Client,
    }
}

pub(super) async fn capture_turn_interrupt(
    state_arc: Arc<TokioMutex<TurnState>>,
    interrupt_tx_arc: Arc<TokioMutex<Option<mpsc::Sender<()>>>>,
    origin: InterruptOrigin,
) -> InterruptOutcome {
    let mut state = state_arc.lock().await;
    match &*state {
        TurnState::Terminal(reason) => InterruptOutcome::AlreadyTerminal(*reason),
        TurnState::Interrupting { .. } => InterruptOutcome::AlreadyInterrupting,
        TurnState::Active => {
            let (ack_tx, ack_rx) = oneshot::channel();
            *state = TurnState::Interrupting {
                ack: ack_tx,
                origin,
            };
            drop(state);
            // Best-effort signal — capacity-1 channel; sending fails only if
            // the receiver has already been dropped (turn task is gone). Even
            // if the signal is lost, the state is already `Interrupting`, and
            // the next progress event in the task loop checks the state.
            let interrupt_tx = interrupt_tx_arc.lock().await.take();
            if let Some(tx) = interrupt_tx {
                let _ = tx.try_send(());
            }
            InterruptOutcome::Captured { ack_rx }
        }
    }
}

pub(super) fn unknown_turn_error(turn_id: &TurnId) -> RpcError {
    let turn_id_str = turn_id.0.to_string();
    RpcError::new(UNKNOWN_TURN_CODE, format!("unknown turn: {turn_id_str}"))
        .with_data(json!({ "turn_id": turn_id_str, "kind": "unknown_turn" }))
}

/// Publish the canonical `approval/decided` durable notification + decision
/// trace. SHARED by the `approval/respond` RPC handler and `peer_respond` (#P1-5)
/// so a master-driven decision is recorded on the wire identically to a
/// client-driven one. Sync (no await) so the RPC path can call it BEFORE the
/// data_dir lock — the decided event must append to the ledger before the woken
/// turn can publish `turn/completed`.
pub(super) fn emit_approval_decided(
    caller: &impl TurnCaller,
    ledger: &UiProtocolLedger,
    event: &ApprovalDecidedEvent,
    tool_name: Option<&str>,
) -> Result<(), SendError> {
    deliver_approval_decided(event, tool_name, |decided| {
        caller.emit_durable(ledger, decided)
    })
}

/// [`emit_approval_decided`] through `emit`, which appends the decision to
/// the ledger and delivers it.
pub(super) fn deliver_approval_decided(
    event: &ApprovalDecidedEvent,
    tool_name: Option<&str>,
    emit: impl FnOnce(UiNotification) -> Result<(), SendError>,
) -> Result<(), SendError> {
    log_decision_tracing(event, tool_name);
    match emit(UiNotification::ApprovalDecided(event.clone())) {
        Err(error @ SendError::LifecycleFailure(_)) => Err(error),
        Err(error) => {
            tracing::warn!(
                ?error,
                "approval decision was durable but not delivered live"
            );
            Ok(())
        }
        Ok(()) => Ok(()),
    }
}

/// Append the approval decision to the durable audit log. SHARED by the
/// `approval/respond` RPC handler and `peer_respond` (#P1-5). Sync given a
/// pre-resolved `data_dir` (the RPC path resolves it via the sessions lock; the
/// peer path captures it at wiring time).
pub(super) fn audit_approval_decided(
    contracts: &UiProtocolContractStores,
    data_dir: &Path,
    event: &ApprovalDecidedEvent,
    tool_name: Option<&str>,
) {
    let audit = contracts.audit_log(data_dir);
    if let Err(error) = audit.record(event, tool_name) {
        tracing::warn!(
            target: "octos.approvals.decision",
            approval_id = %event.approval_id.0,
            error = %error,
            "failed to append approval audit log entry"
        );
    }
}

/// FIX-06: record the remembered scope the person picked, if any. A once-only
/// approval (UPCR-2026-035) records none: it answered exactly one call.
/// Returns whether a scope was recorded.
pub(super) fn record_approval_scope(
    contracts: &UiProtocolContractStores,
    session_id: &SessionKey,
    scope_string: Option<&str>,
    context: Option<&crate::ui_stores::approvals::RespondedApprovalContext>,
    decision: ApprovalDecision,
) -> bool {
    let (Some(scope_string), Some(context)) = (scope_string, context) else {
        return false;
    };
    let scope_kind = ApprovalScopeKind::from_scope_str(scope_string);
    if !scope_kind.is_recordable() {
        return false;
    }
    if context.once_only {
        tracing::info!(
            target: "octos.approvals.decision",
            tool = %context.tool_name,
            scope = scope_string,
            "not recording a remembered scope from a once-only approval"
        );
        return false;
    }
    let match_key = match_key_for(scope_kind, &context.tool_name, &context.turn_id);
    contracts
        .scopes
        .record(session_id, scope_kind, match_key, decision);
    true
}

/// UPCR-2026-035: a control of a host-owned app peer's session attempted from
/// a connection that is not the peer's tool host.
pub(super) fn host_connection_only_error(method: &str) -> RpcError {
    RpcError::permission_denied(format!(
        "{method} on a host-owned app peer's session is accepted only from the connection \
         that registered its tools"
    ))
    .with_data(json!({ "kind": "peer_host_connection_only" }))
}

/// Whether `ws` may answer a prompt (approval or question) owned by
/// `owner` on `session_id`. On a registered host peer's session only the
/// prompt's owning connection or the peer's host connection may; on every
/// other session this adds no restriction. Decided from the persisted tool
/// set, so it holds from the first call after a restart.
pub(super) fn host_session_answer_allowed(
    state: &AppState,
    session_id: &SessionKey,
    owner: Option<u64>,
    caller: &impl TurnCaller,
) -> bool {
    let Some(controller) = persisted_host_session_controller(state, session_id, None) else {
        return true;
    };
    let me = caller.connection_id().0;
    controller == Some(me) || owner == Some(me)
}

/// Calls that start, steer, stop or rewrite the turns of a session.
///
/// The voice lane (`voice/admit`, `voice/commit_admission`) leads to the
/// same turn start but is confined inside its handlers instead: its session
/// rides at `params.turn.session_id` (not `params.session_id`), and the
/// commit's check must sit behind the idempotent short-circuit.
pub(super) const HOST_PEER_SESSION_WRITE_METHODS: &[&str] = &[
    "turn/start",
    "turn/steer",
    "turn/interrupt",
    "session/rollback",
    // UPCR-2026-042: a record-only append still lands in the peer's next
    // turn's prompt — the same injection surface as the writes above.
    "session/append_message",
    "session/goal/set",
    "session/goal/clear",
    "session/goal/operator_transition",
    "loop/create",
    // A monitor's output wakes the session with its text.
    "monitor/create",
    "monitor/resume",
    // Would remove the app peer's session.
    "session/delete",
];

/// Calls that READ a session's transcript. Issue #3494: the write gate
/// above is not enough — on a plain (non-host-managed) serve an external
/// client on the same profile could open/hydrate/page a registered host
/// peer's transcript. Same host-connection-only rule as the writes.
pub(super) const HOST_PEER_SESSION_READ_METHODS: &[&str] = &[
    "session/open",
    "session/hydrate",
    "session/snapshot",
    "session/messages_page",
    "session/status/read",
    // Answers a question over the transcript tail: a transcript read.
    "session/btw",
    "task/output/read",
];

/// UPCR-2026-035 (#2571) + issue #3494: refuse a read or write of a
/// registered host peer's session (`peer-<slug>` or `peerctx-<slug>.<id>`
/// with a tool set on disk) from any connection but the peer's host
/// connection. Decided from the persisted tool set, so it holds from the
/// first call after a restart.
pub(super) fn refuse_foreign_host_peer_session_call(
    state: &AppState,
    ws: &WsConnection,
    method: &str,
    params: &Value,
    connection_profile_id: Option<&str>,
) -> Option<RpcError> {
    if !HOST_PEER_SESSION_WRITE_METHODS.contains(&method)
        && !HOST_PEER_SESSION_READ_METHODS.contains(&method)
    {
        return None;
    }
    // A monitor control names the monitor: its target is the monitor's own
    // session, whatever session the caller names (a base key controls the
    // monitors of every topic on it).
    let monitor_session = (method == "monitor/resume")
        .then(|| params.get("monitor_id").and_then(Value::as_str))
        .flatten()
        .and_then(|id| default_agent_orchestrator().monitor_session(id));
    // Issue #3494: a SessionRef resolves the same way the open handler does.
    // Issue #3494: a SessionRef call is authorized by the ref RECORD's own
    // canonical identity — never re-looked-up under a different profile and
    // reinterpreted as "not a peer" (None is not non-peer).
    if let Some(reference) = params.get("session_ref").and_then(Value::as_str) {
        let record = match crate::api::workspace_registry::resolve_session_ref(
            state,
            connection_profile_id,
            reference,
        ) {
            Ok(record) => record,
            Err(_) => {
                return Some(
                    RpcError::invalid_params(format!("unknown session_ref '{reference}'"))
                        .with_data(json!({ "kind": "unknown_session_ref" })),
                );
            }
        };
        if let Some(explicit) = params.get("profile_id").and_then(Value::as_str)
            && explicit != record.profile_id
        {
            return Some(
                RpcError::invalid_params(format!(
                    "profile_id '{explicit}' does not match the session_ref's profile '{}'",
                    record.profile_id
                ))
                .with_data(json!({ "kind": "profile_ref_mismatch" })),
            );
        }
        let session = match monitor_session {
            Some(session) => session,
            None => SessionKey(record.session_id.clone()),
        };
        let controller =
            persisted_host_session_controller(state, &session, Some(&record.profile_id))?;
        return (controller != Some(ws.connection_id().0))
            .then(|| host_connection_only_error(method));
    }
    let session = match monitor_session {
        Some(session) => session,
        None => session_key_with_optional_topic(
            &SessionKey(params.get("session_id")?.as_str()?.to_owned()),
            params.get("topic").and_then(Value::as_str),
        ),
    };
    // An explicit `profile_id` binds; the routed profile is the fallback —
    // never a silent _main default.
    let profile_override = params
        .get("profile_id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| connection_profile_id.map(str::to_owned));
    let controller =
        persisted_host_session_controller(state, &session, profile_override.as_deref())?;
    (controller != Some(ws.connection_id().0)).then(|| host_connection_only_error(method))
}

/// The controller of `session` when it is a registered host peer's session:
/// from the persisted tool set and the peer's current host route, so it
/// holds from the first call after a restart. The syntax check up front
/// keeps every ordinary session off the profile resolution entirely.
pub(crate) fn persisted_host_session_controller(
    state: &AppState,
    session: &SessionKey,
    profile_override: Option<&str>,
) -> Option<Option<u64>> {
    crate::peers::host_tools::host_peer_slug_of(session)?;
    // An explicit `profile_id` on the call binds the resolution, else the
    // session's own profile — never silently default elsewhere.
    let profile = profile_override.or_else(|| session.profile_id());
    let (_, data_dir) = resolve_profile_data_dir(state, profile).ok()?;
    crate::peers::host_tools::host_peer_session_controller(&data_dir.join("peers"), session)
}

/// Refuse a turn control of a registered host peer's session from any
/// connection but its host connection. Decided from the persisted tool set
/// and the peer's current host route, so it holds from the first call after
/// a restart, not only once a turn of the session has run.
pub(super) fn refuse_foreign_host_turn_control(
    state: &AppState,
    session: &SessionKey,
    caller: &impl TurnCaller,
    method: &str,
) -> Option<RpcError> {
    let controller = persisted_host_session_controller(state, session, None)?;
    (controller != Some(caller.connection_id().0)).then(|| host_connection_only_error(method))
}

/// The origin of one turn of a host-owned app peer's shared conversation,
/// decided at `turn/start` admission (see [`resolve_peer_turn_origin`]).
#[derive(Debug, Clone)]
pub(super) struct PeerTurnOrigin {
    /// `None`: an unlabelled turn (a host turn that set no origin).
    pub(super) origin: Option<octos_ui_protocol::ui_protocol::TurnOrigin>,
}

pub(super) fn turn_origin_error(kind: &str, message: impl Into<String>) -> RpcError {
    RpcError::permission_denied(message.into()).with_data(json!({ "kind": kind }))
}

/// Decide who speaks in `params`'s turn (UPCR-2026-034, the shared
/// peer conversation). `None` for a session that is not a host-owned app
/// peer's own session.
///
/// - A turn whose id the kernel handed out in a `peer/input` of the peer is
///   the system agent's: labelled `system_agent` whoever starts it, and a
///   different requested origin is refused (`turn_origin_mismatch`).
/// - Any other `origin` may be set only by the peer's host connection (the
///   one holding its route; `turn_origin_host_only`), never as
///   `system_agent` (`turn_origin_mismatch`), and only on the peer's own
///   session on its originator's base key (`turn_origin_not_allowed`
///   elsewhere, including request contexts and ordinary sessions).
/// - A request context opened with `share_history` is the person's lane of
///   the peer (UPCR-2026-034, the parallel person context): its turns are
///   the person's (`person` when the host sets no origin), the host may say
///   `person` or `app`, and `system_agent` is refused there
///   (`turn_origin_mismatch`).
pub(super) fn resolve_peer_turn_origin(
    state: &AppState,
    caller: &impl TurnCaller,
    params: &TurnStartParams,
    routed_profile_id: Option<&str>,
) -> Result<Option<PeerTurnOrigin>, RpcError> {
    use octos_ui_protocol::ui_protocol::{TurnOrigin, TurnOriginKind};
    let requested = params.origin.as_ref();
    let not_allowed = || {
        turn_origin_error(
            "turn_origin_not_allowed",
            "turn/start origin is accepted only on a host-owned app peer's own session",
        )
    };
    if let Some(decided) =
        resolve_sharing_context_turn_origin(state, caller, params, routed_profile_id)?
    {
        return Ok(Some(decided));
    }
    let slug = params
        .session_id
        .topic()
        .and_then(|topic| topic.strip_prefix("peer-"))
        .filter(|slug| peer_slug_is_safe(slug));
    let Some(slug) = slug else {
        return match requested {
            Some(_) => Err(not_allowed()),
            None => Ok(None),
        };
    };
    let profile = params.session_id.profile_id().or(routed_profile_id);
    let peers_root = match resolve_profile_data_dir(state, profile) {
        Ok((_, data_dir)) => data_dir.join("peers"),
        Err(error) => {
            return match requested {
                Some(_) => Err(error),
                None => Ok(None),
            };
        }
    };
    let own_session = crate::peers::app_binding::peer_is_host_owned(&peers_root, slug)
        && crate::peers::host_tools::host_peer_session(&peers_root, slug).as_ref()
            == Some(&params.session_id);
    if !own_session {
        return match requested {
            Some(_) => Err(not_allowed()),
            None => Ok(None),
        };
    }
    let turn_id = params.turn_id.0.to_string();
    let from_peer_input = crate::peers::host_tools::peer_input_turn(&peers_root, slug, &turn_id);
    let origin = if from_peer_input {
        if requested.is_some_and(|origin| origin.kind != TurnOriginKind::SystemAgent) {
            return Err(turn_origin_error(
                "turn_origin_mismatch",
                "this turn was handed out in a peer/input: it is the system agent's and \
                 cannot be relabelled",
            ));
        }
        Some(TurnOrigin {
            kind: TurnOriginKind::SystemAgent,
            label: None,
        })
    } else if let Some(requested) = requested {
        if caller.is_external()
            || crate::peers::host_tools::host_route_connection(&peers_root, slug)
                != Some(caller.connection_id().0)
        {
            return Err(turn_origin_error(
                "turn_origin_host_only",
                "only the connection that registered the peer's tools may set a turn origin",
            ));
        }
        if requested.kind == TurnOriginKind::SystemAgent {
            return Err(turn_origin_error(
                "turn_origin_mismatch",
                "only the kernel labels the system agent's input: start that turn from its \
                 peer/input",
            ));
        }
        Some(crate::peers::turn_origin::sanitized(requested))
    } else {
        None
    };
    Ok(Some(PeerTurnOrigin { origin }))
}

/// The origin of a turn on a request context opened with `share_history`
/// (the person's lane of a host-owned app peer); `None` for any other
/// session, which [`resolve_peer_turn_origin`] then decides as before.
pub(super) fn resolve_sharing_context_turn_origin(
    state: &AppState,
    caller: &impl TurnCaller,
    params: &TurnStartParams,
    routed_profile_id: Option<&str>,
) -> Result<Option<PeerTurnOrigin>, RpcError> {
    use crate::peers::app_binding::{
        context_session_key, parse_context_topic, read_context_binding,
    };
    use octos_ui_protocol::ui_protocol::{TurnOrigin, TurnOriginKind};
    let Some((slug, context_id)) = params.session_id.topic().and_then(parse_context_topic) else {
        return Ok(None);
    };
    if !peer_slug_is_safe(slug) {
        return Ok(None);
    }
    let profile = params.session_id.profile_id().or(routed_profile_id);
    let Ok((_, data_dir)) = resolve_profile_data_dir(state, profile) else {
        return Ok(None);
    };
    let peers_root = data_dir.join("peers");
    let sharing = crate::peers::app_binding::peer_is_host_owned(&peers_root, slug)
        && context_session_key(&params.session_id, slug, context_id) == params.session_id
        && crate::peers::host_tools::host_peer_session(&peers_root, slug)
            .is_some_and(|peer| peer.base_key() == params.session_id.base_key())
        && read_context_binding(&peers_root, slug, context_id)
            .is_some_and(|binding| binding.share_history.is_some());
    if !sharing {
        return Ok(None);
    }
    let origin = match params.origin.as_ref() {
        None => TurnOrigin {
            kind: TurnOriginKind::Person,
            label: None,
        },
        Some(requested) => {
            if requested.kind == TurnOriginKind::SystemAgent {
                return Err(turn_origin_error(
                    "turn_origin_mismatch",
                    "a context with shared history is the person's lane: the system agent's \
                     input runs on the peer's own session",
                ));
            }
            if caller.is_external()
                || crate::peers::host_tools::host_route_connection(&peers_root, slug)
                    != Some(caller.connection_id().0)
            {
                return Err(turn_origin_error(
                    "turn_origin_host_only",
                    "only the connection that registered the peer's tools may set a turn origin",
                ));
            }
            crate::peers::turn_origin::sanitized(requested)
        }
    };
    Ok(Some(PeerTurnOrigin {
        origin: Some(origin),
    }))
}

/// UPCR-2026-023 `user_question/respond` handler. Mirrors
/// [`SessionTurnService::handle_approval_respond`]: validate session scope, resolve the pending
/// question's oneshot (typed `user_question_unknown` / `user_question_stale`
/// on miss), and return the ack result.
pub(super) async fn handle_user_question_respond(
    ws: &WsConnection,
    state: &Arc<AppState>,
    contracts: &Arc<UiProtocolContractStores>,
    connection_profile_id: Option<&str>,
    external_owner: Option<ConnectionId>,
    id: String,
    params: UserQuestionRespondParams,
) {
    if let Err(error) = validate_session_scope(
        state.server_runtime(),
        &params.session_id,
        None,
        connection_profile_id,
    ) {
        send_scope_error(ws, id, error);
        return;
    }
    // Same rule as `handle_approval_respond` for a host-owned peer's
    // questions (UPCR-2026-036).
    if let Some(owner) = external_owner {
        if crate::api::host_managed::is_peer_session(&params.session_id) {
            let _ = send_rpc_error(
                ws,
                Some(id),
                crate::api::host_managed::peer_answer_denied("question"),
            );
            return;
        }
        let own = contracts
            .user_questions
            .pending_owner(&params.session_id, &params.question_id)
            == Some(Some(owner.0));
        if !own {
            let _ = send_rpc_error(
                ws,
                Some(id),
                crate::api::host_managed::external_turn_denied("question"),
            );
            return;
        }
    }
    // UPCR-2026-036 (OctoSense ADR 0004 G1): an external client's question
    // is answered by that client only, never by the host or any other
    // connection.
    if !crate::api::host_managed::external_prompt_visible(
        &params.question_id.0.to_string(),
        ws.connection_id.0,
    ) || contracts
        .user_questions
        .external_owner(&params.question_id)
        .is_some_and(|owner| owner != Some(ws.connection_id.0))
    {
        let _ = send_rpc_error(
            ws,
            Some(id),
            crate::api::host_managed::external_question_owner_only(),
        );
        return;
    }
    // UPCR-2026-035: on a registered host peer's session a question is
    // answered by its owning connection or the peer's host connection (the
    // system agent answers through `peer_respond`, not here).
    if !host_session_answer_allowed(
        state,
        &params.session_id,
        contracts
            .user_questions
            .pending_owner(&params.session_id, &params.question_id)
            .flatten(),
        ws,
    ) {
        let _ = send_rpc_error(
            ws,
            Some(id),
            host_connection_only_error("user_question/respond"),
        );
        return;
    }

    let outcome = or_reply!(
        ws,
        id,
        contracts.user_questions.respond_with_context(&params)
    );

    let result = match serde_json::to_value(&outcome.result) {
        Ok(value) => value,
        Err(error) => {
            let _ = send_rpc_error(
                ws,
                Some(id),
                RpcError::internal_error(format!(
                    "failed to serialize user_question/respond result: {error}"
                )),
            );
            return;
        }
    };
    let _ = send_rpc_result(ws, id, result);
}

pub(super) async fn handle_approval_scopes_list(
    ws: &WsConnection,
    scopes: &ScopePolicy,
    connection_profile_id: Option<&str>,
    id: String,
    params: octos_ui_protocol::ui_protocol::ApprovalScopesListParams,
) {
    if let Err(error) = validate_session_scope(
        ws.server_runtime(),
        &params.session_id,
        None,
        connection_profile_id,
    ) {
        send_scope_error(ws, id, error);
        return;
    }

    let result = octos_ui_protocol::ui_protocol::ApprovalScopesListResult {
        scopes: scopes.list_for_session(&params.session_id),
    };
    send_serialized_rpc_result(ws, id, "approval/scopes/list", result);
}

/// `approval/scopes/revoke` (UPCR-2026-R3F8ED0A0): remove one remembered
/// scope entry for the caller's session. Same ownership validation as the
/// list; a malformed `(scope, scope_match)` pair is invalid params, an
/// absent entry is an honest `revoked: false` receipt, and a revoked
/// `tool`/`session` entry makes the next matching request ask again.
pub(super) async fn handle_approval_scopes_revoke(
    ws: &WsConnection,
    scopes: &ScopePolicy,
    connection_profile_id: Option<&str>,
    id: String,
    params: octos_ui_protocol::ui_protocol::ApprovalScopesRevokeParams,
) {
    if let Err(error) = validate_session_scope(
        ws.server_runtime(),
        &params.session_id,
        None,
        connection_profile_id,
    ) {
        send_scope_error(ws, id, error);
        return;
    }
    let kind = ApprovalScopeKind::from_scope_str(&params.scope);
    let Some(match_key) = MatchKey::from_wire_parts(kind, &params.scope_match) else {
        let _ = send_rpc_error(
            ws,
            Some(id),
            RpcError::invalid_params(format!(
                "approval/scopes/revoke: no entry can match scope {:?} with match {:?}",
                params.scope, params.scope_match
            ))
            .with_data(json!({ "kind": "invalid_params" })),
        );
        return;
    };
    let result = octos_ui_protocol::ui_protocol::ApprovalScopesRevokeResult {
        revoked: scopes.revoke(&params.session_id, kind, &match_key),
    };
    send_serialized_rpc_result(ws, id, "approval/scopes/revoke", result);
}

pub(super) async fn handle_diff_preview_get(
    ws: &WsConnection,
    diff_previews: &PendingDiffPreviewStore,
    connection_profile_id: Option<&str>,
    id: String,
    params: octos_ui_protocol::ui_protocol::DiffPreviewGetParams,
) {
    if let Err(error) = validate_session_scope(
        ws.server_runtime(),
        &params.session_id,
        None,
        connection_profile_id,
    ) {
        send_scope_error(ws, id, error);
        return;
    }

    match diff_previews.get(params) {
        Ok(result) => send_serialized_rpc_result(ws, id, "diff/preview/get", result),
        Err(error) => {
            let _ = send_rpc_error(ws, Some(id), error);
        }
    }
}

pub(super) async fn handle_task_output_read(
    ws: &WsConnection,
    state: &Arc<AppState>,
    connection_profile_id: Option<&str>,
    id: String,
    params: octos_ui_protocol::ui_protocol::TaskOutputReadParams,
) {
    if let Err(error) = validate_session_scope(
        state.server_runtime(),
        &params.session_id,
        None,
        connection_profile_id,
    ) {
        send_scope_error(ws, id, error);
        return;
    }
    let Some(sessions) =
        resolve_session_transcript_manager(state, connection_profile_id, None, &params.session_id)
            .await
    else {
        let _ = send_rpc_error(
            ws,
            Some(id),
            runtime_unavailable_error("Session storage unavailable"),
        );
        return;
    };
    let data_dir = sessions.lock().await.data_dir();
    match ui_protocol_task_output::read_task_output_from_data_dir(&data_dir, params) {
        Ok(result) => send_serialized_rpc_result(ws, id, "task/output/read", result),
        Err(error) => {
            let _ = send_rpc_error(ws, Some(id), error);
        }
    }
}

pub(super) async fn handle_task_artifact_list(
    ws: &WsConnection,
    state: &Arc<AppState>,
    connection_profile_id: Option<&str>,
    features: ConnectionUiFeatures,
    id: String,
    params: TaskArtifactListParams,
) {
    if !features.task_artifacts_available() {
        let _ = send_rpc_error(
            ws,
            Some(id),
            RpcError::method_not_supported(
                octos_ui_protocol::ui_protocol::methods::TASK_ARTIFACT_LIST,
            ),
        );
        return;
    }
    match task_artifact_list_result(
        state,
        default_agent_orchestrator(),
        connection_profile_id,
        params,
    ) {
        Ok(result) => send_serialized_rpc_result(
            ws,
            id,
            octos_ui_protocol::ui_protocol::methods::TASK_ARTIFACT_LIST,
            result,
        ),
        Err(error) => {
            let _ = send_rpc_error(ws, Some(id), error);
        }
    }
}

pub(super) async fn handle_task_artifact_read(
    ws: &WsConnection,
    state: &Arc<AppState>,
    connection_profile_id: Option<&str>,
    features: ConnectionUiFeatures,
    id: String,
    params: TaskArtifactReadParams,
) {
    if !features.task_artifacts_available() {
        let _ = send_rpc_error(
            ws,
            Some(id),
            RpcError::method_not_supported(
                octos_ui_protocol::ui_protocol::methods::TASK_ARTIFACT_READ,
            ),
        );
        return;
    }
    let data_dir = match &state.sessions {
        Some(sessions) => Some(sessions.lock().await.data_dir().to_path_buf()),
        None => None,
    };
    match task_artifact_read_result(
        state,
        default_agent_orchestrator(),
        connection_profile_id,
        data_dir.as_deref(),
        params,
    ) {
        Ok(result) => send_serialized_rpc_result(
            ws,
            id,
            octos_ui_protocol::ui_protocol::methods::TASK_ARTIFACT_READ,
            result,
        ),
        Err(error) => {
            let _ = send_rpc_error(ws, Some(id), error);
        }
    }
}

pub(super) async fn handle_task_list(
    ws: &WsConnection,
    state: &Arc<AppState>,
    connection_profile_id: Option<&str>,
    id: String,
    params: TaskListParams,
) {
    let query_session_id =
        session_key_with_optional_topic(&params.session_id, params.topic.as_deref());
    if let Err(error) = validate_session_scope(
        state.server_runtime(),
        &query_session_id,
        None,
        connection_profile_id,
    ) {
        send_scope_error(ws, id, error);
        return;
    }

    // octos#1380: gateway-mode mirrors task/cancel and
    // task/restart_from_node. In `octos serve`, the AppUI server has no local
    // task_query_store because supervisors live in per-profile gateway API
    // channels; proxy task/list to the owning gateway instead of advertising a
    // method that can only return runtime_unavailable.
    if state.task_query_store.is_none() {
        if let Some(port) = gateway_task_api_port(state, connection_profile_id).await {
            match gateway_task_list_snapshot(
                state,
                port,
                &params.session_id,
                params.topic.as_deref(),
            )
            .await
            {
                Ok(tasks) => {
                    let result = TaskListResult {
                        session_id: params.session_id,
                        topic: params.topic,
                        tasks,
                    };
                    send_serialized_rpc_result(
                        ws,
                        id,
                        octos_ui_protocol::ui_protocol::methods::TASK_LIST,
                        result,
                    );
                }
                Err(error) => {
                    let _ = send_rpc_error(ws, Some(id), error);
                }
            }
            return;
        }
    }

    match task_list_snapshot(state, &query_session_id) {
        Ok(tasks) => {
            let result = TaskListResult {
                session_id: params.session_id,
                topic: params.topic,
                tasks,
            };
            send_serialized_rpc_result(
                ws,
                id,
                octos_ui_protocol::ui_protocol::methods::TASK_LIST,
                result,
            );
        }
        Err(error) => {
            let _ = send_rpc_error(ws, Some(id), error);
        }
    }
}

pub(super) async fn handle_task_cancel(
    ws: &WsConnection,
    state: &Arc<AppState>,
    connection_profile_id: Option<&str>,
    id: String,
    params: TaskCancelParams,
) {
    let Some(session_id) = params.session_id.as_ref() else {
        let _ = send_rpc_error(
            ws,
            Some(id),
            RpcError::invalid_params("task/cancel requires session_id for scoped cancellation"),
        );
        return;
    };
    if let Err(error) = validate_session_scope(
        state.server_runtime(),
        session_id,
        params.profile_id.as_deref(),
        connection_profile_id,
    ) {
        send_scope_error(ws, id, error);
        return;
    }

    let task_id = params.task_id.clone();

    // octos#1380: gateway-mode — the `octos serve` API server owns no task
    // supervisor (`task_query_store == None`); the supervisor lives in the
    // gateway process. Proxy the cancel to that process (mirroring the REST
    // `/api/tasks/{id}/cancel` handler) instead of failing `runtime_unavailable`.
    if state.task_query_store.is_none() {
        if let Some(port) = gateway_task_api_port(state, connection_profile_id).await {
            if let Err(error) =
                ensure_task_in_gateway_session(state, port, session_id, &task_id).await
            {
                let _ = send_rpc_error(ws, Some(id), error);
                return;
            }
            let path = format!("/tasks/{}/cancel", task_id);
            let response = crate::api::webhook_proxy::api_post_proxy_json(
                state,
                port,
                &path,
                serde_json::json!({}),
            )
            .await;
            match proxied_task_cancel_outcome(&task_id, response) {
                Ok(()) => send_serialized_rpc_result(
                    ws,
                    id,
                    octos_ui_protocol::ui_protocol::methods::TASK_CANCEL,
                    TaskCancelResult {
                        task_id,
                        status: UiTaskRuntimeState::Cancelled,
                    },
                ),
                Err(error) => {
                    let _ = send_rpc_error(ws, Some(id), error);
                }
            }
            return;
        }
    }

    let store = or_reply!(ws, id, task_query_store_or_error(state));
    match ensure_task_in_session(state, session_id, &task_id).and_then(|()| {
        store
            .cancel_task(&task_id.to_string())
            .map_err(|error| task_cancel_rpc_error(&task_id, error))
    }) {
        Ok(()) => {
            let result = TaskCancelResult {
                task_id,
                status: UiTaskRuntimeState::Cancelled,
            };
            send_serialized_rpc_result(
                ws,
                id,
                octos_ui_protocol::ui_protocol::methods::TASK_CANCEL,
                result,
            );
        }
        Err(error) => {
            let _ = send_rpc_error(ws, Some(id), error);
        }
    }
}

/// octos#1380: resolve the gateway-process api port that owns the task
/// supervisor for `profile_id`. Used when the API server has no local
/// `task_query_store` (`octos serve` runs supervisors in gateway processes).
pub(super) async fn gateway_task_api_port(
    state: &AppState,
    profile_id: Option<&str>,
) -> Option<u16> {
    let pm = state.process_manager.as_ref()?;
    // Mirror `resolve_api_port`: prefer the connection's profile, else fall back
    // to the gateway's first available port (covers no-auth/first-gateway and
    // admin/routed connections that carry no `connection_profile_id`).
    if let Some(profile) = profile_id {
        if let Some(port) = pm.api_port(profile).await {
            return Some(port);
        }
    }
    pm.first_api_port().await.map(|(_, port)| port)
}

/// octos#1380: gateway-mode equivalent of [`ensure_task_in_session`] — confirm
/// `task_id` belongs to `session_id` by proxying the gateway's session task
/// list, so task-control stays session-scoped (not just profile-scoped) and a
/// task id from another session in the same profile yields `unknown_task_id`.
pub(super) async fn ensure_task_in_gateway_session(
    state: &AppState,
    port: u16,
    session_id: &SessionKey,
    task_id: &TaskId,
) -> Result<(), RpcError> {
    let path = gateway_session_tasks_path(session_id, None);
    let response = crate::api::webhook_proxy::api_get_proxy(state, port, &path).await;
    if !response.status().is_success() {
        return Err(RpcError::unknown_task_id(task_id));
    }
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .map_err(|error| {
            RpcError::internal_error(format!(
                "gateway session tasks proxy body read failed: {error}"
            ))
        })?;
    let body: serde_json::Value = serde_json::from_slice(&bytes).map_err(|error| {
        RpcError::internal_error(format!(
            "gateway session tasks proxy returned invalid JSON: {error}"
        ))
    })?;
    if json_task_list_contains(&body, &task_id.to_string()) {
        Ok(())
    } else {
        Err(RpcError::unknown_task_id(task_id))
    }
}

pub(super) async fn gateway_task_list_snapshot(
    state: &AppState,
    port: u16,
    session_id: &SessionKey,
    topic: Option<&str>,
) -> Result<Vec<TaskListEntry>, RpcError> {
    let path = gateway_session_tasks_path(session_id, topic);
    let response = crate::api::webhook_proxy::api_get_proxy(state, port, &path).await;
    let status = response.status();
    if !status.is_success() {
        return Err(RpcError::runtime_not_ready(format!(
            "gateway task/list proxy returned {status}"
        ))
        .with_data(json!({ "kind": "runtime_unavailable" })));
    }
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .map_err(|error| {
            RpcError::internal_error(format!("gateway task/list proxy body read failed: {error}"))
        })?;
    let body: serde_json::Value = serde_json::from_slice(&bytes).map_err(|error| {
        RpcError::internal_error(format!(
            "gateway task/list proxy returned invalid JSON: {error}"
        ))
    })?;
    task_list_entries_from_gateway_value(body)
}

pub(super) fn gateway_session_tasks_path(session_id: &SessionKey, topic: Option<&str>) -> String {
    let mut path = format!(
        "/sessions/{}/tasks",
        crate::api::handlers::encode_api_session_path_id(&session_id.to_string())
    );
    if let Some(topic) = topic.map(str::trim).filter(|topic| !topic.is_empty()) {
        path.push_str("?topic=");
        path.push_str(&octos_bus::session::encode_path_component(topic));
    }
    path
}

pub(super) fn task_list_entries_from_gateway_value(
    value: Value,
) -> Result<Vec<TaskListEntry>, RpcError> {
    match value {
        Value::Array(tasks) => tasks
            .into_iter()
            .map(task_list_entry_from_value)
            .collect::<Result<Vec<_>, _>>(),
        Value::Object(mut object) => match object.remove("tasks") {
            Some(Value::Array(tasks)) => tasks
                .into_iter()
                .map(task_list_entry_from_value)
                .collect::<Result<Vec<_>, _>>(),
            _ => Err(RpcError::internal_error(
                "gateway task/list proxy returned a non-array task snapshot",
            )),
        },
        _ => Err(RpcError::internal_error(
            "gateway task/list proxy returned a non-array task snapshot",
        )),
    }
}

/// Whether a proxied gateway task-list JSON payload contains `task_id`. Accepts
/// a bare array or a `{ "tasks": [...] }` wrapper, matching either an `id` or
/// `task_id` field — defensive against the gateway's untyped task_query shape.
pub(super) fn json_task_list_contains(body: &serde_json::Value, task_id: &str) -> bool {
    let items = body
        .as_array()
        .or_else(|| body.get("tasks").and_then(|tasks| tasks.as_array()));
    match items {
        Some(items) => items.iter().any(|item| {
            item.get("id").and_then(|field| field.as_str()) == Some(task_id)
                || item.get("task_id").and_then(|field| field.as_str()) == Some(task_id)
        }),
        None => false,
    }
}

/// Map a proxied REST `/tasks/{id}/cancel` gateway response onto the WS
/// `task/cancel` outcome: 200 -> cancelled, 404 -> unknown task, 409 -> already
/// terminal, anything else -> typed `runtime_unavailable`.
pub(super) fn proxied_task_cancel_outcome(
    task_id: &TaskId,
    response: axum::response::Response,
) -> Result<(), RpcError> {
    match response.status() {
        axum::http::StatusCode::OK => Ok(()),
        axum::http::StatusCode::NOT_FOUND => Err(task_cancel_rpc_error(
            task_id,
            octos_agent::TaskCancelError::NotFound,
        )),
        axum::http::StatusCode::CONFLICT => Err(task_cancel_rpc_error(
            task_id,
            octos_agent::TaskCancelError::AlreadyTerminal,
        )),
        status => Err(RpcError::runtime_not_ready(format!(
            "gateway task/cancel proxy returned {status}"
        ))
        .with_data(serde_json::json!({ "kind": "runtime_unavailable" }))),
    }
}

/// Map a proxied REST `/tasks/{id}/restart-from-node` gateway response onto the
/// WS `task/restart_from_node` outcome. On 200 the relaunched task id is read
/// from the gateway body; 404/409 map to the typed relaunch errors; anything
/// else to `runtime_unavailable`.
pub(super) async fn proxied_task_restart_outcome(
    task_id: &TaskId,
    response: axum::response::Response,
) -> Result<TaskId, RpcError> {
    match response.status() {
        axum::http::StatusCode::OK => {
            let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
                .await
                .map_err(|error| {
                    RpcError::internal_error(format!(
                        "gateway restart proxy body read failed: {error}"
                    ))
                })?;
            let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(|error| {
                RpcError::internal_error(format!(
                    "gateway restart proxy returned invalid JSON: {error}"
                ))
            })?;
            let new_task_id = value
                .get("new_task_id")
                .and_then(|field| field.as_str())
                .ok_or_else(|| {
                    RpcError::internal_error("gateway restart proxy response missing new_task_id")
                })?;
            new_task_id.parse::<TaskId>().map_err(|error| {
                RpcError::internal_error(format!(
                    "gateway restart proxy returned an invalid relaunched task id: {error}"
                ))
            })
        }
        axum::http::StatusCode::NOT_FOUND => Err(task_relaunch_rpc_error(
            task_id,
            octos_agent::TaskRelaunchError::NotFound,
        )),
        axum::http::StatusCode::CONFLICT => Err(task_relaunch_rpc_error(
            task_id,
            octos_agent::TaskRelaunchError::StillActive,
        )),
        status => Err(RpcError::runtime_not_ready(format!(
            "gateway task/restart_from_node proxy returned {status}"
        ))
        .with_data(serde_json::json!({ "kind": "runtime_unavailable" }))),
    }
}

pub(super) async fn handle_task_restart_from_node(
    ws: &WsConnection,
    state: &Arc<AppState>,
    connection_profile_id: Option<&str>,
    id: String,
    params: TaskRestartFromNodeParams,
) {
    let Some(session_id) = params.session_id.as_ref() else {
        let _ = send_rpc_error(
            ws,
            Some(id),
            RpcError::invalid_params(
                "task/restart_from_node requires session_id for scoped restart",
            ),
        );
        return;
    };
    if let Err(error) = validate_session_scope(
        state.server_runtime(),
        session_id,
        params.profile_id.as_deref(),
        connection_profile_id,
    ) {
        send_scope_error(ws, id, error);
        return;
    }

    let task_id = params.task_id.clone();
    let from_node = params.node_id.clone();

    // octos#1380: gateway-mode proxy (see handle_task_cancel) — forward the
    // relaunch to the gateway process that owns the supervisor when no local
    // store is wired, mirroring the REST `/api/tasks/{id}/restart-from-node`.
    if state.task_query_store.is_none() {
        if let Some(port) = gateway_task_api_port(state, connection_profile_id).await {
            if let Err(error) =
                ensure_task_in_gateway_session(state, port, session_id, &task_id).await
            {
                let _ = send_rpc_error(ws, Some(id), error);
                return;
            }
            let path = format!("/tasks/{}/restart-from-node", task_id);
            let response = crate::api::webhook_proxy::api_post_proxy_json(
                state,
                port,
                &path,
                serde_json::json!({ "node_id": from_node }),
            )
            .await;
            match proxied_task_restart_outcome(&task_id, response).await {
                Ok(new_task_id) => send_serialized_rpc_result(
                    ws,
                    id,
                    octos_ui_protocol::ui_protocol::methods::TASK_RESTART_FROM_NODE,
                    TaskRestartFromNodeResult {
                        original_task_id: task_id,
                        new_task_id,
                        from_node,
                    },
                ),
                Err(error) => {
                    let _ = send_rpc_error(ws, Some(id), error);
                }
            }
            return;
        }
    }

    let store = or_reply!(ws, id, task_query_store_or_error(state));
    let opts = octos_agent::RelaunchOpts {
        from_node: from_node.clone(),
    };
    match ensure_task_in_session(state, session_id, &task_id).and_then(|()| {
        store
            .relaunch_task(&task_id.to_string(), opts)
            .map_err(|error| task_relaunch_rpc_error(&task_id, error))
    }) {
        Ok(new_task_id) => {
            let new_task_id = match new_task_id.parse::<TaskId>() {
                Ok(task_id) => task_id,
                Err(error) => {
                    let _ = send_rpc_error(
                        ws,
                        Some(id),
                        RpcError::internal_error(format!(
                            "task supervisor returned an invalid relaunched task id: {error}"
                        )),
                    );
                    return;
                }
            };
            let result = TaskRestartFromNodeResult {
                original_task_id: task_id,
                new_task_id,
                from_node,
            };
            send_serialized_rpc_result(
                ws,
                id,
                octos_ui_protocol::ui_protocol::methods::TASK_RESTART_FROM_NODE,
                result,
            );
        }
        Err(error) => {
            let _ = send_rpc_error(ws, Some(id), error);
        }
    }
}

// ----- UPCR-2026-009 / -010 / -011 handlers -----

/// The tool name of each transcript row, by index (UPCR-2026-039): for a
/// tool-result row, the name in the nearest earlier `tool_calls` entry with
/// the row's `tool_call_id` (a provider can reuse an id in a later turn);
/// `None` for every other row and for a result whose call the transcript no
/// longer holds. One pass over the whole transcript, so a hydrate `after`
/// cursor that skips the call row still names its result.
pub(super) fn hydrated_tool_names(messages: &[Message]) -> impl Iterator<Item = Option<&str>> {
    // Shared positional pair-and-consume resolution (octos-core): a reused
    // call id binds each result to its own turn's declaration.
    octos_core::transcript_projection::resolve_tool_names_positionally(messages).into_iter()
}

/// A transcript row's tool calls as hydrate carries them (UPCR-2026-039):
/// id and tool name, in call order, without the arguments.
pub(super) fn hydrated_tool_calls(
    msg: &Message,
) -> Vec<octos_ui_protocol::ui_protocol::HydratedToolCall> {
    msg.tool_calls
        .iter()
        .flatten()
        .map(|call| octos_ui_protocol::ui_protocol::HydratedToolCall {
            tool_call_id: call.id.clone(),
            tool_name: call.name.clone(),
        })
        .collect()
}

/// Recover the identity of a committed row after the legacy flat/per-user
/// merge changes its display index. The ledger's persisted timestamp and
/// typed owner are provenance; content/media only verify that provenance and
/// are never used to search for an equal-looking message. Both directions of
/// the mapping must be unique. Missing or conflicting evidence stays unmapped.
///
/// An exact existing ID remains compatible with historical producers whose
/// background row uses the explicitly recorded response-to client message as
/// its thread. Even a matching position-derived ID cannot override a typed
/// owner contradiction; rebinding requires the exact persisted parent/thread.
pub(super) fn hydrated_canonical_message_identities(
    session_id: &SessionKey,
    messages: &[Message],
    envelopes: &[octos_ui_protocol::ui_protocol::EnvelopeV2Notification],
) -> HashMap<usize, (String, bool)> {
    if envelopes.is_empty() {
        return HashMap::new();
    }
    struct Identity<'a> {
        message_id: &'a str,
        persisted_at: chrono::DateTime<Utc>,
        owner: &'a str,
        content: &'a str,
        media: &'a [String],
        background: bool,
    }
    fn identity(envelope: &EnvelopeV2) -> Option<Identity<'_>> {
        match &envelope.payload {
            PayloadV2::AssistantPersisted { text, meta, .. } => Some(Identity {
                message_id: &meta.message_id,
                persisted_at: meta.persisted_at,
                owner: &envelope.thread_id,
                content: text,
                media: &meta.media,
                background: false,
            }),
            PayloadV2::BackgroundChildCompleted {
                message_id,
                persisted_at,
                parent_turn_id,
                content,
                media,
                ..
            } => Some(Identity {
                message_id,
                persisted_at: *persisted_at,
                owner: parent_turn_id,
                content,
                media,
                background: true,
            }),
            _ => None,
        }
    }

    let mut current_ids = HashMap::new();
    let mut owners = HashMap::new();
    for (seq, message) in messages.iter().enumerate() {
        current_ids.insert(
            format!(
                "{}:{seq}:{}",
                session_id.0,
                message.timestamp.timestamp_nanos_opt().unwrap_or(0),
            ),
            seq,
        );
        if let Some(owner) = message.thread_id.as_deref() {
            owners
                .entry((message.timestamp, owner))
                .and_modify(|row| *row = None)
                .or_insert(Some(seq));
        }
    }

    // Replayed copies of the same typed record are harmless. A reused ID with
    // different ownership/payload is not authority for either candidate row.
    let mut references: HashMap<&str, Option<&EnvelopeV2>> = HashMap::new();
    for notification in envelopes {
        if notification.session_id != *session_id {
            continue;
        }
        let envelope = &notification.envelope;
        let Some(Identity { message_id, .. }) = identity(envelope) else {
            continue;
        };
        if message_id.is_empty() {
            continue;
        }
        references
            .entry(message_id)
            .and_modify(|previous| {
                if previous.is_some_and(|previous| {
                    previous.thread_id != envelope.thread_id || previous.payload != envelope.payload
                }) {
                    *previous = None;
                }
            })
            .or_insert(Some(envelope));
    }

    let mut resolved = HashMap::new();
    for envelope in references.into_values().flatten() {
        let Some(Identity {
            message_id,
            persisted_at,
            owner,
            content,
            media,
            background,
        }) = identity(envelope)
        else {
            continue;
        };
        let row = current_ids.get(message_id).copied().or_else(|| {
            (!owner.is_empty())
                .then(|| owners.get(&(persisted_at, owner)).copied().flatten())
                .flatten()
        });
        let Some(row) = row else {
            continue;
        };
        let message = &messages[row];
        let owner_matches = message.thread_id.as_deref().is_some_and(|thread| {
            !thread.is_empty()
                && (thread == owner
                    || matches!(
                        &envelope.payload,
                        PayloadV2::BackgroundChildCompleted {
                            response_to_client_message_id: Some(response_to),
                            ..
                        } if response_to == thread
                    ))
        });
        if owner.is_empty()
            || !owner_matches
            || message.role != MessageRole::Assistant
            || message.timestamp != persisted_at
            || message.content != content
            || message.media != media
        {
            continue;
        }
        resolved
            .entry(row)
            .and_modify(|identity| *identity = None)
            .or_insert(Some((message_id.to_owned(), background)));
    }
    resolved
        .into_iter()
        .filter_map(|(row, identity)| identity.map(|identity| (row, identity)))
        .collect()
}

// Keep redundant streaming history below a quarter of the frame ceiling.
// Otherwise thousands of tiny deltas make the generic frame truncator erase
// even short user/assistant text before it finally shrinks the replay array.
pub(super) fn compact_hydrate_projection_replay(
    events: Vec<EnvelopeV2>,
) -> (Vec<EnvelopeV2>, BTreeMap<String, u64>) {
    let mut threads: BTreeMap<String, Vec<EnvelopeV2>> = BTreeMap::new();
    let mut checkpoints = BTreeMap::new();
    for event in events {
        checkpoints
            .entry(event.thread_id.clone())
            .and_modify(|seq: &mut u64| *seq = (*seq).max(event.seq))
            .or_insert(event.seq);
        threads
            .entry(event.thread_id.clone())
            .or_default()
            .push(event);
    }
    let mut budget = MAX_TEXT_FRAME_BYTES / 4;
    let mut retained = Vec::new();
    for (_, mut thread) in threads {
        thread.sort_by_key(|event| event.seq);
        let complete = thread
            .iter()
            .enumerate()
            .all(|(index, event)| event.seq == index as u64 + 1);
        let bytes = serde_json::to_vec(&thread)
            .map(|bytes| bytes.len())
            .unwrap_or(usize::MAX);
        if complete && bytes <= budget {
            budget -= bytes;
            retained.extend(thread);
        } else {
            // Terminal state is not present in transcript rows. Keep it even
            // when the client reconstructs this thread from durable messages.
            retained.extend(
                thread
                    .into_iter()
                    .filter(|event| matches!(event.payload, PayloadV2::TurnTerminal { .. })),
            );
        }
    }
    retained.sort_by_key(|event| event.cursor.as_ref().map(|cursor| cursor.seq).unwrap_or(0));
    (retained, checkpoints)
}

/// A revoked grant cancels the session's old background work even when its
/// parent already ended. Valid transport loss deliberately does not call this.
async fn abort_revoked_ingress_background_work(
    active_turns: &SharedActiveTurns,
    contracts: &UiProtocolContractStores,
    ledger: &UiProtocolLedger,
    session_id: &SessionKey,
    profile_id: &str,
    turn_profile: &str,
    generation: u64,
) {
    let active = active_turns.lock().await;
    let Some(background_turns) = contracts
        .background_work
        .revoke_generation(session_id, profile_id, generation)
    else {
        return; // A later request already retired this socket's generation.
    };
    finish_revoked_ingress_background_work(
        active,
        contracts,
        ledger,
        session_id,
        profile_id,
        turn_profile,
        background_turns,
    )
    .await;
}

async fn finish_revoked_ingress_background_work(
    active: tokio::sync::MutexGuard<'_, HashMap<SessionKey, ActiveTurn>>,
    contracts: &UiProtocolContractStores,
    ledger: &UiProtocolLedger,
    session_id: &SessionKey,
    profile_id: &str,
    turn_profile: &str,
    background_turns: Vec<TurnId>,
) {
    // Continuation claim + admission uses this same mutex. Stop producers and
    // purge while admission is excluded, then interrupt any already-admitted
    // automatic turn. No session manager or gateway I/O under this lock.
    retire_background_continuations(contracts, ledger, session_id, profile_id, background_turns);
    let continuation = active
        .get(session_id)
        .filter(|turn| turn.owner.is_none() && turn.profile_id == turn_profile)
        .map(|turn| (turn.state.clone(), turn.interrupt_tx.clone()));
    drop(active);
    if let Some((state, interrupt_tx)) = continuation {
        let _ = capture_turn_interrupt(state, interrupt_tx, InterruptOrigin::IngressRevoked).await;
    }
}

async fn abort_single_turn(
    session_id: &SessionKey,
    registered: &ConnectionTurn,
    active_turns: &SharedActiveTurns,
    scopes: &ScopePolicy,
    ledger: &UiProtocolLedger,
    approvals: &PendingApprovalStore,
    user_questions: &PendingQuestionStore,
    origin: InterruptOrigin,
    code: &'static str,
    message: &'static str,
    live_ws: Option<&WsConnection>,
) {
    let turn_id = registered.turn_id.clone();
    let owned = {
        let active = active_turns.lock().await;
        // Reused client IDs do not confer ownership of a newer dispatch.
        if active
            .get(session_id)
            .is_some_and(|current| !registered.matches(current))
        {
            return;
        }
        active.get(session_id).cloned()
    };
    let mut aborted_state: Option<Arc<TokioMutex<TurnState>>> = None;
    let mut aborted_steer: Option<octos_agent::SharedSteerBuffer> = None;
    if let Some(active) = owned {
        aborted_state = Some(active.state.clone());
        aborted_steer = active.steer.clone();
        let _ = capture_turn_interrupt(active.state.clone(), active.interrupt_tx.clone(), origin)
            .await;
        active.turn_cancel.cancel();
        if let Some(prompt) = active.dispatched_prompt {
            let _ =
                tokio::time::timeout(TURN_TOOL_CANCEL_GRACE, prompt.agent_finished.clone()).await;
            prompt.abort_and_wait(Some(&active.abort)).await;
            prompt.persist(session_id).await;
        } else {
            active.abort.abort();
        }
    }
    release_peer_build_cache_slot(
        None,
        session_id,
        &turn_id,
        &registered.state,
        crate::build_cache::pool::SlotOutcome::Cancelled,
    );
    if let Some(state) = aborted_state
        && let Some(transition) = transition_to_terminal_settling_steers(
            state.as_ref(),
            TerminalReason::Interrupted,
            aborted_steer.as_ref(),
            SteerReturnSink::LedgerOnly { ledger },
            session_id,
            &turn_id,
        )
        .await
    {
        let event = TurnErrorEvent {
            session_id: session_id.clone(),
            topic: None,
            turn_id: turn_id.clone(),
            code: code.to_owned(),
            message: message.to_owned(),
            token_usage: None,
            partial_result: None,
        };
        let notif = UiNotification::TurnError(event.clone());
        let terminal_append = ledger.try_append_notification(notif.clone());
        if let Err(error) = &terminal_append {
            warn_ledger_failure(code, error);
        }
        if let Some(ws) = live_ws
            && let Ok(params) = serde_json::to_value(&event)
        {
            let _ = send_raw_notification_ephemeral(ws, notif.method(), params);
        }
        if let Some(data_dir) = ledger.config_data_dir() {
            crate::obs_events::append_obs_event(
                &data_dir,
                &crate::obs_events::ObsEvent::new("turn_error", message)
                    .session(Some(session_id.0.as_str())),
            );
        }
        if terminal_append.is_ok()
            && let Some(ack) = transition.ack
        {
            let _ = ack.send(());
        }
    }
    cancel_connection_turn_prompts(session_id, &turn_id, ledger, approvals, user_questions);
    let mut active = active_turns.lock().await;
    if active
        .get(session_id)
        .is_some_and(|current| registered.matches(current))
    {
        active.remove(session_id);
        scopes.evict_session(session_id);
    } else if !active.contains_key(session_id) {
        scopes.evict_session(session_id);
    }
}

async fn abort_connection_turns(
    active_turns: &SharedActiveTurns,
    connection_turns: &SharedConnectionTurns,
    scopes: &ScopePolicy,
    ledger: &UiProtocolLedger,
    approvals: &PendingApprovalStore,
    user_questions: &PendingQuestionStore,
) {
    let turns = std::mem::take(&mut *connection_turns.lock().await);
    for (session_id, registered) in turns {
        abort_single_turn(
            &session_id,
            &registered,
            active_turns,
            scopes,
            ledger,
            approvals,
            user_questions,
            InterruptOrigin::ConnectionClosed,
            "connection_closed",
            "Connection-bound turn stopped when its transport closed. Reconnect, review the retained prompt, and resend to start a new turn.",
            None,
        )
        .await;
    }
}

include!("ui_protocol_connection_prompts.rs");

/// The caller holds the admission lock. Purge before a replacement generation
/// can create tasks or continuations; delayed old sockets never enter here.
fn retire_background_continuations(
    contracts: &UiProtocolContractStores,
    ledger: &UiProtocolLedger,
    session: &SessionKey,
    profile: &str,
    turns: Vec<TurnId>,
) {
    default_agent_orchestrator().clear_revoked_ingress_continuations(session, profile);
    for turn in turns {
        cancel_connection_turn_prompts(
            session,
            &turn,
            ledger,
            &contracts.approvals,
            &contracts.user_questions,
        );
    }
    contracts.scopes.evict_session(session);
}

/// Serialize snapshot read and generation observation per session/profile.
/// Different sessions keep running during slow storage, while an older read
/// cannot complete after a replacement and overwrite its newer grant stamp.
/// Lock order: grant observation → active_turns → BackgroundWorkStore.
async fn lock_background_grant_observation(
    state: &AppState,
    session: &SessionKey,
    profile: &str,
) -> tokio::sync::OwnedMutexGuard<()> {
    state
        .server_runtime()
        .acquire_ingress_grant_lock(session, profile)
        .await
}

async fn load_background_grants(
    state: &AppState,
) -> eyre::Result<octos_agent::bridge::work_secret::WorkSecretGrantSnapshot> {
    state.work_secret_store.list_for_admission_async().await
}

fn observe_background_grant_read(
    read: &eyre::Result<octos_agent::bridge::work_secret::WorkSecretGrantSnapshot>,
    contracts: &UiProtocolContractStores,
    ledger: &UiProtocolLedger,
    session: &SessionKey,
    profile: &str,
    expected_hash: Option<&str>,
    fail_closed_on_error: bool,
) -> Result<crate::ui_stores::background_work::Observation, RpcError> {
    let grants = match read {
        Ok(snapshot) => snapshot.records().to_vec(),
        Err(error) if !fail_closed_on_error => {
            // Ordinary browser / non-ingress turn (T-0309): a corrupt or
            // unreadable grants file must not strip existing browser
            // capabilities, and must NOT be read as a revocation (which would
            // retire and cancel legitimate background work). Degrade to a
            // read-only observation of the current generation; nothing is
            // cached, so the next admission after the file is repaired
            // observes normally. The error detail names no credential.
            warn!(%error,
                "cannot read ingress grants; admitting non-ingress turn without generation change");
            return Ok(contracts.background_work.peek(session, profile));
        }
        Err(error) => {
            // Ingress bind (a secret was presented) stays fail-closed.
            warn!(%error, "cannot read ingress grants at turn admission");
            return Err(RpcError::internal_error(
                "Cannot verify the session's background-work generation",
            ));
        }
    };
    observe_background_grant_snapshot(
        contracts,
        ledger,
        session,
        profile,
        grants,
        expected_hash,
        chrono::Utc::now(),
    )
}

fn observe_background_grant_snapshot(
    contracts: &UiProtocolContractStores,
    ledger: &UiProtocolLedger,
    session: &SessionKey,
    profile: &str,
    grants: Vec<octos_agent::bridge::work_secret::WorkSecretGrantRecord>,
    expected_hash: Option<&str>,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<crate::ui_stores::background_work::Observation, RpcError> {
    let stamp = grants
        .into_iter()
        .find(|grant| grant.session_id == session.0)
        .map(|grant| crate::ui_stores::background_work::GrantStamp {
            active: grant.active(now),
            token_hash: grant.token_hash,
            created_at: grant.created_at,
        });
    if expected_hash.is_some_and(|hash| {
        !stamp
            .as_ref()
            .is_some_and(|grant| grant.active && grant.token_hash == hash)
    }) {
        return Err(RpcError::invalid_request(
            "Session ingress grant changed during connection bind",
        ));
    }
    let mut observed = contracts.background_work.observe(session, profile, stamp);
    if let Some(turns) = observed.retired.take() {
        retire_background_continuations(contracts, ledger, session, profile, turns);
        // Preserve the distinction for socket bind, which must interrupt an
        // already-admitted automatic turn after releasing the global lock.
        observed.retired = Some(Vec::new());
    }
    Ok(observed)
}

/// The background-work scope an ingress socket owns, resolved in the order
/// turn admission uses, so a revocation reaches the profile the work runs under.
fn ingress_background_profile(
    state: &AppState,
    session_id: &SessionKey,
    connection_profile_id: Option<&str>,
) -> String {
    let active = session_id
        .profile_id()
        .or(connection_profile_id)
        .map(ToOwned::to_owned)
        .or_else(|| state.server_runtime().session_open_profiles.lookup(session_id));
    resolve_session_profile_runtime(state, active.as_deref())
        .map(|runtime| runtime.profile_id.clone())
        .or(active)
        .unwrap_or_else(|| MAIN_PROFILE_ID.to_owned())
}

async fn reject_ingress_bind(
    active: tokio::sync::MutexGuard<'_, HashMap<SessionKey, ActiveTurn>>,
    contracts: &UiProtocolContractStores,
    ledger: &UiProtocolLedger,
    scope: &SessionIngressScope,
    profile: &str,
    turn_profile: &str,
) -> (u16, &'static str) {
    let background_turns = contracts.background_work.revoke_active_grant(
        &scope.session_id,
        profile,
        &octos_agent::bridge::work_secret::hash_token(&scope.token),
        scope.grant_created_at,
    );
    if let Some(background_turns) = background_turns {
        finish_revoked_ingress_background_work(
            active,
            contracts,
            ledger,
            &scope.session_id,
            profile,
            turn_profile,
            background_turns,
        )
        .await;
    } else {
        drop(active);
    }
    (1008, "session_ingress_revoked")
}

async fn bind_ingress_generation(
    state: &AppState,
    contracts: &UiProtocolContractStores,
    ledger: &UiProtocolLedger,
    active_turns: &SharedActiveTurns,
    scope: &SessionIngressScope,
    profile: &str,
    turn_profile: &str,
) -> Result<(u64, crate::ui_stores::background_work::ScopeLease), (u16, &'static str)> {
    // Complete the blocking read before taking the global admission lock. The
    // same snapshot and timestamp still drive validation and observation.
    let _grant_guard = lock_background_grant_observation(state, &scope.session_id, profile).await;
    let grant_snapshot = state
        .work_secret_store
        .list_for_admission_async()
        .await
        .map_err(|error| {
            warn!(%error, "cannot read ingress grants during connection bind");
            (1011, "session_ingress_unavailable")
        })?;
    let active = active_turns.lock().await;
    let now = chrono::Utc::now();
    let grant = match octos_agent::bridge::work_secret::WorkSecretGrantStore::validate_records_at(
        grant_snapshot.records(),
        &scope.session_id.0,
        &scope.token,
        now,
    ) {
        Ok(grant) if grant.created_at == scope.grant_created_at => grant,
        Ok(_) | Err(_) => {
            return Err(reject_ingress_bind(
                active,
                contracts,
                ledger,
                scope,
                profile,
                turn_profile,
            )
            .await);
        }
    };
    let observed = match observe_background_grant_snapshot(
        contracts,
        ledger,
        &scope.session_id,
        profile,
        grant_snapshot.records().to_vec(),
        Some(&grant.token_hash),
        now,
    ) {
        Ok(observed) => observed,
        Err(_) => {
            return Err(reject_ingress_bind(
                active,
                contracts,
                ledger,
                scope,
                profile,
                turn_profile,
            )
            .await);
        }
    };
    let continuation = observed
        .retired
        .and_then(|_| active.get(&scope.session_id))
        .filter(|turn| turn.owner.is_none() && turn.profile_id == turn_profile)
        .map(|turn| (turn.state.clone(), turn.interrupt_tx.clone()));
    drop(active);
    drop(grant_snapshot);
    if let Some((state, interrupt_tx)) = continuation {
        let _ = capture_turn_interrupt(state, interrupt_tx, InterruptOrigin::IngressRevoked).await;
    }
    Ok((observed.generation, observed.lifetime))
}

async fn apply_team_revocation_recv(
    res: Result<
        crate::api::team_auth::TeamRevocationEvent,
        tokio::sync::broadcast::error::RecvError,
    >,
    rx: &mut Option<tokio::sync::broadcast::Receiver<crate::api::team_auth::TeamRevocationEvent>>,
    ws: &WsConnection,
    state: &Arc<AppState>,
    identity: Option<&AuthIdentity>,
    profile_hint: Option<&str>,
    live: (
        &SharedLiveForwarders,
        &SharedActiveTurns,
        &SharedConnectionTurns,
        &UiProtocolContractStores,
        &UiProtocolLedger,
    ),
) {
    match res {
        Ok(revocation) => {
            apply_team_revocation(ws, state, identity, profile_hint, &revocation, live).await;
        }
        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
            if let Some(AuthIdentity::User { id: uid, .. }) = identity {
                let synthetic = crate::api::team_auth::TeamRevocationEvent {
                    membership_id: String::new(),
                    user_id: uid.clone(),
                    workspace_id: None,
                    new_seat: None,
                    member_revision: 0,
                    grant_revision: 0,
                    reason: "lagged".into(),
                };
                apply_team_revocation(ws, state, identity, profile_hint, &synthetic, live).await;
            }
        }
        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
            *rx = None;
        }
    }
}

async fn apply_team_revocation(
    ws: &WsConnection,
    state: &Arc<AppState>,
    identity: Option<&AuthIdentity>,
    profile_hint: Option<&str>,
    revocation: &crate::api::team_auth::TeamRevocationEvent,
    live: (
        &SharedLiveForwarders,
        &SharedActiveTurns,
        &SharedConnectionTurns,
        &UiProtocolContractStores,
        &UiProtocolLedger,
    ),
) {
    let (live_forwarders, active_turns, connection_turns, contracts, ledger) = live;
    if !matches!(identity, Some(AuthIdentity::User { id, .. }) if id == &revocation.user_id) {
        return;
    }
    let _ = send_raw_notification_ephemeral(
        ws,
        crate::api::team_auth::TEAM_GRANT_REVOKED,
        serde_json::to_value(revocation).unwrap_or_default(),
    );
    let mut forwarders = live_forwarders.lock().await;
    let drop_keys: Vec<_> = forwarders
        .keys()
        .filter(|k| {
            crate::api::team_scope::session_matches_revocation(
                state,
                identity,
                profile_hint,
                k,
                revocation,
            )
        })
        .cloned()
        .collect();
    for key in drop_keys {
        if let Some(handle) = forwarders.remove(&key) {
            handle.abort();
        }
    }
    drop(forwarders);
    let revoked_turns: Vec<_> = {
        let mut turns = connection_turns.lock().await;
        let keys: Vec<_> = turns
            .keys()
            .filter(|k| {
                crate::api::team_scope::session_matches_revocation(
                    state,
                    identity,
                    profile_hint,
                    k,
                    revocation,
                )
            })
            .cloned()
            .collect();
        keys.into_iter()
            .filter_map(|k| turns.remove(&k).map(|reg| (k, reg)))
            .collect()
    };
    for (session_id, registered) in revoked_turns {
        abort_single_turn(
            &session_id,
            &registered,
            active_turns,
            &contracts.scopes,
            ledger,
            &contracts.approvals,
            &contracts.user_questions,
            InterruptOrigin::IngressRevoked,
            "team_access_revoked",
            "Team workspace grant was revoked or downgraded; running turn cancelled.",
            Some(ws),
        )
        .await;
    }
}

//! Session scope validation, `session/open`, workspace/sandbox validation, and profile runtime bootstrap.

use super::*;

pub(super) fn authenticated_profile_id(identity: &AuthIdentity) -> Option<&str> {
    match identity {
        AuthIdentity::User { id, .. } if !id.is_empty() => Some(id),
        AuthIdentity::User { .. } | AuthIdentity::Admin => None,
    }
}

pub(crate) fn validate_session_scope(
    runtime: &ServerRuntime,
    session_id: &SessionKey,
    requested_profile_id: Option<&str>,
    connection_profile_id: Option<&str>,
) -> Result<Option<String>, RpcError> {
    if requested_profile_id.is_some_and(str::is_empty) {
        return Err(RpcError::invalid_params("profile_id cannot be empty"));
    }

    if let Some(connection_profile_id) = connection_profile_id {
        validate_authenticated_session_scope(
            runtime,
            session_id,
            requested_profile_id,
            connection_profile_id,
        )?;
        return Ok(Some(connection_profile_id.to_string()));
    }

    if let (Some(requested_profile_id), Some(session_profile_id)) =
        (requested_profile_id, session_id.profile_id())
    {
        if requested_profile_id != session_profile_id {
            return Err(profile_mismatch_error(
                "profile_id does not match session_id profile",
                session_profile_id,
                Some(requested_profile_id),
            ));
        }
    }

    Ok(requested_profile_id
        .map(ToOwned::to_owned)
        .or_else(|| session_bound_profile_id(runtime, session_id)))
}

pub(super) fn validate_authenticated_session_scope(
    runtime: &ServerRuntime,
    session_id: &SessionKey,
    requested_profile_id: Option<&str>,
    connection_profile_id: &str,
) -> Result<(), RpcError> {
    if requested_profile_id.is_some_and(|profile_id| profile_id != connection_profile_id) {
        return Err(authenticated_scope_mismatch_error(
            "profile_id is outside the authenticated profile",
            connection_profile_id,
            requested_profile_id,
        ));
    }

    match session_bound_profile_id(runtime, session_id) {
        Some(session_profile_id) if session_profile_id == connection_profile_id => Ok(()),
        Some(session_profile_id) => Err(authenticated_scope_mismatch_error(
            "session_id is outside the authenticated profile",
            connection_profile_id,
            Some(&session_profile_id),
        )),
        // SPA convention: a fresh session uses a raw `web-N` id with no
        // profile prefix. Accept it under profile auth — the auth layer
        // is the gate, the session_id is just an opaque per-tab handle.
        // PR #857 originally landed this. PR #926 inadvertently added
        // `auth_scope_violation: true` here, which the new 1008
        // close-on-auth-scope-violation path then weaponized — every
        // OTP-authenticated browser session was 1008-closed on
        // `session/open` and the SPA fell into a reconnect storm.
        // Mini5 OTP-flow probe (2026-05-13) reproduced this.
        None => Ok(()),
    }
}

pub(super) fn profile_mismatch_error(
    message: &'static str,
    expected_profile_id: &str,
    actual_profile_id: Option<&str>,
) -> RpcError {
    RpcError::invalid_params(message).with_data(json!({
        "expected_profile_id": expected_profile_id,
        "actual_profile_id": actual_profile_id,
    }))
}

/// Profile-mismatch variant emitted only when the connection IS authenticated
/// (i.e. carries an `AuthIdentity::User`) and the requested scope falls
/// outside that user's profile. The `auth_scope_violation` data tag drives
/// the WS close-code 1008 emit per the SPA bridge contract (Web PR #114) —
/// see `is_auth_scope_violation` for the consumer side.
pub(super) fn authenticated_scope_mismatch_error(
    message: &'static str,
    expected_profile_id: &str,
    actual_profile_id: Option<&str>,
) -> RpcError {
    RpcError::invalid_params(message).with_data(json!({
        "expected_profile_id": expected_profile_id,
        "actual_profile_id": actual_profile_id,
        "auth_scope_violation": true,
    }))
}

/// True iff the error was produced by `validate_authenticated_session_scope`,
/// i.e. the request was rejected because the authenticated identity's profile
/// id does not match the requested session scope. Auth-related rejections
/// trigger a WS close-code 1008 emit so the SPA `crew:auth_expired` listener
/// fires; non-auth `invalid_params` errors (e.g. malformed input) do not.
pub(super) fn is_auth_scope_violation(error: &RpcError) -> bool {
    error
        .data
        .as_ref()
        .and_then(|data| data.get("auth_scope_violation"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

// The session/open pipeline needs the approval and question stores, live
// forwarders, negotiated features, and the caller's profile scope as separate
// pieces — a flat dependency list, not a missing struct.
#[allow(clippy::too_many_arguments, dead_code)]
pub(super) async fn handle_session_open(
    ws: &WsConnection,
    state: &Arc<AppState>,
    ledger: &Arc<UiProtocolLedger>,
    approvals: &PendingApprovalStore,
    questions: &PendingQuestionStore,
    live_forwarders: &SharedLiveForwarders,
    connection_profile_id: Option<&str>,
    pinned_profile_id: Option<&str>,
    features: ConnectionUiFeatures,
    id: String,
    params: SessionOpenParams,
    session_ingress: bool,
) -> bool {
    handle_session_open_with_mode(
        ws,
        state,
        ledger,
        approvals,
        questions,
        live_forwarders,
        connection_profile_id,
        pinned_profile_id,
        features,
        id,
        params,
        session_ingress,
        false,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_session_open_with_mode(
    ws: &WsConnection,
    state: &Arc<AppState>,
    ledger: &Arc<UiProtocolLedger>,
    approvals: &PendingApprovalStore,
    questions: &PendingQuestionStore,
    live_forwarders: &SharedLiveForwarders,
    connection_profile_id: Option<&str>,
    // #2067 — the profile this connection is FROZEN to for its whole lifetime,
    // or `None` when the transport has no such pin. Used only to decide whether
    // the session scope may serve as a DELIVERY filter; it never changes what
    // the session resolves to. See `ledger_event_matches_profile_scope`.
    pinned_profile_id: Option<&str>,
    features: ConnectionUiFeatures,
    id: String,
    mut params: SessionOpenParams,
    session_ingress: bool,
    session_create: bool,
) -> bool {
    normalize_session_open_params_topic(&mut params);
    let _sample_lock = if chat_workspace::sample_mode(&params.session_id).is_some() {
        Some(chat_workspace::lock_samples().await)
    } else {
        None
    };
    let topic_scope = params.topic.clone();

    // Subscribe to the live ledger broadcast BEFORE the replay query so any
    // event that lands while we're still computing replay/opened sits in the
    // broadcast buffer and gets emitted by the forwarder once we hand it off
    // (filtered to seq > replay snapshot head to avoid duplicating replay).
    // Issue #760: without this, late background-task artifacts (deep_research
    // result, mofa podcast, run_pipeline output, TTS audio) reach the ledger
    // but never push to the live WS.
    // #2890 follow-up: a `session_ref` open arrives with an EMPTY
    // `session_id`; subscribing to that empty key would bind the live
    // forwarder to a channel no real event is ever published on, so the
    // ref-opened connection never receives title/status/message/terminal
    // events. Resolve the ref up front (read-only lookup) and subscribe to
    // the RESOLVED session identity instead. Legacy `session_id` opens are
    // unchanged; an unresolvable ref falls through to the raw id and the
    // open's own not_found error path below.
    let service = SessionTurnService::new(state, ledger);
    let session_id_for_subscribe = service.open_target(connection_profile_id, &params);
    let live_rx = ledger.subscribe(&session_id_for_subscribe);

    // #2065 — retire the PREVIOUS forwarder for this session BEFORE
    // `open_session_result` computes the replay baseline (order: subscribe
    // new receiver → retire old lane → baseline → replay → response →
    // pump). With the old order the previous pump stayed live through the
    // new replay window and could deliver a post-baseline event
    // CONCURRENTLY with the replay that also carries it. abort+join fully
    // retires the lane:
    // every await point in the forwarder (recv, the offloaded send's
    // capacity park) is cancellable, and an enqueue is an atomic
    // `try_send` — there is no detached in-flight segment for the join to
    // miss (see `send_durable_offloaded`).
    //
    // Delivery semantics across the handover are AT-LEAST-ONCE, not
    // exactly-once (#2065, tracked): a durable frame the
    // old lane already delivered may be re-delivered by this open's replay
    // (the client's `after` cursor lags what was enqueued), and the client
    // merges durable frames by id/cursor — the normal reconnect-replay
    // overlap every reopen already has. What the retire-before-baseline
    // order guarantees is the absence of CONCURRENT old-pump/new-replay
    // delivery, not global dedupe.
    let previous_forwarder = live_forwarders
        .lock()
        .await
        .remove(&session_id_for_subscribe);
    let reopening = previous_forwarder.is_some();
    if let Some(previous) = previous_forwarder {
        previous.abort();
        let _ = previous.await;
    }

    // R-05 (robust audit): admit before doing any open work — a connection
    // could otherwise install one forwarder task + map entry + ledger
    // subscription per distinct session forever. Refusal drops the fresh
    // broadcast receiver and prunes the idle subscriber slot, mirroring the
    // scope-error path below.
    let forwarder_permit = match admit_live_forwarder(
        live_forwarders,
        &session_id_for_subscribe,
        reopening,
    )
    .await
    {
        ForwarderAdmission::Admitted(permit) => Some(permit),
        ForwarderAdmission::Refused(scope) => {
            drop(live_rx);
            ledger.prune_subscriber_if_idle(&session_id_for_subscribe);
            let _ = send_rpc_error(
                ws,
                Some(id),
                RpcError::internal_error(format!(
                    "session/open refused: the {scope} live-session limit ({} per connection, {} process-wide) is reached; close or delete unused sessions first",
                    MAX_LIVE_FORWARDERS_PER_CONNECTION,
                    MAX_LIVE_FORWARDERS_GLOBAL,
                ))
                .with_data(serde_json::json!({
                    "kind": "session_open_limit_reached",
                    "scope": scope,
                })),
            );
            return false;
        }
    };

    let mut outcome = match service
        .open(
            ws,
            approvals,
            questions,
            connection_profile_id,
            pinned_profile_id,
            features,
            params,
            session_ingress,
            session_create,
            &session_id_for_subscribe,
        )
        .await
    {
        Ok(outcome) => outcome,
        Err(refused) => {
            // Drop the receiver, then opportunistically reclaim the
            // broadcast sender slot if no other connection is subscribed
            // (codex MUST-FIX-3: failure paths previously leaked one
            // sender per failed open).
            drop(live_rx);
            ledger.prune_subscriber_if_idle(&session_id_for_subscribe);
            refused.send(ws, id);
            return false;
        }
    };
    // #2067 (H2) — this session's resolved profile, captured for the live
    // forwarder installed at the end of this function. It is deliberately a
    // per-forwarder value and NOT connection-wide state: a connection keeps one
    // forwarder PER SESSION, and an unscoped connection may open a second
    // session under a different profile. Sharing one mutable cell across
    // forwarders let the second open silently retarget the first session's
    // pump, starving it of every profile-carrying frame.
    let live_profile_scope = outcome.profile_scope.clone();
    // A successful coding-session open joins its canonical workspace team.
    // App peers/context sessions keep their host-owned lifecycle and authority.
    if !session_ingress && peer_handoff_allowed_for_session(&session_id_for_subscribe) {
        let opened = &outcome.result.opened;
        if let (Some(runtime), Some(workspace)) = (
            resolve_session_profile_runtime(state, opened.active_profile_id.as_deref()),
            opened.workspace_root.as_deref(),
        ) {
            // Eviction must not take the seat of a session whose turn is
            // still able to record a result into the team (#2741).
            let turn_active = active_turn_sessions(&state.server_runtime().active_turns).await;
            if let Err(error) = state.ui_protocol.workspace_teams.join(
                &runtime.data_dir,
                Path::new(workspace),
                &opened.session_id,
                ws.connection_id.0,
                &turn_active,
            ) {
                // The join failure degrades to "opened, outside the team"
                // (#2741): a fail-closed refusal here bricks long-lived
                // workspaces — the lifetime member accumulation + the 1024
                // hard cap mean every open past the cap permanently fails.
                // The session stays fully usable (the memory/skills/history
                // bindings are durable, not team-gated); the team features
                // (shared history, team messaging) are absent, and the
                // operator sees the reason in the logs.
                tracing::error!(
                    session = %opened.session_id,
                    workspace = %workspace,
                    %error,
                    "workspace team join failed; the session opened outside the team"
                );
            }
        }
    }

    // #1594 follow-up: a session-ingress connection may only call the
    // session-scoped surface, so the SessionOpened reply it receives must not
    // advertise the raw/global methods it would be denied. Filter only this
    // direct reply; the ledger-broadcast copy other connections observe is
    // untouched (it reflects the session's negotiated features, not this
    // credential's scope).
    if session_ingress {
        filter_capabilities_for_session_ingress(&mut outcome.result.opened.capabilities);
    }
    if ws.is_external() {
        filter_capabilities_for_host_managed_external(&mut outcome.result.opened.capabilities);
    }
    let spend_profile = pinned_profile_id
        .map(str::to_owned)
        .or_else(|| outcome.result.opened.active_profile_id.clone());
    let opened_ref = outcome.result.session_ref.clone();
    let result = match serde_json::to_value(outcome.result) {
        Ok(result) => result,
        Err(error) => {
            let _ = send_rpc_error(
                ws,
                Some(id),
                RpcError::internal_error(format!(
                    "failed to serialize session/open result: {error}"
                )),
            );
            return false;
        }
    };
    // session/open reply is the lifecycle frame that the client blocks on;
    // if it fails the connection is doomed for this command.
    if send_rpc_result(ws, id, result).is_err() {
        return false;
    }
    // Replay frames are durable: drops surface as `protocol/replay_lossy`
    // and the client can refetch via REST.
    //
    // Capability filtering is shared between live and reconnect replay. Canonical
    // v2 envelopes bypass obsolete feature gates; historical source records still
    // use their relevant compatibility gates.
    //
    // We silently skip filtered events rather than emitting
    // `protocol/replay_lossy`. The client never asked for these events,
    // so dropping them is not lossy from their perspective.
    //
    // Reusing the helper keeps replay and live capability behavior in lockstep.
    //
    // No profile-scope arm here: `open_session_result` already retained this
    // exact vector against this exact scope (`outcome.profile_scope`), so a
    // second filter could never fire — and reading it as an independent gate
    // would overstate the delivery path's defences.
    for event in outcome.replay {
        let projected = project_lifecycle_event_to_v2_wire(ledger, &event.event, &event.cursor);
        let mut event_for_wire =
            context_event_for_features(projected.unwrap_or(event.event), features);
        project_session_opened_for_external(&mut event_for_wire, ws.is_external());
        if !live_event_passes_capability_filter(&event_for_wire, features) {
            continue;
        }
        let _ = send_ledger_event_durable(ws, ledger, event_for_wire);
    }
    spend_rpc::replay(
        ws,
        state,
        ledger,
        &session_id_for_subscribe,
        spend_profile.as_deref(),
    )
    .await;
    for event in outcome.pending_approvals {
        let _ = send_ledger_event_durable(
            ws,
            ledger,
            UiProtocolLedgerEvent::Notification(UiNotification::ApprovalRequested(event)),
        );
    }
    // UPCR-2026-023: replay still-pending structured user-questions, gated by
    // `user_question.v1`. A client that did not negotiate the feature never
    // received a `user_question/requested` it could answer, so it must not
    // get one on reconnect either — run each through the same per-connection
    // capability filter the live broadcast uses so replay and live stay in
    // lockstep with the other replay gates above).
    for event in outcome.pending_questions {
        let ledger_event =
            UiProtocolLedgerEvent::Notification(UiNotification::UserQuestionRequested(event));
        if !live_event_passes_capability_filter(&ledger_event, features) {
            continue;
        }
        let _ = send_ledger_event_durable(ws, ledger, ledger_event);
    }
    // Baseline = head_seq captured atomically with replay (codex MUST-FIX-1).
    // Using opened_event.cursor.seq instead would silently filter out any
    // event that happened to land between replay and the session/open
    // append, exactly the gap codex flagged.
    let baseline_seq = outcome.replay_baseline_seq;
    let session_id = match &outcome.opened_event.event {
        UiProtocolLedgerEvent::Notification(UiNotification::SessionOpened(opened)) => {
            opened.session_id.clone()
        }
        _ => session_id_for_subscribe,
    };

    // C8 / GAP A: replay the supervisor's CURRENT task snapshot to this
    // freshly-opened / reconnecting connection as `task/updated` events. A
    // TUI starts with an empty `session.tasks` and only applies incremental
    // updates, so without this it cannot see tasks that were already running
    // when it connected (it would have to wait for the next live transition,
    // and a stable long-running task may never produce one). Each task is
    // routed through the SAME mapping live updates use
    // (`background_task_to_progress_json` -> `map_progress_json`), so the wire
    // shape is identical to a live `task/updated`.
    //
    // These are sent EPHEMERAL (direct to this connection, NOT appended to the
    // ledger): the snapshot is catch-up state for one client, not a new event
    // in session history. Any historical durable `task/updated` events were
    // already shipped by the replay loop above; the client merges by `task_id`
    // (last-write-wins), so a duplicate is harmless and the latest state wins.
    if let Some(store) = state.task_query_store.as_ref() {
        for (task, _data_dir) in store.raw_tasks_for_session(&session_id.0) {
            if let Some(notification) = replay_task_updated_notification(&session_id, &task) {
                let _ = send_notification_ephemeral(ws, ledger, notification);
            }
        }
    }

    // #1594 follow-up: the SessionOpened NOTIFICATION is a documented
    // capability-discovery path (UPCR-2026-007), so an ingress connection's
    // direct-sent copy must be filtered just like the RPC result was. This
    // mutates only the per-connection clone in `outcome`; the shared ledger
    // entry (already appended, broadcast to other connections) is untouched, and
    // `send_ledger_event_durable` sends without re-appending.
    if session_ingress {
        if let UiProtocolLedgerEvent::Notification(UiNotification::SessionOpened(opened)) =
            &mut outcome.opened_event.event
        {
            filter_capabilities_for_session_ingress(&mut opened.capabilities);
        }
    }
    project_session_opened_for_external(&mut outcome.opened_event.event, ws.is_external());
    let ledger_for_forwarder = ledger.clone();
    let opened_event_for_wire =
        context_event_for_features(outcome.opened_event.event, ws.snapshot_live_features());
    let _ = send_ledger_event_durable(ws, ledger, opened_event_for_wire);

    // Hand the broadcast receiver to the per-session live pump. The
    // previous forwarder was already retired BEFORE the replay baseline
    // was computed (W6.1, top of this function); the in-spawn retire is an
    // idempotent second line of defense for direct callers.
    spawn_live_forwarder(
        ws.clone(),
        ledger_for_forwarder,
        session_id,
        opened_ref,
        outcome.workspace,
        baseline_seq,
        ws.connection_id,
        features,
        topic_scope,
        live_profile_scope,
        live_rx,
        live_forwarders.clone(),
        forwarder_permit,
    )
    .await;
    true
}

pub(super) fn normalize_session_open_params_topic(params: &mut SessionOpenParams) {
    let topic = normalized_topic(params.topic.as_deref())
        .or_else(|| params.session_id.topic().map(ToOwned::to_owned));
    params.topic = topic.clone();
    if let Some(topic) = topic.as_deref() {
        params.session_id = session_key_with_optional_topic(&params.session_id, Some(topic));
    }
}

pub(super) fn normalized_topic(topic: Option<&str>) -> Option<String> {
    topic
        .map(str::trim)
        .filter(|topic| !topic.is_empty())
        .map(ToOwned::to_owned)
}

pub(super) fn ledger_event_matches_topic_scope(
    event: &UiProtocolLedgerEvent,
    topic_scope: Option<&str>,
) -> bool {
    // Topic scoping consults `event.topic()`, which now reads the
    // explicit `topic` field carried on every variant whose emit site
    // can drop the topic suffix from `session_id` (TurnStarted,
    // MessageDelta, ToolStarted/Progress/Completed, Approval*, Task*,
    // TurnCompleted/Error/SpawnComplete, projection envelopes,
    // FileAttached, SessionEventBridged). #1329 closes the P0-A class
    // routing drop: emitters populate `topic` from the upstream
    // SessionKey BEFORE any `base_key()` strip, so a topic-scoped
    // subscriber routes the event correctly even when `session_id`
    // was rebuilt from `base_key()` (the gap that previously
    // dropped `file/attached` in slides soak round-13 and was
    // patched with a single-variant exemption — the exemption is
    // no longer needed now that every vulnerable variant carries
    // explicit topic).
    let event_topic = event
        .topic()
        .map(str::trim)
        .filter(|topic| !topic.is_empty());
    match topic_scope.map(str::trim).filter(|topic| !topic.is_empty()) {
        Some(topic) => event_topic == Some(topic),
        None => event_topic.is_none(),
    }
}

/// #2067 — a durable event that names a profile must reach ONLY connections
/// resolved to that profile. This filter runs at both delivery boundaries
/// (the `replay.retain` in `open_session_result` and the live forwarder
/// pump), so a variant it does not recognise
/// leaks across tenants on every shared/unprofiled wire session key — which is
/// exactly what `session/goal/updated` and `session/goal/cleared` did — and
/// what the `loop/*` and `monitor/*` frames beside them did, since most of them
/// are appended DURABLY by the same `record_autonomy_rpc_evidence` ->
/// `send_notification_durable` dispatch and all of them carry tenant text
/// (goal objective, loop prompt, monitor argv/name).
///
/// `MonitorFired`, `MonitorExpired` and `BackgroundActivity` are the
/// exceptions to "stamped by
/// `resolve_autonomy_profile_id`": all three are emitted off runtime sites
/// from a stored record (the continuation drain for a fire, the expiry
/// transition for an expiry), and that record's profile is the TURN's
/// `ProfileRuntime` id whenever the monitor or fleet was created by a model
/// tool. Filtering them is safe only because
/// [`connection_filterable_profile_scope`] refuses to filter on a scope that
/// can disagree with the turn's profile.
///
/// `profile_id` is the connection's RESOLVED scope and is always a concrete
/// string — [`WsConnection`] seeds [`MAIN_PROFILE_ID`] and `session/open`
/// overwrites it with `open_session_result`'s
/// `active_profile_id.unwrap_or(MAIN_PROFILE_ID)`. `_main` is therefore a real
/// scope on both sides of the wire, NOT a wildcard: the emitters normalize the
/// same way (`resolve_autonomy_profile_id` returns `_main` for an unprofiled
/// deployment), and treating an unscoped connection as "authorized for any
/// profile" is deployment-dependent — see the KNOWN LIMITATION on the
/// interactive goal-charge binding.
///
/// NOT filtered, deliberately: `AgentUpdated`, `PeerStaged` and `PeerClosed`.
/// All three are durable and all three leak, but they are stamped from the
/// TURN's `ProfileRuntime` rather than from `validate_session_scope`, and those
/// two resolutions diverge when an unscoped connection carries a routed profile
/// (`connection_profile_id.or(routed_profile_id)` — `validate_session_scope`
/// never consults the routed id). Filtering them before that divergence is
/// closed would starve exactly the reconnect-replay path they exist for. See
/// issue #2081.
///
/// Every arm below prefers the event's top-level stamp and falls back to the
/// profile on the record it carries. The fallback is not cosmetic: the
/// `loop/pause`, `loop/resume` and `loop/delete` results omit the top-level
/// `profile_id` entirely (see `AgentOrchestrator::control_loop`) and only the
/// nested `loop` record names the owner. A fallback can only ever NARROW an
/// event's audience, never widen it.
/// #2067 — the profile scope a connection may be FILTERED against, or `None`
/// when it has none and every delivery must pass.
///
/// Filtering is sound only when the scope a forwarder captured at
/// `session/open` provably equals the profile that session's TURNS run under,
/// for the whole life of the forwarder. That matters because a turn's
/// `ProfileRuntime` hard-binds its profile onto every record the model's tools
/// create (`runtime/profile.rs` registers `MonitorCreateTool::new(profile.id)`,
/// and the tool persists that id), and the durable frames those records emit
/// carry it. Filter against a scope the turn does not share and the connection
/// is starved of its OWN data — fatally so for `background/activity`, whose
/// sink appends over a detached connection and therefore has no delivery path
/// except replay and live fan-out.
///
/// The turn resolves
/// `session.profile_id().or(connection.or(routed.or(session_open)))`, and both
/// `routed` and `session_open` are per-CONNECTION mutable state: `session_open`
/// is a single cell that every successful open overwrites, so opening a second
/// bare session under another profile retargets the turns of the FIRST one.
/// A per-session captured scope can never track that.
///
/// The one binding that cannot drift is an authenticated connection profile:
/// it is frozen at WS upgrade, and `validate_authenticated_session_scope`
/// forces every session opened on that connection to it or rejects the open
/// outright. So the whole connection has exactly one profile, every forwarder
/// captures it, and `connection.or(..)` short-circuits onto it for every turn.
/// That is the only case this filter may act on, and it is exactly the case
/// #2067 reports: a tenant is an authenticated user.
///
/// A routed profile cannot break this even when it names a DIFFERENT profile —
/// which it legitimately can, since an admin-role user is authorized for every
/// profile and a parent user for its owned subaccounts, and both still present
/// an authenticated `connection_profile_id`. `connection.or(routed)` never
/// reaches `routed` while the connection profile is set, and a session key
/// belonging to another profile is rejected before any turn starts.
///
/// Callers pass `None` for a transport whose binding is NOT frozen — stdio
/// rebinds `connection_profile_id_owned` after every successful open, so it
/// drifts exactly as `session_open` does and must not be filtered. Declining to
/// filter costs no tenant isolation: an unscoped WS connection is an
/// admin/operator authorized for every profile (or auth is disabled and every
/// route is deliberately open), and stdio is a single local user.
pub(super) fn ledger_event_matches_profile_scope(
    event: &UiProtocolLedgerEvent,
    profile_id: Option<&str>,
) -> bool {
    // `None` = this connection's scope is not a tenant boundary (see
    // `connection_filterable_profile_scope`); deliver everything.
    let Some(profile_id) = profile_id else {
        return true;
    };
    let UiProtocolLedgerEvent::Notification(notification) = event else {
        return true;
    };
    match notification {
        UiNotification::SkillActionJobUpdated(update) => update.profile_id == profile_id,
        // The goal chip's reducers are session-keyed and apply `updated`
        // unconditionally, so a foreign profile's objective/budget would paint
        // straight into this connection's chip.
        UiNotification::SessionGoalUpdated(update) => optional_profile_scope_matches(
            update
                .profile_id
                .as_deref()
                .or(update.goal.profile_id.as_deref()),
            profile_id,
        ),
        UiNotification::SessionGoalCleared(cleared) => optional_profile_scope_matches(
            cleared.profile_id.as_deref().or_else(|| {
                cleared
                    .goal
                    .as_ref()
                    .and_then(|goal| goal.profile_id.as_deref())
            }),
            profile_id,
        ),
        UiNotification::LoopUpdated(update) => optional_profile_scope_matches(
            update
                .profile_id
                .as_deref()
                .or(update.loop_state.profile_id.as_deref()),
            profile_id,
        ),
        UiNotification::LoopFired(fired) => optional_profile_scope_matches(
            fired.profile_id.as_deref().or_else(|| {
                fired
                    .loop_state
                    .as_ref()
                    .and_then(|loop_state| loop_state.profile_id.as_deref())
            }),
            profile_id,
        ),
        UiNotification::MonitorUpdated(update) => optional_profile_scope_matches(
            update
                .profile_id
                .as_deref()
                .or(update.monitor_state.profile_id.as_deref()),
            profile_id,
        ),
        UiNotification::MonitorFired(fired) => {
            optional_profile_scope_matches(fired.profile_id.as_deref(), profile_id)
        }
        // #2080 — `monitor/expired` is stamped at the expiry transition from
        // the STORED record (same turn-derived profile as `MonitorFired`), and
        // the nested `monitor` snapshot carries it too; top-level first, then
        // the nested fallback, mirroring every other monitor arm.
        UiNotification::MonitorExpired(expired) => optional_profile_scope_matches(
            expired.profile_id.as_deref().or_else(|| {
                expired
                    .monitor_state
                    .as_ref()
                    .and_then(|monitor| monitor.profile_id.as_deref())
            }),
            profile_id,
        ),
        // `session/open` is appended for BROADCAST — the emit site tags it with
        // the opening connection id specifically so OTHER connections observe
        // it — and it carries `workspace_root`, the context snapshot and pane
        // snapshots, i.e. another tenant's paths and buffers on a shared key.
        // Filtering it cannot starve its own opener: that connection's
        // forwarder skips the broadcast copy via `from_connection`, and its own
        // frame arrives through the UNFILTERED `send_ledger_event_durable`
        // direct send in `handle_session_open`. The scopes also agree by
        // construction — `ledger_profile_id` IS `active_profile_id
        // .unwrap_or(MAIN_PROFILE_ID)`, which is exactly this normalization.
        UiNotification::SessionOpened(opened) => {
            optional_profile_scope_matches(opened.active_profile_id.as_deref(), profile_id)
        }
        // `background/activity` is raw OBSERVED text — a monitor's stdout, a
        // fleet summary — and the ledger is its entire delivery mechanism: the
        // sink appends it over a detached connection whose writer is drained to
        // nowhere, so every real client receives it through replay or its own
        // forwarder.
        //
        // Its profile is NOT resolver-derived. The fleet origin is stamped from
        // `FleetRecord.profile_id`, and the single production fleet-creation
        // site is reached only from the model's `goal_plan` tool, so that id is
        // always the TURN's `ProfileRuntime` id; the monitor origin is likewise
        // `ProfileRuntime`-derived whenever the monitor came from
        // `monitor_create` rather than the `monitor/create` RPC. Together with
        // `MonitorFired` and `MonitorExpired` above, these are the only arms
        // here whose stamp can come from the turn rather than from
        // `resolve_autonomy_profile_id` —
        // which is exactly why filtering is gated on
        // `connection_filterable_profile_scope`, under which the two resolutions
        // provably agree.
        UiNotification::BackgroundActivity(activity) => {
            optional_profile_scope_matches(activity.profile_id.as_deref(), profile_id)
        }
        // #2081 — these three were deliberately left unfiltered by #2075:
        // their stamps are TURN-side (the agent record's / peer session's
        // runtime profile), and the issue worried a filter could starve the
        // producing connection when the turn-side resolution diverged from
        // the connection scope. That divergence is only reachable on an
        // UNAUTHENTICATED connection (routed `Host`/`X-Profile-Id` headers),
        // and this filter never applies there — `profile_scope` is the
        // #2067 PINNED connection profile, `None` for every unauthenticated
        // or stdio connection, which takes the deliver-everything arm at
        // the top. Where the filter DOES apply (an authenticated connection
        // pinned to profile P) the scopes agree by construction: the open
        // ran `validate_authenticated_session_scope`, so the session
        // runtime, its background-task mirrors, and its peer staging all
        // stamp P. The stamps here are REQUIRED wire fields (no legacy
        // unstamped rows exist), so a plain comparison is lossless.
        UiNotification::AgentUpdated(update) => update.agent.profile_id == profile_id,
        UiNotification::PeerStaged(staged) => staged.profile_id == profile_id,
        UiNotification::PeerUpdated(updated) => updated.profile_id == profile_id,
        UiNotification::PeerClosed(closed) => closed.profile_id == profile_id,
        _ => true,
    }
}

/// #2067 — compare an OPTIONAL wire profile id against a connection's resolved
/// scope.
///
/// `event_profile_id` is the result of the caller's top-level-then-nested
/// fallback, so a `None` here means the frame names no profile ANYWHERE. That
/// is a LEGACY row: the field is `skip_serializing_if = "Option::is_none"`, and
/// every current producer stamps a concrete id somewhere on the frame
/// (`resolve_autonomy_profile_id` never returns an empty or absent id, and the
/// stored `AutonomyGoalRecord` / `AutonomyLoopRecord` / `AutonomyMonitorRecord`
/// hold a non-optional `profile_id`), so a fully unstamped frame can only have
/// been persisted by a backend that predates the stamp. Only an
/// unprofiled/single-tenant deployment could have produced one, and every
/// connection there resolves to `_main` — so normalizing `None` to `_main` is
/// lossless exactly where such rows exist, while still refusing to hand a
/// legacy row to a real tenant. An empty/whitespace id normalizes the same way
/// rather than becoming an accidental wildcard.
pub(super) fn optional_profile_scope_matches(
    event_profile_id: Option<&str>,
    profile_id: &str,
) -> bool {
    event_profile_id
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .unwrap_or(MAIN_PROFILE_ID)
        == profile_id
}

pub(super) fn stdio_session_open_candidate_profile(
    params: &SessionOpenParams,
    current_profile_id: Option<&str>,
) -> Option<String> {
    params
        .profile_id
        .clone()
        .or_else(|| params.session_id.profile_id().map(ToOwned::to_owned))
        .or_else(|| current_profile_id.map(ToOwned::to_owned))
}

/// Deliver one live broadcast ledger event to `ws` through the forwarder's
/// full filter pipeline: baseline cursor (events `<= baseline_seq` were
/// already shipped via replay), self-connection dedupe (Codex MUST-FIX-2 —
/// the originating handler already direct-sent the wire frame on this
/// connection; other connections still receive it via fan-out), topic
/// scope, profile scope, v2 projection (before the capability gate so a v2
/// connection evaluates `EnvelopeV2` while legacy/v1 connections keep the
/// original event byte-for-byte), and the per-connection capability filter.
///
/// The per-event body of `spawn_live_forwarder`'s pump loop. `Ok(())`
/// covers "sent", "filtered", AND backpressure
/// (`send_ledger_event_durable` already opportunistically emits
/// `replay_lossy`; the caller keeps pumping so a recovered consumer gets
/// caught up). `Err` is only the #924 BLOCK 2 writer-fatal pair — a closed
/// writer OR a latched failure both mean further pumps produce FatalClosed
/// forever, so the caller must stop spinning.
/// UPCR-2026-035: after `peer/prepare` / `peer/context/open` bound a topic,
/// drop any session runtime cached for it before the binding (under any base
/// key). The cache also re-checks the binding on every lookup; this makes the
/// rebuild immediate.
pub(super) async fn invalidate_bound_topics<'a>(
    state: &AppState,
    entries: impl Iterator<Item = &'a Value>,
) {
    let topics: Vec<String> = entries
        .filter_map(|entry| entry["topic"].as_str().map(ToOwned::to_owned))
        .collect();
    for topic in topics {
        state
            .session_cache
            .invalidate_sessions_with_topic(&topic)
            .await;
    }
}

/// Whether `connection` may see the `approval/requested` event `event` (live,
/// on replay, in pending lists and hydrate): an external client's approval
/// only by that client (UPCR-2026-036), a host-routed call's only by the
/// peer's host connection (UPCR-2026-035), every other approval by anyone.
pub(super) fn approval_event_visible_to_connection(
    event: &ApprovalRequestedEvent,
    connection: u64,
) -> bool {
    crate::api::host_managed::external_prompt_visible(&event.approval_id.0.to_string(), connection)
        && crate::peers::host_tools::host_approval_event_visible(event, connection)
}

/// Whether `connection` may see or answer approval `approval_id`: the
/// same rules as [`approval_event_visible_to_connection`], from the id alone.
pub(super) fn approval_id_visible_to_connection(approval_id: &str, connection: u64) -> bool {
    crate::api::host_managed::external_prompt_visible(approval_id, connection)
        && crate::peers::host_tools::host_approval_visible(approval_id, connection)
}

/// Whether `connection` may see the `user_question/requested` event `event`
/// (live, on replay, in pending lists and hydrate): an external client's
/// question only by that client (UPCR-2026-036), every other one by anyone.
pub(super) fn question_visible_to_connection(
    event: &UserQuestionRequestedEvent,
    connection: u64,
) -> bool {
    crate::api::host_managed::external_prompt_visible(&event.question_id.0.to_string(), connection)
}

/// [`approval_event_visible_to_connection`] for a pending approval, also
/// honouring the external owner recorded on the approval itself, so the rule
/// never fails open if the side table evicted the id.
pub(super) fn pending_approval_visible_to_connection(
    approvals: &PendingApprovalStore,
    event: &ApprovalRequestedEvent,
    connection: u64,
) -> bool {
    approval_event_visible_to_connection(event, connection)
        && approvals
            .external_owner(&event.approval_id)
            .is_none_or(|owner| owner == Some(connection))
}

/// [`question_visible_to_connection`] for a pending question, also honouring
/// the external owner recorded on the question itself.
pub(super) fn pending_question_visible_to_connection(
    questions: &PendingQuestionStore,
    event: &UserQuestionRequestedEvent,
    connection: u64,
) -> bool {
    question_visible_to_connection(event, connection)
        && questions
            .external_owner(&event.question_id)
            .is_none_or(|owner| owner == Some(connection))
}

/// Whether `connection` may see this ledger event. Only approval and question
/// events are restricted: those of an external client's turn to that client
/// (UPCR-2026-036), approvals of host-routed calls to the peer's host
/// connection (UPCR-2026-035). Every other event is visible.
pub(super) fn ledger_event_visible_to_connection(
    event: &UiProtocolLedgerEvent,
    connection: ConnectionId,
) -> bool {
    let approval_id = match event {
        UiProtocolLedgerEvent::Notification(UiNotification::ApprovalRequested(e)) => {
            return approval_event_visible_to_connection(e, connection.0);
        }
        UiProtocolLedgerEvent::Notification(UiNotification::ApprovalDecided(e)) => &e.approval_id,
        UiProtocolLedgerEvent::Notification(UiNotification::ApprovalCancelled(e)) => &e.approval_id,
        UiProtocolLedgerEvent::Notification(UiNotification::ApprovalAutoResolved(e)) => {
            &e.approval_id
        }
        UiProtocolLedgerEvent::Notification(UiNotification::UserQuestionRequested(e)) => {
            return question_visible_to_connection(e, connection.0);
        }
        UiProtocolLedgerEvent::Notification(UiNotification::UserQuestionCancelled(e)) => {
            return crate::api::host_managed::external_prompt_visible(
                &e.question_id.0.to_string(),
                connection.0,
            );
        }
        _ => return true,
    };
    approval_id_visible_to_connection(&approval_id.0.to_string(), connection.0)
}

/// [`ledger_event_visible_to_connection`] for a ledgered (live, replayed or
/// recovered) event, also honouring the durable external-prompt marker
/// (UPCR-2026-036, #2625): a marked event is shown only to the live
/// connection the transport recorded as the prompt's owner. Once that record
/// is gone (a restart, or the bounded owner table evicted it) it is shown to
/// nobody, so the replay of an old external prompt never fails open to the
/// host. Unmarked (older) records behave as before.
pub(super) fn ledgered_event_visible_to_connection(
    event: &LedgeredUiProtocolEvent,
    connection: ConnectionId,
) -> bool {
    ledger_event_visible_to_connection(&event.event, connection)
        && (!event.external_prompt
            || crate::api::ui_protocol_ledger::ledger_event_prompt_id(&event.event).is_some_and(
                |prompt_id| {
                    crate::api::host_managed::external_prompt_owner(&prompt_id)
                        == Some(connection.0)
                },
            ))
}

/// [`ledgered_event_visible_to_connection`] for replay and hydrate, where
/// the pending stores are at hand: a marked event is also shown to the
/// owner the store recorded on the prompt itself, so the owning connection
/// still replays its own prompt after the bounded owner table evicted the
/// id. The host never matches (the store's owner is the external
/// connection), and after a restart the stores are empty.
pub(super) fn replayed_event_visible_to_connection(
    event: &LedgeredUiProtocolEvent,
    connection: ConnectionId,
    approvals: &PendingApprovalStore,
    questions: &PendingQuestionStore,
) -> bool {
    if ledgered_event_visible_to_connection(event, connection) {
        return true;
    }
    if !event.external_prompt || !ledger_event_visible_to_connection(&event.event, connection) {
        return false;
    }
    let UiProtocolLedgerEvent::Notification(notification) = &event.event else {
        return false;
    };
    let owner = match notification {
        UiNotification::ApprovalRequested(e) => approvals.external_owner(&e.approval_id),
        UiNotification::ApprovalDecided(e) => approvals.external_owner(&e.approval_id),
        UiNotification::ApprovalCancelled(e) => approvals.external_owner(&e.approval_id),
        UiNotification::ApprovalAutoResolved(e) => approvals.external_owner(&e.approval_id),
        UiNotification::UserQuestionRequested(e) => questions.external_owner(&e.question_id),
        UiNotification::UserQuestionCancelled(e) => questions.external_owner(&e.question_id),
        _ => None,
    };
    owner == Some(Some(connection.0))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn forward_live_ledger_event(
    ws: &WsConnection,
    ledger: &Arc<UiProtocolLedger>,
    event: LedgeredUiProtocolEvent,
    baseline_seq: u64,
    self_connection_id: ConnectionId,
    features: ConnectionUiFeatures,
    topic_scope: Option<&str>,
    profile_scope: Option<&str>,
) -> Result<(), SendError> {
    if event.cursor.seq <= baseline_seq {
        return Ok(());
    }
    if event.from_connection == Some(self_connection_id) {
        return Ok(());
    }
    if !ledgered_event_visible_to_connection(&event, self_connection_id) {
        return Ok(());
    }
    if !ledger_event_matches_topic_scope(&event.event, topic_scope) {
        return Ok(());
    }
    // #2067 (H2) — the profile scope is captured at session/open, never
    // re-read from the connection: a later `session/open` on the same
    // connection can resolve a different profile, and the shared cell would
    // retarget this pump mid-flight.
    if !ledger_event_matches_profile_scope(&event.event, profile_scope) {
        return Ok(());
    }
    let projected = project_lifecycle_event_to_v2_wire(ledger, &event.event, &event.cursor);
    let mut event_for_wire = context_event_for_features(projected.unwrap_or(event.event), features);
    project_session_opened_for_external(&mut event_for_wire, ws.is_external());
    if !live_event_passes_capability_filter(&event_for_wire, features) {
        return Ok(());
    }
    // #2065 — await-safe send: a full stdio
    // queue parks THIS task cooperatively (non-blocking probe + async
    // sleep), never a blocking `SyncSender::send` on any thread — so the
    // park is cancellable and an abort+join retires it with no detached
    // in-flight work.
    match send_ledger_event_durable_offloaded(ws, ledger, event_for_wire).await {
        Err(err @ (SendError::Closed | SendError::FatalClosed)) => Err(err),
        _ => Ok(()),
    }
}

/// Slow consumer fell behind the broadcast ring. The ledger is durable; the
/// client's cursor is the source of truth and a follow-up session/hydrate
/// or reconnect with the last cursor catches them up. This is also the
/// server-side gap detection point for v2: the live projection stream
/// skipped durable records and the client must rehydrate from its cursor.
pub(super) fn log_live_forwarder_lag(
    session_id: &SessionKey,
    skipped: u64,
    features: ConnectionUiFeatures,
) {
    if features.projection_envelope_v2 {
        metrics::counter!("octos_ui_protocol_v2_replay_gap_total").increment(1);
    }
    tracing::warn!(
        target: "octos::ui_protocol::ws",
        session_id = %session_id.0,
        skipped_events = skipped,
        "live ledger forwarder lagged; client must rehydrate via cursor"
    );
}

/// Pump live ledger events for `session_id` into the connection's WS write
/// channel. Filters out events with `cursor.seq <= baseline_seq` (which
/// were already shipped via replay) and applies the same capability
/// gating as the live-emit path. The task ends when the WS write channel
/// closes (peer gone), the broadcast sender is dropped (rare), or the
/// connection cleanup aborts the handle.
///
/// #2065 — every await point here (recv, the offloaded send's capacity
/// park) is cancellable and every enqueue is an atomic `try_send`, so
/// abort+join retires the lane with no detached in-flight work: an
/// uncancellable `spawn_blocking(SyncSender::send)` used to be able to
/// outlive the abort and enqueue a stale frame onto the replacement lane.
/// See `send_durable_offloaded`.
// Each parameter is an independent piece of the forwarder's runtime state
// (connection, ledger, replay baseline, negotiated features, broadcast
// receiver); grouping them would only obscure the per-connection wiring.
#[allow(clippy::too_many_arguments)]
pub(super) async fn spawn_live_forwarder(
    ws: WsConnection,
    ledger: Arc<UiProtocolLedger>,
    session_id: SessionKey,
    opened_ref: Option<String>,
    opened_workspace: Option<SessionWorkspaceBinding>,
    baseline_seq: u64,
    self_connection_id: ConnectionId,
    features: ConnectionUiFeatures,
    topic_scope: Option<String>,
    profile_scope: Option<String>,
    mut rx: tokio::sync::broadcast::Receiver<LedgeredUiProtocolEvent>,
    forwarders: SharedLiveForwarders,
    // R-05: the process-wide slot this forwarder holds; `None` for direct
    // test callers that predate the quota. Dropped when the task ends.
    permit: Option<GlobalLiveForwarderPermit>,
) {
    use tokio::sync::broadcast::error::RecvError;

    // Codex #1336 round-2 BLOCKER 1: keep the per-connection feature
    // snapshot on WsConnection in lockstep with what we received. The
    // forwarder is the canonical source for "this connection's
    // negotiated features" — the direct-send helpers
    // (`send_notification_durable` / `send_notification_ephemeral` /
    // `send_notification_lifecycle`) read this snapshot to apply the
    // same `live_event_passes_capability_filter` the forwarder
    // applies on the broadcast path. Without this sync, a test (or a
    // production path that forgot to call `update_live_features`
    // after `client/hello`) could see the forwarder filter the
    // broadcast copy AND the direct-send path filter it again — or
    // worse, the direct send pass through legacy frames a
    // `projection.envelope.v1` client did not negotiate to receive.
    ws.update_live_features(features);

    // #2065 — retire any PREVIOUS forwarder for
    // this session BEFORE the replacement exists, so "one live lane per
    // (connection, session)" holds across re-opens. The production open
    // path already retired it even earlier — before the replay baseline
    // was computed (see `handle_session_open`) — so this is
    // an idempotent second line of defense for direct callers. abort+join
    // is a full retirement: cancellation lands at a recv/park await and
    // enqueues are atomic, so nothing detached survives the join.
    let previous = forwarders.lock().await.remove(&session_id);
    if let Some(previous) = previous {
        previous.abort();
        let _ = previous.await;
    }

    let session_for_log = session_id.clone();
    // Registered before the pump can run and owned by its task, so the entry
    // lasts exactly as long as the forwarder (finished or aborted).
    let registration = ws.register_live_forwarder(&session_id, opened_ref, opened_workspace);
    let task = tokio::spawn(async move {
        let _registration = registration;
        let _permit = permit;
        loop {
            match rx.recv().await {
                Ok(event) => {
                    if matches!(
                        forward_live_ledger_event(
                            &ws,
                            &ledger,
                            event,
                            baseline_seq,
                            self_connection_id,
                            features,
                            topic_scope.as_deref(),
                            profile_scope.as_deref(),
                        )
                        .await,
                        // #924 BLOCK 2: a closed writer OR a latched failure
                        // both mean further pumps produce FatalClosed
                        // forever; stop spinning.
                        Err(SendError::Closed | SendError::FatalClosed)
                    ) {
                        break;
                    }
                }
                Err(RecvError::Lagged(skipped)) => {
                    log_live_forwarder_lag(&session_for_log, skipped, features);
                }
                Err(RecvError::Closed) => break,
            }
        }
    });
    // #924 NIT 8: store the full JoinHandle so the connection-cleanup
    // path can `await` the aborted task before pruning idle subscribers.
    // Any previous forwarder was retired ABOVE (and, on the open path,
    // before the replay baseline), so this insert never displaces a live
    // task.
    forwarders.lock().await.insert(session_id, task);
}

/// Project one durable ledger event onto the canonical v2 wire envelope.
///
/// Assistant/reasoning/tool content is already stored as native
/// [`UiNotification::EnvelopeV2`] and passes through unchanged. The server's
/// internal turn-lifecycle notifications — `TurnCompleted`, `TurnError`,
/// `FileAttached`, `TurnSpawnComplete` — are kept in the ledger for turn-state
/// and replay, and are projected here into their canonical v2 shape
/// (`TurnTerminal`, `FileAttached`, `BackgroundChildCompleted`) so the client
/// only ever sees the single v2 wire contract. This is a *wire projection*,
/// not a second ledger append: the returned notification carries the source
/// event's cursor, so it never shifts the durable sequence.
pub(super) fn project_lifecycle_event_to_v2_wire(
    ledger: &UiProtocolLedger,
    event: &UiProtocolLedgerEvent,
    cursor: &UiCursor,
) -> Option<UiProtocolLedgerEvent> {
    let UiProtocolLedgerEvent::Notification(notification) = event else {
        return None;
    };

    let projection = match notification {
        UiNotification::EnvelopeV2(envelope) => envelope.clone(),
        UiNotification::TurnCompleted(completed) => {
            let thread_id = completed.turn_id.0.to_string();
            EnvelopeV2Notification {
                session_id: completed.session_id.clone(),
                topic: completed.topic.clone(),
                envelope: EnvelopeV2 {
                    seq: ledger.projection_v2_next_envelope_seq(
                        &completed.session_id,
                        &thread_id,
                        cursor.seq,
                    ),
                    thread_id: thread_id.clone(),
                    cursor: Some(cursor.clone()),
                    turn_id: thread_id,
                    client_message_id: None,
                    payload: PayloadV2::TurnTerminal {
                        outcome: TurnTerminalOutcome::Completed,
                        error: None,
                        // Prefer the producer's exact usage; rows without
                        // it (legacy ledgers, non-LLM paths) keep the
                        // input/output-only projection.
                        token_usage: Some(completed.token_usage.clone().unwrap_or_else(|| {
                            EnvelopeTokenUsage {
                                input_tokens: completed.tokens_in.map(u64::from).unwrap_or(0),
                                output_tokens: completed.tokens_out.map(u64::from).unwrap_or(0),
                                reasoning_tokens: 0,
                                cache_read_tokens: 0,
                                cache_write_tokens: 0,
                            }
                        })),
                    },
                },
            }
        }
        UiNotification::TurnError(error) => {
            let thread_id = error.turn_id.0.to_string();
            let outcome = if error.code == "interrupted" {
                TurnTerminalOutcome::Interrupted
            } else {
                TurnTerminalOutcome::Errored
            };
            EnvelopeV2Notification {
                session_id: error.session_id.clone(),
                topic: error.topic.clone(),
                envelope: EnvelopeV2 {
                    seq: ledger.projection_v2_next_envelope_seq(
                        &error.session_id,
                        &thread_id,
                        cursor.seq,
                    ),
                    thread_id: thread_id.clone(),
                    cursor: Some(cursor.clone()),
                    turn_id: thread_id,
                    client_message_id: None,
                    payload: PayloadV2::TurnTerminal {
                        outcome,
                        error: Some(TurnTerminalError {
                            code: error.code.clone(),
                            message: error.message.clone(),
                            data: error
                                .partial_result
                                .as_ref()
                                .map(|partial| json!({"partial_result": partial})),
                        }),
                        token_usage: error.token_usage.clone(),
                    },
                },
            }
        }
        UiNotification::FileAttached(file) => {
            let thread_id = file.turn_id.0.to_string();
            // The existing background sender emits its per-file legacy
            // notifications after `turn/spawn_complete`. That completion is
            // a linked v2 child stream and already carries its media, so
            // never append a file envelope after the parent's terminal.
            if ledger.projection_v2_has_background_child(&file.session_id, &thread_id, cursor.seq) {
                return None;
            }
            let size_bytes = std::fs::metadata(&file.path)
                .map(|meta| meta.len())
                .unwrap_or(0);
            let mime = file
                .mime
                .as_deref()
                .filter(|mime| !mime.trim().is_empty())
                .unwrap_or("application/octet-stream")
                .to_owned();
            EnvelopeV2Notification {
                session_id: file.session_id.clone(),
                topic: file.topic.clone(),
                envelope: EnvelopeV2 {
                    seq: ledger.projection_v2_next_envelope_seq(
                        &file.session_id,
                        &thread_id,
                        cursor.seq,
                    ),
                    thread_id: thread_id.clone(),
                    cursor: Some(cursor.clone()),
                    turn_id: thread_id.clone(),
                    client_message_id: None,
                    payload: PayloadV2::FileAttached {
                        path: file.path.clone(),
                        mime,
                        size_bytes,
                        attachment_owner: file.attachment_owner.clone().unwrap_or_else(|| {
                            AttachmentOwnerV2 {
                                assistant_segment_id: Some(format!(
                                    "{}:assistant:{}",
                                    thread_id,
                                    ledger.projection_v2_current_assistant_segment_index(
                                        &file.session_id,
                                        &thread_id,
                                        cursor.seq,
                                    )
                                )),
                                tool_call_id: file.tool_call_id.clone(),
                            }
                        }),
                    },
                },
            }
        }
        UiNotification::TurnSpawnComplete(spawn) => {
            let parent_turn_id = spawn
                .turn_id
                .as_ref()
                .map(|turn_id| turn_id.0.to_string())
                .or_else(|| spawn.thread_id.clone())?;
            let child_stream_id = format!("{parent_turn_id}:background:{}", spawn.task_id);
            EnvelopeV2Notification {
                session_id: spawn.session_id.clone(),
                topic: spawn.topic.clone(),
                envelope: EnvelopeV2 {
                    thread_id: child_stream_id.clone(),
                    seq: 1,
                    cursor: Some(cursor.clone()),
                    turn_id: child_stream_id,
                    client_message_id: None,
                    payload: PayloadV2::BackgroundChildCompleted {
                        parent_turn_id,
                        response_to_client_message_id: spawn.response_to_client_message_id.clone(),
                        task_id: spawn.task_id.clone(),
                        content: spawn.content.clone(),
                        tool_call_id: spawn.tool_call_id.clone(),
                        message_id: spawn.message_id.clone(),
                        source: spawn.source.clone(),
                        persisted_at: spawn.persisted_at,
                        media: spawn.media.clone(),
                    },
                },
            }
        }
        _ => return None,
    };

    Some(UiProtocolLedgerEvent::Notification(
        UiNotification::EnvelopeV2(projection),
    ))
}

/// Apply per-connection capability gates to durable UI events.
///
/// Canonical v2 envelopes are never capability-filtered: the Stage-5 server
/// contract delivers `projection/envelope` v2 whenever one is present. The
/// remaining gates cover unrelated additive notifications and historical
/// source records that can still be projected for replay compatibility.
pub(super) fn live_event_passes_capability_filter(
    event: &UiProtocolLedgerEvent,
    features: ConnectionUiFeatures,
) -> bool {
    // Stage 5: a persisted v2 envelope is the sole canonical delivery lane.
    // It must reach every connection independently of an obsolete capability
    // bit, including direct sends and replay.
    if matches!(
        event,
        UiProtocolLedgerEvent::Notification(UiNotification::EnvelopeV2(_))
    ) {
        return true;
    }

    // Every connection is a canonical v2 consumer. A source lifecycle record
    // is superseded by its v2 projection (native envelope or projected
    // terminal / file / background-child), so the raw record is never
    // delivered on the wire — a replayed source event cannot leak beside its
    // projection. Keep this before the historical capability gates below.
    if let UiProtocolLedgerEvent::Notification(
        UiNotification::MessageDelta(_)
        | UiNotification::ReasoningDelta(_)
        | UiNotification::ToolStarted(_)
        | UiNotification::ToolProgress(_)
        | UiNotification::ToolCompleted(_)
        | UiNotification::FileAttached(_)
        | UiNotification::TurnCompleted(_)
        | UiNotification::TurnError(_)
        | UiNotification::TurnSpawnComplete(_),
    ) = event
    {
        return false;
    }
    if !features.context_lifecycle_available() {
        if let UiProtocolLedgerEvent::Notification(
            UiNotification::ContextCompactionCompleted(_)
            | UiNotification::ContextCompactionStarted(_)
            | UiNotification::ContextNormalizationReported(_)
            | UiNotification::ContextStateReported(_),
        ) = event
        {
            return false;
        }
    }
    // `context.state.v1` gate. The live gauge is ledgered on the shared
    // session stream, so a connection that negotiated only the lifecycle
    // baseline (or sent no feature header, which implies that baseline) must
    // not receive a `context/state_reported` produced for another
    // connection, live or on reconnect replay.
    if !features.context_state_available() {
        if let UiProtocolLedgerEvent::Notification(UiNotification::ContextStateReported(_)) = event
        {
            return false;
        }
    }
    if !features.spawn_complete {
        // Clients that did not negotiate this historical notification never
        // receive it. New background results are v2 envelopes instead.
        if let UiProtocolLedgerEvent::Notification(UiNotification::TurnSpawnComplete(_)) = event {
            return false;
        }
    }
    // UPCR-2026-014 M9-α-9: `event.file_attached.v1` gate. Old clients
    // never see the new `file/attached` envelope. New
    // clients see `file/attached` as an additional dedicated signal.
    if !features.file_attached {
        if let UiProtocolLedgerEvent::Notification(UiNotification::FileAttached(_)) = event {
            return false;
        }
    }
    // `event.voice_audio.v1` gate: streamed reply-audio chunks only reach
    // connections that negotiated progressive playback. Others keep the
    // whole-file `file/attached` audio path.
    if !features.voice_audio {
        if let UiProtocolLedgerEvent::Notification(UiNotification::VoiceAudioChunk(_)) = event {
            return false;
        }
    }
    // `plan.todos.v1` gate: the model-authored plan checklist only reaches
    // connections that negotiated it (and know how to render `plan/updated`).
    // Applies on both the live broadcast and reconnect replay, since both
    // routes call this filter.
    if !features.plan_todos {
        if let UiProtocolLedgerEvent::Notification(UiNotification::PlanUpdated(_)) = event {
            return false;
        }
    }
    // #2065 — goal-chip frames are gated on the SAME
    // `coding.goal_runtime.v1` capability the goal RPC surface requires
    // (`raw_method_feature_gate`). Every lane that can deliver a
    // `session/goal/*` frame — session/open replay, the live pump, and the
    // direct sends — funnels through this one filter, so a client that
    // cannot call the goal surface has no chip to maintain and sees zero
    // goal frames instead of ones it would report as unknown.
    if !features.goal_runtime_available() {
        if let UiProtocolLedgerEvent::Notification(
            UiNotification::SessionGoalUpdated(_) | UiNotification::SessionGoalCleared(_),
        ) = event
        {
            return false;
        }
    }
    // #2019 `event.background_activity.v1` gate. The human sink is a NEW
    // notification shape; a client that did not negotiate it cannot render it
    // and would report "unknown UI protocol notification" — the exact
    // ui-protocol-v2-migration trap this pairing exists to avoid. Applies on
    // both the live broadcast and reconnect replay (both call this filter).
    if !features.background_activity {
        if let UiProtocolLedgerEvent::Notification(UiNotification::BackgroundActivity(_)) = event {
            return false;
        }
    }
    // UPCR-2026-RF506E103 `peer.team_message_record.v1` gate. The record of a
    // delivered workspace peer message is a new notification shape; a client
    // that did not negotiate it keeps seeing exactly what it saw before the
    // record existed. Applies on the live broadcast and on reconnect replay.
    if !features.peer_team_message_record_v1 {
        if let UiProtocolLedgerEvent::Notification(UiNotification::PeerTeamMessageReceived(_)) =
            event
        {
            return false;
        }
    }
    // UPCR-2026-023 `user_question.v1` gate. A client that did not negotiate
    // the structured-question capability never installed a
    // `SessionUserQuestionRequester` and has no `user_question/respond` path,
    // so it must never receive a `user_question/requested` it cannot answer —
    // neither via the live broadcast NOR via reconnect replay (both routes
    // call this filter). Mirrors the `ApprovalRequested` / typed-approval
    // gating discipline: only deliver an interactive prompt to a connection
    // that can act on it.
    if !features.user_question_v1 {
        if let UiProtocolLedgerEvent::Notification(
            UiNotification::UserQuestionRequested(_) | UiNotification::UserQuestionCancelled(_),
        ) = event
        {
            return false;
        }
    }
    if !features.skill_action_jobs_available() {
        if let UiProtocolLedgerEvent::Notification(UiNotification::SkillActionJobUpdated(_)) = event
        {
            return false;
        }
    }
    // #1977 blocker 6 — `monitor/*` notifications only reach connections that
    // negotiated `coding.monitor_runtime.v1`. Without this gate an old client
    // (no monitor capability) sharing a session stream could receive a
    // `monitor/updated` / `monitor/fired` / `monitor/expired` produced by
    // another connection's RPC — a capability-contract violation. Applies on
    // both the live broadcast and reconnect replay (both call this filter),
    // mirroring the user_question / plan_todos gating discipline above.
    if !features.monitor_runtime_available() {
        if let UiProtocolLedgerEvent::Notification(
            UiNotification::MonitorUpdated(_)
            | UiNotification::MonitorFired(_)
            | UiNotification::MonitorExpired(_),
        ) = event
        {
            return false;
        }
    }
    true
}

#[derive(Debug)]
pub(super) struct SessionOpenOutcome {
    pub(super) workspace: Option<SessionWorkspaceBinding>,
    pub(super) result: SessionOpenResult,
    pub(super) replay: Vec<LedgeredUiProtocolEvent>,
    pub(super) pending_approvals: Vec<ApprovalRequestedEvent>,
    /// UPCR-2026-023: still-pending structured user-questions to replay on
    /// reconnect, mirroring [`pending_approvals`](Self::pending_approvals).
    /// Gated by the `user_question.v1` capability at the send site.
    pub(super) pending_questions: Vec<UserQuestionRequestedEvent>,
    pub(super) opened_event: LedgeredUiProtocolEvent,
    /// Head seq observed atomically with the replay snapshot. The live
    /// forwarder uses this — NOT `opened_event.cursor.seq` — as its
    /// drop-everything-≤-this baseline. Closes the replay/open race
    /// where an event landing between replay and the session/open append
    /// would otherwise be filtered out (codex PR #761 MUST-FIX-1).
    pub(super) replay_baseline_seq: u64,
    /// #2067 R3 — the profile scope this connection may be FILTERED against,
    /// or `None` when its scope is not a tenant boundary and filtering it
    /// would starve it. See `connection_filterable_profile_scope`.
    pub(super) profile_scope: Option<String>,
}

// Threading both the approval store and the (UPCR-2026-023) question store
// through the session/open contract pushes this past clippy's 7-arg lint;
// the parameters are a flat dependency list, not a missing struct.
#[allow(clippy::too_many_arguments, dead_code)]
pub(super) async fn open_session_result(
    state: &Arc<AppState>,
    ledger: &UiProtocolLedger,
    approvals: &PendingApprovalStore,
    questions: &PendingQuestionStore,
    connection_id: ConnectionId,
    connection_profile_id: Option<&str>,
    pinned_profile_id: Option<&str>,
    features: ConnectionUiFeatures,
    params: SessionOpenParams,
) -> Result<SessionOpenOutcome, RpcError> {
    open_session_result_with_mode(
        state,
        ledger,
        approvals,
        questions,
        connection_id,
        connection_profile_id,
        pinned_profile_id,
        features,
        params,
        false,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn open_session_result_with_mode(
    state: &Arc<AppState>,
    ledger: &UiProtocolLedger,
    approvals: &PendingApprovalStore,
    questions: &PendingQuestionStore,
    connection_id: ConnectionId,
    connection_profile_id: Option<&str>,
    pinned_profile_id: Option<&str>,
    features: ConnectionUiFeatures,
    mut params: SessionOpenParams,
    session_create: bool,
) -> Result<SessionOpenOutcome, RpcError> {
    let session_ref = if let Some(reference) = params.session_ref.clone() {
        if !features.workspace_session_refs_v1 {
            return Err(RpcError::invalid_params(
                "session_ref requires feature workspace.session_refs.v1",
            )
            .with_data(json!({
                "kind": "feature_required",
                "feature": octos_ui_protocol::ui_protocol::UI_PROTOCOL_FEATURE_WORKSPACE_SESSION_REFS_V1,
            })));
        }
        let record = crate::api::workspace_registry::resolve_session_ref(
            state,
            connection_profile_id,
            &reference,
        )?;
        params.session_id = SessionKey(record.session_id.clone());
        params.profile_id = Some(record.profile_id.clone());
        params.cwd = record
            .workspace
            .as_ref()
            .map(|workspace| workspace.canonical_path.clone());
        Some(reference)
    } else {
        if params.session_id.is_empty() {
            return Err(RpcError::invalid_params(
                "session/open requires session_id or session_ref",
            ));
        }
        None
    };
    normalize_session_open_params_topic(&mut params);
    let _sample_lock = if chat_workspace::sample_mode(&params.session_id).is_some() {
        Some(chat_workspace::lock_samples().await)
    } else {
        None
    };
    let topic_scope = params.topic.clone();
    let active_profile_id = validate_session_scope(
        state.server_runtime(),
        &params.session_id,
        params.profile_id.as_deref(),
        connection_profile_id,
    )?;
    let ledger_profile_id = active_profile_id
        .clone()
        .unwrap_or_else(|| MAIN_PROFILE_ID.to_owned());
    // #2067 — see `ledger_event_matches_profile_scope`. `validate_session_scope`
    // returns the connection profile verbatim when there is one, so this equals
    // `ledger_profile_id` in that case; naming the pin directly keeps the
    // invariant (scope == the turn's profile) visible at the resolution site.
    let profile_scope = pinned_profile_id.map(ToOwned::to_owned);
    if let Some(profile_id) = active_profile_id.as_deref() {
        ensure_known_profile(state, profile_id)?;
    }
    ensure_session_profile_runtime(state, active_profile_id.as_deref()).await?;
    let requested_workspace = requested_open_workspace(
        state,
        features,
        active_profile_id.as_deref(),
        &params,
        session_create,
    )?;
    validate_session_sandbox_feature_gate(features, &params)?;
    if params.work_mode.is_some() && !features.session_work_mode_v1 {
        return Err(
            RpcError::invalid_params("work_mode requires feature session.work_mode.v1").with_data(
                json!({
                    "kind": "feature_required",
                    "feature": octos_ui_protocol::ui_protocol::UI_PROTOCOL_FEATURE_SESSION_WORK_MODE_V1,
                }),
            ),
        );
    }
    // M11-F deliverable D: re-introduce the
    // `appui.default_session_cwd` Tier-2 fallback that M11-E's
    // `clone_session_tools` deletion took out. Pre-resolution order:
    //   Tier 1 — `requested_workspace` (validated client cwd above).
    //   Tier 2 — `AppState::appui_default_session_cwd` (operator default).
    //   Tier 3 — `SessionRuntime::bootstrap`'s
    //            `<profile.data_dir>/users/<encoded base>/workspace`.
    //
    // We resolve Tier 2 here, in the UI Protocol entrypoint, rather
    // than threading it through `SessionRuntime::bootstrap`. Rationale:
    //  - The bootstrap signature stays stable across M11-F.
    //  - Tier 2 is a serve-level operator setting (octos serve reads
    //    `config.appui.default_session_cwd`) — the runtime layer
    //    doesn't otherwise see operator-level config, so leaving the
    //    resolution at the dispatcher keeps `ProfileRuntime` /
    //    `SessionRuntime` free of `AppState`-shaped knowledge.
    //  - The hint is passed verbatim into `SessionRuntimeCache::get_or_init`,
    //    which forwards it to `SessionRuntime::bootstrap`'s
    //    `workspace_hint`. `validate_workspace_hint` runs the same
    //    safety check on it as on a client-supplied cwd (canonicalize,
    //    reject banned system roots).
    let effective_workspace_hint: Option<PathBuf> = requested_workspace
        .clone()
        .or_else(|| state.appui_default_session_cwd.clone())
        // An implicit same-process reopen may reuse its already established
        // explicit binding, but a recovered disk cwd is never inferred here.
        .or_else(|| {
            state
                .server_runtime()
                .session_workspaces
                .runtime_hint(&ledger_profile_id, &params.session_id)
        });
    if effective_workspace_hint.is_none() {
        require_recovered_scoped_session_open(
            state,
            ledger,
            &params.session_id,
            &ledger_profile_id,
        )?;
    }
    // M11-E: when a profile is registered for this session, materialize
    // the `SessionRuntime` against the validated workspace hint NOW so
    // the subsequent `turn/start` (and any cached read of
    // `session_runtime.workspace_root`) observes the supplied cwd.
    //
    // The cache's `get_or_init` is single-flight: a same-key hit returns
    // the EXISTING `Arc<SessionRuntime>` and IGNORES the new
    // `workspace_hint`. That means a client cannot silently change a
    // running session's cwd by re-opening with a different `cwd`
    // parameter; the first cwd wins until the runtime is evicted (LRU,
    // idle TTL, explicit `invalidate`). The `SessionOpened` reply is
    // sourced from the cached runtime's `workspace_root` (not the
    // requested hint) so the wire response truthfully reflects which
    // workspace the next turn will use — closing the cache/wire
    // divergence codex flagged on PR #884 follow-up.
    //
    // The `session_workspaces()` map is kept as a thin read-through view for
    // the legacy WS dispatcher fallback (no profile registered — setup wizard
    // / single-agent serve) and for pane snapshots that need a sync read of
    // the workspace root. It stores both the effective root and the provenance
    // of the runtime hint: a derived Tier-3 root remains available to tools and
    // UI without being mistaken for an explicit cwd on a later cache lookup.
    let mut effective_workspace_root: Option<PathBuf> = None;
    let mut effective_runtime_hint: Option<PathBuf> = None;
    // The provider the open-time context snapshot derives its compaction
    // threshold from — the SAME peer-lane→profile-primary resolution the
    // session's turns use. Stays `None` when no session runtime
    // materializes (profile-less open), which makes the snapshot fail open
    // (publish without compacting) rather than guess a window.
    let mut open_context_provider: Option<Arc<dyn octos_llm::LlmProvider>> = None;
    let mut open_episode_handoff = None;
    // UPCR-2026-038: the declared `client_commands` the session runtime
    // accepted. Stays `None` when the open declared none or no runtime
    // materializes to apply them.
    let mut accepted_client_commands: Option<Vec<String>> = None;
    let mut commit_writable = false;
    if let Some(profile_runtime) =
        resolve_session_profile_runtime(state, active_profile_id.as_deref())
    {
        let hint = effective_workspace_hint.clone();
        // Capture the session epoch BEFORE resolving permissions so any
        // concurrent `permission/profile/set` (which bumps the epoch AFTER
        // writing the store) that could have made these permissions stale
        // also invalidates this epoch — the cache insert then rejects the
        // stale bootstrap (codex P1 round 3 on #1639).
        let permissions_epoch = state.session_cache.session_generation(&params.session_id);
        let permissions = effective_permissions_for_session(
            state,
            &params.session_id,
            active_profile_id.as_deref(),
        )
        .await?;
        let sandbox_override = validate_requested_session_sandbox(
            features,
            &params,
            &permissions.apply_to_sandbox(&profile_runtime.default_sandbox),
        )?;
        match state
            .session_cache
            .get_or_init_with_permissions_and_sandbox(
                &profile_runtime,
                params.session_id.clone(),
                hint,
                permissions,
                sandbox_override,
                permissions_epoch,
            )
            .await
        {
            Ok(runtime) => {
                commit_writable = permissions.file_access.allows_write()
                    && turn_commit::writable(state, &params.session_id, &runtime);
                // Per-project ledger isolation (#1666): registered BEFORE the
                // `replay_after_with_head` below, so this open replays (and
                // this session's turns later append) under the per-cwd
                // storage identity. No-op when the store wasn't relocated.
                register_session_ledger_scope(state, ledger, &runtime);
                // Every open re-declares: a client that omits the field must
                // not inherit commands another client declared earlier.
                let accepted = runtime.apply_client_commands(
                    connection_id.0,
                    params.client_commands.as_deref().unwrap_or_default(),
                );
                accepted_client_commands = params.client_commands.is_some().then_some(accepted);
                open_context_provider =
                    Some(session_llm_provider_for(&params.session_id, &runtime));
                open_episode_handoff = Some(crate::conversation_episode::BridgeMemoryContext {
                    profile_id: runtime.profile.profile_id.clone(),
                    workspace_root: runtime.workspace_root.clone(),
                    memory: runtime.memory.episodes.clone(),
                    memory_enabled: runtime.agent.agent_config().save_episodes,
                    embedder: runtime.profile.embedder.clone(),
                    recall: Some(runtime.memory.recall.clone()),
                });
                effective_workspace_root = Some(runtime.workspace_root.clone());
                effective_runtime_hint = effective_workspace_hint
                    .as_ref()
                    .map(|_| runtime.workspace_root.clone());
                // Sticky marker: record this profile as the folder's active one
                // so a later bare launch resumes it deterministically (beats the
                // store-mtime recency fallback in `derive_sticky_profile`). Gated
                // on the SAME condition `resolve_sessions_root_from_hint` uses to
                // relocate the store — `sessions_in_cwd && effective hint present`
                // — so the marker lands in the same `<cwd>/.octos` the store did
                // (client cwd OR operator `appui_default_session_cwd`), and a
                // no-hint (web/gateway) session that stays in its data-dir
                // workspace never drops a stray marker there. Written to the
                // runtime's canonical `workspace_root` (the store's actual parent,
                // post-canonicalize), not the raw hint. Best-effort in the helper.
                if state.session_cache.sessions_in_cwd() && effective_workspace_hint.is_some() {
                    crate::runtime::session::write_active_profile_marker(
                        &runtime.workspace_root,
                        &profile_runtime.profile_id,
                        match connection_profile_id {
                            Some(profile_id) => crate::runtime::session::ActiveProfileOwner::User {
                                profile_id: profile_id.to_string(),
                            },
                            None => crate::runtime::session::ActiveProfileOwner::Admin,
                        },
                    );
                }
            }
            Err(error) => {
                tracing::error!(
                    error = %error,
                    profile_id = %profile_runtime.profile_id,
                    session = %params.session_id,
                    "session/open: SessionRuntime::bootstrap failed",
                );
                // The most common bootstrap failure is a non-writable workspace
                // folder — the session can't create its `.octos-workspace.toml`
                // there. Surface a clear, actionable message naming the folder
                // instead of the opaque "failed to bootstrap session runtime".
                if is_permission_denied_error(&error) {
                    return Err(workspace_not_writable_error(params.cwd.as_deref()));
                }
                return Err(runtime_unavailable_error(format!(
                    "failed to bootstrap session runtime: {error}"
                )));
            }
        }
    } else if params.sandbox.is_some() {
        return Err(RpcError::invalid_params(
            "session/open sandbox requires a configured profile runtime",
        )
        .with_data(json!({
            "kind": "sandbox_runtime_unavailable",
            "active_profile_id": active_profile_id,
        })));
    } else if let Some(workspace_root) = effective_workspace_hint.as_ref() {
        // No profile registered (legacy single-agent serve). Stash the
        // effective hint in the read-through map so the legacy
        // dispatcher's pane-snapshot path can pick it up.
        effective_workspace_root = Some(workspace_root.clone());
        effective_runtime_hint = Some(workspace_root.clone());
    }
    if let Some(root) = effective_workspace_root.as_ref() {
        state.server_runtime().session_workspaces.set_resolved(
            &ledger_profile_id,
            params.session_id.clone(),
            root.clone(),
            effective_runtime_hint.clone(),
        );
    }
    // #436 — record a `peer-<slug>` session's wire key so `peer_send_input`
    // (wired on the master's turn, which cannot know the peer's client-chosen
    // wire id) can resolve the slug to the continuation-queue key it enqueues
    // an injected turn under. No-op for non-peer / unprofiled sessions.
    register_peer_wire_session(state, &params.session_id);
    // Open-time context snapshot — deliberately BEFORE the replay head is
    // taken: when the open-time threshold pass compacts an oversized rebuilt
    // ledger, its started/completed lifecycle events are appended to the
    // ledger HERE so this very open's replay delivers them in-band and the
    // client renders the compaction UX (live block + sticky notice). A
    // silent 1.17M→4K rewrite of the session's context is exactly the kind
    // of event the UPCR-2026-026 surface exists for. Feature-gating is the
    // replay filter's job (`ContextCompaction*` events are dropped for
    // connections without `context_lifecycle`).
    let Some(sessions) = resolve_sessions_for_lookup(
        state,
        connection_profile_id,
        active_profile_id.as_deref(),
        &params.session_id,
    )
    .await
    else {
        return Err(runtime_unavailable_error("Sessions not available"));
    };
    if params.session_id.profile_id().is_none()
        && let Some(owner_profile_id) = connection_profile_id
        && resolve_session_profile_runtime(state, Some(owner_profile_id)).is_none()
    {
        legacy_raw_session_ownership(sessions.clone(), owner_profile_id, &params.session_id, true)
            .await?;
    }
    // Opening a saved session can compact its history before the first turn.
    // Resolve the runtime window before reading history or taking writer locks.
    if let Some(provider) = open_context_provider.as_ref() {
        provider.ensure_ready().await;
    }
    let (data_dir, history) = {
        let sessions = crate::api::session_mutation_proxy::lock_sessions(sessions.clone())
            .await
            .map_err(|_| runtime_unavailable_error("Session storage is busy; please retry"))?;
        let data_dir = sessions.data_dir();
        // Read the durable record, not a potentially stale resident mirror:
        // an alternate SessionHandle may have deleted or rewritten it.
        let history = sessions
            .load(&params.session_id)
            .await
            .map(|session| session.messages)
            .unwrap_or_default();
        (data_dir, history)
    };
    let (context, context_state, open_compaction_events) = appui_context_open_snapshot(
        state.server_runtime(),
        &data_dir,
        &params.session_id,
        &history,
        open_context_provider.as_ref(),
        open_episode_handoff.as_ref(),
    );
    for notification in open_compaction_events {
        ledger.try_append_notification_from(notification, connection_id)?;
    }
    let (mut replay, replay_baseline_seq) =
        ledger.replay_after_with_head(&params.session_id, params.after.as_ref())?;
    // Only a successful open creates discovery state. In particular, an
    // invalid replay cursor must not leave a new session visible in
    // session/list. Persist through the SAME owning manager before the opened
    // event is committed so a first turn can be listed while it awaits approval.
    let work_mode =
        ensure_session_discovery_record(&sessions, &params.session_id, params.work_mode).await?;
    // The mode is fixed at creation: an open that names another one must not
    // get a session whose mode differs from what it asked for.
    if let Some(requested) = params.work_mode.filter(|requested| *requested != work_mode) {
        return Err(RpcError::invalid_params(format!(
            "this session was created in {} mode; work_mode {} cannot reopen it",
            work_mode.as_str(),
            requested.as_str()
        ))
        .with_data(json!({
            "kind": "work_mode_mismatch",
            "requested": requested,
            "work_mode": work_mode,
        })));
    }
    replay.retain(|event| {
        ledger_event_matches_topic_scope(&event.event, topic_scope.as_deref())
            && ledger_event_matches_profile_scope(&event.event, profile_scope.as_deref())
            && replayed_event_visible_to_connection(event, connection_id, approvals, questions)
    });
    let replayed_approval_ids = replay
        .iter()
        .filter_map(|event| match &event.event {
            UiProtocolLedgerEvent::Notification(UiNotification::ApprovalRequested(approval)) => {
                Some(approval.approval_id.clone())
            }
            _ => None,
        })
        .collect::<HashSet<_>>();
    let pending_approvals = approvals
        .pending_for_session(&params.session_id)
        .into_iter()
        .filter(|approval| {
            let event = UiProtocolLedgerEvent::Notification(UiNotification::ApprovalRequested(
                approval.clone(),
            ));
            ledger_event_matches_topic_scope(&event, topic_scope.as_deref())
        })
        .filter(|approval| !replayed_approval_ids.contains(&approval.approval_id))
        .filter(|approval| {
            pending_approval_visible_to_connection(approvals, approval, connection_id.0)
        })
        .collect::<Vec<_>>();

    // UPCR-2026-023: replay still-pending structured user-questions on
    // reconnect, mirroring the pending-approval replay above EXACTLY —
    // topic-scope filtered, and de-duplicated against any question already
    // carried in the cursor replay window. The `user_question.v1` capability
    // gate is applied at the send site (`live_event_passes_capability_filter`
    // / the dedicated send loop) so a non-negotiated client never receives a
    // question it cannot answer.
    let replayed_question_ids = replay
        .iter()
        .filter_map(|event| match &event.event {
            UiProtocolLedgerEvent::Notification(UiNotification::UserQuestionRequested(
                question,
            )) => Some(question.question_id.clone()),
            _ => None,
        })
        .collect::<HashSet<_>>();
    let pending_questions = questions
        .pending_for_session(&params.session_id)
        .into_iter()
        .filter(|question| {
            let event = UiProtocolLedgerEvent::Notification(UiNotification::UserQuestionRequested(
                question.clone(),
            ));
            ledger_event_matches_topic_scope(&event, topic_scope.as_deref())
        })
        .filter(|question| !replayed_question_ids.contains(&question.question_id))
        .filter(|question| {
            pending_question_visible_to_connection(questions, question, connection_id.0)
        })
        .collect::<Vec<_>>();

    let (context, context_state) = if features.context_lifecycle_available() {
        (Some(context), Some(context_state))
    } else {
        (None, None)
    };

    // The cached SessionRuntime's `workspace_root` is the source of truth
    // for the wire response when present. Fall back to the legacy lookup
    // when no SessionRuntime was materialized (no profile registered).
    let workspace = effective_workspace_root
        .as_ref()
        .map(|root| SessionWorkspaceBinding {
            root: root.clone(),
            runtime_hint: effective_runtime_hint,
        });
    let workspace_root = effective_workspace_root.or_else(|| {
        session_workspace_root_for_profile(
            state.server_runtime(),
            active_profile_id.as_deref(),
            &params.session_id,
        )
    });
    let panes = features
        .pane_snapshots
        .then(|| build_pane_snapshot(&data_dir, &params.session_id, workspace_root.as_deref()));
    // UPCR-2026-007: advertise the negotiated capability set in-band so
    // clients don't have to rely on out-of-band knowledge of which feature
    // tokens the server honours.
    let mut capabilities = features.advertised_capabilities(state);
    if !commit_writable {
        turn_commit::hide_capability(&mut capabilities);
    }
    // Surface the server-persisted per-session reasoning/thinking effort so a
    // restarting/reconnecting TUI can restore its local `/thinking` state and
    // mark its menu. Read from the same disk-backed store the turn path writes
    // (`<data_dir>/users/.../<topic>.reasoning_effort.json`); `None` when the
    // session has never set an effort.
    let reasoning_effort = crate::api::ui_protocol_reasoning_effort::read_reasoning_effort_async(
        &data_dir,
        &params.session_id,
    )
    .await;
    // Tag the broadcast with our connection id so the live forwarder
    // installed below skips this event (we direct-send it inline at the
    // call site). Other connections still observe the broadcast.
    let opened_event = match ledger.try_append_notification_from(
        UiNotification::SessionOpened(SessionOpened {
            session_id: params.session_id,
            active_profile_id,
            workspace_root: workspace_root.map(|path| path.to_string_lossy().to_string()),
            context,
            context_state,
            cursor: None,
            panes,
            capabilities,
            reasoning_effort,
            accepted_client_commands,
            work_mode: None,
        }),
        connection_id,
    ) {
        Ok(event) => event,
        Err(error) => return Err(error.into()),
    };
    let UiProtocolLedgerEvent::Notification(UiNotification::SessionOpened(mut opened)) =
        opened_event.event.clone()
    else {
        unreachable!("session/open ledger append returns session/open notification");
    };
    let (context, context_state) =
        context_snapshot_for_features(opened.context, opened.context_state, features);
    opened.context = context;
    opened.context_state = context_state;
    // Only this reply carries the mode; the ledger record stays as it was.
    opened.work_mode = features.session_work_mode_v1.then_some(work_mode);
    let session_ref_result = if features.workspace_session_refs_v1 {
        let workspace = opened.workspace_root.as_deref().and_then(|root| {
            crate::api::workspace_registry::register_workspace(
                state,
                &ledger_profile_id,
                root,
                None,
            )
            .ok()
        });
        let info = crate::api::handlers::SessionInfo {
            id: opened.session_id.0.clone(),
            message_count: history.len(),
            title: None,
            updated_at: Some(chrono::Utc::now().to_rfc3339()),
            last_prompt: None,
            active_turn: false,
            work_mode: None,
        };
        let catalog_ref = crate::api::workspace_registry::ensure_session_ref(
            state,
            &ledger_profile_id,
            &opened.session_id,
            workspace.as_ref(),
            &info,
            true,
        )?
        .session_ref;
        Some(session_ref.clone().unwrap_or(catalog_ref))
    } else {
        None
    };
    // #2162: a raw wire id opened under an explicit profile is otherwise
    // unaddressable by later lookups on an unscoped connection — record the
    // profile this open resolved so hydrate/status route to the same
    // identity the open materialized. Keyed by the id the reply echoes (what
    // the client will send back); success-only, mirroring the WS loop's
    // per-connection `resolved_open_profile` cell (which cannot scope one
    // id per session on a multi-session socket). Only the case where the
    // binding is load-bearing is recorded: a canonical id resolves through
    // its own embedded profile, and a profile-less open shares the _main /
    // process-wide manager with every lookup already — recording either
    // would only add stale entries, and a profile-less reopen of a raw id
    // would steal an existing binding onto `_main`.
    if opened.active_profile_id.is_some() && opened.session_id.profile_id().is_none() {
        state
            .server_runtime()
            .session_open_profiles
            .record(opened.session_id.clone(), &ledger_profile_id);
    }
    let mut result = SessionOpenResult::new(opened);
    result.session_ref = session_ref_result;
    result.created = if session_create {
        Some(true)
    } else if session_ref.is_some() {
        Some(false)
    } else {
        None
    };
    Ok(SessionOpenOutcome {
        workspace,
        result,
        replay,
        pending_approvals,
        pending_questions,
        opened_event,
        replay_baseline_seq,
        profile_scope,
    })
}

pub(super) fn validate_requested_session_cwd(
    state: &AppState,
    features: ConnectionUiFeatures,
    active_profile_id: Option<&str>,
    params: &SessionOpenParams,
    session_create: bool,
) -> Result<Option<PathBuf>, RpcError> {
    let Some(cwd) = params
        .cwd
        .as_deref()
        .map(str::trim)
        .filter(|cwd| !cwd.is_empty())
    else {
        return Ok(None);
    };

    if !features.session_workspace_cwd && !session_create && params.session_ref.is_none() {
        return Err(RpcError::invalid_params(
            "session/open cwd requires feature session.workspace_cwd.v1",
        )
        .with_data(json!({
            "kind": "feature_required",
            "feature": UI_PROTOCOL_FEATURE_SESSION_WORKSPACE_CWD_V1,
        })));
    }

    let workspace_root = canonical_existing_dir(cwd)?;
    validate_session_workspace_allowed(state, active_profile_id, &workspace_root)?;
    Ok(Some(workspace_root))
}

pub(super) fn validate_session_sandbox_feature_gate(
    features: ConnectionUiFeatures,
    params: &SessionOpenParams,
) -> Result<(), RpcError> {
    if params.sandbox.is_some() && !features.session_sandbox {
        return Err(RpcError::invalid_params(
            "session/open sandbox requires feature session.sandbox.v1",
        )
        .with_data(json!({
            "kind": "feature_required",
            "feature": UI_PROTOCOL_FEATURE_SESSION_SANDBOX_V1,
        })));
    }
    Ok(())
}

pub(super) fn validate_requested_session_sandbox(
    features: ConnectionUiFeatures,
    params: &SessionOpenParams,
    inherited: &octos_agent::SandboxConfig,
) -> Result<Option<octos_agent::SandboxConfig>, RpcError> {
    validate_session_sandbox_feature_gate(features, params)?;
    let Some(requested) = params.sandbox.as_ref() else {
        return Ok(None);
    };

    let mut narrowed = inherited.clone();
    if let Some(enabled) = requested.enabled {
        if !enabled && inherited.enabled {
            return Err(session_sandbox_widening_error(
                "enabled",
                json!(enabled),
                json!(inherited.enabled),
                "session sandbox cannot disable profile-level sandbox isolation",
            ));
        }
        narrowed.enabled = enabled;
    }

    if let Some(network_access) = requested.network_access {
        if network_access && !inherited.allow_network {
            return Err(session_sandbox_widening_error(
                "network_access",
                json!(network_access),
                json!(inherited.allow_network),
                "session sandbox cannot enable network access denied by the profile",
            ));
        }
        narrowed.allow_network = network_access;
    }

    if !requested.read_allow_paths.is_empty() {
        let requested_paths =
            canonical_session_sandbox_paths("read_allow_paths", &requested.read_allow_paths)?;
        if !inherited.read_allow_paths.is_empty() {
            let inherited_paths = canonical_session_sandbox_paths(
                "inherited_read_allow_paths",
                &inherited.read_allow_paths,
            )?;
            for requested_path in &requested_paths {
                if !inherited_paths
                    .iter()
                    .any(|allowed| requested_path == allowed || requested_path.starts_with(allowed))
                {
                    return Err(session_sandbox_widening_error(
                        "read_allow_paths",
                        json!(requested_path.to_string_lossy()),
                        json!(
                            inherited_paths
                                .iter()
                                .map(|path| path.to_string_lossy().to_string())
                                .collect::<Vec<_>>()
                        ),
                        "session sandbox read paths must stay within the profile allowlist",
                    ));
                }
            }
        }
        narrowed.read_allow_paths = requested_paths
            .into_iter()
            .map(|path| path.to_string_lossy().to_string())
            .collect();
    }

    Ok(Some(narrowed))
}

pub(super) fn canonical_session_sandbox_paths(
    field: &str,
    paths: &[String],
) -> Result<Vec<PathBuf>, RpcError> {
    paths
        .iter()
        .map(|path| {
            let trimmed = path.trim();
            if trimmed.is_empty() {
                return Err(RpcError::invalid_params(format!(
                    "session/open sandbox {field} path must not be empty"
                ))
                .with_data(json!({
                    "kind": "session_sandbox_path_empty",
                    "field": field,
                })));
            }
            let expanded = expand_home_path(trimmed);
            std::fs::canonicalize(&expanded).map_err(|error| {
                RpcError::invalid_params(format!(
                    "session/open sandbox {field} path is not accessible: {path}"
                ))
                .with_data(json!({
                    "kind": "session_sandbox_path_not_accessible",
                    "field": field,
                    "path": path,
                    "error": error.to_string(),
                }))
            })
        })
        .collect()
}

pub(super) fn session_sandbox_widening_error(
    field: &'static str,
    requested: Value,
    inherited: Value,
    message: &'static str,
) -> RpcError {
    RpcError::permission_denied(message).with_data(json!({
        "kind": "session_sandbox_would_widen_profile",
        "field": field,
        "requested": requested,
        "inherited": inherited,
    }))
}

pub(super) fn canonical_existing_dir(path: &str) -> Result<PathBuf, RpcError> {
    let expanded = expand_home_path(path);
    let canonical = std::fs::canonicalize(&expanded).map_err(|error| {
        RpcError::invalid_params(format!("session/open cwd is not accessible: {path}")).with_data(
            json!({
                "kind": "cwd_not_accessible",
                "cwd": path,
                "error": error.to_string(),
            }),
        )
    })?;
    if !canonical.is_dir() {
        return Err(RpcError::invalid_params(format!(
            "session/open cwd is not a directory: {path}"
        ))
        .with_data(json!({
            "kind": "cwd_not_directory",
            "cwd": path,
        })));
    }
    Ok(canonical)
}

pub(super) fn expand_home_path(path: &str) -> PathBuf {
    if path == "~" {
        return dirs::home_dir().unwrap_or_else(|| PathBuf::from(path));
    }
    if let Some(rest) = path.strip_prefix("~/") {
        return dirs::home_dir()
            .map(|home| home.join(rest))
            .unwrap_or_else(|| PathBuf::from(path));
    }
    PathBuf::from(path)
}

pub(super) fn validate_session_workspace_allowed(
    state: &AppState,
    active_profile_id: Option<&str>,
    workspace_root: &Path,
) -> Result<(), RpcError> {
    // M11-F: per-session cwd is only honored on the profile-aware
    // dispatch path (`SessionRuntime` materialized via
    // `SessionRuntimeCache`). The legacy single-agent fallback was
    // deleted in M11-F — `octos serve` bootstraps every profile in
    // `ProfileStore::list()` at startup, so an unregistered profile
    // here is a configuration bug. We still surface the
    // `cwd_runtime_unavailable` typed error so the client sees a
    // distinct shape from a path-safety rejection.
    //
    // We check the SPECIFIC routed profile, not just "any profile is
    // registered" — a multi-profile deployment may have profiles A, B,
    // and a request that routes to profile C should still get the
    // `cwd_runtime_unavailable` rejection (codex round-3 fix). Reject
    // early so the client sees a typed error instead of a silent
    // wire/turn mismatch.
    //
    // Path safety mirrors `SessionRuntime::bootstrap`'s
    // `validate_workspace_hint`: the cwd must canonicalize and must
    // not be rooted under a banned system path (`/etc`, `/usr`,
    // `/sbin`, …). Cross-session containment is intentionally NOT
    // checked here — coding-agent UIs point sessions at arbitrary
    // repos. Session-scope access control belongs in the auth /
    // connection-profile gate (`validate_session_scope`), not the cwd
    // validator.
    if resolve_session_profile_runtime(state, active_profile_id).is_none() {
        // Distinguish "profile exists but no LLM configured" from "no
        // profile registered at all" so the client can route the user
        // to the right setup flow. #952: solo `session/open` previously
        // returned the generic `cwd_runtime_unavailable` even when the
        // profile was simply missing its LLM selection — replace with
        // typed `profile_unconfigured`.
        let candidate = active_profile_id.unwrap_or(MAIN_PROFILE_ID);
        if let Some(store) = state.profile_store.as_ref() {
            if let Ok(Some(profile)) = store.get(candidate) {
                if profile.enabled
                    && profile.parent_id.is_none()
                    && !profile.config.has_llm_selection()
                {
                    return Err(RpcError::invalid_params(
                        "session/open requires the routed profile to have an LLM selection",
                    )
                    .with_data(json!({
                        "kind": "profile_unconfigured",
                        "cwd": workspace_root.to_string_lossy(),
                        "active_profile_id": candidate,
                        "missing": "llm",
                    })));
                }
            }
        }

        return Err(RpcError::invalid_params(
            "session/open cwd requires a configured profile runtime",
        )
        .with_data(json!({
            "kind": "cwd_runtime_unavailable",
            "cwd": workspace_root.to_string_lossy(),
            "active_profile_id": active_profile_id,
        })));
    }

    validate_session_workspace_path_safety(workspace_root)
}

/// Path-safety gate for multi-profile session cwds.
///
/// Mirrors the banned-system-path list in
/// `crate::runtime::session::validate_workspace_hint`. The two paths
/// must stay in lockstep; the duplicate exists because
/// `SessionRuntime::bootstrap` does not see `AppState` and cannot call
/// back into this module. TODO(post-M11): collapse to a shared helper.
pub(super) fn validate_session_workspace_path_safety(
    workspace_root: &Path,
) -> Result<(), RpcError> {
    // `validate_requested_session_cwd` already canonicalized the path
    // and verified it is a directory, so we only need to guard against
    // banned system roots here.
    let mut components = workspace_root.components();
    let _root = components.next();
    if let Some(first) = components.next() {
        let first = first.as_os_str();
        const BANNED: &[&str] = &[
            "etc", "sbin", "bin", "boot", "dev", "proc", "sys", "usr", "var", "root",
        ];
        for entry in BANNED {
            if first == std::ffi::OsStr::new(entry) {
                return Err(RpcError::invalid_params(format!(
                    "session/open cwd is rooted under a system path /{entry}"
                ))
                .with_data(json!({
                    "kind": "cwd_system_path_banned",
                    "cwd": workspace_root.to_string_lossy(),
                    "banned_root": entry,
                })));
            }
        }
    }
    Ok(())
}

/// #1057: shared root-escape detector for `onboarding/workspace_probe`.
///
/// Mirrors `validate_session_workspace_path_safety` but returns the banned
/// system-root component (if any) instead of an `RpcError`. The probe
/// surfaces `root_escape: true` plus the banned component so the TUI can
/// render a typed recovery hint without first eating an `invalid_params`
/// error on `session/open`.
///
/// "Root escape" here means "the resolved canonical workspace would land
/// the agent under a banned OS path (`/etc`, `/usr`, `/proc`, ...)", i.e.
/// the same safety gate `session/open` enforces. We don't add the
/// `bin`/`sbin`/`var` set used by some validators because the probe is the
/// onboarding gate and we want the same answer the runtime would give.
pub(super) fn workspace_root_escape_under_system_path(path: &Path) -> Option<&'static str> {
    let mut components = path.components();
    let _root = components.next();
    let first = components.next()?;
    let first = first.as_os_str();
    const BANNED: &[&str] = &[
        "etc", "sbin", "bin", "boot", "dev", "proc", "sys", "usr", "var", "root",
    ];
    for entry in BANNED {
        if first == std::ffi::OsStr::new(entry) {
            return Some(*entry);
        }
    }
    None
}

/// #1057: parameters for `onboarding/workspace_probe`.
#[derive(Debug, Deserialize)]
pub(super) struct OnboardingWorkspaceProbeParams {
    /// User-supplied path string (may contain `~/`, may not exist yet, may
    /// be a regular file rather than a directory). The probe canonicalizes
    /// when possible and reports the answer truthfully — it does not error
    /// on missing paths because the TUI uses this RPC to walk users through
    /// recovery.
    pub(super) path: String,
}

/// #1057: backend-owned workspace status for TUI onboarding.
///
/// Resolves `params.path` against the local filesystem and returns a
/// summary the TUI can show in its onboarding/setup wizard:
///
/// - `requested_path`: the unmodified input (with `~` expansion noted via
///   `expanded_path`).
/// - `expanded_path`: the `~/`-expanded path before canonicalization. Equal
///   to `requested_path` when no expansion happened.
/// - `canonical_path`: `std::fs::canonicalize` result (string) or `null`
///   when the path doesn't exist.
/// - `exists`, `is_directory`, `writable`: filesystem state.
/// - `workspace_policy.present`: whether `workspace_policy.toml` exists in
///   the resolved root.
/// - `workspace_policy.parse_error`: `null` when the file parses, otherwise
///   the toml parser's error string.
/// - `workspace_policy.kind`: parsed `workspace.kind` (e.g. `"coding"`)
///   when the file parses, else `null`.
/// - `root_escape`: `true` when the canonical (or expanded) path roots
///   under a banned system path (`/etc`, `/usr`, …). The TUI uses this to
///   show a "pick another directory" prompt without running `session/open`
///   first.
/// - `banned_root`: the banned system component (`"etc"`, …) when
///   `root_escape == true`, else `null`.
pub(super) fn onboarding_workspace_probe_result(
    state: &AppState,
    path: &str,
) -> Result<Value, RpcError> {
    if !supports_local_solo_profile_create(state) {
        // #1057 bullet 4: tenant / cloud rejection is typed so TUI clients
        // get the same shape as `profile/local/create`.
        return Err(local_profile_permission_error(
            "profile_local_unsupported",
            "onboarding/workspace_probe is available only in local solo mode",
            state,
        ));
    }
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err(
            RpcError::invalid_params("path is required").with_data(json!({
                "kind": "workspace_probe_invalid_path",
                "reason": "empty",
            })),
        );
    }
    let expanded = expand_home_path(trimmed);
    let canonical = std::fs::canonicalize(&expanded).ok();

    // Determine what path to evaluate "root escape" against: prefer the
    // canonical answer (truthful for symlinks) and fall back to the
    // expanded literal so non-existent paths still get a typed answer.
    let evaluated_path: &Path = canonical.as_deref().unwrap_or(expanded.as_path());
    let banned_root = workspace_root_escape_under_system_path(evaluated_path);
    let root_escape = banned_root.is_some();

    let metadata = canonical.as_deref().and_then(|p| std::fs::metadata(p).ok());
    let exists = metadata.is_some();
    let is_directory = metadata.as_ref().map(|m| m.is_dir()).unwrap_or(false);
    let writable = canonical
        .as_deref()
        .filter(|_| is_directory)
        .map(directory_is_writable)
        .unwrap_or(false);

    let policy = workspace_policy_probe(canonical.as_deref());

    Ok(json!({
        "requested_path": trimmed,
        "expanded_path": expanded.to_string_lossy(),
        "canonical_path": canonical.as_ref().map(|p| p.to_string_lossy().to_string()),
        "exists": exists,
        "is_directory": is_directory,
        "writable": writable,
        "workspace_policy": policy,
        "root_escape": root_escape,
        "banned_root": banned_root,
        "runtime_mode": runtime_mode_for_state(state),
    }))
}

/// WEB-WORKSPACE-BROWSER-CONTRACT-5000 §1: `onboarding/workspace_list`
/// returns at most this many directory entries; `truncated` reports that
/// more existed. The cap also bounds the per-entry writability probes,
/// which touch the filesystem once per returned entry.
pub(super) const ONBOARDING_WORKSPACE_LIST_MAX_ENTRIES: usize = 500;

/// WEB-WORKSPACE-BROWSER-CONTRACT-5000 §2: a new folder `name` is one path
/// component of 1..=255 bytes.
pub(super) const ONBOARDING_WORKSPACE_CREATE_MAX_NAME_BYTES: usize = 255;

/// Contract §1: parameters for `onboarding/workspace_list`.
///
/// `path` is absolute, or `~`-prefixed, or null/empty meaning "the
/// server's own working directory". Params may be omitted entirely, which
/// is the same as `{"path": null}`.
#[derive(Debug, Default, Deserialize)]
pub(super) struct OnboardingWorkspaceListParams {
    #[serde(default)]
    pub(super) path: Option<String>,
}

/// Contract §2: parameters for `onboarding/workspace_create`.
#[derive(Debug, Deserialize)]
pub(super) struct OnboardingWorkspaceCreateParams {
    pub(super) parent: String,
    pub(super) name: String,
}

/// Per-method typed error kinds for the shared workspace-browse path
/// resolver. The contract gives `workspace_list` and `workspace_create`
/// disjoint `data.kind` vocabularies for the same underlying failures, so
/// the resolver is parameterised over them rather than duplicated.
pub(super) struct OnboardingWorkspacePathErrorKinds {
    pub(super) invalid: &'static str,
    pub(super) not_found: &'static str,
    pub(super) permission_denied: &'static str,
    pub(super) root_escape: &'static str,
}

/// Typed `invalid_params` error in the probe's shape: a `data.kind`
/// discriminant the client switches on, never a raw server string.
pub(super) fn workspace_browse_error(kind: &str, message: impl Into<String>) -> RpcError {
    RpcError::invalid_params(message).with_data(json!({ "kind": kind }))
}

/// Typed `permission_denied` error for the `*_permission_denied` kinds.
/// Same `data.kind` shape; only the JSON-RPC code differs, matching how
/// `local_profile_permission_error` types the local-solo refusal.
pub(super) fn workspace_browse_permission_error(
    kind: &str,
    message: impl Into<String>,
) -> RpcError {
    RpcError::permission_denied(message).with_data(json!({ "kind": kind }))
}

/// Typed root-escape error. `banned_root` names the banned system
/// component (`"etc"`, …) when the escape is into a system path, and is
/// null for a symlink escape out of the requested parent.
pub(super) fn workspace_browse_root_escape_error(
    kind: &str,
    message: impl Into<String>,
    banned_root: Option<&str>,
) -> RpcError {
    RpcError::invalid_params(message).with_data(json!({
        "kind": kind,
        "banned_root": banned_root,
    }))
}

/// Contract §1/§2: resolve a client-supplied directory path the way
/// `onboarding/workspace_probe` does — trim, expand `~`, canonicalize —
/// and apply the same banned-system-root rule
/// (`workspace_root_escape_under_system_path`).
///
/// The root-escape check runs against BOTH the expanded literal and the
/// canonical answer, and either one banning the path refuses it.
///
/// Checking the literal is what makes `/etc` refuse on macOS, where `/etc`
/// is a symlink whose canonical form (`/private/etc`) no longer starts with
/// a banned component — `onboarding/workspace_probe` evaluates the
/// canonical form only, so it would answer `root_escape: false` there.
/// Checking the canonical form afterwards catches the opposite case: a
/// path that looks innocent but symlinks INTO a system root. Either check
/// alone fails open.
///
/// The literal check does mean a hand-typed `/var/folders/...` (the macOS
/// per-user temp root, which really is under the banned `/var`) is refused.
/// That is the intended fail-closed answer, and it does not affect the
/// browse flow: every path the client sends back came from a previous
/// `canonical_path` or entry `path`, which never starts with a symlinked
/// system root.
pub(super) fn onboarding_workspace_resolve_dir(
    raw: &str,
    kinds: &OnboardingWorkspacePathErrorKinds,
) -> Result<PathBuf, RpcError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(workspace_browse_error(kinds.invalid, "path is required"));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(workspace_browse_error(
            kinds.invalid,
            "path must not contain control characters",
        ));
    }
    let expanded = expand_home_path(trimmed);
    if !expanded.is_absolute() {
        return Err(workspace_browse_error(
            kinds.invalid,
            "path must be absolute or `~`-prefixed",
        ));
    }
    if let Some(banned_root) = workspace_root_escape_under_system_path(&expanded) {
        return Err(workspace_browse_root_escape_error(
            kinds.root_escape,
            format!(
                "{} is rooted under the system path /{banned_root}",
                expanded.display()
            ),
            Some(banned_root),
        ));
    }
    let canonical = std::fs::canonicalize(&expanded).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => workspace_browse_error(
            kinds.not_found,
            format!("{} does not exist", expanded.display()),
        ),
        std::io::ErrorKind::PermissionDenied => workspace_browse_permission_error(
            kinds.permission_denied,
            format!("{} cannot be read", expanded.display()),
        ),
        _ => workspace_browse_error(
            kinds.invalid,
            format!("{} cannot be resolved: {error}", expanded.display()),
        ),
    })?;
    if let Some(banned_root) = workspace_root_escape_under_system_path(&canonical) {
        return Err(workspace_browse_root_escape_error(
            kinds.root_escape,
            format!(
                "{} resolves under the system path /{banned_root}",
                canonical.display()
            ),
            Some(banned_root),
        ));
    }
    Ok(canonical)
}

pub(super) const ONBOARDING_WORKSPACE_LIST_ERROR_KINDS: OnboardingWorkspacePathErrorKinds =
    OnboardingWorkspacePathErrorKinds {
        invalid: "workspace_list_invalid_path",
        not_found: "workspace_list_not_found",
        permission_denied: "workspace_list_permission_denied",
        root_escape: "workspace_list_root_escape",
    };

pub(super) const ONBOARDING_WORKSPACE_CREATE_ERROR_KINDS: OnboardingWorkspacePathErrorKinds =
    OnboardingWorkspacePathErrorKinds {
        // The contract gives `workspace_create` no invalid-path kind: an
        // unusable `parent` is reported as a parent that could not be found.
        invalid: "workspace_create_parent_not_found",
        not_found: "workspace_create_parent_not_found",
        permission_denied: "workspace_create_permission_denied",
        root_escape: "workspace_create_root_escape",
    };

/// WEB-WORKSPACE-BROWSER-CONTRACT-5000 §1 — server-side folder browsing
/// for the web "Add workspace" form. The browser cannot read the server's
/// filesystem and its own directory picker hands back a handle with no
/// path, so the server answers the listing.
///
/// Result (exactly these fields — neither side invents any):
/// - `canonical_path`: the resolved directory.
/// - `parent_path`: the parent, or null at the filesystem root or when the
///   parent would be a banned system path.
/// - `writable`: whether a folder could be created inside `canonical_path`
///   (gates the client's New folder affordance).
/// - `entries`: DIRECTORIES ONLY, sorted case-insensitively by name, each
///   `{name, path, writable}` with `path` canonical and absolute.
/// - `truncated`: true when more than `ONBOARDING_WORKSPACE_LIST_MAX_ENTRIES`
///   directories existed.
/// - `hidden_skipped`: how many dot-directories were omitted.
///
/// Local-solo only, refused exactly like `onboarding/workspace_probe`.
pub(super) fn onboarding_workspace_list_result(
    state: &AppState,
    path: Option<&str>,
) -> Result<Value, RpcError> {
    if !supports_local_solo_profile_create(state) {
        return Err(local_profile_permission_error(
            "profile_local_unsupported",
            "onboarding/workspace_list is available only in local solo mode",
            state,
        ));
    }
    let canonical = match path {
        // A path was supplied: it must be absolute (or `~`-prefixed).
        Some(raw) => onboarding_workspace_resolve_dir(raw, &ONBOARDING_WORKSPACE_LIST_ERROR_KINDS)?,
        // Null/omitted: the server's own working directory.
        None => std::env::current_dir()
            .and_then(std::fs::canonicalize)
            .map_err(|error| {
                workspace_browse_error(
                    ONBOARDING_WORKSPACE_LIST_ERROR_KINDS.invalid,
                    format!("the server working directory cannot be resolved: {error}"),
                )
            })?,
    };

    let metadata = std::fs::metadata(&canonical).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => workspace_browse_error(
            ONBOARDING_WORKSPACE_LIST_ERROR_KINDS.not_found,
            format!("{} does not exist", canonical.display()),
        ),
        _ => workspace_browse_permission_error(
            ONBOARDING_WORKSPACE_LIST_ERROR_KINDS.permission_denied,
            format!("{} cannot be inspected: {error}", canonical.display()),
        ),
    })?;
    if !metadata.is_dir() {
        return Err(workspace_browse_error(
            "workspace_list_not_a_directory",
            format!("{} is not a directory", canonical.display()),
        ));
    }

    let read_dir = std::fs::read_dir(&canonical).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => workspace_browse_error(
            ONBOARDING_WORKSPACE_LIST_ERROR_KINDS.not_found,
            format!("{} does not exist", canonical.display()),
        ),
        _ => workspace_browse_permission_error(
            ONBOARDING_WORKSPACE_LIST_ERROR_KINDS.permission_denied,
            format!("{} cannot be listed: {error}", canonical.display()),
        ),
    })?;

    let mut hidden_skipped: u64 = 0;
    let mut directories: Vec<(String, PathBuf)> = Vec::new();
    for entry in read_dir {
        // A racing unlink between `read_dir` and the entry read is not a
        // listing failure — the folder simply is not there any more.
        let Ok(entry) = entry else { continue };
        let entry_path = entry.path();
        // Follow symlinks: a symlink to a directory is browsable, and the
        // entry's `path` is reported canonically below.
        let is_directory = std::fs::metadata(&entry_path)
            .map(|metadata| metadata.is_dir())
            .unwrap_or(false);
        if !is_directory {
            // Files are never listed, and never counted as hidden.
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            hidden_skipped += 1;
            continue;
        }
        directories.push((name, entry_path));
    }

    directories.sort_by(|left, right| {
        left.0
            .to_lowercase()
            .cmp(&right.0.to_lowercase())
            // Case-insensitive ties keep a deterministic order.
            .then_with(|| left.0.cmp(&right.0))
    });
    let truncated = directories.len() > ONBOARDING_WORKSPACE_LIST_MAX_ENTRIES;
    directories.truncate(ONBOARDING_WORKSPACE_LIST_MAX_ENTRIES);

    // Writability is probed only for the entries actually returned, so a
    // huge directory costs at most `MAX_ENTRIES` probes.
    let entries: Vec<Value> = directories
        .into_iter()
        .map(|(name, entry_path)| {
            let entry_canonical = std::fs::canonicalize(&entry_path).unwrap_or(entry_path);
            json!({
                "name": name,
                "path": entry_canonical.to_string_lossy(),
                "writable": directory_is_writable(&entry_canonical),
            })
        })
        .collect();

    // Null at the filesystem root, and null when stepping up would land the
    // client in a banned system path it could never use anyway.
    let parent_path = canonical
        .parent()
        .filter(|parent| workspace_root_escape_under_system_path(parent).is_none())
        .map(|parent| parent.to_string_lossy().to_string());

    Ok(json!({
        "canonical_path": canonical.to_string_lossy(),
        "parent_path": parent_path,
        "writable": directory_is_writable(&canonical),
        "entries": entries,
        "truncated": truncated,
        "hidden_skipped": hidden_skipped,
    }))
}

/// Contract §2: `name` is exactly one path component — no `/`, no `\`, not
/// `.`, not `..`, no NUL or control characters, 1..=255 bytes, and it must
/// not start or end with whitespace. The client pre-validates the same
/// rules; the server is the authority.
pub(super) fn validate_onboarding_workspace_folder_name(name: &str) -> Result<(), RpcError> {
    let reject = |reason: &str| {
        RpcError::invalid_params(format!("name is not a valid folder name: {reason}")).with_data(
            json!({
                "kind": "workspace_create_invalid_name",
                "reason": reason,
            }),
        )
    };
    if name.is_empty() {
        return Err(reject("empty"));
    }
    if name.len() > ONBOARDING_WORKSPACE_CREATE_MAX_NAME_BYTES {
        return Err(reject("longer than 255 bytes"));
    }
    if name != name.trim() {
        return Err(reject("leading or trailing whitespace"));
    }
    if name == "." || name == ".." {
        return Err(reject("`.` and `..` are not folder names"));
    }
    if name.contains('/') || name.contains('\\') {
        return Err(reject("must be a single path component"));
    }
    // `char::is_control` covers NUL along with every other control char.
    if name.chars().any(char::is_control) {
        return Err(reject("control characters are not allowed"));
    }
    // Belt and braces: whatever the host OS considers a separator, the name
    // must still parse as exactly one normal component.
    if !matches!(
        Path::new(name).components().next(),
        Some(std::path::Component::Normal(_))
    ) || Path::new(name).components().count() != 1
    {
        return Err(reject("must be a single path component"));
    }
    Ok(())
}

/// WEB-WORKSPACE-BROWSER-CONTRACT-5000 §2 — create one folder under an
/// existing parent, so the operator can make a workspace directory from
/// the browser instead of shelling into the server.
///
/// Result (exactly these fields): `{ "canonical_path": …, "created": bool }`.
/// `created` is false when a directory of that name already existed — an
/// idempotent success, not an error.
///
/// Local-solo only, refused exactly like `onboarding/workspace_probe`.
pub(super) fn onboarding_workspace_create_result(
    state: &AppState,
    parent: &str,
    name: &str,
) -> Result<Value, RpcError> {
    if !supports_local_solo_profile_create(state) {
        return Err(local_profile_permission_error(
            "profile_local_unsupported",
            "onboarding/workspace_create is available only in local solo mode",
            state,
        ));
    }
    // Name first: a bad name is refused without touching the filesystem.
    validate_onboarding_workspace_folder_name(name)?;

    let parent_canonical =
        onboarding_workspace_resolve_dir(parent, &ONBOARDING_WORKSPACE_CREATE_ERROR_KINDS)?;
    let parent_metadata =
        std::fs::metadata(&parent_canonical).map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => workspace_browse_error(
                ONBOARDING_WORKSPACE_CREATE_ERROR_KINDS.not_found,
                format!("{} does not exist", parent_canonical.display()),
            ),
            _ => workspace_browse_permission_error(
                ONBOARDING_WORKSPACE_CREATE_ERROR_KINDS.permission_denied,
                format!(
                    "{} cannot be inspected: {error}",
                    parent_canonical.display()
                ),
            ),
        })?;
    if !parent_metadata.is_dir() {
        return Err(workspace_browse_error(
            "workspace_create_parent_not_a_directory",
            format!("{} is not a directory", parent_canonical.display()),
        ));
    }
    if !directory_is_writable(&parent_canonical) {
        return Err(workspace_browse_permission_error(
            ONBOARDING_WORKSPACE_CREATE_ERROR_KINDS.permission_denied,
            format!("{} is not writable", parent_canonical.display()),
        ));
    }

    let target = parent_canonical.join(name);
    let created = match std::fs::create_dir(&target) {
        Ok(()) => true,
        // Idempotent success (or a non-directory squatter — checked below).
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => false,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(workspace_browse_error(
                ONBOARDING_WORKSPACE_CREATE_ERROR_KINDS.not_found,
                format!(
                    "{} disappeared before the folder could be created",
                    parent_canonical.display()
                ),
            ));
        }
        Err(error) => {
            return Err(workspace_browse_permission_error(
                ONBOARDING_WORKSPACE_CREATE_ERROR_KINDS.permission_denied,
                format!("{} could not be created: {error}", target.display()),
            ));
        }
    };

    if !created {
        // Contract §2: a non-directory already at that path is an error,
        // not a success.
        let existing = std::fs::metadata(&target).map_err(|error| {
            workspace_browse_permission_error(
                ONBOARDING_WORKSPACE_CREATE_ERROR_KINDS.permission_denied,
                format!("{} cannot be inspected: {error}", target.display()),
            )
        })?;
        if !existing.is_dir() {
            return Err(workspace_browse_error(
                "workspace_create_exists_not_directory",
                format!("{} already exists and is not a directory", target.display()),
            ));
        }
    }

    // Contract §2: the created path, canonicalized, must still live under
    // `parent` — a pre-existing symlink must not hand the client a folder
    // somewhere else on the box.
    let canonical = std::fs::canonicalize(&target).map_err(|error| {
        workspace_browse_permission_error(
            ONBOARDING_WORKSPACE_CREATE_ERROR_KINDS.permission_denied,
            format!("{} cannot be resolved: {error}", target.display()),
        )
    })?;
    if !canonical.starts_with(&parent_canonical) {
        return Err(workspace_browse_root_escape_error(
            ONBOARDING_WORKSPACE_CREATE_ERROR_KINDS.root_escape,
            format!(
                "{} resolves outside {}",
                canonical.display(),
                parent_canonical.display()
            ),
            None,
        ));
    }
    if let Some(banned_root) = workspace_root_escape_under_system_path(&canonical) {
        return Err(workspace_browse_root_escape_error(
            ONBOARDING_WORKSPACE_CREATE_ERROR_KINDS.root_escape,
            format!(
                "{} resolves under the system path /{banned_root}",
                canonical.display()
            ),
            Some(banned_root),
        ));
    }

    Ok(json!({
        "canonical_path": canonical.to_string_lossy(),
        "created": created,
    }))
}

/// #1057: probe writability by attempting to create + delete a temp file in
/// the resolved workspace root. We do NOT fall back to filesystem-permission
/// bit inspection because on macOS / Linux the effective writability
/// depends on ACLs, mount-time `ro` flags, and capability sets that
/// `Permissions.mode()` cannot answer. The probe must reflect the answer
/// the agent would get when it next tries to write.
pub(super) fn directory_is_writable(path: &Path) -> bool {
    // #1147 codex P2: use a unique per-call probe filename so a stale
    // file from a killed prior probe (or a user-created `.octos-workspace-probe`)
    // doesn't cause `create_new` to fail with `AlreadyExists` and
    // falsely report `writable=false`. PID + nanos + process-local
    // atomic counter make collision practically impossible.
    use std::sync::atomic::{AtomicU64, Ordering};
    static PROBE_COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let counter = PROBE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let probe = path.join(format!(".octos-workspace-probe-{pid}-{nanos}-{counter}"));
    let attempt = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe);
    match attempt {
        Ok(file) => {
            drop(file);
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// #1057: report `workspace_policy.toml` presence + parse status. We do not
/// load the policy into the runtime here — that responsibility lives with
/// `SessionRuntime::bootstrap`. The probe only answers "would a future
/// session/open against this directory hit a policy parse failure?".
pub(super) fn workspace_policy_probe(root: Option<&Path>) -> Value {
    let Some(root) = root else {
        return json!({
            "present": false,
            "parse_error": null,
            "kind": null,
        });
    };
    // #1147 codex P2: probe the canonical runtime policy filename
    // (`octos_agent::workspace_policy::WORKSPACE_POLICY_FILE`,
    // currently `.octos-workspace.toml`) — the previous `workspace_policy.toml`
    // hardcoded name didn't match what `SessionRuntime::bootstrap`
    // actually reads, so the probe reported `present=false` for
    // every real workspace.
    let policy_path = root.join(octos_agent::workspace_policy::WORKSPACE_POLICY_FILE);
    if !policy_path.exists() {
        return json!({
            "present": false,
            "parse_error": null,
            "kind": null,
        });
    }
    let raw = match std::fs::read_to_string(&policy_path) {
        Ok(raw) => raw,
        Err(error) => {
            return json!({
                "present": true,
                "parse_error": format!("read error: {error}"),
                "kind": null,
            });
        }
    };
    match toml::from_str::<octos_agent::workspace_policy::WorkspacePolicy>(&raw) {
        Ok(policy) => json!({
            "present": true,
            "parse_error": null,
            "kind": policy.workspace.kind.as_str(),
        }),
        Err(error) => json!({
            "present": true,
            "parse_error": error.to_string(),
            "kind": null,
        }),
    }
}

/// Resolve the active `ProfileRuntime` for the routed session. Dynamically
/// bootstrapped or reloaded runtimes override the immutable startup map, so
/// execution, peer resources and snapshot state follow the same profile.
///
/// `active_profile_id` is the profile id `validate_session_scope`
/// produced for this session/open. It may be `None` when the legacy
/// no-profile flow is in use (single-agent serve, no connection-level
/// profile identity). Falls back to `MAIN_PROFILE_ID` so the
/// canonical "_main" profile in standalone deployments still resolves.
pub(crate) fn resolve_session_profile_runtime(
    state: &AppState,
    active_profile_id: Option<&str>,
) -> Option<Arc<crate::runtime::ProfileRuntime>> {
    let candidate = active_profile_id.unwrap_or(MAIN_PROFILE_ID);
    if crate::runtime::host_scope::profile().is_some_and(|id| id != candidate) {
        return None;
    }
    state.profiles.get(candidate)
}

/// T-0718: an EXTERNAL installer (`octos skills` runs in its own process)
/// cannot raise the in-process skill-mutation event, so before handing out
/// a cached runtime, compare its skill fingerprint against a fresh scan
/// and rebuild when it drifted. The web install/remove path already
/// rebuilds eagerly; both paths converge on the same runtime state. On a
/// rebuild error the stale runtime keeps serving (logged) — a half-written
/// skill tree must not take chat down.
/// alan0x r4 (P2): the recursive fingerprint scan walks and stats every
/// file under every plugin root — it runs on a blocking thread, and
/// concurrent requests for the same profile coalesce onto one scan.
pub(super) async fn skills_layer_fingerprint_async(
    server_runtime: &Arc<ServerRuntime>,
    profile_id: &str,
    dirs: Vec<std::path::PathBuf>,
) -> u64 {
    let fallback = dirs.clone();
    let inflight = Arc::clone(&server_runtime.skill_scan_inflight);
    let mut rx = {
        let mut map = inflight.lock().await;
        match map.get(profile_id) {
            Some(rx) => rx.clone(),
            None => {
                let (tx, rx) = tokio::sync::watch::channel(None);
                map.insert(profile_id.to_owned(), rx.clone());
                let profile = profile_id.to_owned();
                let inflight_cleanup = Arc::clone(&inflight);
                tokio::spawn(async move {
                    let result = tokio::task::spawn_blocking(move || {
                        crate::runtime::profile::skills_layer_fingerprint(&dirs)
                    })
                    .await
                    .ok();
                    let _ = tx.send(result);
                    inflight_cleanup.lock().await.remove(&profile);
                });
                rx
            }
        }
    };
    let result = rx
        .wait_for(|result| result.is_some())
        .await
        .ok()
        .and_then(|guard| *guard);
    match result {
        Some(fingerprint) => fingerprint,
        // The scanner task vanished without a result (join failure); scan
        // inline rather than stall the request.
        None => crate::runtime::profile::skills_layer_fingerprint(&fallback),
    }
}

pub(super) async fn ensure_profile_runtime_skills_fresh(
    state: &AppState,
    profile_id: &str,
    runtime: Arc<crate::runtime::ProfileRuntime>,
) -> Arc<crate::runtime::ProfileRuntime> {
    // Startup-pinned profiles (no dynamic store) keep restart semantics —
    // the same answer the committed-runtime race gives them today.
    if state.profile_store.is_none() {
        return runtime;
    }
    let dirs = runtime
        .plugin_dirs
        .iter()
        .cloned()
        .chain([runtime.data_dir.join("skills")])
        .collect::<Vec<_>>();
    let fresh = skills_layer_fingerprint_async(state.server_runtime(), profile_id, dirs).await;
    if fresh == runtime.skills_fingerprint {
        return runtime;
    }
    tracing::info!(
        profile_id = %profile_id,
        "skill inputs changed since the runtime was assembled; rebuilding"
    );
    // Boxed: rebuild re-enters the runtime lookup, and the compiler needs
    // the indirection to break the type-level future cycle.
    if let Err(error) = Box::pin(rebuild_profile_runtime_after_skill_mutation(
        state, profile_id,
    ))
    .await
    {
        tracing::warn!(error = ?error, profile_id = %profile_id, "skill refresh rebuild failed");
        return runtime;
    }
    if let Some(replacement) = state.profiles.live_get(profile_id)
        && !Arc::ptr_eq(&replacement, &runtime)
    {
        return replacement;
    }
    // Startup-pinned (or a lost race): re-read the pinned slot; fall back to
    // what we had when nothing was replaced.
    state
        .profiles
        .get(profile_id)
        .filter(|pinned| !Arc::ptr_eq(pinned, &runtime))
        .unwrap_or(runtime)
}

pub(crate) async fn ensure_session_profile_runtime(
    state: &AppState,
    active_profile_id: Option<&str>,
) -> Result<Option<Arc<crate::runtime::ProfileRuntime>>, RpcError> {
    ensure_session_profile_runtime_inner(state, active_profile_id, true).await
}

/// `refresh_skills=false` for the skill-mutation rebuild itself — running
/// the freshness check there would recurse.
pub(super) async fn ensure_session_profile_runtime_inner(
    state: &AppState,
    active_profile_id: Option<&str>,
    refresh_skills: bool,
) -> Result<Option<Arc<crate::runtime::ProfileRuntime>>, RpcError> {
    let profile_id = active_profile_id.unwrap_or(MAIN_PROFILE_ID);
    if let Some(host_profile) = crate::runtime::host_scope::profile() {
        if profile_id != host_profile {
            return Err(RpcError::permission_denied(
                "profile is outside the host scope",
            ));
        }
        // Never lazily reopen an ambient profile or its custom data directory.
        return Ok(state.profiles.get(profile_id));
    }
    let Some(store) = state.profile_store.as_ref() else {
        return Ok(state.profiles.get(profile_id));
    };

    // First-page auxiliary requests and session/open can observe the same
    // cold cache. Bootstrap only once per profile; otherwise our own parallel
    // attempt holds redb's exclusive lock and the other reports a false
    // "another process" failure (#2299). Recheck the cache under this guard.
    let bootstrap_lock = state.profiles.bootstrap_lock(profile_id);
    let _bootstrap_guard = bootstrap_lock.lock().await;

    if let Some(runtime) = state.profiles.live_get(profile_id) {
        if !refresh_skills {
            return Ok(Some(runtime));
        }
        // The refresh path re-enters this function inside the mutation
        // rebuild; the bootstrap lock is not reentrant, and the cached
        // runtime is already in hand, so drop the guard first.
        drop(_bootstrap_guard);
        return Ok(Some(
            ensure_profile_runtime_skills_fresh(state, profile_id, runtime).await,
        ));
    }
    if let Some(runtime) = state.profiles.current_startup(profile_id) {
        if !refresh_skills {
            return Ok(Some(runtime));
        }
        drop(_bootstrap_guard);
        return Ok(Some(
            ensure_profile_runtime_skills_fresh(state, profile_id, runtime).await,
        ));
    }

    // #2164: a profile/llm select/upsert/delete that commits while this
    // bootstrap is in flight bumps the generation and must not be undone by
    // this insert — a runtime built from the PRE-commit file would silently
    // serve the old provider chain for the next turn. Capture the generation
    // up front, verify it at insert time, and on a lost race retry once from
    // the freshly committed file.
    for attempt in 0..2 {
        let generation = state.profiles.generation(profile_id);
        let profile = store.get(profile_id).map_err(|error| {
            runtime_unavailable_error(format!("failed to read profile: {error}"))
        })?;
        let Some(profile) = profile else {
            return Ok(None);
        };
        let profile = store.resolve_runtime_profile(&profile);
        let profile_data_dir = store.resolve_data_dir(&profile);
        // Restart recovery belongs exclusively to `octos serve` startup, which
        // scans every persisted profile before runtimes are bootstrapped. This
        // helper also runs for live cache replacement (for example
        // `profile/llm/select`), where marking active jobs abandoned would lie
        // about work still executing in this process.
        // `enabled` controls whether a profile's standalone gateway process is
        // auto-started; it must not disable authenticated AppUI/skill sessions.
        // Public BYOK profiles are intentionally created with `enabled: false`
        // so a VPS does not eagerly start one gateway per account. They still
        // need an on-demand ProfileRuntime after selecting an LLM.
        if profile.parent_id.is_some() || !profile.config.has_llm_selection() {
            return Ok(None);
        }

        // Lazily-created profiles must honour host-level policy too — without
        // host_memory, a host opt-out of (default-on) memory refresh would not
        // bind profiles created after startup.
        let mut retired = state.profiles.take_retired(profile_id);
        let had_retired = retired.is_some();
        // Boxed: the bootstrap future is large, and this function is awaited
        // inside many request futures that run on worker-thread stacks.
        let startup_template = state.profiles.startup_template(profile_id);
        let bootstrap = Box::pin(crate::runtime::ProfileRuntime::bootstrap_replacing(
            &profile,
            &profile_data_dir,
            Some(store.octos_home_dir()),
            crate::runtime::BootstrapRole::Serve,
            startup_template.as_ref().map(|t| &t.plugins),
            startup_template.as_ref().map(|t| &t.voice),
            state.host_memory.as_ref(),
            &mut retired,
        ))
        .await;
        if bootstrap.is_err() {
            if let Some(retired) = retired.take() {
                state.profiles.restore_retired(profile_id, retired);
            }
        }
        let runtime = bootstrap.map_err(|error| {
            // Lock contention is a config mistake with a concrete fix, so it gets
            // its own typed kind and a sentence the operator can act on. Anything
            // else stays `runtime_unavailable` — but formatted with `{error:#}`
            // so the eyre chain survives to the client. Plain `{error}` prints
            // only the outermost context, which is how "failed to open episode
            // store for profile 'x'" used to reach the TUI with its actual cause
            // (and its remedy) silently dropped.
            if octos_memory::is_episode_store_locked(&error) && had_retired {
                // This process still holds the stores through the runtime a
                // configuration change retired; it frees them when its
                // in-flight work ends. Not a second octos process.
                profile_runtime_switching_error(profile_id)
            } else if octos_memory::is_episode_store_locked(&error) {
                data_dir_locked_error(profile_id, &error)
            } else {
                runtime_unavailable_error(format!(
                    "failed to bootstrap ProfileRuntime for profile '{profile_id}': {error:#}"
                ))
            }
        })?;
        if let Some(lifecycle) = runtime.runtime_lifecycle.as_ref() {
            lifecycle.attach_server_runtime(state.server_runtime().clone());
        }
        if state
            .profiles
            .insert_if_current(profile_id, generation, runtime.clone())
        {
            crate::autonomy::agent_orchestrator::default_agent_orchestrator()
                .ensure_fleet_pool_for_profile(&runtime);
            return Ok(Some(runtime));
        }
        tracing::debug!(
            profile_id = %profile_id,
            attempt,
            "profile runtime bootstrap raced a profile/llm commit; retrying from the committed file"
        );
    }
    Err(runtime_unavailable_error(format!(
        "profile '{profile_id}' configuration changed while its runtime was bootstrapping; \
         retry the turn"
    )))
}

pub(super) async fn rebuild_profile_runtime_after_skill_mutation(
    state: &AppState,
    profile_id: &str,
) -> Result<(), RpcError> {
    // #2186: capture the generation BEFORE fetching the runtime. The
    // replacement derives from the CURRENT cached runtime, so it carries that
    // runtime's provider chain — if a profile/llm commit lands anywhere after
    // this point (generation bump + cache drop + fresh bootstrap), the guarded
    // replace below refuses to overwrite the committed runtime with one
    // rebuilt from the pre-commit chain. The per-profile skill mutation lock
    // held by the callers serializes rebuilds against each other, but NOT
    // against profile/llm commits, which is the race this guards.
    let generation = state.profiles.generation(profile_id);
    let Some(current) =
        ensure_session_profile_runtime_inner(state, Some(profile_id), false).await?
    else {
        return Ok(());
    };
    if state.profile_store.is_none() {
        return Err(runtime_unavailable_error(
            "profile runtime catalog is unavailable for skill mutation",
        ));
    }
    let base_is_startup_pinned = state.profiles.is_startup_instance(profile_id, &current);
    let replacement = current.rebuild_plugin_layer().await.map_err(|error| {
        runtime_unavailable_error(format!(
            "failed to rebuild profile runtime after skill mutation: {error}"
        ))
    })?;
    if !state.profiles.replace_if_current(
        profile_id,
        generation,
        &current,
        base_is_startup_pinned,
        replacement.clone(),
    ) {
        // The racing commit already invalidated the session cache and dropped
        // the stale entry and re-bootstrapped from the committed file (which
        // includes this skill mutation). Dropping
        // the stale replacement is the conservative outcome either way.
        tracing::debug!(
            profile_id = %profile_id,
            "skill-mutation runtime rebuild raced a profile/llm commit; \
             keeping the committed runtime"
        );
        return Ok(());
    }
    crate::autonomy::agent_orchestrator::default_agent_orchestrator()
        .ensure_fleet_pool_for_profile(&replacement);
    state.session_cache.invalidate_profile(profile_id).await;
    Ok(())
}

/// Explain why `ensure_session_profile_runtime`/`resolve_session_profile_runtime`
/// returned `None` for `profile_id`, re-deriving the same checks in the same
/// order. The 4 call sites used to collapse every cause (no profile store, no
/// such profile, sub-account, or no LLM selection) into one "Set up the profile
/// with an API key" message.
pub(super) fn profile_runtime_unavailable_message(state: &AppState, profile_id: &str) -> String {
    let Some(store) = state.profile_store.as_ref() else {
        return format!(
            "No profile store is configured, so profile '{profile_id}' cannot be resolved."
        );
    };
    let profile = match store.get(profile_id) {
        Ok(Some(profile)) => profile,
        Ok(None) => return format!("Profile '{profile_id}' does not exist."),
        Err(error) => return format!("Failed to read profile '{profile_id}': {error}"),
    };
    if profile.parent_id.is_some() {
        return format!(
            "Profile '{profile_id}' is a sub-account and does not have its own runtime."
        );
    }
    if !profile.config.has_llm_selection() {
        return format!(
            "No ProfileRuntime registered for profile '{profile_id}'. \
             Set up the profile with an API key in the dashboard."
        );
    }
    format!("Profile '{profile_id}' runtime is unavailable.")
}

/// Invalidate and rebuild an on-demand AppUI runtime after the self-service
/// profile endpoint changes runtime configuration. The REST settings surface
/// predates `profile/llm/upsert`; without this bridge it persisted a new
/// model/key while every following skill action kept using a stale runtime (or
/// had no runtime at all) until the server restarted.
pub(crate) async fn refresh_profile_runtime_after_profile_update(
    state: &AppState,
    profile_id: &str,
    config_revision: Option<String>,
) -> ProfileLlmRuntimeTransition {
    commit_profile_llm_runtime_transition(state, profile_id, config_revision).await
}

pub(crate) fn session_workspace_root_for_profile(
    runtime: &ServerRuntime,
    profile_id: Option<&str>,
    session_id: &SessionKey,
) -> Option<PathBuf> {
    // The cached SessionRuntime is authoritative after bootstrap. This map is
    // only the synchronous read-through view used before an async cache lookup
    // can complete, so its key must include the resolved profile as well as the
    // raw session id.
    let workspace_profile_id = workspace_profile_scope(profile_id, session_id);
    runtime
        .session_workspaces
        .get(&workspace_profile_id, session_id)
}

pub(crate) fn session_workspace_root_for_state(
    state: &AppState,
    session_id: &SessionKey,
) -> Option<PathBuf> {
    session_workspace_root_for_profile(state.server_runtime(), None, session_id)
}

/// Append the per-session workspace-root hint to the system prompt.
///
/// Preserve the workspace marker and path wording that the SPA recognizes.
pub(super) fn append_workspace_root_hint(
    mut prompt: String,
    workspace_root: Option<&Path>,
) -> String {
    // Prompt-cache stability opt-out: the per-session workspace path embeds
    // the session id, so this hint is the ONLY volatile byte in an otherwise
    // byte-identical system prompt across sessions — it single-handedly
    // breaks KV-cache prefix reuse for every new session (measured on the
    // appui card-generation path: 35% shared prefix with the hint, ~99%
    // without). Hosts whose agents never do file work (the phone's
    // card-generation appui) set OCTOS_OMIT_WORKSPACE_HINT=1 in the kernel's
    // spawn env to drop it; every other surface keeps today's bytes.
    if std::env::var_os("OCTOS_OMIT_WORKSPACE_HINT").is_some_and(|v| v == "1") {
        return prompt;
    }
    if let Some(workspace_root) = workspace_root {
        prompt.push_str("\n\nAppUi session workspace root: ");
        prompt.push_str(&workspace_root.to_string_lossy());
        prompt.push_str(
            "\nThe server approved this cwd for the current session. Resolve relative shell and file-tool paths against this workspace. \
             Create requested attachments here in the requested format. If a dependency, download, or delivery fails, \
             explain what failed and ask before substituting another format, a script, or base64 text.",
        );
    }
    prompt
}

pub(super) const MAX_PANE_WORKSPACE_ENTRIES: usize = 200;
pub(super) const MAX_PANE_ARTIFACT_ITEMS: usize = 80;
pub(super) const MAX_PANE_GIT_HISTORY: usize = 12;

pub(super) fn build_pane_snapshot(
    data_dir: &Path,
    session_id: &SessionKey,
    workspace_root: Option<&Path>,
) -> UiPaneSnapshot {
    let workspace_dirs = ui_protocol_session_workspace_dirs(data_dir, session_id, workspace_root);
    let mut limitations = Vec::new();
    let workspace = build_workspace_pane_snapshot(&workspace_dirs, &mut limitations);
    let artifacts = build_artifact_pane_snapshot(&workspace_dirs);
    let git = build_git_pane_snapshot(&workspace_dirs);

    UiPaneSnapshot {
        session_id: session_id.clone(),
        generated_at: Some(Utc::now()),
        workspace: Some(workspace),
        artifacts: Some(artifacts),
        git: Some(git),
        limitations,
    }
}

pub(super) fn build_workspace_pane_snapshot(
    workspace_dirs: &[PathBuf],
    limitations: &mut Vec<UiPaneSnapshotLimitation>,
) -> UiWorkspacePaneSnapshot {
    let root = workspace_dirs
        .iter()
        .find(|path| path.exists())
        .or_else(|| workspace_dirs.first())
        .cloned()
        .unwrap_or_default();

    let mut entries = Vec::new();
    let mut truncated = false;
    if root.exists() {
        collect_workspace_entries(&root, &root, &mut entries, &mut truncated);
    } else {
        limitations.push(UiPaneSnapshotLimitation {
            code: "workspace_missing".into(),
            message: format!("workspace root does not exist: {}", root.display()),
        });
    }

    let mut workspace_limitations = Vec::new();
    if truncated {
        workspace_limitations.push(UiPaneSnapshotLimitation {
            code: "workspace_truncated".into(),
            message: format!("workspace tree limited to {MAX_PANE_WORKSPACE_ENTRIES} entries"),
        });
    }

    let root = root.to_string_lossy().to_string();
    UiWorkspacePaneSnapshot {
        root: root.clone(),
        readable_roots: vec![root.clone()],
        writable_roots: vec![root],
        contract: vec![
            "api octos-app-ui/v1alpha1".into(),
            "source session/open panes".into(),
            "feature pane.snapshots.v1".into(),
        ],
        entries,
        limitations: workspace_limitations,
    }
}

/// Wire format uses `/` separators on every platform. Only Windows needs
/// the conversion — elsewhere `\` is a legal filename character.
#[cfg(windows)]
pub(super) fn wire_relative_path(relative: &Path) -> String {
    relative.to_string_lossy().replace('\\', "/")
}

#[cfg(not(windows))]
pub(super) fn wire_relative_path(relative: &Path) -> String {
    relative.to_string_lossy().into_owned()
}

pub(super) fn collect_workspace_entries(
    root: &Path,
    dir: &Path,
    entries: &mut Vec<UiWorkspacePaneEntry>,
    truncated: &mut bool,
) {
    if entries.len() >= MAX_PANE_WORKSPACE_ENTRIES {
        *truncated = true;
        return;
    }

    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return;
    };
    let mut children = read_dir.flatten().collect::<Vec<_>>();
    children.sort_by_key(|entry| entry.file_name());

    for child in children {
        if entries.len() >= MAX_PANE_WORKSPACE_ENTRIES {
            *truncated = true;
            return;
        }

        let path = child.path();
        let file_name = child.file_name();
        let label = file_name.to_string_lossy().to_string();
        if should_skip_pane_dir(&label) {
            continue;
        }

        let Ok(metadata) = child.metadata() else {
            continue;
        };
        let relative = path.strip_prefix(root).unwrap_or(&path);
        let relative_path = wire_relative_path(relative);
        let depth = relative.components().count().saturating_sub(1);
        let (kind, detail) = if metadata.is_dir() {
            ("directory", Some("dir".into()))
        } else if metadata.is_file() {
            ("file", Some(format_size(metadata.len())))
        } else if metadata.file_type().is_symlink() {
            ("symlink", None)
        } else {
            ("other", None)
        };

        entries.push(UiWorkspacePaneEntry {
            path: relative_path,
            label,
            depth,
            kind: kind.into(),
            detail,
        });

        if metadata.is_dir() {
            collect_workspace_entries(root, &path, entries, truncated);
        }
    }
}

pub(super) fn build_artifact_pane_snapshot(workspace_dirs: &[PathBuf]) -> UiArtifactPaneSnapshot {
    let mut artifacts = Vec::new();
    for root in workspace_dirs.iter().filter(|path| path.exists()) {
        collect_artifact_items(root, root, &mut artifacts);
        if artifacts.len() >= MAX_PANE_ARTIFACT_ITEMS {
            break;
        }
    }

    artifacts.sort_by(|left, right| {
        right
            .0
            .cmp(&left.0)
            .then_with(|| left.1.title.cmp(&right.1.title))
    });
    artifacts.truncate(MAX_PANE_ARTIFACT_ITEMS);

    let items = artifacts.into_iter().map(|(_, item)| item).collect();
    UiArtifactPaneSnapshot {
        items,
        limitations: Vec::new(),
    }
}

pub(super) fn collect_artifact_items(
    root: &Path,
    dir: &Path,
    artifacts: &mut Vec<(std::time::SystemTime, UiArtifactPaneItem)>,
) {
    if artifacts.len() >= MAX_PANE_ARTIFACT_ITEMS {
        return;
    }

    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return;
    };
    for child in read_dir.flatten() {
        if artifacts.len() >= MAX_PANE_ARTIFACT_ITEMS {
            return;
        }

        let path = child.path();
        let label = child.file_name().to_string_lossy().to_string();
        if should_skip_pane_dir(&label) {
            continue;
        }

        let Ok(metadata) = child.metadata() else {
            continue;
        };
        if metadata.is_dir() {
            collect_artifact_items(root, &path, artifacts);
            continue;
        }
        if !metadata.is_file() {
            continue;
        }

        let modified = metadata
            .modified()
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        let updated_at = Some(chrono::DateTime::<Utc>::from(modified));
        let relative = path.strip_prefix(root).unwrap_or(&path);
        let relative_path = wire_relative_path(relative);
        artifacts.push((
            modified,
            UiArtifactPaneItem {
                title: label,
                kind: "file".into(),
                path: Some(relative_path.clone()),
                uri: Some(relative_path),
                source: Some("workspace".into()),
                status: format_size(metadata.len()),
                source_task_id: None,
                preview_id: None,
                size_bytes: Some(metadata.len()),
                updated_at,
            },
        ));
    }
}

pub(super) fn build_git_pane_snapshot(workspace_dirs: &[PathBuf]) -> UiGitPaneSnapshot {
    let Some(repo_root) = workspace_dirs
        .iter()
        .filter(|path| path.exists())
        .find_map(|path| git_repo_root(path))
    else {
        return UiGitPaneSnapshot {
            repo_root: None,
            branch: None,
            head: None,
            clean: true,
            status: Vec::new(),
            history: Vec::new(),
            limitations: vec![UiPaneSnapshotLimitation {
                code: "git_unavailable".into(),
                message: "no git repository found for session workspace".into(),
            }],
        };
    };

    let branch = git_output(&repo_root, ["branch", "--show-current"]);
    let head = git_output(&repo_root, ["rev-parse", "--short", "HEAD"]);
    let status_output = git_output(&repo_root, ["status", "--porcelain=v1"]).unwrap_or_default();
    let status = status_output
        .lines()
        .filter_map(parse_git_status_line)
        .collect::<Vec<_>>();
    let history_limit = MAX_PANE_GIT_HISTORY.to_string();
    let history_output = git_output(
        &repo_root,
        ["log", "--oneline", "-n", history_limit.as_str()],
    )
    .unwrap_or_default();
    let history = history_output
        .lines()
        .filter_map(parse_git_history_line)
        .collect::<Vec<_>>();

    UiGitPaneSnapshot {
        repo_root: Some(repo_root.to_string_lossy().to_string()),
        branch,
        head,
        clean: status.is_empty(),
        status,
        history,
        limitations: Vec::new(),
    }
}

pub(super) fn git_repo_root(path: &Path) -> Option<PathBuf> {
    git_output(path, ["rev-parse", "--show-toplevel"]).map(PathBuf::from)
}

pub(super) fn git_output<const N: usize>(repo_root: &Path, args: [&str; N]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }

    let text = String::from_utf8(output.stdout).ok()?;
    let text = text.trim().to_string();
    (!text.is_empty()).then_some(text)
}

pub(super) fn parse_git_status_line(line: &str) -> Option<UiGitStatusItem> {
    let code = line.get(0..2)?.trim().to_string();
    let path = line.get(3..)?.trim().to_string();
    if path.is_empty() {
        return None;
    }

    Some(UiGitStatusItem {
        detail: git_status_detail(&code).into(),
        code: if code.is_empty() { "?".into() } else { code },
        path,
    })
}

pub(super) fn git_status_detail(code: &str) -> &'static str {
    match code {
        "M" | "MM" | "AM" | "A M" | " M" | "M " => "modified",
        "A" | "A " => "added",
        "D" | " D" | "D " => "deleted",
        "R" | "R " => "renamed",
        "??" => "untracked",
        _ => "changed",
    }
}

pub(super) fn parse_git_history_line(line: &str) -> Option<UiGitHistoryItem> {
    let (commit, summary) = line.split_once(' ')?;
    Some(UiGitHistoryItem {
        commit: commit.into(),
        summary: summary.into(),
    })
}

pub(super) fn should_skip_pane_dir(label: &str) -> bool {
    matches!(label, ".git" | "target" | "node_modules")
}

pub(super) fn format_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / 1024.0 / 1024.0)
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

pub(super) fn ui_protocol_session_workspace_dirs(
    data_dir: &Path,
    session_id: &SessionKey,
    workspace_root: Option<&Path>,
) -> Vec<PathBuf> {
    let profile_id = infer_profile_id_from_data_dir(data_dir);
    let mut dirs = Vec::with_capacity(4);
    let mut seen = HashSet::new();

    if let Some(workspace_root) = workspace_root {
        let path = workspace_root.to_path_buf();
        if seen.insert(path.clone()) {
            dirs.push(path);
        }
    }

    for key in [
        session_id.clone(),
        SessionKey::with_profile(&profile_id, session_id.channel(), session_id.chat_id()),
        SessionKey::with_profile(MAIN_PROFILE_ID, session_id.channel(), session_id.chat_id()),
        SessionKey::new(session_id.channel(), session_id.chat_id()),
    ] {
        let encoded_base = octos_bus::session::encode_path_component(key.base_key());
        let path = data_dir.join("users").join(encoded_base).join("workspace");
        if seen.insert(path.clone()) {
            dirs.push(path);
        }
    }

    dirs
}

pub(super) fn infer_profile_id_from_data_dir(data_dir: &Path) -> String {
    data_dir
        .file_name()
        .and_then(|name| (name == "data").then_some(data_dir))
        .and_then(|_| data_dir.parent())
        .and_then(|parent| parent.file_name())
        .and_then(|name| name.to_str())
        .filter(|value| !value.is_empty())
        .unwrap_or(MAIN_PROFILE_ID)
        .to_string()
}

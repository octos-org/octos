//! Autonomy RPC dispatch, raw AppUI router, `client/hello` negotiation, and command routing.

use super::*;
#[path = "approval_rules.rs"]
pub(super) mod approval_rules;
#[path = "session_remote.rs"]
pub(super) mod session_remote;
#[path = "session_worktree.rs"]
pub(super) mod session_worktree;
#[path = "snapshot_toggle.rs"]
pub(super) mod snapshot_toggle;
#[path = "workspace_diff.rs"]
pub(super) mod workspace_diff;

pub(super) fn is_autonomy_method(method: &str) -> bool {
    octos_ui_protocol::autonomy_rpc::autonomy_method_spec(method).is_some()
}

pub(super) fn autonomy_method_available(method: &str, features: ConnectionUiFeatures) -> bool {
    use octos_ui_protocol::autonomy_rpc::AutonomyFeature;

    let Some(spec) = octos_ui_protocol::autonomy_rpc::autonomy_method_spec(method) else {
        return false;
    };
    match spec.feature {
        AutonomyFeature::AgentControl => features.agent_control_available(),
        AutonomyFeature::GoalRuntime => features.goal_runtime_available(),
        AutonomyFeature::LoopRuntime => features.loop_runtime_available(),
        AutonomyFeature::MonitorRuntime => features.monitor_runtime_available(),
    }
}

pub(super) fn resolve_autonomy_profile_id(
    runtime: &ServerRuntime,
    session_id: Option<&SessionKey>,
    requested_profile_id: Option<&str>,
    connection_profile_id: Option<&str>,
) -> Result<String, RpcError> {
    // #2081 — trim-align with `optional_profile_scope_matches`: a
    // whitespace-only id must be refused here rather than mint a
    // pseudo-profile the delivery filter normalizes to `_main`.
    if requested_profile_id.is_some_and(|profile_id| profile_id.trim().is_empty()) {
        return Err(RpcError::invalid_params("profile_id cannot be empty"));
    }
    if let Some(session_id) = session_id {
        return Ok(validate_session_scope(
            runtime,
            session_id,
            requested_profile_id,
            connection_profile_id,
        )?
        .or_else(|| session_id.profile_id().map(ToOwned::to_owned))
        .or_else(|| connection_profile_id.map(ToOwned::to_owned))
        .unwrap_or_else(|| MAIN_PROFILE_ID.to_owned()));
    }
    if let Some(connection_profile_id) = connection_profile_id {
        if requested_profile_id.is_some_and(|profile_id| profile_id != connection_profile_id) {
            return Err(RpcError::permission_denied(
                "profile_id is outside the authenticated profile",
            )
            .with_data(json!({
                "kind": "auth_scope_violation",
                "connection_profile_id": connection_profile_id,
                "requested_profile_id": requested_profile_id,
            })));
        }
        return Ok(connection_profile_id.to_owned());
    }
    Ok(requested_profile_id
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| MAIN_PROFILE_ID.to_owned()))
}

/// #1973 fix B — how the autonomy RPC surface resolves a profile's data dir
/// (for the `goal_clear` durable-ledger sync). `None` (unit tests, callers
/// with no profile store) skips the sync — byte-identical legacy behavior.
pub(super) type ProfileDataDirResolver<'a> = &'a dyn Fn(&str) -> Option<PathBuf>;

pub(super) fn raw_autonomy_rpc_with_ledger(
    runtime: &ServerRuntime,
    request: &RpcRequest<Value>,
    features: ConnectionUiFeatures,
    connection_profile_id: Option<&str>,
    profile_data_dir_for: Option<ProfileDataDirResolver<'_>>,
) -> Result<Value, RpcError> {
    raw_autonomy_rpc_with_orchestrator_and_ledger(
        runtime,
        request,
        features,
        connection_profile_id,
        default_agent_orchestrator(),
        profile_data_dir_for,
    )
}

pub(super) fn raw_autonomy_rpc_with_orchestrator_and_ledger(
    runtime: &ServerRuntime,
    request: &RpcRequest<Value>,
    features: ConnectionUiFeatures,
    connection_profile_id: Option<&str>,
    orchestrator: &dyn AgentOrchestrator,
    profile_data_dir_for: Option<ProfileDataDirResolver<'_>>,
) -> Result<Value, RpcError> {
    use octos_ui_protocol::ui_protocol::methods;

    let method = request.method.as_str();
    if !autonomy_method_available(method, features) {
        return Err(RpcError::method_not_supported(method));
    }

    let command = parse_autonomy_command(method, request.params.clone())?;
    match command {
        AutonomyCommand::AgentList(params) => {
            let profile_id = resolve_autonomy_profile_id(
                runtime,
                params.session_id.as_ref(),
                params.profile_id.as_deref(),
                connection_profile_id,
            )?;
            orchestrator.list_agents(AgentListRequest {
                session_id: params.session_id,
                profile_id,
                connection_profile_id: connection_profile_id.map(ToOwned::to_owned),
            })
        }
        AutonomyCommand::AgentStatusRead(params) => {
            let profile_id = resolve_autonomy_profile_id(
                runtime,
                params.session_id.as_ref(),
                params.profile_id.as_deref(),
                connection_profile_id,
            )?;
            orchestrator.read_agent_status(AgentRequest {
                agent_id: params.agent_id,
                session_id: params.session_id,
                profile_id,
            })
        }
        AutonomyCommand::AgentOutputRead(params) => {
            let profile_id = resolve_autonomy_profile_id(
                runtime,
                params.session_id.as_ref(),
                params.profile_id.as_deref(),
                connection_profile_id,
            )?;
            let cursor =
                parse_agent_output_cursor(params.cursor, params.session_id.as_ref(), &profile_id)?;
            orchestrator.read_agent_output(AgentOutputRequest {
                agent_id: params.agent_id,
                session_id: params.session_id,
                profile_id,
                cursor,
                limit: params.limit,
            })
        }
        AutonomyCommand::AgentArtifactList(params) => {
            let profile_id = resolve_autonomy_profile_id(
                runtime,
                params.session_id.as_ref(),
                params.profile_id.as_deref(),
                connection_profile_id,
            )?;
            orchestrator.list_agent_artifacts(
                AgentRequest {
                    agent_id: params.agent_id,
                    session_id: params.session_id,
                    profile_id,
                },
                None,
            )
        }
        AutonomyCommand::TaskArtifactList(params) => {
            // Spec-conforming clients (UPCR-2026-019 / M13) pass `task_id`;
            // legacy callers may still pass `agent_id`. Accept either.
            let agent_id = params.resolve_agent_id(method)?;
            let profile_id = resolve_autonomy_profile_id(
                runtime,
                params.session_id.as_ref(),
                params.profile_id.as_deref(),
                connection_profile_id,
            )?;
            orchestrator.list_agent_artifacts(
                AgentRequest {
                    agent_id,
                    session_id: params.session_id,
                    profile_id,
                },
                params.task_id.as_deref(),
            )
        }
        AutonomyCommand::AgentArtifactRead(params) => {
            let profile_id = resolve_autonomy_profile_id(
                runtime,
                params.session_id.as_ref(),
                params.profile_id.as_deref(),
                connection_profile_id,
            )?;
            orchestrator.read_agent_artifact(AgentArtifactReadRequest {
                agent_id: params.agent_id,
                artifact_id: params.artifact_id,
                path: params.path,
                session_id: params.session_id,
                profile_id,
            })
        }
        AutonomyCommand::TaskArtifactRead(params) => {
            // Spec-conforming clients (UPCR-2026-019 / M13) pass `task_id`;
            // legacy callers may still pass `agent_id`. Accept either.
            let agent_id = params.resolve_agent_id(method)?;
            let profile_id = resolve_autonomy_profile_id(
                runtime,
                params.session_id.as_ref(),
                params.profile_id.as_deref(),
                connection_profile_id,
            )?;
            orchestrator.read_agent_artifact(AgentArtifactReadRequest {
                agent_id,
                artifact_id: params.artifact_id,
                path: params.path,
                session_id: params.session_id,
                profile_id,
            })
        }
        AutonomyCommand::AgentInterrupt(params) | AutonomyCommand::AgentClose(params) => {
            let profile_id = resolve_autonomy_profile_id(
                runtime,
                params.session_id.as_ref(),
                params.profile_id.as_deref(),
                connection_profile_id,
            )?;
            let request = AgentRequest {
                agent_id: params.agent_id,
                session_id: params.session_id,
                profile_id,
            };
            if method == methods::AGENT_INTERRUPT {
                orchestrator.interrupt_agent(request)
            } else {
                orchestrator.close_agent(request)
            }
        }
        AutonomyCommand::SessionGoalGet(params) => {
            let profile_id = resolve_autonomy_profile_id(
                runtime,
                Some(&params.session_id),
                params.profile_id.as_deref(),
                connection_profile_id,
            )?;
            orchestrator.get_goal(GoalSessionRequest {
                session_id: params.session_id,
                profile_id,
            })
        }
        AutonomyCommand::SessionGoalSet(params) => {
            let profile_id = resolve_autonomy_profile_id(
                runtime,
                Some(&params.session_id),
                params.profile_id.as_deref(),
                connection_profile_id,
            )?;
            orchestrator.set_goal(GoalSetRequest {
                session_id: params.session_id,
                profile_id,
                objective: params.objective,
                status: params.status,
                token_budget: params.token_budget,
                transition_actor: params.transition_actor,
            })
        }
        AutonomyCommand::SessionGoalClear(params) => {
            let profile_id = resolve_autonomy_profile_id(
                runtime,
                Some(&params.session_id),
                params.profile_id.as_deref(),
                connection_profile_id,
            )?;
            // #1973 fix B — resolve the profile data dir so the clear also
            // syncs the durable per-goal ledger row to `cleared` (best-effort;
            // `None` — no store / unresolvable profile — is a plain clear).
            let ledger_data_dir =
                profile_data_dir_for.and_then(|resolve| resolve(profile_id.as_str()));
            orchestrator.clear_goal_with_ledger_sync(
                GoalSessionRequest {
                    session_id: params.session_id,
                    profile_id,
                },
                ledger_data_dir.as_deref(),
            )
        }
        AutonomyCommand::SessionGoalOperatorTransition(params) => {
            let profile_id = resolve_autonomy_profile_id(
                runtime,
                Some(&params.session_id),
                params.profile_id.as_deref(),
                connection_profile_id,
            )?;
            let ledger_data_dir =
                profile_data_dir_for.and_then(|resolve| resolve(profile_id.as_str()));
            orchestrator.operator_transition_goal_with_ledger_sync(
                GoalSessionRequest {
                    session_id: params.session_id,
                    profile_id,
                },
                &params.goal_id,
                &params.action,
                &params.reason,
                ledger_data_dir.as_deref(),
            )
        }
        AutonomyCommand::LoopCreate(params) => {
            let profile_id = resolve_autonomy_profile_id(
                runtime,
                Some(&params.session_id),
                params.profile_id.as_deref(),
                connection_profile_id,
            )?;
            orchestrator.create_loop(LoopCreateRequest {
                session_id: params.session_id,
                profile_id,
                prompt: params.prompt,
                command: params.command,
                interval_seconds: params.interval_seconds,
                mode: params.mode,
            })
        }
        AutonomyCommand::LoopList(params) => {
            let profile_id = resolve_autonomy_profile_id(
                runtime,
                params.session_id.as_ref(),
                params.profile_id.as_deref(),
                connection_profile_id,
            )?;
            orchestrator.list_loops(LoopListRequest {
                session_id: params.session_id,
                profile_id,
            })
        }
        AutonomyCommand::LoopDelete(params)
        | AutonomyCommand::LoopPause(params)
        | AutonomyCommand::LoopResume(params)
        | AutonomyCommand::LoopFireNow(params) => {
            let profile_id = resolve_autonomy_profile_id(
                runtime,
                params.session_id.as_ref(),
                params.profile_id.as_deref(),
                connection_profile_id,
            )?;
            let kind = match method {
                methods::LOOP_DELETE => LoopControlKind::Delete,
                methods::LOOP_PAUSE => LoopControlKind::Pause,
                methods::LOOP_RESUME => LoopControlKind::Resume,
                methods::LOOP_FIRE_NOW => LoopControlKind::FireNow,
                _ => unreachable!("loop control method matched above"),
            };
            orchestrator.control_loop(LoopControlRequest {
                loop_id: params.loop_id,
                session_id: params.session_id,
                profile_id,
                kind,
            })
        }
        AutonomyCommand::MonitorCreate(params) => {
            let profile_id = resolve_autonomy_profile_id(
                runtime,
                Some(&params.session_id),
                params.profile_id.as_deref(),
                connection_profile_id,
            )?;
            // The profile data dir roots the monitor-notes sidecar AND is
            // the probe's default cwd (a session workspace root is not
            // resolvable from this pure handler; the profile data dir is the
            // default — NOT a sandbox boundary, same as serve-mode goal tools).
            let data_dir = profile_data_dir_for.and_then(|resolve| resolve(profile_id.as_str()));
            // #1977 blocker 6 — an UNKNOWN mode is a typed `monitor_invalid_spec`
            // error, NOT a silent fallback to poll (which would arm a different
            // watcher than the caller asked for).
            let mode = match params.mode.as_deref().map(str::trim) {
                None | Some("") | Some("poll") => {
                    crate::autonomy::monitor_runtime::MonitorMode::Poll {
                        interval_secs: params.interval_seconds.unwrap_or(
                            crate::autonomy::monitor_runtime::MONITOR_MIN_POLL_INTERVAL_SECS,
                        ),
                    }
                }
                Some("stream") => crate::autonomy::monitor_runtime::MonitorMode::Stream,
                Some(other) => {
                    return Err(monitor_invalid_spec_error(
                        &params.session_id,
                        &profile_id,
                        format!("unknown monitor mode `{other}` (use `poll` or `stream`)"),
                    ));
                }
            };
            let spec = crate::autonomy::monitor_runtime::MonitorSpec {
                name: params.name,
                argv: params.argv,
                filter_regex: params.filter_regex,
                batch_ms: params
                    .batch_ms
                    .unwrap_or(crate::autonomy::monitor_runtime::MONITOR_DEFAULT_BATCH_MS),
                mode,
                timeout_secs: params.timeout_secs,
                persistent: params.persistent.unwrap_or(false),
                max_events_per_hour: params.max_events_per_hour.unwrap_or(
                    crate::autonomy::monitor_runtime::MONITOR_DEFAULT_MAX_EVENTS_PER_HOUR,
                ),
                goal_id: params.goal_id,
                cwd: data_dir.clone(),
            };
            orchestrator.create_monitor(MonitorCreateRequest {
                session_id: params.session_id,
                profile_id,
                spec,
                data_dir,
            })
        }
        AutonomyCommand::MonitorList(params) => {
            let profile_id = resolve_autonomy_profile_id(
                runtime,
                params.session_id.as_ref(),
                params.profile_id.as_deref(),
                connection_profile_id,
            )?;
            orchestrator.list_monitors(MonitorListRequest {
                session_id: params.session_id,
                profile_id,
            })
        }
        AutonomyCommand::MonitorPause(params)
        | AutonomyCommand::MonitorResume(params)
        | AutonomyCommand::MonitorDelete(params) => {
            let profile_id = resolve_autonomy_profile_id(
                runtime,
                params.session_id.as_ref(),
                params.profile_id.as_deref(),
                connection_profile_id,
            )?;
            let kind = match method {
                methods::MONITOR_PAUSE => MonitorControlKind::Pause,
                methods::MONITOR_RESUME => MonitorControlKind::Resume,
                methods::MONITOR_DELETE => MonitorControlKind::Delete,
                _ => unreachable!("monitor control method matched above"),
            };
            orchestrator.control_monitor(MonitorControlRequest {
                monitor_id: params.monitor_id,
                session_id: params.session_id,
                profile_id,
                kind,
            })
        }
    }
}

// Raw-dispatch entry point: it threads the full per-request dispatch context
// (connection, stores, negotiated features, profile scope, rpc id) through to
// every raw method arm, so the wide flat parameter list is intentional.
pub(super) async fn handle_raw_appui_rpc(
    ws: &WsConnection,
    state: &Arc<AppState>,
    ledger: &Arc<UiProtocolLedger>,
    contracts: &Arc<UiProtocolContractStores>,
    active_turns: &SharedActiveTurns,
    connection_turns: &SharedConnectionTurns,
    features: ConnectionUiFeatures,
    connection_profile_id: Option<&str>,
    id: String,
    request: &RpcRequest<Value>,
) -> bool {
    handle_raw_appui_rpc_with_identity(
        ws,
        state,
        ledger,
        contracts,
        active_turns,
        connection_turns,
        features,
        &HeaderMap::new(),
        None,
        connection_profile_id,
        None,
        id,
        request,
    )
    .await
}

pub(super) async fn handle_raw_appui_rpc_with_identity(
    ws: &WsConnection,
    state: &Arc<AppState>,
    ledger: &Arc<UiProtocolLedger>,
    contracts: &Arc<UiProtocolContractStores>,
    active_turns: &SharedActiveTurns,
    connection_turns: &SharedConnectionTurns,
    features: ConnectionUiFeatures,
    connection_headers: &HeaderMap,
    connection_identity: Option<&AuthIdentity>,
    connection_profile_id: Option<&str>,
    opened_profile: Option<&str>,
    id: String,
    request: &RpcRequest<Value>,
) -> bool {
    if request.method == octos_ui_protocol::ui_protocol::methods::APPROVAL_RESPOND
        && request.params.get("rule_commit").is_some()
    {
        match approval_rules::respond(ws, state, connection_profile_id, request).await {
            Ok(value) => {
                let _ = send_rpc_result(ws, id, value);
            }
            Err(error) => {
                let _ = send_rpc_error(ws, Some(id), error);
            }
        }
        return true;
    }
    // SINGLE SOURCE OF TRUTH: `raw_method_is_dispatched` decides the raw surface.
    // Anything it rejects is NOT dispatched here (it flows to the typed surface),
    // which lets the match default below be `unreachable!` and guarantees the
    // session-ingress deny gate (which consults the same function) can never
    // drift from what this handler actually serves.
    if !raw_method_is_dispatched(request.method.as_str(), features.stdio_transport) {
        return false;
    }
    if skill_action_method_available(request.method.as_str(), features) == Some(false) {
        let _ = send_rpc_error(
            ws,
            Some(id),
            RpcError::method_not_supported(request.method.as_str()),
        );
        return true;
    }
    if voice_admission_method_available(request.method.as_str(), features) == Some(false) {
        let _ = send_rpc_error(
            ws,
            Some(id),
            RpcError::method_not_supported(request.method.as_str()),
        );
        return true;
    }
    // UPCR-2026-R48CB467B: strict opt-in — the reviewed-install method is
    // unknown to old cores and to connections that never negotiated the
    // feature, so both see `method_not_supported` before any param parsing.
    if request.method == APPUI_METHOD_PROFILE_SKILLS_INSTALL_REVIEWED
        && !features.skill_reviewed_install_v1
    {
        let _ = send_rpc_error(
            ws,
            Some(id),
            RpcError::method_not_supported(request.method.as_str()),
        );
        return true;
    }

    if request.method == APPUI_METHOD_REVIEW_START {
        handle_review_start(
            ws,
            state,
            ledger,
            contracts,
            active_turns,
            connection_turns,
            connection_profile_id,
            features,
            id,
            request,
        )
        .await;
        return true;
    }

    if request.method == APPUI_METHOD_TURN_STEER {
        handle_turn_steer(
            ws,
            state,
            ledger,
            contracts,
            active_turns,
            connection_turns,
            connection_profile_id,
            features,
            id,
            request,
        )
        .await;
        return true;
    }

    if request.method == APPUI_METHOD_VOICE_ADMIT {
        handle_voice_admit(ws, state, contracts, connection_profile_id, id, request).await;
        return true;
    }

    if request.method == APPUI_METHOD_VOICE_COMMIT_ADMISSION {
        handle_voice_commit_admission(
            ws,
            state,
            ledger,
            contracts,
            active_turns,
            connection_turns,
            connection_profile_id,
            features,
            id,
            request,
        )
        .await;
        return true;
    }
    if snapshot_toggle::is_async_method(request.method.as_str()) {
        snapshot_toggle::spawn_dispatch(ws, state, connection_profile_id, id, request);
        return true;
    }

    if let Err(err) = crate::api::team_revocation::authorize_raw_rpc(
        state,
        connection_identity.or(ws.notification_identity.as_ref()),
        connection_profile_id,
        request.method.as_str(),
        &request.params,
    ) {
        let _ = send_rpc_error(ws, Some(id), err);
        return true;
    }
    if session_remote::is_method(request.method.as_str()) {
        session_remote::spawn_dispatch(ws, state, contracts, connection_profile_id, id, request);
        return true;
    }

    let result = match request.method.as_str() {
        SAMPLE_PREPARE => {
            if !sample_prepare_available(state, features) || ws.is_external() || ws.session_ingress
            {
                Err(RpcError::method_not_supported(SAMPLE_PREPARE))
            } else if connection_identity.is_none() {
                Err(auth_unavailable_error(SAMPLE_PREPARE))
            } else {
                prepare_sample_workspace(state, request, connection_profile_id).await
            }
        }
        method if crate::api::snapshot_sharing::METHODS.contains(&method) => {
            crate::api::snapshot_sharing::rpc(state, ws.snapshot_owner.as_deref(), request).await
        }
        method if crate::api::team_spend::is_method(method) => {
            crate::api::team_spend::rpc(
                state,
                features.team_workspaces,
                connection_identity.or(ws.notification_identity.as_ref()),
                request,
            )
            .await
        }
        method if crate::api::team_scope::is_method(method) => {
            crate::api::team_scope::rpc(
                state,
                features.team_workspaces,
                connection_headers,
                connection_identity.or(ws.notification_identity.as_ref()),
                request,
            )
            .await
        }
        method if crate::api::team_auth::is_method(method) => {
            crate::api::team_auth::rpc(
                state,
                features.team_workspaces,
                connection_identity.or(ws.notification_identity.as_ref()),
                request,
            )
            .await
        }
        method if approval_rules::is_method(method) => {
            approval_rules::dispatch(ws, state, connection_profile_id, request).await
        }
        workspace_diff::METHOD => {
            workspace_diff::dispatch(ws, state, connection_profile_id, request).await
        }
        method if session_worktree::is_method(method) => {
            session_worktree::dispatch(ws, state, connection_profile_id, request).await
        }
        method if snapshot_toggle::is_method(method) => {
            snapshot_toggle::dispatch(ws, state, connection_profile_id, request).await
        }
        method if octos_ui_protocol::im_group_bindings::METHODS.contains(&method) => {
            group_bindings::dispatch(ws, state, ledger, connection_profile_id, request).await
        }
        method if background_run_rpc::METHODS.contains(&method) => {
            background_run_rpc::dispatch(
                state,
                features,
                connection_identity,
                connection_profile_id,
                request,
            )
            .await
        }
        method if notification_rpc::METHODS.contains(&method) => {
            notification_rpc::dispatch(
                ws,
                state,
                ledger,
                features,
                connection_identity,
                connection_profile_id,
                request,
            )
            .await
        }
        method if is_autonomy_method(method) => {
            // #1973 fix B — profile data-dir resolver for the `goal_clear`
            // durable-ledger sync (honors per-profile `data_dir` overrides via
            // the store's own resolution).
            let profile_data_dir_for = |profile_id: &str| -> Option<PathBuf> {
                let store = state.profile_store.as_ref()?;
                let profile = store.get(profile_id).ok().flatten()?;
                Some(store.resolve_data_dir(&profile))
            };
            raw_autonomy_rpc_with_ledger(
                state.server_runtime(),
                request,
                features,
                connection_profile_id,
                Some(&profile_data_dir_for),
            )
        }
        APPUI_METHOD_CONFIG_CAPABILITIES_LIST => {
            let mut capabilities = features.advertised_capabilities(state);
            if crate::api::host_managed::is_external(state, connection_identity) {
                filter_capabilities_for_host_managed_external(&mut capabilities);
            }
            Ok(json!({ "capabilities": capabilities }))
        }
        #[cfg(unix)]
        EDIT_OPEN | EDIT_SAVE => {
            if !features.delivered_text_edit || features.stdio_transport {
                Err(RpcError::method_not_supported(&request.method))
            } else {
                delivered_text::rpc(
                    ws,
                    state,
                    request,
                    connection_profile_id,
                    features.delivered_html,
                )
                .await
            }
        }
        spend_rpc::GET | spend_rpc::SET => {
            spend_rpc::settings(ws, state, connection_headers, opened_profile, request).await
        }
        doctor_rpc::RUN => doctor_rpc::run(state, features).await,
        #[cfg(unix)]
        INSTRUCTIONS_READ | INSTRUCTIONS_UPDATE => {
            session_instructions::rpc(
                ws,
                state,
                request,
                connection_headers,
                connection_identity,
                connection_profile_id,
            )
            .await
        }
        workspace_team::LIST | workspace_team::LEADER | workspace_team::MESSAGE => {
            workspace_team_rpc::rpc(ws, state, request, connection_profile_id).await
        }
        octos_ui_protocol::ui_protocol::methods::SERVER_INSTANCE_GET => state
            .ui_protocol
            .shared_instance
            .get()
            .cloned()
            .ok_or_else(|| {
                RpcError::invalid_request("server is not a discoverable shared instance")
            }),
        APPUI_METHOD_SERVER_SHUTDOWN => handle_server_shutdown(state),
        APPUI_METHOD_SESSION_STATUS_READ => {
            raw_session_status_result(
                state,
                request,
                features,
                connection_identity.and_then(authenticated_profile_id),
                connection_profile_id,
            )
            .await
        }
        APPUI_METHOD_SESSION_COMPACT => {
            let scoped_profile_id = connection_identity
                .and_then(authenticated_profile_id)
                .or(connection_profile_id);
            handle_session_compact(ws, state, ledger, features, scoped_profile_id, request).await
        }
        APPUI_METHOD_SESSION_COMPACT_MODE_SET => {
            let scoped_profile_id = connection_identity
                .and_then(authenticated_profile_id)
                .or(connection_profile_id);
            handle_session_compact_mode_set(state, scoped_profile_id, request)
        }
        APPUI_METHOD_PROFILE_LLM_CATALOG => raw_catalog_result(state, connection_profile_id),
        APPUI_METHOD_PROFILE_LLM_LIST => {
            let params: RawProfileParams = match parse_raw_params(request) {
                Ok(params) => params,
                Err(error) => {
                    let _ = send_rpc_error(ws, Some(id), error);
                    return true;
                }
            };
            let scoped_profile_id = connection_identity
                .and_then(authenticated_profile_id)
                .or(connection_profile_id);
            match raw_scoped_llm_profile_id(
                params.profile_id.clone(),
                params.session_id.as_ref(),
                scoped_profile_id,
            ) {
                Ok(profile_id) => {
                    let profile = state
                        .profile_store
                        .as_ref()
                        .and_then(|store| store.get(&profile_id).ok().flatten());
                    if let Some(session_id) = params.session_id {
                        Ok(model_list_result(
                            state,
                            session_id,
                            &profile_id,
                            profile.as_ref(),
                        ))
                    } else {
                        Ok(profile_llm_list_result(
                            state,
                            &profile_id,
                            profile.as_ref(),
                        ))
                    }
                }
                Err(error) => Err(error),
            }
        }
        APPUI_METHOD_PROFILE_LLM_UPSERT
        | APPUI_METHOD_PROFILE_LLM_TEST
        | APPUI_METHOD_PROFILE_LLM_SELECT
        | APPUI_METHOD_PROFILE_LLM_DELETE
        | APPUI_METHOD_PROFILE_LLM_FETCH_MODELS => {
            dispatch_profile_llm_mutation(
                state,
                request,
                connection_identity,
                connection_profile_id,
                ws.is_external(),
                ws.session_ingress,
                features.stdio_transport,
            )
            .await
        }
        APPUI_METHOD_PROFILE_LIST => {
            raw_profile_list(state, request, connection_identity, connection_profile_id)
        }
        APPUI_METHOD_PROFILE_SET_DEFAULT => {
            raw_profile_set_default(state, request, connection_identity, connection_profile_id)
        }
        APPUI_METHOD_PROFILE_DELETE => {
            raw_profile_delete(state, request, connection_identity, connection_profile_id).await
        }
        APPUI_METHOD_PROFILE_SUB_PROVIDERS_LIST => {
            raw_profile_sub_providers_list(state, request, connection_profile_id)
        }
        APPUI_METHOD_PROFILE_SUB_PROVIDERS_UPSERT => {
            raw_profile_sub_providers_upsert(state, request, connection_profile_id).await
        }
        APPUI_METHOD_PROFILE_SUB_PROVIDERS_REMOVE => {
            raw_profile_sub_providers_remove(state, request, connection_profile_id).await
        }
        APPUI_METHOD_SNAPSHOT_LIST => raw_snapshot_list(ws, state, request, connection_profile_id),
        APPUI_METHOD_STORAGE_USAGE => {
            crate::api::storage_accounting::raw_storage_usage(state, request, connection_profile_id)
        }
        APPUI_METHOD_STORAGE_CLEANUP_PREVIEW => {
            crate::api::storage_accounting::raw_storage_cleanup_preview(
                state,
                request,
                connection_profile_id,
            )
        }
        APPUI_METHOD_STORAGE_CLEANUP_APPLY => {
            crate::api::storage_accounting::raw_storage_cleanup_apply(
                state,
                request,
                connection_profile_id,
            )
            .await
        }
        APPUI_METHOD_SNAPSHOT_RESTORE => {
            raw_snapshot_restore(ws, state, request, connection_profile_id).await
        }
        APPUI_METHOD_PEER_PREPARE => {
            let result =
                raw_peer_prepare(ws, state, ledger, contracts, request, connection_profile_id)
                    .await;
            if let Ok(value) = &result {
                invalidate_bound_topics(state, value["peers"].as_array().into_iter().flatten())
                    .await;
            }
            result
        }
        APPUI_METHOD_PEER_GATHER => raw_peer_gather(state, request, connection_profile_id),
        APPUI_METHOD_PEER_MODEL_SET => raw_peer_model_set(state, request, connection_profile_id),
        APPUI_METHOD_PEER_CONTEXT_OPEN => {
            let result =
                raw_peer_context_open_from(state, request, connection_profile_id, Some(ws));
            if let Ok(value) = &result {
                invalidate_bound_topics(state, std::iter::once(value)).await;
            }
            result
        }
        APPUI_METHOD_PEER_CONTEXT_CLOSE => {
            raw_peer_context_close(state, request, connection_profile_id).await
        }
        rpc_peer_auth_rotate::APPUI_METHOD_PEER_HOST_ROTATE => {
            rpc_peer_auth_rotate::raw_peer_host_rotate(state, request, connection_profile_id).await
        }
        // Defence in depth behind `external_gate`: an external client of a
        // host-managed server never registers or answers host tools.
        APPUI_METHOD_PEER_TOOLS_REGISTER
        | APPUI_METHOD_PEER_TOOL_RESULT
        | APPUI_METHOD_PEER_INPUT_REJECT
        | APPUI_METHOD_SESSION_TOOL_LIST_SET
        | APPUI_METHOD_SESSION_TOOL_LIST_GET
        | APPUI_METHOD_PEER_PURGE
        | APPUI_METHOD_PEER_TOOLS_UNREGISTER
            if ws.is_external() =>
        {
            Err(external_host_tools_denied(&request.method))
        }
        APPUI_METHOD_PEER_TOOLS_UNREGISTER => {
            raw_peer_tools_unregister(ws, state, request, connection_profile_id)
        }
        APPUI_METHOD_PEER_TOOLS_REGISTER => {
            raw_peer_tools_register(ws, state, request, connection_profile_id)
        }
        APPUI_METHOD_PEER_TOOL_RESULT => {
            raw_peer_tool_result(ws.connection_id.0, state, request, connection_profile_id)
        }
        APPUI_METHOD_PEER_INPUT_REJECT => {
            raw_peer_input_reject(ws.connection_id.0, state, request, connection_profile_id)
        }
        APPUI_METHOD_SESSION_TOOL_LIST_SET => {
            raw_session_tool_list_set(ws, state, request, connection_profile_id)
        }
        APPUI_METHOD_SESSION_TOOL_LIST_GET => {
            raw_session_tool_list_get(ws, state, request, connection_profile_id)
        }
        // Boxed: the purge future is large, and this dispatch future is
        // nested inside every connection's (and the stdio runtime's) stack.
        APPUI_METHOD_PEER_PURGE => {
            Box::pin(peer_purge::raw_peer_purge(
                ws,
                state,
                ledger,
                contracts,
                active_turns,
                request,
                connection_profile_id,
            ))
            .await
        }
        APPUI_METHOD_SESSION_HISTORY_SEARCH => {
            session_history_search::page(ws, state, request, connection_profile_id, features).await
        }
        APPUI_METHOD_SESSION_HISTORY_LIST => {
            session_history::list(
                state,
                connection_identity.or(ws.notification_identity.as_ref()),
                request,
                connection_profile_id,
            )
            .await
        }
        APPUI_METHOD_PROFILE_SKILLS_LIST => {
            raw_profile_skills_list(state, request, connection_profile_id).await
        }
        APPUI_METHOD_SKILL_ACTION_LIST => {
            raw_skill_action_list(state, request, connection_profile_id, features).await
        }
        APPUI_METHOD_SKILL_ACTION_INVOKE => {
            raw_skill_action_invoke(
                state,
                ledger,
                request,
                connection_profile_id,
                Some(SkillActionInvokeUiContext {
                    ws: ws.clone(),
                    contracts: Arc::clone(contracts),
                    features,
                }),
            )
            .await
        }
        APPUI_METHOD_SKILL_ACTION_JOB_LIST => {
            raw_skill_action_job_list(state, ledger, request, connection_profile_id).await
        }
        APPUI_METHOD_SKILL_ACTION_JOB_RETRY => {
            Box::pin(raw_skill_action_job_retry(
                state,
                ledger,
                request,
                connection_profile_id,
                SkillActionInvokeUiContext {
                    ws: ws.clone(),
                    contracts: Arc::clone(contracts),
                    features,
                },
            ))
            .await
        }
        APPUI_METHOD_SKILL_ACTION_JOB_DISMISS => {
            raw_skill_action_job_dismiss(state, ledger, request, connection_profile_id).await
        }
        APPUI_METHOD_SKILL_ACTION_JOB_READ => {
            raw_skill_action_job_read(state, ledger, request, connection_profile_id).await
        }
        APPUI_METHOD_PROFILE_SKILLS_REGISTRY_SEARCH => {
            raw_profile_skills_registry_search(state, request, connection_profile_id).await
        }
        APPUI_METHOD_PROFILE_SKILLS_INSTALL => {
            raw_profile_skills_install(state, request, connection_profile_id).await
        }
        APPUI_METHOD_PROFILE_SKILLS_INSTALL_REVIEWED => {
            raw_profile_skills_install_reviewed(state, request, connection_profile_id).await
        }
        APPUI_METHOD_PROFILE_SKILLS_REMOVE => {
            raw_profile_skills_remove(state, request, connection_profile_id).await
        }
        APPUI_METHOD_AUTH_STATUS => {
            let authenticated = connection_identity.is_some();
            let resolved_profile_id = connection_identity
                .and_then(authenticated_profile_id)
                .or(connection_profile_id)
                .unwrap_or(MAIN_PROFILE_ID);
            let email_login_enabled = state.auth_manager.is_some();
            let admin_token_login_enabled =
                state.auth_token.is_some() || state.admin_token_store.exists();
            let allow_self_registration = state
                .auth_manager
                .as_ref()
                .is_some_and(|m| m.allow_self_registration());
            Ok(json!({
                "bootstrap_mode": false,
                "email_login_enabled": email_login_enabled,
                "admin_token_login_enabled": admin_token_login_enabled,
                "allow_self_registration": allow_self_registration,
                "authenticated": authenticated,
                "email_otp": email_login_enabled,
                "token_login": admin_token_login_enabled,
                "profile_id": resolved_profile_id,
                "scoped_profile": {
                    "id": resolved_profile_id,
                    "name": resolved_profile_id,
                    "email_login_enabled": email_login_enabled
                }
            }))
        }
        APPUI_METHOD_AUTH_ME if features.stdio_transport => {
            Err(auth_unavailable_error(APPUI_METHOD_AUTH_ME))
        }
        octos_ui_protocol::ui_protocol::methods::CONTENT_LIST if features.stdio_transport => Err(
            auth_unavailable_error(octos_ui_protocol::ui_protocol::methods::CONTENT_LIST),
        ),
        octos_ui_protocol::ui_protocol::methods::CONTENT_DELETE if features.stdio_transport => Err(
            auth_unavailable_error(octos_ui_protocol::ui_protocol::methods::CONTENT_DELETE),
        ),
        APPUI_METHOD_AUTH_ME => match connection_identity {
            Some(AuthIdentity::Admin) => Ok(json!({
                "role": "admin",
                "profile_id": connection_profile_id.unwrap_or(MAIN_PROFILE_ID),
            })),
            Some(AuthIdentity::User { id, role, .. }) => {
                let email = state
                    .user_store
                    .as_ref()
                    .and_then(|store| store.get(id).ok().flatten())
                    .map(|user| user.email);
                Ok(json!({
                    "id": id,
                    "role": role,
                    "email": email,
                    "profile_id": id,
                }))
            }
            None => Err(auth_unavailable_error(APPUI_METHOD_AUTH_ME)),
        },
        APPUI_METHOD_AUTH_SEND_CODE => Err(auth_unavailable_error(APPUI_METHOD_AUTH_SEND_CODE)),
        APPUI_METHOD_AUTH_VERIFY => Err(auth_unavailable_error(APPUI_METHOD_AUTH_VERIFY)),
        APPUI_METHOD_AUTH_LOGOUT if features.stdio_transport => {
            Err(auth_unavailable_error(APPUI_METHOD_AUTH_LOGOUT))
        }
        APPUI_METHOD_AUTH_LOGOUT => match (connection_identity, state.auth_manager.as_ref()) {
            (Some(_), Some(auth_mgr)) => {
                let bearer = connection_headers
                    .get(axum::http::header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.strip_prefix("Bearer "))
                    .or_else(|| crate::api::router::bearer_subprotocol_token(connection_headers));
                if let Some(token) = bearer.filter(|t| !t.is_empty()) {
                    auth_mgr.revoke_session(token).await;
                    Ok(json!({ "ok": true }))
                } else {
                    Err(auth_unavailable_error(APPUI_METHOD_AUTH_LOGOUT))
                }
            }
            _ => Err(auth_unavailable_error(APPUI_METHOD_AUTH_LOGOUT)),
        },
        APPUI_METHOD_MCP_OAUTH_START
        | APPUI_METHOD_MCP_OAUTH_COMPLETE
        | APPUI_METHOD_MCP_OAUTH_CANCEL
        | APPUI_METHOD_MCP_OAUTH_REVOKE => {
            let result = match request.method.as_str() {
                APPUI_METHOD_MCP_OAUTH_START => {
                    crate::api::mcp_connectors::oauth_start(
                        state,
                        connection_identity,
                        connection_profile_id,
                        connection_headers,
                        request.params.clone(),
                    )
                    .await
                }
                APPUI_METHOD_MCP_OAUTH_COMPLETE => {
                    crate::api::mcp_connectors::oauth_complete(
                        state,
                        connection_identity,
                        connection_profile_id,
                        request.params.clone(),
                    )
                    .await
                }
                APPUI_METHOD_MCP_OAUTH_CANCEL => {
                    crate::api::mcp_connectors::oauth_cancel(
                        state,
                        connection_identity,
                        connection_profile_id,
                        request.params.clone(),
                    )
                    .await
                }
                APPUI_METHOD_MCP_OAUTH_REVOKE => {
                    crate::api::mcp_connectors::oauth_revoke(
                        state,
                        connection_identity,
                        connection_profile_id,
                        request.params.clone(),
                    )
                    .await
                }
                _ => Err(RpcError::internal_error("unhandled OAuth method")),
            };
            match result {
                Ok(value) => send_aux_rpc_result(ws, id, request.method.as_str(), value),
                Err(error) => {
                    let _ = send_rpc_error(ws, Some(id), error);
                }
            }
            return true;
        }
        APPUI_METHOD_MCP_CONNECTOR_CREATE
        | APPUI_METHOD_MCP_CONNECTOR_UPDATE
        | APPUI_METHOD_MCP_CONNECTOR_DELETE
        | APPUI_METHOD_MCP_CONNECTOR_SET_ENABLED
        | APPUI_METHOD_MCP_CONNECTOR_RECONNECT => {
            if !features.mcp_connector_manage_v1 {
                let _ = send_rpc_error(
                    ws,
                    Some(id),
                    RpcError::method_not_supported(request.method.as_str()),
                );
                return true;
            }
            if request.method == APPUI_METHOD_MCP_CONNECTOR_SET_ENABLED
                && request
                    .params
                    .get("enabled")
                    .and_then(Value::as_bool)
                    .is_none()
            {
                let _ = send_rpc_error(
                    ws,
                    Some(id),
                    RpcError::invalid_params("enabled must be a boolean"),
                );
                return true;
            }
            let result = match request.method.as_str() {
                APPUI_METHOD_MCP_CONNECTOR_CREATE => {
                    crate::api::mcp_connectors::create(
                        state,
                        connection_identity,
                        connection_profile_id,
                        request.params.clone(),
                    )
                    .await
                }
                APPUI_METHOD_MCP_CONNECTOR_UPDATE => {
                    crate::api::mcp_connectors::update(
                        state,
                        connection_identity,
                        connection_profile_id,
                        request.params.clone(),
                    )
                    .await
                }
                APPUI_METHOD_MCP_CONNECTOR_DELETE => {
                    crate::api::mcp_connectors::delete(
                        state,
                        connection_identity,
                        connection_profile_id,
                        request.params.clone(),
                    )
                    .await
                }
                APPUI_METHOD_MCP_CONNECTOR_SET_ENABLED => {
                    crate::api::mcp_connectors::set_enabled(
                        state,
                        connection_identity,
                        connection_profile_id,
                        request.params.clone(),
                        request.params["enabled"].as_bool().unwrap_or(false),
                    )
                    .await
                }
                APPUI_METHOD_MCP_CONNECTOR_RECONNECT => {
                    crate::api::mcp_connectors::reconnect(
                        state,
                        connection_identity,
                        connection_profile_id,
                        request.params.clone(),
                    )
                    .await
                }
                _ => Err(RpcError::internal_error("unhandled connector method")),
            };
            match result {
                Ok(value) => send_aux_rpc_result(ws, id, request.method.as_str(), value),
                Err(error) => {
                    let _ = send_rpc_error(ws, Some(id), error);
                }
            }
            return true;
        }
        chat_connector::SET_ACCESS | chat_connector::FORGET_TOOL => {
            if !chat_connector::available(state, features) || !ws.server_owns_turns() {
                Err(RpcError::method_not_supported(&request.method))
            } else {
                chat_connector::change(
                    state,
                    connection_profile_id,
                    &request.method,
                    &request.params,
                )
            }
        }
        APPUI_METHOD_MCP_STATUS_LIST | APPUI_METHOD_TOOL_STATUS_LIST => {
            let params: RawProfileParams = match parse_raw_params(request) {
                Ok(params) => params,
                Err(error) => {
                    let _ = send_rpc_error(ws, Some(id), error);
                    return true;
                }
            };
            let Some(session_id) = params.session_id else {
                let _ = send_rpc_error(
                    ws,
                    Some(id),
                    RpcError::invalid_params("session_id is required"),
                );
                return true;
            };
            let active_profile_id = match validate_session_scope(
                state.server_runtime(),
                &session_id,
                params.profile_id.as_deref(),
                connection_profile_id,
            ) {
                Ok(active_profile_id) => active_profile_id,
                Err(error) => {
                    let _ = send_rpc_error(ws, Some(id), error);
                    return true;
                }
            };
            if request.method == APPUI_METHOD_MCP_STATUS_LIST {
                let mut value = crate::api::mcp_connectors::status_list(
                    state,
                    &session_id,
                    active_profile_id.as_deref(),
                    connection_profile_id,
                    features.mcp_connector_manage_v1,
                    ws.is_external(),
                );
                if chat_connector::available(state, features) && ws.server_owns_turns() {
                    chat_connector::project(state, connection_profile_id, &session_id, &mut value);
                }
                Ok(value)
            } else {
                match tool_status_list_result(state, &session_id, active_profile_id.as_deref())
                    .await
                {
                    Ok(result) => Ok(result),
                    Err(error) => {
                        let _ = send_rpc_error(ws, Some(id), error);
                        return true;
                    }
                }
            }
        }
        crate::api::local_model_inventory::METHOD => {
            crate::api::local_model_inventory::handle(
                &request.params,
                features.can_list_local_models(state),
            )
            .await
        }
        APPUI_METHOD_ONBOARDING_WORKSPACE_PROBE => {
            let params: OnboardingWorkspaceProbeParams = match parse_raw_params(request) {
                Ok(params) => params,
                Err(error) => {
                    let _ = send_rpc_error(ws, Some(id), error);
                    return true;
                }
            };
            onboarding_workspace_probe_result(
                state,
                connection_identity,
                ws.is_external(),
                ws.session_ingress,
                &params.path,
            )
        }
        APPUI_METHOD_ONBOARDING_WORKSPACE_LIST => {
            // WEB-WORKSPACE-BROWSER-CONTRACT-5000 §1: params may be omitted
            // entirely, which means the same as `{"path": null}` — list the
            // server's own working directory.
            let params: OnboardingWorkspaceListParams = match parse_optional_raw_params(request) {
                Ok(params) => params,
                Err(error) => {
                    let _ = send_rpc_error(ws, Some(id), error);
                    return true;
                }
            };
            onboarding_workspace_list_result(
                state,
                connection_identity,
                ws.is_external(),
                ws.session_ingress,
                params.path.as_deref(),
            )
        }
        APPUI_METHOD_ONBOARDING_WORKSPACE_CREATE => {
            let params: OnboardingWorkspaceCreateParams = match parse_raw_params(request) {
                Ok(params) => params,
                Err(error) => {
                    let _ = send_rpc_error(ws, Some(id), error);
                    return true;
                }
            };
            onboarding_workspace_create_result(
                state,
                connection_identity,
                ws.is_external(),
                ws.session_ingress,
                &params.parent,
                &params.name,
            )
        }
        // Unreachable: the `raw_method_is_dispatched` guard at the top of this
        // function admits exactly the methods handled above. A method reaching
        // here means the guard and this match have drifted — a bug, and (for
        // session-ingress creds) a scope-bypass, so fail loudly rather than
        // silently routing it to the typed surface.
        other => unreachable!("raw_method_is_dispatched admitted an unhandled method: {other}"),
    };

    match result {
        Ok(result) => {
            let continuation_target =
                appui_continuation_target_from_raw_result(request.method.as_str(), &result);
            // M15-F5 (#44): the PRODUCTION goal/loop runtime never emitted the
            // `session/goal/updated` / `loop/updated` / `loop/fired`
            // server→client notifications the autonomy soak verifier requires,
            // nor the goal/loop evidence ledgers. Derive them from the real
            // orchestrator RPC result here and dispatch them durably so they
            // reach the client AND get recorded in `appui-transcript.jsonl`.
            // NO-OP in normal production (env-gated evidence write + the
            // notifications are still correct production wire frames).
            for notification in autonomy_rpc_notifications(request.method.as_str(), &result) {
                let _ = send_notification_durable(ws, ledger, notification);
            }
            let _ = send_rpc_result(ws, id, result);
            if let Some((session_id, profile_id)) = continuation_target {
                // This immediate-drain path is `loop/fire_now` only (see
                // `appui_continuation_target_from_raw_result`); loops are not
                // cwd-scoped, so the goal store key equals the wire id.
                let _ = maybe_spawn_appui_master_continuation_runner(
                    ws,
                    state,
                    ledger,
                    contracts,
                    active_turns,
                    connection_turns,
                    session_id.clone(),
                    session_id,
                    profile_id,
                    features,
                )
                .await;
            }
        }
        Err(error) => {
            let _ = send_rpc_error(ws, Some(id), error);
        }
    }
    true
}

pub(super) fn appui_continuation_target_from_raw_result(
    method: &str,
    result: &Value,
) -> Option<(SessionKey, String)> {
    if method != octos_ui_protocol::ui_protocol::methods::LOOP_FIRE_NOW
        || result
            .get("fire")
            .and_then(|fire| fire.get("queued"))
            .and_then(Value::as_bool)
            != Some(true)
    {
        return None;
    }

    let session_id: SessionKey = serde_json::from_value(result.get("session_id")?.clone()).ok()?;
    let profile_id = result
        .get("profile_id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| session_id.profile_id().map(ToOwned::to_owned))
        .unwrap_or_else(|| MAIN_PROFILE_ID.to_owned());
    Some((session_id, profile_id))
}

pub(super) fn handle_client_hello_rpc(
    ws: &WsConnection,
    state: &Arc<AppState>,
    id: String,
    request: &RpcRequest<Value>,
    features: &mut ConnectionUiFeatures,
    connection_headers: &HeaderMap,
) -> bool {
    if request.method != APPUI_METHOD_CLIENT_HELLO {
        return false;
    }
    let params: RawClientHelloParams = match parse_optional_raw_params(request) {
        Ok(params) => params,
        Err(error) => {
            let _ = send_rpc_error(ws, Some(id), error);
            return true;
        }
    };
    if !params.supported_features.is_empty() {
        let local_model_operator = features.local_model_operator;
        let admin_onboarding = features.admin_onboarding;
        let admin_llm_operator = features.admin_llm_operator;
        let job_control_access = features.job_control_access;
        *features = ConnectionUiFeatures::from_requested_feature_tokens(
            params.supported_features.iter().map(String::as_str),
            features.stdio_transport,
        );
        features.local_model_operator = local_model_operator;
        features.admin_onboarding = admin_onboarding;
        features.admin_llm_operator = admin_llm_operator;
        features.job_control_access = job_control_access;
    }
    // Codex #1336 round-2 BLOCKER 1: keep the per-connection feature
    // snapshot on WsConnection in lockstep with the local `features`
    // copy. The send-helpers (`send_notification_durable` /
    // `send_notification_ephemeral` / `send_notification_lifecycle` /
    // `send_ledger_event_durable`) consult `ws.snapshot_live_features()`
    // to apply the same `live_event_passes_capability_filter` the
    // broadcast forwarder uses — without this sync a connection that
    // negotiated `projection.envelope.v1` mid-session would still
    // receive legacy frames on direct sends.
    // `octos serve --host-managed`: an external client never chooses a
    // workspace; its sessions stay in the workspace octos bound them to.
    if !ws.server_owns_turns() {
        features.chat_connector_consent = false;
        features.mcp_text = false;
    }
    if ws.is_external() {
        features.session_workspace_cwd = false;
    }
    features.notification_access = ws.notification_identity.is_some();
    features.spend_access = spend_rpc::settings_owner(ws, state, connection_headers, None).is_ok();
    features.snapshot_sharing = ws.snapshot_owner.is_some();
    features.team_workspaces = crate::api::team_auth::available(
        state,
        ws.notification_identity.is_some(),
        ws.is_external(),
        ws.session_ingress,
        features.stdio_transport,
    );
    features.browser_view &= ws.browser_authenticated;
    features.browser_handoff &= ws.browser_authenticated && features.browser_view;
    features.browser_effects &= ws.browser_authenticated && features.browser_handoff;
    features.browser_agent_input &= ws.browser_authenticated && features.browser_handoff;
    ws.update_live_features(*features);
    let transport = if features.stdio_transport {
        "stdio"
    } else {
        "websocket"
    };
    let mut capabilities = features.advertised_capabilities(state);
    // #1594 follow-up: a session-ingress credential can only call the
    // session-scoped surface, so don't advertise the raw/global methods it
    // would be denied — keep advertised == callable.
    if ws.session_ingress {
        filter_capabilities_for_session_ingress(&mut capabilities);
    }
    if ws.is_external() {
        filter_capabilities_for_host_managed_external(&mut capabilities);
    }
    let _ = send_rpc_result(
        ws,
        id,
        json!({
            "type": "server_hello",
            "transport": transport,
            "client_transport": params.transport,
            "client": params.client,
            "capabilities": capabilities,
        }),
    );
    true
}

pub(super) fn route_rpc_command(
    request: RpcRequest<Value>,
    features: ConnectionUiFeatures,
) -> Result<UiCommand, RpcError> {
    let method_str = request.method.as_str();
    if method_str.starts_with("memory/")
        && request
            .params
            .get("session_id")
            .is_some_and(|value| !value.is_null())
        && !features.memory_session_scope_v1
    {
        return Err(RpcError::invalid_params(
            "session_id requires memory.session_scope.v1",
        ));
    }
    if !ui_protocol_server_supported_methods().contains(&method_str) {
        return Err(RpcError::method_not_supported(method_str));
    }
    // UPCR-2026-009 / -010 / -011 + M12 Phase D-1: when the method is
    // gated behind a feature flag and the connection did not negotiate
    // that flag, reject with `method_not_supported` BEFORE attempting
    // to deserialize the params. Doing the gate first means clients
    // that targeted a capability-gated method without negotiating the
    // feature see a clean `method_not_supported` (and can fall back
    // to REST) instead of `invalid_params` for an unrelated payload
    // shape — the spec contract is "we don't know about this method
    // at all", not "we half-know it".
    //
    // Two gate flavours coexist:
    //
    // 1. **Legacy header-present gates** (`session/hydrate`,
    //    `thread/graph/get`, `turn/state/get`, `task/list`,
    //    `task/cancel`, `task/restart_from_node`): pre-existing
    //    capabilities that historically relied on
    //    `header_present == true` to fire — clients that send NO
    //    feature header at all see the full first-slice in
    //    `SessionOpened.capabilities` per UPCR-2026-007 and so see
    //    these methods as available. Changing that legacy behaviour
    //    here is out of scope for Phase D-1.
    //
    // 2. **Strict opt-in gates** (M12 Phase D-1 auxiliary methods):
    //    the rollout-flag contract is "no negotiation = no access".
    //    A client that sends no feature header at all must NOT trip
    //    into the new methods accidentally — otherwise the additive
    //    Phase D-1 contract is broken for every pre-existing client.
    //    These gates fire regardless of `header_present`.
    //
    // Codex review 2026-05-12: the original implementation collapsed
    // both flavours under `if features.header_present { ... }`, which
    // let no-header clients call `session/delete` and friends without
    // negotiating the capability. The split below restores the
    // strict-opt-in semantic for the new surface while preserving
    // legacy behaviour for pre-existing gates that explicitly relied
    // on it.

    // Flavour 2: strict opt-in. Always reject when the capability is
    // not negotiated, regardless of whether the client sent any
    // feature header at all.
    let strict_gated = match method_str {
        octos_ui_protocol::ui_protocol::methods::SESSION_LIST
        | octos_ui_protocol::ui_protocol::methods::SESSION_SNAPSHOT
        | octos_ui_protocol::ui_protocol::methods::SESSION_MESSAGES_PAGE
        | octos_ui_protocol::ui_protocol::methods::SESSION_STATUS_GET
        | octos_ui_protocol::ui_protocol::methods::SESSION_FILES_LIST
        | octos_ui_protocol::ui_protocol::methods::SESSION_TASKS_LIST
        | octos_ui_protocol::ui_protocol::methods::SESSION_WORKSPACE_GET
        | octos_ui_protocol::ui_protocol::methods::SESSION_TITLE_SET
        | octos_ui_protocol::ui_protocol::methods::SESSION_DELETE
        | octos_ui_protocol::ui_protocol::methods::SYSTEM_STATUS_GET
        | octos_ui_protocol::ui_protocol::methods::CONTENT_LIST
        | octos_ui_protocol::ui_protocol::methods::CONTENT_DELETE
        | octos_ui_protocol::ui_protocol::methods::CONTENT_BULK_DELETE
        | octos_ui_protocol::ui_protocol::methods::MEMORY_OVERVIEW
        | octos_ui_protocol::ui_protocol::methods::MEMORY_ENTITY
        | octos_ui_protocol::ui_protocol::methods::MEMORY_SEARCH
        | octos_ui_protocol::ui_protocol::methods::MEMORY_LOAD
        | octos_ui_protocol::ui_protocol::methods::MEMORY_INGEST
        | octos_ui_protocol::ui_protocol::methods::MEMORY_REQUEST
        | octos_ui_protocol::ui_protocol::methods::MEMORY_PROMOTE
        | octos_ui_protocol::ui_protocol::methods::MEMORY_ENTRIES
        | octos_ui_protocol::ui_protocol::methods::MEMORY_EDIT
        | octos_ui_protocol::ui_protocol::methods::MEMORY_DELETE
        | octos_ui_protocol::ui_protocol::methods::MEMORY_RECORDS
        | octos_ui_protocol::ui_protocol::methods::MEMORY_RECORD_SOURCES
        | octos_ui_protocol::ui_protocol::methods::MEMORY_RECORD_DELETE
        | octos_ui_protocol::ui_protocol::methods::CRON_CREATE
        | octos_ui_protocol::ui_protocol::methods::CRON_DELETE
        | octos_ui_protocol::ui_protocol::methods::CRON_LIST
        | octos_ui_protocol::ui_protocol::methods::CRON_TOGGLE => {
            Some(features.auxiliary_rest_to_ws_v1)
        }
        octos_ui_protocol::ui_protocol::methods::CRON_UPDATE
        | octos_ui_protocol::ui_protocol::methods::CRON_RUN_NOW
        | octos_ui_protocol::ui_protocol::methods::CRON_RUNS => Some(features.cron_management),
        APPUI_METHOD_MCP_CONNECTOR_CREATE
        | APPUI_METHOD_MCP_CONNECTOR_UPDATE
        | APPUI_METHOD_MCP_CONNECTOR_DELETE
        | APPUI_METHOD_MCP_CONNECTOR_SET_ENABLED
        | APPUI_METHOD_MCP_CONNECTOR_RECONNECT => Some(features.mcp_connector_manage_v1),
        APPUI_METHOD_MCP_OAUTH_START
        | APPUI_METHOD_MCP_OAUTH_COMPLETE
        | APPUI_METHOD_MCP_OAUTH_CANCEL
        | APPUI_METHOD_MCP_OAUTH_REVOKE => Some(features.mcp_oauth_v1),
        octos_ui_protocol::ui_protocol::methods::SESSION_TURN_COMMIT_PREPARE
        | octos_ui_protocol::ui_protocol::methods::SESSION_TURN_COMMIT_APPLY => {
            Some(features.session_turn_commit_v1 && !features.stdio_transport && cfg!(unix))
        }
        octos_ui_protocol::ui_protocol::methods::SESSION_FILES_READ => {
            Some(features.session_files_read_v1)
        }
        octos_ui_protocol::ui_protocol::methods::SESSION_PENDING_LIST => {
            Some(features.session_pending_v1)
        }
        octos_ui_protocol::ui_protocol::methods::SESSION_EXECUTION_ENVIRONMENT_READ => {
            Some(features.session_execution_environment_v1)
        }
        octos_ui_protocol::ui_protocol::methods::CATALOG_BOOTSTRAP => {
            Some(features.catalog_bootstrap_v1)
        }
        octos_ui_protocol::ui_protocol::methods::SESSION_CHAT_CREATE => {
            Some(features.session_chat_workspace_v1)
        }
        // UPCR-2026-023: `user_question/respond` is strict opt-in. A client
        // that did not negotiate `user_question.v1` never received a
        // `user_question/requested`, so it has nothing to answer; reject the
        // method outright instead of routing a forged response.
        octos_ui_protocol::ui_protocol::methods::USER_QUESTION_RESPOND => {
            Some(features.user_question_v1)
        }
        _ => None,
    };
    if let Some(false) = strict_gated {
        return Err(RpcError::method_not_supported(method_str));
    }

    // Flavour 1: legacy header-present gates. Fire only when the
    // client opted into negotiation per UPCR-2026-007 but skipped a
    // specific feature.
    if features.header_present {
        let gated = match method_str {
            octos_ui_protocol::ui_protocol::methods::SESSION_HYDRATE => {
                Some(features.session_hydrate)
            }
            octos_ui_protocol::ui_protocol::methods::THREAD_GRAPH_GET => {
                Some(features.thread_graph)
            }
            octos_ui_protocol::ui_protocol::methods::TURN_STATE_GET => {
                Some(features.turn_state_get)
            }
            octos_ui_protocol::ui_protocol::methods::TASK_LIST
            | octos_ui_protocol::ui_protocol::methods::TASK_CANCEL
            | octos_ui_protocol::ui_protocol::methods::TASK_RESTART_FROM_NODE => {
                Some(features.harness_task_control)
            }
            octos_ui_protocol::ui_protocol::methods::TASK_ARTIFACT_LIST
            | octos_ui_protocol::ui_protocol::methods::TASK_ARTIFACT_READ => {
                Some(features.harness_task_artifacts)
            }
            _ => None,
        };
        if let Some(false) = gated {
            return Err(RpcError::method_not_supported(method_str));
        }
    }
    UiCommand::from_rpc_request(request)
}

pub(super) fn string_session_with_optional_topic(
    session_id: &str,
    topic: Option<&str>,
) -> SessionKey {
    session_key_with_optional_topic(&SessionKey(session_id.to_owned()), topic)
}

/// SINGLE SOURCE OF TRUTH for which methods `handle_raw_appui_rpc` dispatches —
/// the raw path that runs BEFORE `route_rpc_command`, so it never reaches the
/// typed `validate_session_ingress_command_scope` gate.
///
/// `handle_raw_appui_rpc` early-returns `false` for any method this rejects and
/// treats its own match default as `unreachable!`, so the dispatcher and the
/// session-ingress deny gate CANNOT drift: a new raw arm that isn't also added
/// here is dead (its feature won't dispatch) and trips the coverage test, while
/// adding it here without a matching arm panics the `unreachable!`. Both point
/// back to this one function.
pub(super) fn raw_method_is_dispatched(method: &str, stdio_transport: bool) -> bool {
    if approval_rules::is_method(method)
        || session_remote::is_method(method)
        || session_worktree::is_method(method)
        || snapshot_toggle::is_method(method)
        || matches!(
            method,
            spend_rpc::GET
                | spend_rpc::SET
                | doctor_rpc::RUN
                | SAMPLE_PREPARE
                | workspace_diff::METHOD
                | APPUI_METHOD_SKILL_ACTION_JOB_DISMISS
                | APPUI_METHOD_SKILL_ACTION_JOB_RETRY
        )
        || notification_rpc::METHODS.contains(&method)
        || crate::api::snapshot_sharing::METHODS.contains(&method)
        || crate::api::team_auth::is_method(method)
        || octos_ui_protocol::im_group_bindings::METHODS.contains(&method)
        || background_run_rpc::METHODS.contains(&method)
        || (cfg!(unix) && UNIX_WS_METHODS.contains(&method))
    {
        return !stdio_transport;
    }
    if method == APPUI_METHOD_REVIEW_START
        || method == APPUI_METHOD_TURN_STEER
        || is_autonomy_method(method)
    {
        return true;
    }
    if matches!(
        method,
        workspace_team::LIST
            | workspace_team::LEADER
            | workspace_team::MESSAGE
            | octos_ui_protocol::ui_protocol::methods::SERVER_INSTANCE_GET
            | APPUI_METHOD_CONFIG_CAPABILITIES_LIST
            | APPUI_METHOD_SERVER_SHUTDOWN
            | APPUI_METHOD_SESSION_STATUS_READ
            | APPUI_METHOD_SESSION_HISTORY_LIST
            | APPUI_METHOD_SESSION_HISTORY_SEARCH
            | APPUI_METHOD_PROFILE_LIST
            | APPUI_METHOD_PROFILE_SET_DEFAULT
            | APPUI_METHOD_PROFILE_DELETE
            | APPUI_METHOD_PROFILE_LLM_CATALOG
            | APPUI_METHOD_PROFILE_LLM_LIST
            | APPUI_METHOD_PROFILE_LLM_UPSERT
            | APPUI_METHOD_PROFILE_LLM_TEST
            | APPUI_METHOD_PROFILE_LLM_SELECT
            | APPUI_METHOD_PROFILE_LLM_DELETE
            | APPUI_METHOD_PROFILE_LLM_FETCH_MODELS
            | APPUI_METHOD_PROFILE_SUB_PROVIDERS_LIST
            | APPUI_METHOD_PROFILE_SUB_PROVIDERS_UPSERT
            | APPUI_METHOD_PROFILE_SUB_PROVIDERS_REMOVE
            | APPUI_METHOD_SNAPSHOT_LIST
            | APPUI_METHOD_SNAPSHOT_RESTORE
            | APPUI_METHOD_STORAGE_USAGE
            | APPUI_METHOD_STORAGE_CLEANUP_PREVIEW
            | APPUI_METHOD_STORAGE_CLEANUP_APPLY
            | APPUI_METHOD_PEER_PREPARE
            | APPUI_METHOD_PEER_GATHER
            | APPUI_METHOD_PEER_MODEL_SET
            | APPUI_METHOD_PEER_CONTEXT_OPEN
            | APPUI_METHOD_PEER_CONTEXT_CLOSE
            | APPUI_METHOD_PEER_TOOLS_REGISTER
            | APPUI_METHOD_PEER_TOOL_RESULT
            | APPUI_METHOD_PEER_INPUT_REJECT
            | APPUI_METHOD_SESSION_TOOL_LIST_SET
            | APPUI_METHOD_SESSION_TOOL_LIST_GET
            | APPUI_METHOD_PEER_PURGE
            | APPUI_METHOD_PEER_TOOLS_UNREGISTER
            | rpc_peer_auth_rotate::APPUI_METHOD_PEER_HOST_ROTATE
            | APPUI_METHOD_PROFILE_SKILLS_LIST
            | APPUI_METHOD_PROFILE_SKILLS_REGISTRY_SEARCH
            | APPUI_METHOD_PROFILE_SKILLS_INSTALL
            | APPUI_METHOD_PROFILE_SKILLS_INSTALL_REVIEWED
            | APPUI_METHOD_PROFILE_SKILLS_REMOVE
            | APPUI_METHOD_SKILL_ACTION_LIST
            | APPUI_METHOD_SKILL_ACTION_INVOKE
            | APPUI_METHOD_SKILL_ACTION_JOB_LIST
            | APPUI_METHOD_SKILL_ACTION_JOB_READ
            | APPUI_METHOD_AUTH_STATUS
            | APPUI_METHOD_AUTH_ME
            | APPUI_METHOD_AUTH_SEND_CODE
            | APPUI_METHOD_AUTH_VERIFY
            | APPUI_METHOD_AUTH_LOGOUT
            | chat_connector::SET_ACCESS
            | chat_connector::FORGET_TOOL
            | APPUI_METHOD_MCP_STATUS_LIST
            | APPUI_METHOD_MCP_CONNECTOR_CREATE
            | APPUI_METHOD_MCP_CONNECTOR_UPDATE
            | APPUI_METHOD_MCP_CONNECTOR_DELETE
            | APPUI_METHOD_MCP_CONNECTOR_SET_ENABLED
            | APPUI_METHOD_MCP_CONNECTOR_RECONNECT
            | APPUI_METHOD_MCP_OAUTH_START
            | APPUI_METHOD_MCP_OAUTH_COMPLETE
            | APPUI_METHOD_MCP_OAUTH_CANCEL
            | APPUI_METHOD_MCP_OAUTH_REVOKE
            | APPUI_METHOD_TOOL_STATUS_LIST
            | crate::api::local_model_inventory::METHOD
            | APPUI_METHOD_ONBOARDING_WORKSPACE_PROBE
            | APPUI_METHOD_ONBOARDING_WORKSPACE_LIST
            | APPUI_METHOD_ONBOARDING_WORKSPACE_CREATE
            | APPUI_METHOD_SESSION_COMPACT
            | APPUI_METHOD_SESSION_COMPACT_MODE_SET
            | APPUI_METHOD_VOICE_ADMIT
            | APPUI_METHOD_VOICE_COMMIT_ADMISSION
    ) {
        return true;
    }
    // Content methods are dispatched by the raw handler ONLY on the stdio
    // transport (where they return an auth-unavailable error); on every other
    // transport they fall through to the typed surface. A session-ingress
    // socket is never stdio, so these never reach the ingress deny gate.
    stdio_transport
        && matches!(
            method,
            octos_ui_protocol::ui_protocol::methods::CONTENT_LIST
                | octos_ui_protocol::ui_protocol::methods::CONTENT_DELETE
        )
}

/// Whether a session-ingress credential can actually CALL `method`. This is the
/// inverse of the two ingress deny surfaces:
///   - `raw_method_is_dispatched` (the whole raw surface is denied), and
///   - the global (non-session-scoped) typed methods
///     `validate_session_ingress_command_scope` rejects.
///
/// Used to filter advertised capabilities (#1594 follow-up) so the surface an
/// ingress connection is TOLD about matches what it can invoke. The global list
/// below must stay in lockstep with the reject arm of
/// `validate_session_ingress_command_scope`; `session_ingress_capability_filter_matches_scope`
/// pins the two together.
pub(super) fn session_ingress_callable_method(method: &str) -> bool {
    if raw_method_is_dispatched(method, false) {
        return false;
    }
    !matches!(
        method,
        APPUI_METHOD_PROFILE_LOCAL_CREATE
            | APPUI_METHOD_SERVER_SHUTDOWN
            | octos_ui_protocol::ui_protocol::methods::SESSION_TURN_COMMIT_PREPARE
            | octos_ui_protocol::ui_protocol::methods::SESSION_TURN_COMMIT_APPLY
            | octos_ui_protocol::ui_protocol::methods::SESSION_LIST
            | octos_ui_protocol::ui_protocol::methods::SESSION_PENDING_LIST
            | octos_ui_protocol::ui_protocol::methods::SYSTEM_STATUS_GET
            | octos_ui_protocol::ui_protocol::methods::IM_STATUS_GET
            | octos_ui_protocol::ui_protocol::methods::CONTENT_LIST
            | octos_ui_protocol::ui_protocol::methods::CONTENT_DELETE
            | octos_ui_protocol::ui_protocol::methods::CONTENT_BULK_DELETE
            | octos_ui_protocol::ui_protocol::methods::MEMORY_OVERVIEW
            | octos_ui_protocol::ui_protocol::methods::MEMORY_ENTITY
            | octos_ui_protocol::ui_protocol::methods::MEMORY_SEARCH
            | octos_ui_protocol::ui_protocol::methods::MEMORY_LOAD
            | octos_ui_protocol::ui_protocol::methods::MEMORY_INGEST
            | octos_ui_protocol::ui_protocol::methods::MEMORY_REQUEST
            | octos_ui_protocol::ui_protocol::methods::MEMORY_PROMOTE
            | octos_ui_protocol::ui_protocol::methods::MEMORY_ENTRIES
            | octos_ui_protocol::ui_protocol::methods::MEMORY_EDIT
            | octos_ui_protocol::ui_protocol::methods::MEMORY_DELETE
            | octos_ui_protocol::ui_protocol::methods::MEMORY_RECORDS
            | octos_ui_protocol::ui_protocol::methods::MEMORY_RECORD_SOURCES
            | octos_ui_protocol::ui_protocol::methods::MEMORY_RECORD_DELETE
            | octos_ui_protocol::ui_protocol::methods::CRON_UPDATE
            | octos_ui_protocol::ui_protocol::methods::CRON_RUN_NOW
            | octos_ui_protocol::ui_protocol::methods::CRON_RUNS
            | octos_ui_protocol::ui_protocol::methods::CRON_LIST
            | octos_ui_protocol::ui_protocol::methods::CRON_TOGGLE
            | octos_ui_protocol::ui_protocol::methods::SESSION_FORK
            | octos_ui_protocol::ui_protocol::methods::SMART_HOME_STATUS_GET
            | octos_ui_protocol::ui_protocol::methods::SMART_HOME_DEVICE_LIST
            | octos_ui_protocol::ui_protocol::methods::SMART_HOME_DEVICE_COMMAND
            | octos_ui_protocol::ui_protocol::methods::SMART_HOME_CAMERA_STREAM_START
            | octos_ui_protocol::ui_protocol::methods::SMART_HOME_CAMERA_STREAM_STOP
    )
}

/// Restrict advertised `supported_methods` to what a session-ingress credential
/// can actually call, closing the advertised-vs-callable gap on the
/// `client_hello` and `session/open` responses an ingress connection receives.
pub(super) fn filter_capabilities_for_session_ingress(capabilities: &mut UiProtocolCapabilities) {
    capabilities.supported_features.retain(|feature| {
        feature != octos_ui_protocol::ui_protocol::UI_PROTOCOL_FEATURE_SESSION_TURN_COMMIT_V1
            && feature != octos_ui_protocol::ui_protocol::UI_PROTOCOL_FEATURE_SESSION_PENDING_V1
    });
    capabilities
        .supported_methods
        .retain(|method| session_ingress_callable_method(method));
    filter_peer_prepare_inputs_capability(capabilities);
}

pub(super) fn filter_peer_prepare_inputs_capability(capabilities: &mut UiProtocolCapabilities) {
    if !capabilities
        .supported_methods
        .iter()
        .any(|m| m == APPUI_METHOD_PEER_PREPARE)
    {
        // Features that qualify `peer/prepare` (declared inputs, workflow
        // result routing) are advertised only where the connection can call it.
        capabilities.supported_features.retain(|f| {
            f != APPUI_FEATURE_PEER_PREPARE_INPUTS && f != APPUI_FEATURE_PEER_WORKFLOW_DISPATCH_V1
        });
    }
}

/// Host-managed external credentials share the exact allowlist used by the
/// execution gate. Permission UI is advertised only when its methods survive.
pub(super) fn filter_capabilities_for_host_managed_external(
    capabilities: &mut UiProtocolCapabilities,
) {
    capabilities.supported_features.retain(|feature| {
        feature != octos_ui_protocol::ui_protocol::UI_PROTOCOL_FEATURE_SESSION_TURN_COMMIT_V1
            && feature != octos_ui_protocol::ui_protocol::UI_PROTOCOL_FEATURE_SESSION_PENDING_V1
    });
    capabilities.supported_methods.retain(|method| {
        crate::api::host_managed::EXTERNAL_ALLOWED_METHODS.contains(&method.as_str())
    });
    filter_peer_prepare_inputs_capability(capabilities);
    if !capabilities.supported_methods.iter().any(|method| {
        matches!(
            method.as_str(),
            "permission/profile/set" | "permission/profile/list"
        )
    }) {
        capabilities
            .supported_features
            .retain(|feature| feature != APPUI_FEATURE_PERMISSION_PROFILE_V1);
    }
}

/// Project a shared SessionOpened for one receiving connection. The durable
/// ledger keeps the host view; replay and live delivery mutate only their clone.
pub(super) fn project_session_opened_for_external(
    event: &mut UiProtocolLedgerEvent,
    external: bool,
) {
    if external
        && let UiProtocolLedgerEvent::Notification(UiNotification::SessionOpened(opened)) = event
    {
        filter_capabilities_for_host_managed_external(&mut opened.capabilities);
    }
}

pub(super) fn validate_session_ingress_command_scope(
    command: &UiCommand,
    allowed_session_id: &SessionKey,
) -> Result<(), RpcError> {
    let actual = match command {
        UiCommand::ProfileLocalCreate(_)
        | UiCommand::TurnCommitPrepare(_)
        | UiCommand::TurnCommitApply(_)
        | UiCommand::SessionCreate(_)
        | UiCommand::SessionChatCreate(_)
        | UiCommand::WorkspaceList(_)
        | UiCommand::WorkspaceRegister(_)
        | UiCommand::WorkspaceGet(_)
        | UiCommand::CatalogBootstrap(_)
        | UiCommand::LaunchResolve(_)
        | UiCommand::SessionList(_)
        | UiCommand::SessionPendingList(_)
        | UiCommand::SystemStatusGet(_)
        | UiCommand::ImStatusGet(_)
        | UiCommand::ContentList(_)
        | UiCommand::ContentDelete(_)
        | UiCommand::ContentBulkDelete(_)
        | UiCommand::MemoryOverview(_)
        | UiCommand::MemoryEntity(_)
        | UiCommand::MemorySearch(_)
        | UiCommand::MemoryLoad(_)
        | UiCommand::MemoryIngest(_)
        | UiCommand::MemoryRequest(_)
        | UiCommand::MemoryPromote(_)
        | UiCommand::MemoryEntries(_)
        | UiCommand::MemoryEdit(_)
        | UiCommand::MemoryDelete(_)
        | UiCommand::MemoryRecords(_)
        | UiCommand::MemoryRecordSources(_)
        | UiCommand::MemoryRecordDelete(_)
        | UiCommand::CronCreate(_)
        | UiCommand::CronUpdate(_)
        | UiCommand::CronRunNow(_)
        | UiCommand::CronRuns(_)
        | UiCommand::CronDelete(_)
        | UiCommand::CronList(_)
        | UiCommand::CronToggle(_)
        | UiCommand::SessionFork(_)
        | UiCommand::SmartHomeStatusGet(_)
        | UiCommand::SmartHomeDeviceList(_)
        | UiCommand::SmartHomeDeviceCommand(_)
        | UiCommand::SmartHomeCameraStreamStart(_)
        | UiCommand::SmartHomeCameraStreamStop(_) => {
            return Err(RpcError::invalid_request(
                "session ingress credentials may only call session-scoped methods",
            ));
        }
        UiCommand::SessionOpen(params) => {
            if params.session_ref.is_some() {
                if params.topic.is_some() {
                    return Err(RpcError::invalid_request(
                        "session ingress credential is scoped to a different session",
                    ));
                }
                allowed_session_id.clone()
            } else {
                session_key_with_optional_topic(&params.session_id, params.topic.as_deref())
            }
        }
        UiCommand::TurnStart(params) => {
            session_key_with_optional_topic(&params.session_id, params.topic.as_deref())
        }
        UiCommand::TurnInterrupt(params) => params.session_id.clone(),
        UiCommand::ApprovalRespond(params) => params.session_id.clone(),
        UiCommand::UserQuestionRespond(params) => params.session_id.clone(),
        UiCommand::ApprovalScopesList(params) => params.session_id.clone(),
        UiCommand::ApprovalScopesRevoke(params) => params.session_id.clone(),
        UiCommand::PermissionProfileList(params) => params.session_id.clone(),
        UiCommand::PermissionProfileSet(params) => params.session_id.clone(),
        UiCommand::DiffPreviewGet(params) => params.session_id.clone(),
        UiCommand::TaskList(params) => {
            session_key_with_optional_topic(&params.session_id, params.topic.as_deref())
        }
        UiCommand::TaskCancel(params) => params.session_id.clone().ok_or_else(|| {
            RpcError::invalid_params(
                "session ingress task/cancel requires params.session_id to enforce scope",
            )
        })?,
        UiCommand::TaskRestartFromNode(params) => params.session_id.clone().ok_or_else(|| {
            RpcError::invalid_params(
                "session ingress task/restart_from_node requires params.session_id to enforce scope",
            )
        })?,
        UiCommand::TaskOutputRead(params) => params.session_id.clone(),
        UiCommand::TaskArtifactList(params) => params.session_id.clone(),
        UiCommand::TaskArtifactRead(params) => params.session_id.clone(),
        UiCommand::SessionHydrate(params) => params.session_id.clone(),
        UiCommand::SessionRollback(params) => params.session_id.clone(),
        UiCommand::SessionAppendMessage(params) => params.session_id.clone(),
        UiCommand::ThreadGraphGet(params) => params.session_id.clone(),
        UiCommand::TurnStateGet(params) => params.session_id.clone(),
        UiCommand::SessionBtw(params) => {
            session_key_with_optional_topic(&params.session_id, params.topic.as_deref())
        }
        UiCommand::SessionSnapshot(params) => {
            string_session_with_optional_topic(&params.session_id, params.topic.as_deref())
        }
        UiCommand::SessionMessagesPage(params) => SessionKey(params.session_id.clone()),
        UiCommand::SessionStatusGet(params) => {
            string_session_with_optional_topic(&params.session_id, params.topic.as_deref())
        }
        UiCommand::SessionFilesList(params) => SessionKey(params.session_id.clone()),
        UiCommand::SessionFilesRead(params) => SessionKey(params.session_id.clone()),
        UiCommand::SessionExecutionEnvironmentRead(params) => {
            SessionKey(params.session_id.clone())
        }
        UiCommand::SessionTasksList(params) => {
            string_session_with_optional_topic(&params.session_id, params.topic.as_deref())
        }
        UiCommand::SessionWorkspaceGet(params) => SessionKey(params.session_id.clone()),
        UiCommand::SessionTitleSet(params) => SessionKey(params.session_id.clone()),
        UiCommand::SessionDelete(SessionDeleteParams::SessionId(id)) => SessionKey(id.clone()),
        UiCommand::SessionDelete(SessionDeleteParams::SessionRef(_)) => {
            return Err(RpcError::permission_denied(
                "session ingress cannot select a workspace reference",
            ));
        }
        UiCommand::RouterSetMode(params) => params.session_id.clone(),
        UiCommand::RouterGetMetrics(params) => params.session_id.clone(),
    };

    if actual == *allowed_session_id {
        Ok(())
    } else {
        Err(RpcError::invalid_request(
            "session ingress credential is scoped to a different session",
        ))
    }
}

pub(crate) fn ui_protocol_server_supported_methods() -> Vec<&'static str> {
    let mut methods = octos_ui_protocol::ui_protocol::UI_PROTOCOL_FIRST_SERVER_METHODS.to_vec();
    methods.extend(APPUI_EXTRA_METHODS.iter().copied());
    methods.extend(notification_rpc::METHODS);
    methods.extend(octos_ui_protocol::im_group_bindings::METHODS);
    methods
}

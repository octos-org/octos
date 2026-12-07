//! Skill action listing, invocation, job inspection, and execution-environment RPC handlers.

use super::*;

pub(super) async fn session_execution_environment_result(
    state: &Arc<AppState>,
    params: &octos_ui_protocol::ui_protocol::SessionExecutionEnvironmentReadParams,
    connection_profile_id: Option<&str>,
) -> Result<octos_ui_protocol::ui_protocol::SessionExecutionEnvironmentReadResult, RpcError> {
    let session_id = SessionKey(params.session_id.clone());
    let active_profile_id = validate_session_scope(
        state.server_runtime(),
        &session_id,
        params.profile_id.as_deref(),
        connection_profile_id,
    )?;
    let runtime = session_runtime_with_effective_permissions(
        state,
        &session_id,
        active_profile_id.as_deref(),
    )
    .await?;
    Ok(runtime
        .execution_environment
        .get_or_init(
            &params.session_id,
            runtime.tools.sandbox(),
            &runtime.workspace_root,
        )
        .await)
}

pub(super) async fn handle_session_execution_environment_read(
    ws: &WsConnection,
    state: &Arc<AppState>,
    connection_profile_id: Option<&str>,
    id: String,
    params: octos_ui_protocol::ui_protocol::SessionExecutionEnvironmentReadParams,
) {
    match session_execution_environment_result(state, &params, connection_profile_id).await {
        Ok(result) => {
            let _ = send_ui_rpc_result(
                ws,
                id,
                octos_ui_protocol::ui_protocol::UiRpcResult::SessionExecutionEnvironmentRead(
                    result,
                ),
            );
        }
        Err(error) => {
            let _ = send_rpc_error(ws, Some(id), error);
        }
    }
}

pub(super) async fn raw_skill_action_list(
    state: &Arc<AppState>,
    request: &RpcRequest<Value>,
    connection_profile_id: Option<&str>,
    features: ConnectionUiFeatures,
) -> Result<Value, RpcError> {
    let params: RawSkillActionListParams = parse_raw_params(request)?;
    let Some(session_id) = params.session_id else {
        return Err(RpcError::invalid_params("session_id is required"));
    };
    let active_profile_id = validate_session_scope(
        state.server_runtime(),
        &session_id,
        params.profile_id.as_deref(),
        connection_profile_id,
    )?;
    let session_runtime = session_runtime_with_effective_permissions(
        state,
        &session_id,
        active_profile_id.as_deref(),
    )
    .await?;
    let records = trusted_skill_action_records(
        &session_runtime.profile.skill_actions,
        &session_runtime.tools,
        params.surface.as_deref(),
        &params.tags,
    );
    let actions = records
        .into_iter()
        .filter(|record| skill_action_execution_available(&record.action, features))
        .map(skill_action_record_to_value)
        .collect::<Vec<_>>();
    Ok(json!({
        "profile_id": active_profile_id.unwrap_or_else(|| MAIN_PROFILE_ID.to_owned()),
        "session_id": session_id,
        "count": actions.len(),
        "actions": actions,
    }))
}

pub(super) async fn raw_skill_action_invoke(
    state: &Arc<AppState>,
    ledger: &Arc<UiProtocolLedger>,
    request: &RpcRequest<Value>,
    connection_profile_id: Option<&str>,
    ui_context: Option<SkillActionInvokeUiContext>,
) -> Result<Value, RpcError> {
    let params: RawSkillActionInvokeParams = parse_raw_params(request)?;
    let active_profile_id = validate_session_scope(
        state.server_runtime(),
        &params.session_id,
        params.profile_id.as_deref(),
        connection_profile_id,
    )?;
    let permissions = state
        .session_cache
        .watch_session_generation(&params.session_id);
    let session_runtime = session_runtime_with_effective_permissions(
        state,
        &params.session_id,
        active_profile_id.as_deref(),
    )
    .await?;
    let records = trusted_skill_action_records(
        &session_runtime.profile.skill_actions,
        &session_runtime.tools,
        None,
        &[],
    );
    let record = resolve_skill_action_record(&records, &params.action_id).ok_or_else(|| {
        RpcError::invalid_params(format!(
            "skill action '{}' is not available in this session",
            params.action_id
        ))
    })?;
    if !skill_action_record_is_trusted(record, &session_runtime.tools) {
        return Err(RpcError::invalid_params(format!(
            "skill action '{}' is no longer bound to its declaring plugin tool",
            params.action_id
        )));
    }
    let features = ui_context
        .as_ref()
        .map(|context| context.features)
        .unwrap_or_default();
    if !skill_action_execution_available(&record.action, features) {
        return Err(RpcError::method_not_supported(
            APPUI_METHOD_SKILL_ACTION_INVOKE,
        ));
    }
    if record.action.checkpoint_version.is_some() {
        return background_run_rpc::invoke(state, &session_runtime, record, params.arguments).await;
    }
    let execution_context = skill_execution_context(
        state,
        ledger,
        &session_runtime,
        &params.session_id,
        &record.action.id,
        ui_context,
    );
    match record.action.execution {
        octos_agent::plugins::SkillActionExecution::Sync => {
            invoke_skill_action_tool_binding(
                &record.action,
                &session_runtime.tools,
                &session_runtime.workspace_root,
                Some(session_runtime.profile.profile_id.as_str()),
                params.arguments,
                &execution_context,
            )
            .await
        }
        octos_agent::plugins::SkillActionExecution::Background => {
            let batch_permit = reserve_skill_action_batch(state.server_runtime())?;
            let profile_id = session_runtime.profile.profile_id.clone();
            skill_job_supervisor(state, ledger, &session_runtime, &params.session_id)?;
            let (response, queued_jobs) = enqueue_background_skill_action_jobs(
                &record.action,
                &record.skill_id,
                &session_runtime.tools,
                &session_runtime.workspace_root,
                Some(profile_id.as_str()),
                &profile_id,
                &params.session_id,
                params.arguments,
                &execution_context,
            )?;
            let registry = session_runtime.tools.clone();
            let concurrency_class = queued_jobs
                .first()
                .map(|queued| registry.concurrency_class(&queued.tool))
                .unwrap_or_default();
            tokio::spawn(run_background_skill_action_batch(
                state.server_runtime().clone(),
                registry,
                queued_jobs,
                permissions,
                concurrency_class,
                batch_permit,
            ));
            Ok(response)
        }
    }
}

fn skill_execution_context(
    state: &Arc<AppState>,
    ledger: &Arc<UiProtocolLedger>,
    session_runtime: &crate::runtime::SessionRuntime,
    session_id: &SessionKey,
    action_id: &str,
    ui_context: Option<SkillActionInvokeUiContext>,
) -> SkillActionExecutionContext {
    let session_scope = session_runtime
        .agent
        .session_scope()
        .filter(|scope| scope.workspace() == session_runtime.workspace_root.as_path())
        .cloned();
    if session_runtime.agent.session_scope().is_some() && session_scope.is_none() {
        warn!(
            session = %session_id,
            workspace = %session_runtime.workspace_root.display(),
            "skill action skipped a mismatched SessionScope"
        );
    }
    let approval_requester = ui_context.map(|ui_context| {
        Arc::new(UiProtocolApprovalRequester {
            ws: Arc::new(ui_context.ws),
            ledger: Arc::clone(ledger),
            contracts: ui_context.contracts,
            state: Arc::clone(state),
            // #1842(b) — the peers root of the RESOLVED runtime profile.
            peers_root: session_runtime.profile.data_dir.join("peers"),
            session_id: session_id.clone(),
            turn_id: TurnId::new(),
            features: ui_context.features,
            mcp_text: None,
        }) as Arc<dyn octos_agent::ToolApprovalRequester>
    });
    SkillActionExecutionContext {
        tool_context: octos_agent::tools::ToolContext {
            tool_id: action_id.to_owned(),
            session_scope,
            ..octos_agent::tools::ToolContext::zero()
        },
        approval_requester,
    }
}

fn skill_job_supervisor(
    state: &AppState,
    ledger: &Arc<UiProtocolLedger>,
    session_runtime: &crate::runtime::SessionRuntime,
    session_id: &SessionKey,
) -> Result<Arc<octos_agent::TaskSupervisor>, RpcError> {
    let profile_id = &session_runtime.profile.profile_id;
    let supervisor = session_runtime.tools.supervisor();
    // #2055 review round 2 (hole d) — background skill actions
    // register on THIS cached supervisor, not the per-turn snapshot
    // the turn path wires, so give it the goal-task-row observer
    // pair here (resolve-at-callback; idempotent re-install).
    wire_goal_task_row_observers_for_cached_supervisor(
        &supervisor,
        session_id,
        profile_id,
        &session_runtime.profile.data_dir,
    );
    install_skill_action_job_projection_listener(&supervisor, profile_id, session_id, ledger);
    enable_peer_task_persistence(
        &supervisor,
        ui_protocol_task_output::task_state_path(&session_runtime.sessions_root, session_id),
        &session_runtime.profile.data_dir.join("peers"),
        profile_id,
        &session_id.0,
    )
    .map_err(|error| {
        RpcError::internal_error(format!(
            "failed to enable skill action task persistence: {error}"
        ))
    })?;
    if let Some(store) = state.task_query_store.as_ref() {
        store.register(session_id, &supervisor, &session_runtime.sessions_root);
    }
    Ok(supervisor)
}

pub(super) fn skill_action_job_record_to_value(
    job: SkillActionJobRecord,
) -> Result<Value, RpcError> {
    serde_json::to_value(job).map_err(|error| {
        RpcError::internal_error(format!("failed to serialize skill action job: {error}"))
    })
}

/// Resolve resource storage without bootstrapping a model. A dynamically
/// loaded or reloaded runtime takes precedence over the startup map.
pub(super) fn resolve_profile_data_dir(
    state: &AppState,
    active_profile_id: Option<&str>,
) -> Result<(String, PathBuf), RpcError> {
    let profile_id = active_profile_id.unwrap_or(MAIN_PROFILE_ID).to_owned();
    if crate::runtime::host_scope::profile().is_some_and(|id| id != profile_id) {
        return Err(RpcError::permission_denied(
            "profile is outside the host scope",
        ));
    }
    if let Some(runtime) = resolve_session_profile_runtime(state, Some(&profile_id)) {
        return Ok((profile_id, runtime.data_dir.clone()));
    }
    if crate::runtime::host_scope::active() {
        return Err(runtime_unavailable_error(
            "host-scoped profile is unavailable".to_owned(),
        ));
    }
    let store = profile_store(state)?;
    let profile = store
        .get(&profile_id)
        .map_err(|error| runtime_unavailable_error(format!("failed to read profile: {error}")))?
        .ok_or_else(|| profile_unresolved_error(&profile_id))?;
    Ok((profile_id, store.resolve_data_dir(&profile)))
}

fn skill_action_sessions_root(
    state: &AppState,
    runtime: Option<&crate::runtime::ProfileRuntime>,
    profile: &str,
    data_dir: &std::path::Path,
    hint: Option<&std::path::Path>,
) -> PathBuf {
    if let Some(runtime) = runtime {
        crate::runtime::session::resolve_sessions_root_from_hint(
            runtime,
            hint,
            state.session_cache.sessions_in_cwd(),
        )
    } else {
        crate::runtime::session::persisted_sessions_root(
            profile,
            data_dir,
            hint,
            state.session_cache.sessions_in_cwd(),
        )
    }
}

pub(super) async fn load_skill_action_job_view(
    state: &Arc<AppState>,
    ledger: &Arc<UiProtocolLedger>,
    session_id: &SessionKey,
    active_profile_id: Option<&str>,
) -> Result<(String, Vec<SkillActionJobRecord>), RpcError> {
    match session_runtime_with_effective_permissions(state, session_id, active_profile_id).await {
        Ok(runtime) => {
            let profile_id = runtime.profile.profile_id.clone();
            let supervisor = skill_job_supervisor(state, ledger, &runtime, session_id)?;
            let tasks = supervisor.task_status_snapshot().map_err(|error| {
                RpcError::internal_error(format!("failed to read skill action tasks: {error}"))
            })?;
            let jobs = project_skill_action_jobs(tasks, &profile_id, session_id);
            Ok((profile_id, jobs))
        }
        Err(_) => {
            let (profile_id, store_root) = resolve_profile_data_dir(state, active_profile_id)?;
            // #2056 round 3 (R4) — `store_root` IS the profile data dir, so the
            // throwaway supervisor inside can wire the goal-task-row observers
            // and reconcile like every other restore path.
            let hint = session_workspace_root_for_profile(
                state.server_runtime(),
                Some(&profile_id),
                session_id,
            );
            let root = skill_action_sessions_root(
                state,
                resolve_session_profile_runtime(state, Some(&profile_id)).as_deref(),
                &profile_id,
                &store_root,
                hint.as_deref(),
            );
            let jobs = load_skill_action_jobs(&root, &store_root, &profile_id, session_id)
                .map_err(|error| {
                    RpcError::internal_error(format!(
                        "failed to restore skill action tasks: {error}"
                    ))
                })?;
            Ok((profile_id, jobs))
        }
    }
}

pub(super) async fn raw_skill_action_job_list(
    state: &Arc<AppState>,
    ledger: &Arc<UiProtocolLedger>,
    request: &RpcRequest<Value>,
    connection_profile_id: Option<&str>,
) -> Result<Value, RpcError> {
    let params: RawSkillActionJobListParams = parse_raw_params(request)?;
    let Some(session_id) = params.session_id else {
        return Err(RpcError::invalid_params("session_id is required"));
    };
    let active_profile_id = validate_session_scope(
        state.server_runtime(),
        &session_id,
        params.profile_id.as_deref(),
        connection_profile_id,
    )?;
    let (profile_id, jobs) =
        load_skill_action_job_view(state, ledger, &session_id, active_profile_id.as_deref())
            .await?;
    let mut jobs = visible_skill_action_jobs(jobs, params.include_history);
    if let Some(batch_id) = params
        .batch_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        jobs.retain(|job| job.batch_id == batch_id);
    }
    if let Some(action_id) = params
        .action_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        jobs.retain(|job| job.action_id == action_id);
    }
    let jobs = jobs
        .into_iter()
        .map(skill_action_job_record_to_value)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(json!({
        "profile_id": profile_id,
        "session_id": session_id,
        "count": jobs.len(),
        "jobs": jobs,
    }))
}

pub(super) async fn raw_skill_action_job_read(
    state: &Arc<AppState>,
    ledger: &Arc<UiProtocolLedger>,
    request: &RpcRequest<Value>,
    connection_profile_id: Option<&str>,
) -> Result<Value, RpcError> {
    let params: RawSkillActionJobReadParams = parse_raw_params(request)?;
    let active_profile_id = validate_session_scope(
        state.server_runtime(),
        &params.session_id,
        params.profile_id.as_deref(),
        connection_profile_id,
    )?;
    let (_profile_id, jobs) = load_skill_action_job_view(
        state,
        ledger,
        &params.session_id,
        active_profile_id.as_deref(),
    )
    .await?;
    let Some(job) = jobs.into_iter().find(|job| job.job_id == params.job_id) else {
        return Err(skill_action_job_missing(&params.job_id));
    };
    Ok(json!({
        "job": skill_action_job_record_to_value(job)?,
    }))
}

fn skill_action_job_missing(id: &str) -> RpcError {
    RpcError::invalid_params(format!("skill action job '{id}' was not found"))
        .with_data(json!({ "kind": "skill_action_job_not_found", "job_id": id }))
}

pub(super) async fn raw_skill_action_job_dismiss(
    state: &Arc<AppState>,
    ledger: &Arc<UiProtocolLedger>,
    request: &RpcRequest<Value>,
    connection_profile_id: Option<&str>,
) -> Result<Value, RpcError> {
    let params: RawSkillActionJobReadParams = parse_raw_params(request)?;
    let session = &params.session_id;
    let profile = validate_session_scope(
        state.server_runtime(),
        session,
        params.profile_id.as_deref(),
        connection_profile_id,
    )?;
    // An audit edit needs the same store as the job, but must not start a
    // model or run the orphan sweep (a parked worker is still recoverable).
    let (profile, profile_root) = resolve_profile_data_dir(state, profile.as_deref())?;
    let hint = session_workspace_root_for_profile(state.server_runtime(), Some(&profile), session);
    let runtime = resolve_session_profile_runtime(state, Some(&profile));
    let root = skill_action_sessions_root(
        state,
        runtime.as_deref(),
        &profile,
        &profile_root,
        hint.as_deref(),
    );
    let live = match runtime {
        Some(runtime) => {
            state
                .session_cache
                .get_cached_with_hint(&runtime, session.clone(), hint)
                .await
        }
        None => None,
    };
    let supervisor = live.map_or_else(
        || Arc::new(octos_agent::TaskSupervisor::new()),
        |runtime| runtime.tools.supervisor(),
    );
    install_skill_action_job_projection_listener(&supervisor, &profile, session, ledger);
    let path = ui_protocol_task_output::task_state_path(&root, session);
    let job = dismiss_skill_action_job(&supervisor, &path, &params.job_id, &profile, session)
        .map_err(|error| match error {
            DismissError::Missing => skill_action_job_missing(&params.job_id),
            DismissError::NotTerminal => {
                RpcError::invalid_request("only terminal skill action jobs may be dismissed")
                    .with_data(
                        json!({"kind":"skill_action_job_not_terminal","job_id":params.job_id}),
                    )
            }
            DismissError::Store(error) => RpcError::internal_error(format!(
                "failed to persist skill action dismissal: {error}"
            )),
        })?;
    Ok(json!({ "job": skill_action_job_record_to_value(job)? }))
}

fn retry_input(
    task: &octos_agent::BackgroundTask,
    meta: &SkillActionProjectionMetadata,
    action: &octos_agent::plugins::SkillActionDef,
    workspace: &Path,
) -> Result<Value, RpcError> {
    use octos_agent::plugins::{SkillActionFileMaterialization as Mode, SkillActionInputMode};
    use octos_bus::file_handle::{
        ToolPathScope, resolve_tool_path, resolve_upload_reference, upload_owned_by_tenant,
    };

    let mismatch =
        || RpcError::invalid_request("stored job input no longer matches the action binding");
    let input = task
        .tool_input
        .as_ref()
        .filter(|v| v.is_object())
        .ok_or_else(mismatch)?;
    match (
        action.binding.input_mode(),
        &meta.input_path,
        &meta.materialized_path,
    ) {
        (SkillActionInputMode::Single, None, None) => {
            validate_action_arguments(&action.input_schema, input)?
        }
        (SkillActionInputMode::FileEach, Some(raw), Some(path)) => {
            let field = action.binding.file_argument().unwrap_or("path");
            let mut arguments = input.as_object().ok_or_else(mismatch)?.clone();
            if arguments.remove(field).as_ref().and_then(Value::as_str) != Some(path.as_str())
                || arguments.contains_key("paths")
            {
                return Err(mismatch());
            }
            arguments.insert("paths".into(), json!([raw]));
            validate_action_arguments(&action.input_schema, &Value::Object(arguments))?;
            // Recheck the stored destination in today's workspace/tenant. Do not
            // rematerialize an upload or substitute its original name for tool_input.
            match action.binding.file_materialization() {
                Mode::Raw if raw != path => return Err(mismatch()),
                Mode::Raw => {}
                Mode::TurnMedia if let Some(upload) = resolve_upload_reference(path) => {
                    if !upload_owned_by_tenant(&upload, Some(&meta.profile_id)) {
                        return Err(mismatch());
                    }
                }
                Mode::TurnMedia if raw == path => {}
                Mode::TurnMedia | Mode::WorkspaceRelative => {
                    let resolved =
                        resolve_tool_path(workspace, None, path).map_err(|_| mismatch())?;
                    let root = workspace.canonicalize().map_err(|_| mismatch())?;
                    let file = resolved.absolute.canonicalize().map_err(|_| mismatch())?;
                    if resolved.scope != ToolPathScope::Workspace
                        || !file.starts_with(root)
                        || !file.is_file()
                    {
                        return Err(mismatch());
                    }
                }
            }
        }
        _ => return Err(mismatch()),
    }
    Ok(input.clone())
}

pub(super) async fn raw_skill_action_job_retry(
    state: &Arc<AppState>,
    ledger: &Arc<UiProtocolLedger>,
    request: &RpcRequest<Value>,
    connection_profile_id: Option<&str>,
    ui: SkillActionInvokeUiContext,
) -> Result<Value, RpcError> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Params {
        session_id: SessionKey,
        job_id: String,
        profile_id: Option<String>,
    }
    let params: Params = parse_raw_params(request)?;
    let session = &params.session_id;
    let profile = validate_session_scope(
        state.server_runtime(),
        session,
        params.profile_id.as_deref(),
        connection_profile_id,
    )?;
    let profile_name = profile.as_deref().unwrap_or(MAIN_PROFILE_ID);
    // Serialize competing retries with skill install/removal until a worker owns
    // the committed successor. All awaits precede registration and dispatch.
    let _mutation = state.profile_skill_mutation_locks.lock(profile_name).await;
    let permissions = state.session_cache.watch_session_generation(session);
    let runtime =
        session_runtime_with_effective_permissions(state, session, profile.as_deref()).await?;
    let profile_name = runtime.profile.profile_id.as_str();
    let path = ui_protocol_task_output::task_state_path(&runtime.sessions_root, session);
    let supervisor = runtime.tools.supervisor();
    let read = |id: &str| {
        supervisor
            .update_persisted_projection(&path, id, |_| Ok::<_, std::io::Error>(None))
            .map_err(|e| RpcError::internal_error(format!("failed to read skill action task: {e}")))
    };
    let scoped = |task: &octos_agent::BackgroundTask| {
        SkillActionProjectionMetadata::from_task(task).filter(|m| {
            m.profile_id == profile_name
                && &m.session_id == session
                && task.session_key.as_deref() == Some(&session.0)
        })
    };
    let parent = read(&params.job_id)?.ok_or_else(|| skill_action_job_missing(&params.job_id))?;
    let mut meta = scoped(&parent).ok_or_else(|| skill_action_job_missing(&params.job_id))?;
    if !matches!(
        project_skill_action_job(&parent).map(|j| j.status),
        Some(crate::api::skill_action_jobs::SkillActionJobStatus::Failed)
    ) {
        return Err(RpcError::invalid_request(
            "only failed skill action jobs can be retried",
        ));
    }
    let records =
        trusted_skill_action_records(&runtime.profile.skill_actions, &runtime.tools, None, &[]);
    let record = records
        .iter()
        .find(|r| r.skill_id == meta.skill_id && r.action.id == meta.action_id)
        .filter(|r| {
            r.action.execution == octos_agent::plugins::SkillActionExecution::Background
                && r.action.checkpoint_version.is_none()
                && r.action.binding.tool_name() == Some(parent.tool_name.as_str())
                && skill_action_record_is_trusted(r, &runtime.tools)
        })
        .ok_or_else(|| {
            RpcError::permission_denied("original skill action or tool binding is unavailable")
        })?;
    let mut context =
        skill_execution_context(state, ledger, &runtime, session, &meta.action_id, Some(ui));
    if !runtime.permissions.file_access.allows_write() {
        return Err(RpcError::permission_denied(
            "Background execution is unavailable in this session",
        ));
    }
    if runtime
        .profile
        .tool_policy
        .as_ref()
        .is_some_and(|p| !p.is_allowed(&parent.tool_name))
    {
        return Err(RpcError::permission_denied(
            "tool is denied by the current profile",
        ));
    }
    if let Some(profile) = runtime.agent.profile() {
        context.tool_context.permissions =
            octos_agent::tools::ToolPermissions::from_profile(&profile);
    }
    if runtime.agent.session_scope().is_some() && context.tool_context.session_scope.is_none() {
        return Err(RpcError::permission_denied(
            "job is outside the current workspace",
        ));
    }
    let args = retry_input(&parent, &meta, &record.action, &runtime.workspace_root)?;
    let tool = runtime
        .tools
        .validate_direct_call(&context.tool_context, &parent.tool_name, &args)
        .map_err(|e| RpcError::permission_denied(e.to_string()))?;
    if !tool.is_available()
        || tool
            .as_any()
            .downcast_ref::<octos_agent::plugins::PluginTool>()
            .is_none_or(|p| p.approval_denied())
    {
        return Err(RpcError::permission_denied(
            "tool is unavailable under current permissions",
        ));
    }
    validate_action_arguments(&tool.input_schema(), &args)?;
    if permissions.has_changed().unwrap_or(true) {
        return Err(RpcError::permission_denied("session permissions changed"));
    }
    let attempt = meta
        .attempt
        .checked_add(1)
        .ok_or_else(|| RpcError::invalid_request("job attempt exhausted"))?;
    let supervisor = skill_job_supervisor(state, ledger, &runtime, session)?;
    if let Some(id) = &meta.superseded_by
        && let Some(child) = read(id)?
    {
        let linked = scoped(&child).filter(|m| {
            m.retry_of.as_deref() == Some(&parent.id)
                && m.attempt == attempt
                && m.skill_id == meta.skill_id
                && m.action_id == meta.action_id
        });
        if linked.is_none() {
            return Err(RpcError::invalid_request(
                "inconsistent skill action successor",
            ));
        }
        return Ok(json!({"job": project_skill_action_job(&child)}));
    }
    let permit = reserve_skill_action_batch(state.server_runtime())?;
    let id = meta
        .superseded_by
        .take()
        .unwrap_or_else(|| TaskId::new().to_string());
    meta.retry_of = Some(parent.id.clone());
    meta.attempt = attempt;
    meta.result = None;
    meta.dismissed_at = None;
    supervisor
        .register_projected_successor(&path, &parent, &id, meta.into_value(), |latest| {
            let old = scoped(latest).ok_or_else(|| std::io::Error::other("job scope changed"))?;
            if latest.status != parent.status
                || latest.tool_input != parent.tool_input
                || latest.tool_name != parent.tool_name
                || old.skill_id != record.skill_id
                || old.action_id != record.action.id
                || old.superseded_by.as_ref().is_some_and(|other| other != &id)
                || permissions.has_changed().unwrap_or(true)
            {
                return Err(std::io::Error::other("job binding or permissions changed"));
            }
            let mut value = latest
                .projection_metadata
                .clone()
                .ok_or_else(|| std::io::Error::other("missing job metadata"))?;
            value["superseded_by"] = json!(id);
            Ok(value)
        })
        .map_err(|e| {
            RpcError::internal_error(format!("could not register skill action retry: {e}"))
        })?;
    let job = supervisor
        .get_task(&id)
        .and_then(|task| project_skill_action_job(&task))
        .ok_or_else(|| skill_action_job_missing(&id))?;
    let class = runtime.tools.concurrency_class(&parent.tool_name);
    let queued = QueuedSkillActionJob {
        tool: parent.tool_name,
        args,
        workspace_root: runtime.workspace_root.clone(),
        execution_context: context,
        _terminal_guard: octos_agent::TaskTerminalGuard::new(supervisor, id.clone()),
        task_id: id,
    };
    tokio::spawn(run_background_skill_action_batch(
        state.server_runtime().clone(),
        runtime.tools.clone(),
        vec![queued],
        permissions,
        class,
        permit,
    ));
    Ok(json!({"job": job}))
}

pub(super) async fn raw_profile_skills_registry_search(
    state: &Arc<AppState>,
    request: &RpcRequest<Value>,
    connection_profile_id: Option<&str>,
) -> Result<Value, RpcError> {
    let params: RawProfileSkillsRegistrySearchParams = parse_raw_params(request)?;
    let profile_id = raw_profile_skill_profile_id(params.profile_id, connection_profile_id)?;
    let skills_dir = raw_profile_skills_dir(state, &profile_id)?;
    let installed = octos_services::skills_manager::list_skills(&skills_dir)
        .map_err(|err| RpcError::internal_error(format!("failed to list skills: {err}")))?;
    let installed_names: HashSet<String> = installed.into_iter().map(|skill| skill.name).collect();
    let q = params.q;
    let packages = tokio::task::spawn_blocking(move || {
        octos_services::skills_manager::search_registry(q.as_deref(), None)
    })
    .await
    .map_err(|err| RpcError::internal_error(format!("registry search join error: {err}")))?
    .map_err(|err| RpcError::internal_error(format!("failed to search skill registry: {err}")))?;

    let packages = packages
        .into_iter()
        .map(|package| {
            let mut installed_skills = package
                .skills
                .iter()
                .filter(|skill| installed_names.contains(*skill))
                .cloned()
                .collect::<Vec<_>>();
            if installed_skills.is_empty() && installed_names.contains(&package.name) {
                installed_skills.push(package.name.clone());
            }
            let mut value = serde_json::to_value(package).map_err(|err| {
                RpcError::internal_error(format!("failed to encode registry package: {err}"))
            })?;
            if let Some(object) = value.as_object_mut() {
                object.insert(
                    "installed".into(),
                    Value::Bool(!installed_skills.is_empty()),
                );
                object.insert("installed_skills".into(), json!(installed_skills));
            }
            Ok(value)
        })
        .collect::<Result<Vec<_>, RpcError>>()?;

    Ok(json!({
        "profile_id": profile_id,
        // T-0563: report the Core host platform using the SAME `platform_key()`
        // `install_reviewed` validates against, so the web can build a legal
        // install request for source-only or multi-platform packages without
        // guessing from the browser.
        "server_platform": octos_services::skills_manager::platform_key(),
        "packages": packages,
    }))
}

pub(super) async fn raw_profile_skills_install(
    state: &Arc<AppState>,
    request: &RpcRequest<Value>,
    connection_profile_id: Option<&str>,
) -> Result<Value, RpcError> {
    let params: RawProfileSkillsInstallParams = parse_raw_params(request)?;
    let profile_id = raw_profile_skill_profile_id(params.profile_id, connection_profile_id)?;
    // Keep disk mutation, plugin rebuild/publication, and session eviction in
    // one per-profile critical section so an older rebuild cannot publish last.
    let _mutation_guard = state.profile_skill_mutation_locks.lock(&profile_id).await;
    let skills_dir = raw_profile_skills_dir(state, &profile_id)?;
    let repo =
        nonempty(Some(params.repo)).ok_or_else(|| RpcError::invalid_params("repo is required"))?;
    let branch = nonempty(params.branch).unwrap_or_else(|| "main".into());
    let force = params.force;
    let result = tokio::task::spawn_blocking(move || {
        octos_services::skills_manager::install_skill(&skills_dir, &repo, force, &branch)
    })
    .await
    .map_err(|err| RpcError::internal_error(format!("skill install join error: {err}")))?
    .map_err(|err| RpcError::invalid_params(format!("failed to install skill: {err}")))?;
    if !result.installed.is_empty() {
        rebuild_profile_runtime_after_skill_mutation(state, &profile_id).await?;
    }
    Ok(json!({
        "profile_id": profile_id,
        "ok": true,
        "installed": result.installed,
        "skipped": result.skipped,
        "deps_installed": result.deps_installed,
    }))
}

/// UPCR-2026-R48CB467B `profile/skills/install_reviewed`: install exactly
/// the reviewed object (pinned commit + bound artifact digest/signature).
/// The registry is re-fetched and every expected value re-checked BEFORE
/// any download or disk publish; the publish is an atomic rename with the
/// previous install preserved until the runtime rebuild confirms — a rebuild
/// failure rolls the disk state back and reports an error, so the receipt
/// never falsely claims success. The call is synchronous and one-shot: a
/// timed-out or unknown result is never replayed server-side, and a removed
/// skill is only ever restored by a fresh explicit request.
pub(super) async fn raw_profile_skills_install_reviewed(
    state: &Arc<AppState>,
    request: &RpcRequest<Value>,
    connection_profile_id: Option<&str>,
) -> Result<Value, RpcError> {
    let params: RawProfileSkillsInstallReviewedParams = parse_raw_params(request)?;
    let profile_id = raw_profile_skill_profile_id(params.profile_id, connection_profile_id)?;
    // Same per-profile critical section as the legacy install: disk
    // mutation, runtime rebuild and rollback must not interleave.
    let _mutation_guard = state.profile_skill_mutation_locks.lock(&profile_id).await;
    let skills_dir = raw_profile_skills_dir(state, &profile_id)?;
    let install_request = octos_services::skills_manager::ReviewedInstallRequest {
        package: params.package,
        repo: params.repo,
        source_commit: params.source_commit,
        reviewed_at: params.reviewed_at,
        platform: params.platform,
        artifact: params.artifact.map(|artifact| {
            octos_services::skills_manager::ReviewedArtifactExpectation {
                sha256: artifact.sha256,
                signature: artifact.signature,
            }
        }),
        force: params.force,
    };
    let skills_dir_for_install = skills_dir.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        octos_services::skills_manager::install_reviewed_skill(
            &skills_dir_for_install,
            &install_request,
        )
    })
    .await
    .map_err(|err| RpcError::internal_error(format!("reviewed skill install join error: {err}")))?
    .map_err(|err| {
        let kind = err
            .downcast_ref::<octos_services::skills_manager::ReviewedInstallError>()
            .map(|typed| typed.kind)
            .unwrap_or("reviewed_install_failed");
        RpcError::invalid_params(format!("failed to install the reviewed skill: {err:#}"))
            .with_data(json!({ "kind": kind }))
    })?;
    let receipt = outcome.receipt.clone();
    let installed = outcome.installed.clone();
    if !installed.is_empty() {
        if let Err(error) = rebuild_profile_runtime_after_skill_mutation(state, &profile_id).await {
            // Roll the disk state back: the receipt must never report a
            // success the runtime cannot serve.
            let skills_dir_for_rollback = skills_dir.clone();
            let backup = outcome.backup_dir.clone();
            let skill_name = installed[0].clone();
            let rollback = tokio::task::spawn_blocking(move || {
                octos_services::skills_manager::rollback_reviewed_install(
                    &skills_dir_for_rollback,
                    &skill_name,
                    backup.as_deref(),
                )
            })
            .await;
            let rolled_back = matches!(rollback, Ok(Ok(())));
            let mut data = json!({
                "kind": "reviewed_install_rebuild_failed",
                "rolled_back": rolled_back,
            });
            if !rolled_back {
                data["rollback_error"] = Value::String(format!("{rollback:?}"));
            }
            let mut error = error;
            error.message = format!(
                "reviewed skill install rolled back after the runtime rebuild failed: {}",
                error.message
            );
            error.data = Some(data);
            return Err(error);
        }
        octos_services::skills_manager::commit_reviewed_install_backup(
            outcome.backup_dir.as_deref(),
        )
        .map_err(|err| {
            RpcError::internal_error(format!(
                "failed to clean up the replaced install backup: {err:#}"
            ))
        })?;
    }
    Ok(json!({
        "profile_id": profile_id,
        "ok": true,
        "installed": installed,
        "package": receipt.package,
        "repo": receipt.repo,
        "source_commit": receipt.source_commit,
        "reviewed_at": receipt.reviewed_at,
        "platform": receipt.platform,
        "artifact_sha256": receipt.artifact_sha256,
        "artifact_bytes": receipt.artifact_bytes,
    }))
}

pub(super) async fn raw_profile_skills_remove(
    state: &Arc<AppState>,
    request: &RpcRequest<Value>,
    connection_profile_id: Option<&str>,
) -> Result<Value, RpcError> {
    let params: RawProfileSkillsRemoveParams = parse_raw_params(request)?;
    let profile_id = raw_profile_skill_profile_id(params.profile_id, connection_profile_id)?;
    // See install: the guard spans the full mutation-to-publication sequence.
    let _mutation_guard = state.profile_skill_mutation_locks.lock(&profile_id).await;
    let skills_dir = raw_profile_skills_dir(state, &profile_id)?;
    let name =
        nonempty(Some(params.name)).ok_or_else(|| RpcError::invalid_params("name is required"))?;
    let removed = name.clone();
    tokio::task::spawn_blocking(move || {
        octos_services::skills_manager::remove_skill(&skills_dir, &name)
    })
    .await
    .map_err(|err| RpcError::internal_error(format!("skill remove join error: {err}")))?
    .map_err(|err| RpcError::invalid_params(format!("failed to remove skill: {err}")))?;
    rebuild_profile_runtime_after_skill_mutation(state, &profile_id).await?;
    Ok(json!({
        "profile_id": profile_id,
        "ok": true,
        "removed": removed,
        "message": format!("Removed skill: {removed}"),
    }))
}

/// `profile/llm/select` — promote one CONFIGURED model (the primary or any
/// fallback) to be the ACTIVE primary. The demoted primary becomes a fallback,
/// so switching back and forth never loses a configuration. Persisted to the
/// profile store, and the profile's cached runtimes are evicted so the very
/// next turn runs on the newly selected model — no restart.
pub(super) async fn raw_profile_llm_select(
    state: &Arc<AppState>,
    request: &RpcRequest<Value>,
    connection_profile_id: Option<&str>,
) -> Result<Value, RpcError> {
    let params: RawProfileLlmSelectParams = parse_raw_params(request)?;
    let profile_id = raw_scoped_llm_profile_id(
        params.profile_id.clone(),
        params.session_id.as_ref(),
        connection_profile_id,
    )?;
    let model_id = nonempty(params.model_id)
        .ok_or_else(|| RpcError::invalid_params("model_id is required"))?;
    let family_id = nonempty(params.family_id);
    let route_id = nonempty(params.route_id);

    let store = profile_store(state)?;
    let mut profile = store
        .get(&profile_id)
        .map_err(|err| RpcError::internal_error(format!("failed to read profile: {err}")))?
        .ok_or_else(|| RpcError::not_found("profile", profile_id.clone()))?;

    let mut llm = profile.config.llm.take().unwrap_or_default();
    let matches_family_model = |selection: &crate::profiles::LlmModelSelectionConfig| {
        selection.model_id.as_deref() == Some(model_id.as_str())
            && family_id
                .as_deref()
                .is_none_or(|family| selection.family_id.as_deref() == Some(family))
    };
    let matches_route = |selection: &crate::profiles::LlmModelSelectionConfig| {
        route_id.as_deref().is_none_or(|route| {
            selection
                .route
                .as_ref()
                .and_then(|selection_route| selection_route.route_id.as_deref())
                == Some(route)
        })
    };
    let matches_exact = |selection: &crate::profiles::LlmModelSelectionConfig| {
        matches_family_model(selection) && matches_route(selection)
    };
    // The route is a REAL discriminator: the same family/model can be
    // configured on two routes with different endpoints and credentials.
    // An exact route match always wins; the TUI's synthetic default
    // ("official" when a configured entry carries no route) may fall back
    // to a family/model match ONLY when that match is unambiguous.
    let route_is_synthetic_default = route_id.as_deref() == Some("official");
    let exact_primary = llm.primary.as_ref().is_some_and(matches_exact);
    let exact_fallback = llm.fallbacks.iter().position(matches_exact);
    let target = if exact_primary {
        None
    } else if let Some(index) = exact_fallback {
        Some(index)
    } else if route_is_synthetic_default {
        let primary_matches = llm.primary.as_ref().is_some_and(matches_family_model);
        let fallback_matches = llm
            .fallbacks
            .iter()
            .enumerate()
            .filter(|(_, selection)| matches_family_model(selection))
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        match (primary_matches, fallback_matches.as_slice()) {
            (true, []) => None,
            (false, [index]) => Some(*index),
            (false, []) => {
                profile.config.llm = Some(llm);
                return Err(RpcError::not_found(
                    "configured model",
                    format!(
                        "{model_id} (not configured on profile '{profile_id}' — save it \
                         first via profile/llm/upsert / the onboarding provider step)"
                    ),
                ));
            }
            _ => {
                profile.config.llm = Some(llm);
                return Err(RpcError::invalid_params(format!(
                    "model '{model_id}' is configured on multiple routes — pass the \
                     route_id to disambiguate"
                )));
            }
        }
    } else {
        profile.config.llm = Some(llm);
        return Err(RpcError::not_found(
            "configured model",
            format!(
                "{model_id} (not configured on profile '{profile_id}' — save it first \
                 via profile/llm/upsert / the onboarding provider step)"
            ),
        ));
    };
    let already_primary = target.is_none();
    // Never persist a selection the runtime cannot activate: the eviction
    // below would silently keep the CURRENT provider chain for live sessions
    // (ensure fails with a warn) while the next `session/open` fails
    // bootstrap outright — a keyless primary bricks the profile until the
    // file is hand-edited. Reject up front, naming the missing key. The
    // idempotent re-select of a keyless primary rejects too: that state
    // needs the key (or a different selection), not an "applied" echo.
    {
        let target_selection = match target {
            Some(index) => &llm.fallbacks[index],
            None => llm
                .primary
                .as_ref()
                .expect("already_primary implies a matched primary"),
        };
        if let Err(error) = llm_selection_activation_error(&profile, target_selection) {
            profile.config.llm = Some(llm);
            return Err(error);
        }
    }
    let mut applied = already_primary;
    if !already_primary {
        let Some(index) = target else {
            unreachable!("already_primary guarantees a fallback target index");
        };
        let promoted = llm.fallbacks.remove(index);
        if let Some(demoted) = llm.primary.take() {
            upsert_llm_fallback(&mut llm.fallbacks, demoted);
        }
        llm.primary = Some(promoted);
        applied = true;
    }
    profile.config.llm = Some(llm);

    // The switch must take effect on the NEXT turn, not the next restart:
    // cached SessionRuntimes embed the old provider chain and the dynamic
    // ProfileRuntime caches forever, so run the SAME post-commit transition
    // as upsert/delete (#2164) — evict both caches (generation-guarded) and
    // rebuild. `applied` stays persistence-only; the runtime disposition is
    // stamped onto the result separately.
    let transition = if !already_primary {
        profile.updated_at = Utc::now();
        store
            .save_with_merge(&mut profile)
            .map_err(|err| RpcError::internal_error(format!("failed to save profile: {err}")))?;
        Some(
            commit_profile_llm_runtime_transition(
                state,
                &profile_id,
                Some(profile.updated_at.to_rfc3339()),
            )
            .await,
        )
    } else {
        None
    };

    let session_id = params
        .session_id
        .unwrap_or_else(|| SessionKey::with_profile_topic(&profile_id, "local", "tui", "coding"));
    let refreshed = store.get(&profile_id).ok().flatten().unwrap_or(profile);
    let models = model_list_result(state, session_id.clone(), &profile_id, Some(&refreshed));
    let selected = models
        .get("models")
        .and_then(Value::as_array)
        .and_then(|models| {
            models
                .iter()
                .find(|model| model.get("selected") == Some(&Value::Bool(true)))
                .cloned()
        })
        .unwrap_or_else(|| json!({ "model": model_id, "selected": true }));
    let mut result = json!({
        "session_id": session_id,
        "selected": selected,
        "applied": applied,
        "runtime_policy_stamp": runtime_policy_stamp_for_profile(
            state,
            &profile_id,
            Some(&session_id),
            Some(&refreshed),
        )?,
    });
    stamp_profile_llm_runtime_transition(
        &mut result,
        transition
            .as_ref()
            .unwrap_or(&ProfileLlmRuntimeTransition::unchanged()),
    );
    Ok(result)
}

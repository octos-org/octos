//! UPCR-2026-R94F8B0DC. The manifest producer owns its continuation data.
use super::*;
use octos_core::ui_protocol::background_runs as wire;
use octos_store::background_runs::{
    AttemptOutcome, BackgroundRun, BackgroundRuns, ProducedFile, ResumeRun, RunProducer,
};
pub(super) use wire::{FEATURE, METHODS};

pub(super) fn enabled(features: ConnectionUiFeatures) -> bool {
    features.background_runs
        && features.workspace_session_refs_v1
        && features.notification_access
        && !features.stdio_transport
}

pub(super) fn advertise(features: ConnectionUiFeatures, capabilities: &mut UiProtocolCapabilities) {
    if enabled(features) {
        capabilities.supported_features.push(FEATURE.into());
        capabilities
            .supported_methods
            .extend(METHODS.map(str::to_owned));
    }
}

fn process_id() -> uuid::Uuid {
    static PROCESS_ID: OnceLock<uuid::Uuid> = OnceLock::new();
    *PROCESS_ID.get_or_init(uuid::Uuid::new_v4)
}

fn not_found() -> RpcError {
    RpcError::new(
        octos_core::ui_protocol::rpc_error_codes::RESOURCE_NOT_FOUND,
        "Background run not found",
    )
    .with_data(json!({"kind": "background_run_not_found"}))
}

fn storage_error(error: eyre::Report) -> RpcError {
    tracing::error!(%error, "background run store failed");
    RpcError::internal_error("Background run storage unavailable")
}

struct Scope {
    profile: String,
    data_dir: PathBuf,
    session: SessionKey,
    workspace: Option<PathBuf>,
    principal: String,
}

impl Scope {
    fn resolve(
        state: &AppState,
        identity: &AuthIdentity,
        connection_profile: Option<&str>,
        session_ref: &str,
    ) -> Result<Self, RpcError> {
        let profile_filter = match identity {
            AuthIdentity::User { id, .. } if connection_profile.is_none_or(|scope| scope == id) => {
                Some(id.as_str())
            }
            AuthIdentity::User { .. } => return Err(not_found()),
            AuthIdentity::Admin => connection_profile,
        };
        let row =
            crate::api::workspace_registry::resolve_session_ref(state, profile_filter, session_ref)
                .map_err(|_| not_found())?;
        let profile = row.profile_id;
        let data_dir = crate::api::handlers::resolve_profile_data_dir_by_id(state, &profile)
            .map_err(|_| not_found())?;
        let (session, workspace) = crate::api::workspace_registry::notification_session(
            state,
            &data_dir,
            &profile,
            session_ref,
        )
        .ok_or_else(not_found)?;
        let principal = match identity {
            AuthIdentity::Admin => "admin".to_owned(),
            AuthIdentity::User { .. } => format!(
                "user:{}",
                crate::api::notification_events::owner_key(state, &profile)
                    .map_err(storage_error)?
            ),
        };
        Ok(Self {
            profile,
            data_dir,
            session,
            workspace,
            principal,
        })
    }

    async fn executor(
        &self,
        state: &Arc<AppState>,
    ) -> Result<Arc<crate::runtime::SessionRuntime>, RpcError> {
        let profile = ensure_session_profile_runtime(state, Some(&self.profile))
            .await?
            .ok_or_else(|| runtime_unavailable_error("Profile runtime is unavailable"))?;
        let epoch = state.session_cache.session_generation(&self.session);
        let permissions =
            effective_permissions_for_session(state, &self.session, Some(&self.profile)).await?;
        if !permissions.file_access.allows_write() {
            return Err(RpcError::permission_denied(
                "Background execution is unavailable in this session",
            ));
        }
        state
            .session_cache
            .get_or_init_with_permissions(
                &profile,
                self.session.clone(),
                self.workspace.clone(),
                permissions,
                epoch,
            )
            .await
            .map_err(storage_error)
    }
}

fn producer_record(
    runtime: &crate::runtime::SessionRuntime,
    producer: &RunProducer,
) -> Option<SkillActionRecord> {
    trusted_skill_action_records(&runtime.profile.skill_actions, &runtime.tools, None, &[])
        .into_iter()
        .find(|record| {
            record.action.checkpoint_version.as_deref() == Some(&producer.checkpoint_version)
                && format!("{}/{}", record.skill_id, record.action.id) == producer.id
        })
}

pub(super) async fn invoke(
    state: &Arc<AppState>,
    runtime: &Arc<crate::runtime::SessionRuntime>,
    record: &SkillActionRecord,
    arguments: Value,
) -> Result<Value, RpcError> {
    if !runtime.permissions.file_access.allows_write() {
        return Err(RpcError::permission_denied(
            "Background execution is unavailable in this session",
        ));
    }
    let session_ref = crate::api::workspace_registry::admitted_session_ref(
        &runtime.profile.data_dir,
        &runtime.profile.profile_id,
        &runtime.session_key,
        Some(&runtime.workspace_root),
    )
    .map_err(storage_error)?
    .ok_or_else(not_found)?;
    let prepared = prepare_skill_action_tool_invocation(
        &record.action,
        &runtime.tools,
        &runtime.workspace_root,
        Some(&runtime.profile.profile_id),
        arguments,
    )?;
    let [call] = prepared.calls.as_slice() else {
        return Err(RpcError::invalid_params(
            "A resumable action must submit one invocation",
        ));
    };
    let producer = RunProducer {
        id: format!("{}/{}", record.skill_id, record.action.id),
        checkpoint_version: record
            .action
            .checkpoint_version
            .clone()
            .ok_or_else(not_found)?,
        arguments: call.args.clone(),
    };
    let store = state
        .ui_protocol
        .background_runs
        .open(&runtime.profile.data_dir, true)
        .map_err(storage_error)?
        .ok_or_else(not_found)?;
    let permit = reserve_skill_action_batch()?;
    let run = store
        .create(&session_ref, producer, process_id())
        .map_err(storage_error)?;
    let accepted = run.snapshot.clone();
    queue_attempt(state, runtime, store, run, record.clone(), permit);
    Ok(json!({"ok": true, "execution": "background", "run": accepted}))
}

pub(super) async fn dispatch(
    state: &Arc<AppState>,
    features: ConnectionUiFeatures,
    identity: Option<&AuthIdentity>,
    connection_profile: Option<&str>,
    request: &RpcRequest<Value>,
) -> Result<Value, RpcError> {
    if !enabled(features) {
        return Err(RpcError::method_not_supported(&request.method));
    }
    let identity = identity.ok_or_else(not_found)?;
    let reference = request
        .params
        .get("session_ref")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid_params("Expected a session_ref"))?;
    let scope = Scope::resolve(state, identity, connection_profile, reference)?;
    let store = state
        .ui_protocol
        .background_runs
        .open(&scope.data_dir, false)
        .map_err(storage_error)?;

    if request.method == wire::LIST {
        let params: wire::ListParams = parse_raw_params(request)?;
        let limit = params.limit.unwrap_or(25) as usize;
        if !(1..=100).contains(&limit) {
            return Err(RpcError::invalid_params(
                "Run list limit must be between 1 and 100",
            ));
        }
        let mut rows = match store.as_deref() {
            Some(store) => store
                .list(reference, params.cursor, limit + 1)
                .map_err(storage_error)?
                .ok_or_else(not_found)?,
            None if params.cursor.is_some() => return Err(not_found()),
            None => Vec::new(),
        };
        let next_cursor = if rows.len() > limit {
            rows.pop();
            rows.last().map(|row| row.snapshot.run_id)
        } else {
            None
        };
        if let Some(store) = store.as_deref() {
            for run in &mut rows {
                refresh(state, &scope, store, run).await?;
            }
        }
        let executor = resume_executor(state, &scope, &rows).await;
        let runs = rows
            .into_iter()
            .map(|row| view(row, executor.as_deref()))
            .collect();
        return Ok(json!(wire::ListResult { runs, next_cursor }));
    }

    let params: wire::ReadParams = parse_raw_params(request)?;
    let store = store.ok_or_else(not_found)?;
    let mut run = store
        .read(reference, params.run_id)
        .map_err(storage_error)?
        .ok_or_else(not_found)?;
    refresh(state, &scope, &store, &mut run).await?;
    if request.method == wire::READ {
        let executor = resume_executor(state, &scope, std::slice::from_ref(&run)).await;
        return Ok(json!(view(run, executor.as_deref())));
    }

    let params: wire::ResumeParams = parse_raw_params(request)?;
    if params.request_id.is_empty() || params.request_id.len() > 128 {
        return Err(RpcError::invalid_params(
            "Run resume request_id must have 1–128 bytes",
        ));
    }
    let executor = scope.executor(state).await?;
    let record = producer_record(&executor, &run.producer);
    let permit = (run.snapshot.state == wire::RunState::Recoverable
        && run.snapshot.revision == params.expected_revision
        && record.is_some())
    .then(|| reserve_skill_action_batch().ok())
    .flatten();
    match store
        .resume(&params, &scope.principal, process_id(), permit.is_some())
        .map_err(storage_error)?
    {
        ResumeRun::Replay(snapshot) => Ok(json!(snapshot)),
        ResumeRun::Accepted(run) => {
            let snapshot = run.snapshot.clone();
            let (Some(record), Some(permit)) = (record, permit) else {
                return Err(RpcError::internal_error("Run dispatch was not reserved"));
            };
            queue_attempt(state, &executor, store, run, record, permit);
            Ok(json!(snapshot))
        }
        ResumeRun::Missing => Err(not_found()),
        ResumeRun::ReusedRequest => Err(conflict("request_id_conflict")),
        ResumeRun::StaleRevision => Err(conflict("run_revision_conflict")),
        ResumeRun::NotRecoverable => Err(conflict("run_not_resumable")),
    }
}

async fn resume_executor(
    state: &Arc<AppState>,
    scope: &Scope,
    runs: &[BackgroundRun],
) -> Option<Arc<crate::runtime::SessionRuntime>> {
    if runs
        .iter()
        .any(|run| run.snapshot.state == wire::RunState::Recoverable)
    {
        return scope.executor(state).await.ok();
    }
    None
}

fn conflict(kind: &str) -> RpcError {
    RpcError::invalid_params("Background run cannot accept this resume")
        .with_data(json!({"kind": kind}))
}

async fn refresh(
    state: &Arc<AppState>,
    scope: &Scope,
    store: &BackgroundRuns,
    run: &mut BackgroundRun,
) -> Result<(), RpcError> {
    if !run.pending_publications.is_empty()
        && let Ok(runtime) = scope.executor(state).await
    {
        let _ = complete_publications(&runtime, store, run)
            .await
            .map_err(storage_error)?;
        *run = store
            .read(&run.snapshot.session_ref, run.snapshot.run_id)
            .map_err(storage_error)?
            .ok_or_else(not_found)?;
    }
    if let Some(current) = store
        .recover_lost_attempt(run, process_id())
        .map_err(storage_error)?
    {
        *run = current;
    }
    Ok(())
}

fn view(
    mut run: BackgroundRun,
    executor: Option<&crate::runtime::SessionRuntime>,
) -> wire::RunSnapshot {
    run.snapshot.can_resume = run.snapshot.state == wire::RunState::Recoverable
        && executor.is_some_and(|runtime| producer_record(runtime, &run.producer).is_some());
    run.snapshot
}

#[derive(Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum ProducerResult {
    Recoverable {
        checkpoint: Value,
    },
    Succeeded {
        #[serde(default)]
        outputs: Vec<ProducedFile>,
    },
}

fn queue_attempt(
    state: &Arc<AppState>,
    runtime: &Arc<crate::runtime::SessionRuntime>,
    store: Arc<BackgroundRuns>,
    run: BackgroundRun,
    record: SkillActionRecord,
    permit: tokio::sync::OwnedSemaphorePermit,
) {
    let runtime = runtime.clone();
    let state = state.clone();
    let permissions = state
        .session_cache
        .watch_session_generation(&runtime.session_key);
    tokio::spawn(async move {
        let _permit = permit;
        if let Err(error) =
            execute_attempt(&state, &runtime, &store, &run, &record, permissions).await
        {
            let failure =
                store.finish_attempt(&run, AttemptOutcome::Failed("dispatch_failed".into()));
            tracing::warn!(%error, storage_error = ?failure.err(), run_id = %run.snapshot.run_id, "background attempt failed");
        }
    });
}

async fn execute_attempt(
    state: &Arc<AppState>,
    runtime: &crate::runtime::SessionRuntime,
    store: &BackgroundRuns,
    run: &BackgroundRun,
    record: &SkillActionRecord,
    mut permissions: tokio::sync::watch::Receiver<u64>,
) -> eyre::Result<()> {
    let tools = &runtime.tools;
    let supervisor = tools.supervisor();
    let octos_agent::plugins::SkillActionBinding::Tool { tool, .. } = &record.action.binding;
    let _exclusive = if tools.concurrency_class(tool) == octos_agent::ConcurrencyClass::Exclusive {
        Some(exclusive_skill_action_semaphore().acquire_owned().await?)
    } else {
        None
    };
    let current = effective_permissions_for_session(
        state,
        &runtime.session_key,
        Some(&runtime.profile.profile_id),
    )
    .await
    .map_err(|error| eyre::eyre!(error.message))?;
    if current != runtime.permissions || permissions.has_changed().unwrap_or(true) {
        return Err(eyre::eyre!("Background execution permissions changed"));
    }
    enable_peer_task_persistence(
        &supervisor,
        ui_protocol_task_output::task_state_path(&runtime.sessions_root, &runtime.session_key),
        &runtime.profile.data_dir.join("peers"),
        &runtime.profile.profile_id,
        &runtime.session_key.0,
    )?;
    let task_id = supervisor
        .try_register_with_input(
            tool,
            &run.reservation.to_string(),
            Some(&runtime.session_key.0),
            None,
        )
        .map_err(|error| eyre::eyre!(error.to_string()))?;
    let _worker = octos_agent::TaskTerminalGuard::new(supervisor.clone(), task_id.clone());
    let Some(active) = store.start_attempt(run, task_id.parse()?, process_id())? else {
        let _ = supervisor.cancel(&task_id);
        return Ok(());
    };
    let cancel = supervisor.cancel_token(&task_id);
    supervisor.mark_running(&task_id);
    let args = json!({
        "arguments": active.producer.arguments,
        "run_id": active.snapshot.run_id,
        "checkpoint": active.checkpoint,
    });
    let execution_context = SkillActionExecutionContext {
        tool_context: octos_agent::tools::ToolContext {
            tool_id: record.action.id.clone(),
            session_scope: runtime.agent.session_scope().cloned(),
            ..octos_agent::tools::ToolContext::zero()
        },
        approval_requester: None,
    };
    let execute =
        execute_skill_action_tool_call(&record.action.id, tool, tools, &args, &execution_context);
    let result = tokio::select! {
        biased;
        _ = cancel.cancelled() => None,
        _ = permissions.changed() => None,
        result = execute => Some(result),
    };
    let outcome = match result {
        None => AttemptOutcome::Cancelled,
        Some(Ok(result)) if result.success => {
            match serde_json::from_str::<ProducerResult>(&result.output) {
                Ok(ProducerResult::Recoverable { checkpoint }) => {
                    AttemptOutcome::Checkpoint(checkpoint)
                }
                Ok(ProducerResult::Succeeded { outputs }) if outputs.is_empty() => {
                    AttemptOutcome::Succeeded
                }
                Ok(ProducerResult::Succeeded { outputs }) => {
                    match publish_outputs(runtime, store, &active, outputs).await {
                        Ok(None) => supervisor.mark_completed(&task_id, vec![]),
                        Ok(Some(code)) => supervisor.mark_failed(&task_id, code),
                        Err(error) => {
                            store.finish_attempt(
                                &active,
                                AttemptOutcome::Failed("publication_failed".into()),
                            )?;
                            return Err(error);
                        }
                    }
                    return Ok(());
                }
                Err(_) => AttemptOutcome::Failed("producer_invalid_result".into()),
            }
        }
        Some(_) => AttemptOutcome::Failed("producer_failed".into()),
    };
    match &outcome {
        AttemptOutcome::Failed(code) => supervisor.mark_failed(&task_id, code.clone()),
        AttemptOutcome::Cancelled => {
            let _ = supervisor.cancel(&task_id);
        }
        _ => supervisor.mark_completed(&task_id, vec![]),
    }
    store.finish_attempt(&active, outcome)?;
    Ok(())
}

async fn publish_outputs(
    runtime: &crate::runtime::SessionRuntime,
    store: &BackgroundRuns,
    run: &BackgroundRun,
    mut outputs: Vec<ProducedFile>,
) -> eyre::Result<Option<String>> {
    eyre::ensure!(outputs.len() <= 32, "Too many background outputs");
    let workspace = runtime.workspace_root.canonicalize()?;
    let hidden = crate::runtime::chat_workspace::hidden_from(
        &runtime.profile.data_dir,
        &runtime.session_key,
    );
    for output in &mut outputs {
        let path = workspace.join(&output.source).canonicalize()?;
        eyre::ensure!(
            path.is_file()
                && path.starts_with(&workspace)
                && !hidden.iter().any(|root| path.starts_with(root)),
            "Background output is outside the session workspace",
        );
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| eyre::eyre!("Invalid background output name"))?;
        eyre::ensure!(
            !name.chars().any(|c| c.is_control() || c == '\\'),
            "Invalid background output name"
        );
        output.source = path
            .strip_prefix(&workspace)?
            .to_string_lossy()
            .into_owned();
        output.display_name = name.to_owned();
    }
    if let Some(reserved) = store.reserve_publications(run, outputs)? {
        return complete_publications(runtime, store, &reserved).await;
    }
    Ok(None)
}

async fn complete_publications(
    runtime: &crate::runtime::SessionRuntime,
    store: &BackgroundRuns,
    run: &BackgroundRun,
) -> eyre::Result<Option<String>> {
    // Serialize recovery and the worker through the same session manager.
    let mut sessions = runtime.sessions.lock().await;
    let Some(run) = store
        .read(&run.snapshot.session_ref, run.snapshot.run_id)?
        .filter(|current| current.reservation == run.reservation)
    else {
        return Ok(None);
    };
    for output in &run.pending_publications {
        let data_dir = runtime.profile.data_dir.clone();
        let retention = runtime.profile.artifact_retention;
        let session = runtime.session_key.clone();
        let source = PathBuf::from(&output.source);
        let workspace = runtime.workspace_root.clone();
        let reference = output.delivery.download_ref.clone();
        let retained = tokio::task::spawn_blocking(move || {
            let mut source_missing = false;
            let result = octos_bus::session_artifacts::retain_background_output(
                &data_dir,
                &session,
                &reference,
                || {
                    crate::api::handlers::open_workspace_file(&workspace, &source).inspect_err(
                        |error| {
                            source_missing = matches!(
                                error.kind(),
                                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                            )
                        },
                    )
                },
                retention,
            );
            if source_missing {
                Ok(false)
            } else {
                result.map(|()| true)
            }
        })
        .await??;
        let delivery_id = output.delivery.delivery_id;
        if !retained {
            let code = "publication_source_missing".to_owned();
            store.finish_publication(&run, delivery_id, Some(code.clone()))?;
            return Ok(Some(code));
        }
        let mut message = octos_core::Message::system("Background run output");
        message.client_message_id = Some(delivery_id.to_string());
        message.source = Some("background_run".to_owned());
        message.media.push(output.delivery.download_ref.clone());
        sessions
            .add_message_once_with_seq(&runtime.session_key, message)
            .await?;
        store.finish_publication(&run, delivery_id, None)?;
    }
    Ok(run.snapshot.failure_code)
}

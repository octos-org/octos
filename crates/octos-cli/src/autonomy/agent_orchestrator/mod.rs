use std::collections::BTreeSet;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::goal_loop_runtime::{
    BUILT_IN_MAINTENANCE_PROMPT, DenyReason, GoalCompletionVerdict, GoalPolicyDecision,
    GoalRuntime, GoalRuntimePolicy, GoalRuntimeState, LoopFireContext, LoopFireDecision,
    LoopFireTrigger, LoopInvocation, LoopRuntime, LoopRuntimePolicy, MaintenancePromptResolution,
    MaintenancePromptSource, NextDueState, RuntimeIdleState as GoalRuntimeIdleState,
    SlashCommandAuthorization, WaitUntil, resolve_maintenance_prompt,
};
use super::human_events::{CapDecision, OriginBudget, cap_admit};
use super::master_continuation_scheduler::{
    MAX_REDELIVERY_ATTEMPTS, MasterContinuationDedupeKey, MasterContinuationEnqueueOutcome,
    MasterContinuationReason, MasterContinuationRequest, MasterContinuationRuntimeState,
    MasterContinuationScheduler, QueuedMasterContinuation, ReinsertOutcome, item_workspace,
};
use super::monitor_runtime::{
    MonitorBatchDirective, MonitorMode, MonitorRateDecision, MonitorRateWindow, MonitorSink,
    MonitorWatchConfig, append_monitor_note, monitor_batch_hash,
};
use super::supervisor_store::{
    ArtifactRecord as SupervisorArtifactRecord, COALESCED_METADATA_KEYS, ChildAgentRecord,
    ChildStatus, CoalescedTombstoneEntry, CohortEpochAdmission, ContinuationQueueOutcome,
    ContinuationStatus, GroupStatus, HeartbeatPing, PendingContinuationRecord,
    SupervisedGroupRecord, SupervisorEvent, SupervisorMetadata, SupervisorState, SupervisorStore,
    TerminalKind, TerminalState,
};
use super::workspace_scope::WorkspaceScope;
use chrono::Utc;
use octos_agent::tools::mcp_agent::DispatchContextContract;
use octos_agent::{Agent, AgentConfig, RoleTemplate, SpawnOnlyFailureSignal, ToolRegistry};
use octos_core::ui_protocol::{
    MonitorExpiredEvent, OutputCursor, RpcError, autonomy_error_kinds as kinds, methods,
    rpc_error_codes,
};
use octos_core::{AgentId, MAIN_PROFILE_ID, SessionKey, TaskId};
use octos_fleet::{
    AcceptanceVerdict, CompleteOutcome, DenyEscalationOutcome, Fleet, FleetBudget,
    FleetKernelStore, LaunchOutcome, PlanEdit, PlanMutateOutcome, TaskSpec, WorkerGrant,
};
use octos_fleet_worker::FleetWorkerPool;
use octos_llm::LlmProvider;
use octos_memory::EpisodeStore;
use serde_json::{Value, json};
use tokio::sync::mpsc;

/// Insert `key => value` pairs into a metadata map, each value via `json!`.
macro_rules! meta {
    ($map:expr, $($key:expr => $value:expr),+ $(,)?) => {
        $( $map.insert($key.into(), json!($value)); )+
    };
}

mod contract;
// Keep the contract types accessible through the orchestrator module
// path.
pub(crate) use contract::*;

mod prompts;
mod types;
mod wire;

pub(crate) use prompts::*;
pub(crate) use types::*;
pub(crate) use wire::*;

/// Clones share goal and fleet state, so a spawned monitor can own a
/// handle to the instance that launched it.
#[derive(Debug, Default, Clone)]
pub(crate) struct InProcessAgentOrchestrator {
    shared: Arc<OrchestratorShared>,
}

#[derive(Debug, Default)]
struct OrchestratorShared {
    state: StdMutex<AutonomyRuntimeState>,
    /// A wire session can open several projects. Keep its current scope under a
    /// separate lock so goal handlers can resolve storage keys while holding state.
    goal_scopes: StdMutex<HashMap<String, String>>,
    /// The sidecar restores the last folder registered for each wire before
    /// supervisor goals load. Without a sidecar, registrations last one process.
    goal_scopes_sidecar: OnceLock<PathBuf>,
    /// Live registrations survive sidecar pruning even before their first
    /// goal exists. Access this set under the scope lock.
    live_goal_scope_wires: StdMutex<std::collections::HashSet<String>>,
    /// A rolled-back boot wake gets one retry on the next fleet outbox tick.
    fleet_wake_retry: StdMutex<Vec<MasterContinuationRequest>>,
    /// Capture the ledger at registration so a goal replacement cannot redirect
    /// settlement. Keep a provisional failure bound for a later owner correction.
    goal_task_ledger_bindings: StdMutex<HashMap<String, GoalTaskLedgerBinding>>,
}

/// Expiry bounds the correction window after a provisional failure has reached
/// disk. The ledger retains that failure if the owner never corrects it.
const PROVISIONAL_CORRECTION_RETENTION: std::time::Duration =
    std::time::Duration::from_secs(30 * 60);

/// Cancellation may emit a single change event. Retry transient write
/// failures so the ledger can settle without another notification.
const GOAL_TASK_SETTLE_ATTEMPTS: u32 = 5;

fn goal_task_settle_backoff(attempt: u32) -> std::time::Duration {
    let base = std::time::Duration::from_millis(100);
    let capped = base.saturating_mul(1u32 << attempt.min(4));
    capped.min(std::time::Duration::from_secs(2))
}

/// Generations span the process so a late guard cannot release a newer
/// binding, even if the same task ID was removed and registered again.
fn next_goal_task_binding_generation() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Capture the parent goal, task seed and profile directory together so ledger
/// workers can create and settle the row without locking orchestrator state.
#[derive(Debug, Clone)]
struct GoalTaskLedgerBinding {
    goal_row: octos_fleet::Goal,
    title: String,
    assigned_peer: Option<String>,
    profile_data_dir: PathBuf,
    /// Start the correction window on the first successful provisional settle.
    /// Redelivery must not extend it, and live tasks must never expire.
    retained_since: Option<std::time::Instant>,
    /// Check the captured generation before each write attempt, including
    /// attempts that wake from backoff after the task was registered again.
    generation: u64,
    /// Count queued and backing-off attempts as in flight so expiry cannot
    /// discard a correction between enqueue and its final write.
    in_flight: u32,
}

impl GoalTaskLedgerBinding {
    /// Stashing assigns the generation and initializes flight accounting
    /// when the binding enters the map.
    fn new_unstashed(
        goal_row: octos_fleet::Goal,
        title: String,
        assigned_peer: Option<String>,
        profile_data_dir: PathBuf,
    ) -> Self {
        Self {
            goal_row,
            title,
            assigned_peer,
            profile_data_dir,
            retained_since: None,
            generation: 0,
            in_flight: 0,
        }
    }

    /// Restore and live registration must derive the same row identity. Only
    /// native specialists use an agent ID as their tool call ID.
    fn for_task(
        goal_row: octos_fleet::Goal,
        task: &octos_agent::BackgroundTask,
        profile_data_dir: PathBuf,
    ) -> Self {
        let assigned_peer = (task.tool_name == "native_agent" && !task.tool_call_id.is_empty())
            .then(|| task.tool_call_id.clone());
        Self::new_unstashed(
            goal_row,
            task.tool_name.clone(),
            assigned_peer,
            profile_data_dir,
        )
    }

    fn ledger_path(&self) -> PathBuf {
        InProcessAgentOrchestrator::goal_ledger_path(&self.profile_data_dir, &self.goal_row.goal_id)
    }
}

/// The scheduler hands the guard through the timer to the writer. Dropping either
/// future releases exactly its generation's hold, even before the attempt runs.
struct GoalTaskSettleFlightGuard {
    orchestrator: InProcessAgentOrchestrator,
    task_id: String,
    generation: u64,
}

impl Drop for GoalTaskSettleFlightGuard {
    fn drop(&mut self) {
        self.orchestrator
            .release_goal_task_settle_flight(&self.task_id, self.generation);
    }
}

/// SQLite contention can outlast a registration callback. Use the blocking
/// pool on executor threads and run inline on synchronous callers.
fn offload_goal_ledger_io(work: impl FnOnce() + Send + 'static) {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            handle.spawn_blocking(work);
        }
        Err(_) => work(),
    }
}

/// Runtime actors and workspace lookups use wire IDs. The NUL separator
/// distinguishes a scoped storage key from any valid wire ID.
pub(crate) fn wire_key_from_goal_key(key: &SessionKey) -> SessionKey {
    match key.0.split_once("\u{0}~cwd-") {
        Some((wire, _)) => SessionKey(wire.to_owned()),
        None => key.clone(),
    }
}

/// Terminal replay must consult the delivery marks of the orchestrator
/// that owns the mirror, including when that instance is local.
pub(crate) fn upsert_background_task_agent(
    task: &octos_agent::BackgroundTask,
    runtime_profile_id: Option<&str>,
) -> Result<Option<(SessionKey, Value)>, RpcError> {
    default_agent_orchestrator().upsert_background_task_agent(task, runtime_profile_id)
}

impl InProcessAgentOrchestrator {
    pub(crate) fn upsert_background_task_agent(
        &self,
        task: &octos_agent::BackgroundTask,
        runtime_profile_id: Option<&str>,
    ) -> Result<Option<(SessionKey, Value)>, RpcError> {
        let Some(session_id) = background_task_session_id(task) else {
            return Ok(None);
        };
        let (cwd, workspace_scope) = match background_task_workspace(task) {
            Ok(workspace) => workspace,
            Err(error) => {
                tracing::warn!(task_id = %task.id, %error, "invalid task workspace; skipping mirror");
                return Ok(None);
            }
        };
        // A matching terminal status restored from disk has already been delivered.
        // Readmitting the agent would advance the group's scatter epoch.
        if task.status.is_terminal() {
            let profile_id = runtime_profile_id
                .filter(|profile| !profile.is_empty())
                .or_else(|| session_id.profile_id())
                .unwrap_or(MAIN_PROFILE_ID);
            if self.should_skip_stale_terminal_upsert(
                &session_id,
                profile_id,
                &background_task_agent_id(task),
                &background_task_agent_status(task),
            ) {
                // Refresh the mirrors and repair the join even when admission is skipped.
                // The child record can survive a crash before its scatter is persisted.
                tracing::debug!(
                    task_id = %task.id,
                    session = %session_id,
                    "stale terminal background-task re-forward suppressed for admission \
                     (store-seeded delivered mark); output/artifact refresh and scatter \
                     reconciliation still run"
                );
                let agent_id = background_task_agent_id(task);
                let artifacts = background_task_artifacts(task);
                if !artifacts.is_empty() {
                    let _ = self.set_agent_artifacts(&agent_id, &session_id, profile_id, artifacts);
                }
                if let Some(final_output) = task.final_output.as_deref() {
                    if !final_output.trim().is_empty() {
                        // A restored mirror may contain only a summary. The supervisor's final
                        // output is authoritative on replay.
                        let _ = self.set_agent_output_forced(
                            &agent_id,
                            &session_id,
                            profile_id,
                            final_output,
                        );
                    }
                }
                self.reconcile_scatter_for_existing_group(
                    &session_id,
                    profile_id,
                    workspace_scope.as_ref(),
                );
                return Ok(None);
            }
        }
        // Bare AppUI session keys carry no profile. Route completion to the
        // turn's runtime profile so its continuation can re-enter the session.
        let profile_id = runtime_profile_id
            .filter(|profile| !profile.is_empty())
            .or_else(|| session_id.profile_id())
            .unwrap_or(MAIN_PROFILE_ID)
            .to_owned();
        let agent_id = background_task_agent_id(task);
        let status = background_task_agent_status(task);
        let artifacts = background_task_artifacts(task);
        let task_id = task.id.parse::<TaskId>().ok();
        let last_task = background_task_last_task(task);

        let orchestrator = self;
        orchestrator.upsert_agent_scoped(
            AgentUpsert {
                agent_id: agent_id.clone(),
                parent_agent_id: Some("master".to_owned()),
                session_id: session_id.clone(),
                task_id,
                path: format!("master/{agent_id}"),
                role: task
                    .role
                    .clone()
                    .unwrap_or_else(|| "background_task".to_owned()),
                nickname: background_task_nickname(task),
                backend_kind: background_task_backend_kind(task),
                status,
                last_task,
                cwd,
                profile_id: profile_id.clone(),
            },
            workspace_scope,
        )?;
        // Refresh the mirrors only after admission succeeds.
        if task.status.is_terminal()
            && let Some(final_output) = task.final_output.as_deref()
            && !final_output.trim().is_empty()
        {
            let _ = self.set_agent_output_forced(
                &agent_id,
                &session_id,
                profile_id.as_str(),
                final_output,
            );
        }

        if !artifacts.is_empty() {
            let _ =
                orchestrator.set_agent_artifacts(&agent_id, &session_id, &profile_id, artifacts);
        }
        // A specialist may already have streamed its output. Fill the mirror
        // only if that stream left it empty.
        if let Some(final_output) = task.final_output.as_deref() {
            if !final_output.trim().is_empty() {
                let _ = orchestrator.set_agent_output_if_empty(
                    &agent_id,
                    &session_id,
                    &profile_id,
                    final_output,
                );
            }
        }
        // Serialize after refreshing artifacts and output so observers see the
        // same record as output readers.
        let state = self.state();
        let agent = get_agent(
            &state,
            &AgentRequest {
                agent_id,
                session_id: Some(session_id.clone()),
                profile_id,
            },
        )?;
        Ok(Some((session_id, autonomy_agent_json(agent))))
    }
}

/// Success mirrors the child into its group. Failure recovery shares a
/// task key with deferred acknowledgement so both routes produce one turn.
pub(crate) fn route_terminal_event_to_continuation_queue(
    event: &octos_agent::TerminalEvent,
    runtime_profile_id: Option<&str>,
) {
    default_agent_orchestrator()
        .route_terminal_event_to_continuation_queue(event, runtime_profile_id);
}

impl InProcessAgentOrchestrator {
    pub(crate) fn route_terminal_event_to_continuation_queue(
        &self,
        event: &octos_agent::TerminalEvent,
        runtime_profile_id: Option<&str>,
    ) {
        // Goal-ledger settlement uses the change feed because cancellation and
        // an owner's correction can both bypass this terminal callback.
        match &event.outcome {
            octos_agent::TerminalOutcome::Completed => {
                if let Err(error) =
                    self.upsert_background_task_agent(&event.task, runtime_profile_id)
                {
                    tracing::warn!(task_id = %event.task.id, error = %error.message,
                    "terminal task mirror admission failed");
                }
            }
            octos_agent::TerminalOutcome::Failed(signal) => {
                // Only a model told the task started needs an asynchronous recovery
                // turn. Other failures already reached it synchronously.
                if !event.synth_ack_emitted {
                    tracing::debug!(
                        task_id = %signal.task_id,
                        tool = %signal.tool_name,
                        "spawn_only failure terminal event suppressed (synth-ack never emitted; prompt selection)"
                    );
                    return;
                }
                let Some(session_id) = background_task_session_id(&event.task) else {
                    tracing::debug!(
                        task_id = %signal.task_id,
                        "spawn_only failure terminal event has no resolvable session; skipping recovery enqueue"
                    );
                    return;
                };
                // Use the same profile resolution as successful completions so both
                // outcomes wake the runtime that owns the turn.
                let profile_id = runtime_profile_id
                    .filter(|profile| !profile.is_empty())
                    .or_else(|| session_id.profile_id())
                    .unwrap_or(MAIN_PROFILE_ID)
                    .to_owned();
                let outcome =
                    self.enqueue_spawn_only_failure_continuation(&session_id, &profile_id, signal);
                if outcome.is_duplicate() {
                    tracing::debug!(
                        session = %session_id,
                        task_id = %signal.task_id,
                        tool = %signal.tool_name,
                        "spawn_only failure recovery continuation suppressed (duplicate dedupe key)"
                    );
                } else {
                    tracing::info!(
                        session = %session_id,
                        task_id = %signal.task_id,
                        tool = %signal.tool_name,
                        profile = %profile_id,
                        "spawn_only failure recovery continuation queued (unified terminal sink)"
                    );
                }
            }
        }
    }
}

/// Live and restored verdicts must have the same authority. An observer failure
/// stays provisional across restart so it cannot supersede an owner's completion.
fn terminal_settle_authority(
    task: &octos_agent::BackgroundTask,
) -> Option<(octos_fleet::TaskSettleAuthority, bool)> {
    match task.status {
        octos_agent::TaskStatus::Completed => {
            Some((octos_fleet::TaskSettleAuthority::Completion, true))
        }
        octos_agent::TaskStatus::Cancelled => {
            Some((octos_fleet::TaskSettleAuthority::FinalFailure, true))
        }
        octos_agent::TaskStatus::Failed if task.failed_by_observer => {
            Some((octos_fleet::TaskSettleAuthority::ProvisionalFailure, false))
        }
        octos_agent::TaskStatus::Failed => {
            Some((octos_fleet::TaskSettleAuthority::FinalFailure, true))
        }
        octos_agent::TaskStatus::Spawned | octos_agent::TaskStatus::Running => None,
        // A parked task awaits reattachment and has no terminal verdict.
        octos_agent::TaskStatus::Parked => None,
    }
}

/// A named listener can be installed repeatedly without replacing the
/// runtime's primary change callback.
pub(crate) const GOAL_TASK_ROW_SETTLE_LISTENER_KEY: &str = "goal-task-row-settle";

pub(crate) fn install_goal_task_row_settle_listener(supervisor: &octos_agent::TaskSupervisor) {
    supervisor.set_on_change_listener(GOAL_TASK_ROW_SETTLE_LISTENER_KEY, |task| {
        default_agent_orchestrator().settle_goal_task_row_from_change(task);
    });
}

/// Registration requires an active goal. Restore resolves the ledger owner
/// at any status because inactive goals can still have unsettled task rows.
pub(crate) fn install_goal_task_row_observers(
    supervisor: &octos_agent::TaskSupervisor,
    profile_data_dir: &Path,
    resolve_register_binding: impl Fn() -> Option<(String, String)> + Send + Sync + 'static,
    resolve_restore_binding: impl Fn() -> Option<(String, String)> + Send + Sync + 'static,
) {
    let data_dir = profile_data_dir.to_path_buf();
    supervisor.set_on_register(move |task| {
        let Some((goal_id, profile_id)) = resolve_register_binding() else {
            return;
        };
        default_agent_orchestrator().record_goal_task_registration(
            &data_dir,
            &profile_id,
            &goal_id,
            task,
        );
    });
    // Installing the restore handler also delivers a restore that finished
    // before observer wiring.
    let restore_data_dir = profile_data_dir.to_path_buf();
    supervisor.set_on_restore(move |restored| {
        let Some((goal_id, profile_id)) = resolve_restore_binding() else {
            return;
        };
        default_agent_orchestrator().reconcile_goal_task_rows_after_restore(
            &restore_data_dir,
            &profile_id,
            &goal_id,
            restored,
        );
    });
    install_goal_task_row_settle_listener(supervisor);
}

/// Restore consumers share a single callback slot. Compose them at
/// installation so each sees the restored table.
pub(crate) fn install_goal_task_row_observers_composed(
    supervisor: &octos_agent::TaskSupervisor,
    profile_data_dir: &Path,
    resolve_register_binding: impl Fn() -> Option<(String, String)> + Send + Sync + 'static,
    on_restore: impl Fn(&[octos_agent::BackgroundTask]) + Send + Sync + 'static,
) {
    let data_dir = profile_data_dir.to_path_buf();
    supervisor.set_on_register(move |task| {
        let Some((goal_id, profile_id)) = resolve_register_binding() else {
            return;
        };
        default_agent_orchestrator().record_goal_task_registration(
            &data_dir,
            &profile_id,
            &goal_id,
            task,
        );
    });
    supervisor.set_on_restore(on_restore);
    install_goal_task_row_settle_listener(supervisor);
}

type ExtraRestoreConsumer = Box<dyn Fn(&[octos_agent::BackgroundTask]) + Send + Sync + 'static>;

fn install_goal_task_row_observers_resolving_at_callback_composed(
    supervisor: &octos_agent::TaskSupervisor,
    session_id: &SessionKey,
    profile_id: &str,
    profile_data_dir: &Path,
    extra_restore_consumer: Option<ExtraRestoreConsumer>,
) {
    let register_session = session_id.clone();
    let register_profile = profile_id.to_owned();
    let register_resolver = move || {
        default_agent_orchestrator()
            .active_goal_id(&register_session, &register_profile)
            .map(|goal_id| (goal_id, register_profile.clone()))
    };
    match extra_restore_consumer {
        None => {
            let restore_session = session_id.clone();
            let restore_profile = profile_id.to_owned();
            install_goal_task_row_observers(
                supervisor,
                profile_data_dir,
                register_resolver,
                move || {
                    default_agent_orchestrator()
                        .bound_goal_id(&restore_session, &restore_profile)
                        .map(|goal_id| (goal_id, restore_profile.clone()))
                },
            );
        }
        Some(extra) => {
            // Installing an interim handler could consume a pending restore before
            // the other consumer is attached.
            let reconcile_session = session_id.clone();
            let reconcile_profile = profile_id.to_owned();
            let reconcile_data_dir = profile_data_dir.to_path_buf();
            install_goal_task_row_observers_composed(
                supervisor,
                profile_data_dir,
                register_resolver,
                move |restored| {
                    if let Some(goal_id) = default_agent_orchestrator()
                        .bound_goal_id(&reconcile_session, &reconcile_profile)
                    {
                        default_agent_orchestrator().reconcile_goal_task_rows_after_restore(
                            &reconcile_data_dir,
                            &reconcile_profile,
                            &goal_id,
                            restored,
                        );
                    }
                    extra(restored);
                },
            );
        }
    }
}

/// Long-lived supervisors resolve the current goal when the task
/// registers because sessions can replace goals between turns.
pub(crate) fn install_goal_task_row_observers_resolving_at_callback(
    supervisor: &octos_agent::TaskSupervisor,
    session_id: &SessionKey,
    profile_id: &str,
    profile_data_dir: &Path,
) {
    install_goal_task_row_observers_resolving_at_callback_composed(
        supervisor,
        session_id,
        profile_id,
        profile_data_dir,
        None,
    );
}

/// The turn-scoped path can reconcile the pre-adoption snapshot. Parked
/// rows have no verdict until adoption fires the change listener.
pub(crate) fn install_peer_restore_observers_composed(
    supervisor: &octos_agent::TaskSupervisor,
    profile_data_dir: &Path,
    resolve_register_binding: impl Fn() -> Option<(String, String)> + Send + Sync + 'static,
    on_restore: impl Fn(&[octos_agent::BackgroundTask]) + Send + Sync + 'static,
) {
    install_goal_task_row_observers_composed(
        supervisor,
        profile_data_dir,
        resolve_register_binding,
        on_restore,
    );
}

/// Capture the supervisor weakly because it owns the restore callback.
/// An inherited callback may outlive the parent supervisor.
pub(crate) fn install_peer_restore_observers_resolving_at_callback(
    supervisor: &Arc<octos_agent::TaskSupervisor>,
    session_id: &SessionKey,
    profile_id: &str,
    profile_data_dir: &Path,
) {
    let restore_supervisor = Arc::downgrade(supervisor);
    let adoption_data_dir = profile_data_dir.to_path_buf();
    let adoption_profile = profile_id.to_owned();
    let adoption_master_session = session_id.to_string();
    install_goal_task_row_observers_resolving_at_callback_composed(
        supervisor,
        session_id,
        profile_id,
        profile_data_dir,
        // Adoption restores goal bindings from staged peers. Reconcile the
        // updated table so newly completed peers settle against those bindings.
        Some(Box::new(move |_restored| {
            let Some(supervisor) = restore_supervisor.upgrade() else {
                // An inherited callback can outlive its parent supervisor. Adoption
                // then has no parent table to update.
                return;
            };
            crate::peers::adopt_parked_peer_tasks_with_results(
                &supervisor,
                &adoption_profile,
                &adoption_master_session,
                &adoption_data_dir,
                &supervisor.get_all_tasks(),
            );
            if let Some(goal_id) = default_agent_orchestrator().bound_goal_id(
                &SessionKey(adoption_master_session.clone()),
                &adoption_profile,
            ) {
                default_agent_orchestrator().reconcile_goal_task_rows_after_restore(
                    &adoption_data_dir,
                    &adoption_profile,
                    &goal_id,
                    &supervisor.get_all_tasks(),
                );
            }
        })),
    );
}

type LoopRunnableFilter<'a> = dyn Fn(&SessionKey, &str) -> bool + 'a;

impl InProcessAgentOrchestrator {
    /// Capture identity, objective and revision together. The verifier's
    /// verdict is valid only for that snapshot.
    pub(crate) fn goal_verification_snapshot(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
    ) -> Option<GoalVerificationSnapshot> {
        let key = self.scoped_goal_key(session_id);
        let state = self.state();
        let goal = state.goals.get(&key)?;
        if goal.profile_id != profile_id {
            return None;
        }
        Some(GoalVerificationSnapshot {
            goal_id: goal.goal_id.clone(),
            objective: goal.objective.clone(),
            revision: goal.revision,
        })
    }

    fn state(&self) -> std::sync::MutexGuard<'_, AutonomyRuntimeState> {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Return the storage key while registering the scope under the same lock.
    /// Another open on this wire can change the mapping immediately afterward.
    pub(crate) fn set_goal_scope(
        &self,
        session_id: &SessionKey,
        scope: Option<String>,
    ) -> SessionKey {
        // Release state before taking the scope lock so collecting keys for
        // pruning never nests the two locks.
        let gc_live_goal_keys = self.goal_key_snapshot_for_scope_gc();
        let mut scopes = self
            .shared
            .goal_scopes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let registered_key = match scope.as_deref() {
            Some(scope) => SessionKey(format!("{}\u{0}~cwd-{scope}", session_id.0)),
            None => session_id.clone(),
        };
        let changed = match scope {
            Some(scope) => {
                self.mark_scope_wire_live(session_id);
                scopes.insert(session_id.0.clone(), scope.clone()) != Some(scope)
            }
            None => scopes.remove(session_id.0.as_str()).is_some(),
        };
        // Reopening a session often repeats its registration. Only a changed
        // scope needs a disk write.
        if changed {
            self.persist_goal_scopes_locked(&scopes, Some(&gc_live_goal_keys));
        }
        registered_key
    }

    /// A headless keeper may seed an unknown workspace. The check and insert
    /// must be atomic with respect to an authoritative session open.
    pub(crate) fn set_goal_scope_if_absent(&self, session_id: &SessionKey, scope: &str) -> bool {
        use std::collections::hash_map::Entry;
        // Snapshot goal keys outside the scope lock, even when this seed
        // ultimately finds an existing registration.
        let gc_live_goal_keys = self.goal_key_snapshot_for_scope_gc();
        let mut scopes = self
            .shared
            .goal_scopes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let registered = match scopes.entry(session_id.0.clone()) {
            Entry::Occupied(_) => false,
            Entry::Vacant(slot) => {
                slot.insert(scope.to_owned());
                true
            }
        };
        if registered {
            self.mark_scope_wire_live(session_id);
            self.persist_goal_scopes_locked(&scopes, Some(&gc_live_goal_keys));
        }
        registered
    }

    /// Call under the scope lock so persistence sees a consistent view of
    /// registrations and their live exemptions.
    fn mark_scope_wire_live(&self, session_id: &SessionKey) {
        self.shared
            .live_goal_scope_wires
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(session_id.0.clone());
    }

    /// Collect keys before acquiring the scope lock. Goal handlers may
    /// already hold the state lock when resolving a scope.
    fn goal_key_snapshot_for_scope_gc(&self) -> std::collections::HashSet<String> {
        self.state().goals.keys().map(|key| key.0.clone()).collect()
    }

    /// Load before supervisor restore so scoped work is dispatchable at boot.
    /// Live registrations that raced the load take precedence over disk.
    pub(crate) fn configure_goal_scopes_sidecar(&self, path: PathBuf) -> std::io::Result<()> {
        let path = self.shared.goal_scopes_sidecar.get_or_init(|| path);
        let loaded: HashMap<String, String> = match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => HashMap::new(),
            Err(error) => return Err(error),
        };
        // Hold the lock through write-back to capture registrations made before the
        // sidecar was configured. Goals have yet to restore, so skip pruning here.
        let mut scopes = self
            .shared
            .goal_scopes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for (wire, scope) in loaded {
            scopes.entry(wire).or_insert(scope);
        }
        self.persist_goal_scopes_locked(&scopes, None);
        Ok(())
    }

    /// Serialize writes under the scope lock so an older snapshot cannot overwrite a
    /// newer one. Prune only disk entries with neither a live registration nor a goal.
    fn persist_goal_scopes_locked(
        &self,
        scopes: &HashMap<String, String>,
        gc_live_goal_keys: Option<&std::collections::HashSet<String>>,
    ) {
        let Some(path) = self.shared.goal_scopes_sidecar.get() else {
            return;
        };
        let to_write: HashMap<&String, &String> = match gc_live_goal_keys {
            None => scopes.iter().collect(),
            Some(goal_keys) => {
                let live = self
                    .shared
                    .live_goal_scope_wires
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                scopes
                    .iter()
                    .filter(|(wire, scope)| {
                        live.contains(wire.as_str())
                            || goal_keys.contains(&format!("{wire}\u{0}~cwd-{scope}"))
                    })
                    .collect()
            }
        };
        let payload = match serde_json::to_vec_pretty(&to_write) {
            Ok(payload) => payload,
            Err(error) => {
                tracing::warn!(%error, "goal-scopes sidecar: failed to serialize scope map");
                return;
            }
        };
        let tmp = path.with_extension("json.tmp");
        let written = std::fs::write(&tmp, &payload).and_then(|()| std::fs::rename(&tmp, path));
        if let Err(error) = written {
            tracing::warn!(
                %error,
                path = %path.display(),
                "goal-scopes sidecar: failed to persist scope map; scoped goals may be \
                 invisible after a restart until their session reopens"
            );
        }
    }

    /// The keeper checks this registration before seeding a fresh wire so it
    /// cannot redirect work from a live workspace.
    pub(crate) fn goal_scope(&self, session_id: &SessionKey) -> Option<String> {
        self.shared
            .goal_scopes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(session_id.0.as_str())
            .cloned()
    }

    /// Match the ledger's NUL-separated storage identity so a folder's goal
    /// and transcript resolve under the same scope.
    pub(crate) fn scoped_goal_key(&self, session_id: &SessionKey) -> SessionKey {
        let scopes = self
            .shared
            .goal_scopes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match scopes.get(session_id.0.as_str()) {
            Some(scope) => SessionKey(format!("{}\u{0}~cwd-{scope}", session_id.0)),
            None => session_id.clone(),
        }
    }

    /// Dispatch a scoped goal only while its folder owns the wire session.
    /// The runtime resolves its workspace using the wire ID alone.
    pub(crate) fn goal_target_is_dispatchable(&self, target: &SessionKey) -> bool {
        if !target.0.contains("\u{0}~cwd-") {
            return true;
        }
        let wire = wire_key_from_goal_key(target);
        self.scoped_goal_key(&wire) == *target
    }

    pub(crate) fn configure_supervisor_store(
        &self,
        root_dir: impl AsRef<Path>,
    ) -> std::io::Result<()> {
        let store = SupervisorStore::new(root_dir);
        let supervisor_state = store.load_state()?;
        let workspace_compat = WorkspaceCompat::build(&supervisor_state)?;
        // Validate the entire persisted queue before publishing restored state.
        for continuation in supervisor_state.continuations.values() {
            workspace_compat.request_scope(continuation)?;
        }
        let mut state = self.state();
        state.supervisor_store = Some(store);
        state.workspace_message_occurrences.extend(
            supervisor_state
                .continuations
                .values()
                .filter(|c| c.group_id == crate::peers::workspace_team::MESSAGE_KIND)
                .map(|c| c.continuation_id.clone()),
        );
        restore_runtime_from_supervisor_state(&mut state, &supervisor_state, &workspace_compat);
        seed_delivered_terminal_marks(&mut state, &supervisor_state, &workspace_compat);
        // Restore assigns fresh scheduler sequence numbers. Sorting first makes
        // delivery order deterministic across boots.
        let mut reenqueue: Vec<&PendingContinuationRecord> = supervisor_state
            .continuations
            .values()
            .filter(|continuation| continuation.status != ContinuationStatus::Completed)
            .collect();
        reenqueue.sort_by_key(|continuation| {
            (
                restart_reenqueue_join_epoch(continuation),
                continuation.queued_at_ms,
                continuation.continuation_id.clone(),
            )
        });
        for continuation in reenqueue {
            if let Some(mut request) = master_continuation_request_from_persisted(continuation) {
                if let Some(scope) = workspace_compat.request_scope(continuation)? {
                    request = request
                        .with_metadata("workspace_scope", scope.key())
                        .with_metadata("workspace", scope.display_path());
                }
                let dedupe_key = request.stable_dedupe_key();
                state.continuations.enqueue(request);
                // Preserve the durable attempt so late events from an older delivery
                // cannot settle the restored revision.
                if continuation.attempt > 0 {
                    state
                        .continuations
                        .stamp_persisted_attempt(&dedupe_key, continuation.attempt);
                }
            }
        }
        // A crash can leave the last child durable without its scatter join.
        // Rebuild missing joins after restoring delivery marks and pending work.
        reconcile_missing_scatters_on_restore(&mut state);
        Ok(())
    }

    /// Loop deletion needs the profile's cron service to remove jobs created
    /// by the loop.
    pub(crate) fn set_cron_service(&self, service: std::sync::Arc<octos_bus::CronService>) {
        let mut state = self.state();
        state.cron_service = Some(service);
    }
    pub(crate) fn set_fleet_store(&self, store: FleetKernelStore) {
        let mut state = self.state();
        state.fleet_store = Some(store);
    }

    /// The drain owns a store clone so it can access the fleet database
    /// after releasing the orchestrator lock.
    pub(crate) fn fleet_store(&self) -> Option<FleetKernelStore> {
        self.state().fleet_store.clone()
    }

    /// Dispatch uses the keeper profile's worker pool. Boot paths without a
    /// fleet kernel leave it unset.
    pub(crate) fn set_fleet_pool(&self, pool: Arc<FleetWorkerPool>) {
        let mut state = self.state();
        state.fleet_pool = Some(pool);
    }

    pub(crate) fn fleet_pool(&self) -> Option<Arc<FleetWorkerPool>> {
        self.state().fleet_pool.clone()
    }

    /// Use the worker pool's keeper profile directory so fleet-driven
    /// terminal transitions reach the goal's own ledger.
    pub(crate) fn set_fleet_ledger_data_dir(&self, data_dir: std::path::PathBuf) {
        self.state().fleet_ledger_data_dir = Some(data_dir);
    }

    pub(crate) fn fleet_ledger_data_dir(&self) -> Option<std::path::PathBuf> {
        self.state().fleet_ledger_data_dir.clone()
    }

    /// Acknowledge an outbox event only after its wake is durable. The state lock
    /// covers synchronous enqueue and persist while async outbox I/O runs outside it.
    pub(crate) async fn drain_fleet_outbox(&self, store: &FleetKernelStore) -> eyre::Result<usize> {
        // The next drain tick provides the backoff for failed boot-resume
        // writes.
        self.retry_stashed_fleet_wakes();
        super::fleet_wake::drain_fleet_outbox_once(
            store,
            now_ms_u64,
            super::fleet_wake::FLEET_WAKE_MAX_BATCH,
            |req| self.commit_fleet_keeper_wake(req),
        )
        .await
    }

    /// Keep the rolled-back boot wake until the next outbox tick so
    /// transient store contention does not strand a ready fleet.
    pub(crate) fn stash_fleet_wake_retry(&self, request: MasterContinuationRequest) {
        self.shared
            .fleet_wake_retry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(request);
    }

    /// Drain the stash before retrying. The tick supplies the backoff and a
    /// second failure waits for a new fleet event or restart.
    pub(crate) fn retry_stashed_fleet_wakes(&self) -> usize {
        let stashed: Vec<MasterContinuationRequest> = {
            let mut retry = self
                .shared
                .fleet_wake_retry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::take(&mut *retry)
        };
        if stashed.is_empty() {
            return 0;
        }
        let mut committed = 0usize;
        for request in stashed {
            let dedupe_key = request.dedupe_key.clone();
            match self.commit_fleet_keeper_wake(request) {
                super::fleet_wake::WakeCommit::Durable => {
                    committed += 1;
                    tracing::info!(
                        dedupe_key = ?dedupe_key,
                        "fleet boot-resume wake retry committed durably"
                    );
                }
                super::fleet_wake::WakeCommit::NotDurable => tracing::warn!(
                    dedupe_key = ?dedupe_key,
                    "fleet boot-resume wake retry FAILED to persist; dropping it for this boot \
                     — the fleet stays Ready with no keeper wake until the next fleet event or \
                     a restart re-runs boot-resume"
                ),
            }
        }
        committed
    }

    /// A duplicate is durable only with a backing store. Roll back a failed write
    /// so redelivery cannot mistake an in-memory enqueue for a durable one.
    pub(crate) fn commit_fleet_keeper_wake(
        &self,
        request: MasterContinuationRequest,
    ) -> super::fleet_wake::WakeCommit {
        use super::fleet_wake::WakeCommit;
        let mut state = self.state();
        let has_store = state.supervisor_store.is_some();
        match state.continuations.enqueue(request) {
            MasterContinuationEnqueueOutcome::Duplicate { .. } if has_store => WakeCommit::Durable,
            MasterContinuationEnqueueOutcome::Duplicate { .. } => WakeCommit::NotDurable,
            MasterContinuationEnqueueOutcome::Queued(continuation) => {
                match persist_continuation_queued_checked(&mut state, &continuation) {
                    Ok(()) if has_store => WakeCommit::Durable,
                    Ok(()) => WakeCommit::NotDurable,
                    Err(err) => {
                        tracing::error!(
                            ?err,
                            "fleet keeper wake durable persist failed; rolling back enqueue"
                        );
                        cancel_pending_continuation(&mut state, &continuation.dedupe_key);
                        WakeCommit::NotDurable
                    }
                }
            }
        }
    }

    /// Boot treats an in-memory wake as usable for this process. With a
    /// store configured, a failed commit means the wake was rolled back.
    pub(crate) fn has_supervisor_store(&self) -> bool {
        self.state().supervisor_store.is_some()
    }

    /// Solo boot pauses restored loops until the operator resumes them. Retire
    /// their queued fires durably since resume uses each loop's own schedule.
    pub(crate) fn pause_restored_loops_for_solo_boot(&self) -> Vec<(String, SessionKey)> {
        let mut state = self.state();
        let state = &mut *state;
        let supervisor_store = state.supervisor_store.as_ref();
        let now = now_ms();
        let mut paused = Vec::new();
        for loop_record in state.loops.values_mut() {
            if loop_record.status != "active" {
                continue;
            }
            loop_record.status = "paused".to_owned();
            loop_record.updated_at_ms = now;
            persist_loop_state_with_store(supervisor_store, loop_record);
            paused.push((loop_record.loop_id.clone(), loop_record.session_id.clone()));
        }
        let parked: std::collections::HashSet<&str> =
            paused.iter().map(|(loop_id, _)| loop_id.as_str()).collect();
        let orphaned_fires: Vec<_> = state
            .continuations
            .pending_items()
            .filter(|item| {
                item.reason == MasterContinuationReason::LoopFire
                    && item
                        .loop_id
                        .as_ref()
                        .is_some_and(|loop_id| parked.contains(loop_id.as_str()))
            })
            .map(|item| {
                (
                    item.group_id.clone(),
                    item.dedupe_key.clone(),
                    item.loop_id.clone(),
                )
            })
            .collect();
        for (group_id, dedupe_key, loop_id) in orphaned_fires {
            cancel_pending_continuation(state, &dedupe_key);
            if let Some(store) = state.supervisor_store.as_ref() {
                let _ = store.record_continuation_completed(
                    group_id.as_str(),
                    dedupe_key.as_str(),
                    now_ms_u64(),
                    Some("discarded:solo_boot_parked_loop".into()),
                    // Revision zero discards the queued fire without matching a particular
                    // delivery attempt.
                    0,
                );
            }
            tracing::info!(
                loop_id = ?loop_id.as_ref().map(|id| id.as_str()),
                dedupe_key = %dedupe_key.as_str(),
                "solo boot: retired queued loop fire alongside its parked loop"
            );
        }
        paused
    }

    /// Persist each pause in supervisor state and sync its goal ledger when
    /// the owning profile directory can be resolved.
    pub(crate) fn pause_restored_goals_for_solo_boot_with_ledger_sync(
        &self,
        profile_data_dir_for: &dyn Fn(&str) -> Option<PathBuf>,
    ) -> Vec<(String, SessionKey)> {
        let mut parked_snapshots: Vec<(AutonomyGoalRecord, SessionKey)> = Vec::new();
        let paused = {
            let mut state = self.state();
            let state = &mut *state;
            let supervisor_store = state.supervisor_store.as_ref();
            let now = now_ms();
            let mut paused = Vec::new();
            for (session_id, goal) in state.goals.iter_mut() {
                if goal.status != "active" {
                    continue;
                }
                goal.status = "paused".to_owned();
                goal.updated_at_ms = now;
                persist_goal_state_with_store(supervisor_store, session_id, goal, false);
                paused.push((goal.goal_id.clone(), session_id.clone()));
                parked_snapshots.push((goal.clone(), session_id.clone()));
            }
            let parked: std::collections::HashSet<&str> =
                paused.iter().map(|(goal_id, _)| goal_id.as_str()).collect();
            let orphaned: Vec<_> = state
                .continuations
                .pending_items()
                .filter(|item| {
                    item.reason == MasterContinuationReason::GoalContinue
                        && item
                            .goal_id
                            .as_ref()
                            .is_some_and(|goal_id| parked.contains(goal_id.as_str()))
                })
                .map(|item| (item.group_id.clone(), item.dedupe_key.clone()))
                .collect();
            for (group_id, dedupe_key) in orphaned {
                cancel_pending_continuation(state, &dedupe_key);
                if let Some(store) = state.supervisor_store.as_ref() {
                    let _ = store.record_continuation_completed(
                        group_id.as_str(),
                        dedupe_key.as_str(),
                        now_ms_u64(),
                        Some("discarded:solo_boot_parked_goal".into()),
                        0,
                    );
                }
                tracing::info!(
                    dedupe_key = %dedupe_key.as_str(),
                    "solo boot: retired queued goal continuation alongside its parked goal"
                );
            }
            paused
        };
        // Use the captured snapshots after releasing state so SQLite I/O for
        // one profile cannot stall access to live goals.
        for (snapshot, session_id) in parked_snapshots {
            if let Some(profile_dir) = profile_data_dir_for(&snapshot.profile_id) {
                self.sync_transition_to_ledger_blocking(
                    &profile_dir,
                    &snapshot,
                    "solo boot: goal parked paused (resume with /goal resume)",
                    &session_id,
                    true,
                    false,
                );
            }
        }
        paused
    }

    /// Only an operator may reopen or archive a goal. Archive is terminal,
    /// and reopening an exhausted goal requires raising its budget first.
    pub(crate) fn operator_transition_goal(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
        expected_goal_id: Option<&str>,
        action: &str,
        reason: &str,
        ledger_data_dir: Option<&Path>,
    ) -> Result<Value, String> {
        let target_status = match action {
            "reopen" => "active",
            "archive" => "archived",
            other => {
                return Err(format!(
                    "unknown operator goal action `{other}` (use `reopen` or `archive`)"
                ));
            }
        };
        let key = self.scoped_goal_key(session_id);
        let snapshot = {
            let mut state = self.state();
            let Some(goal) = state.goals.get_mut(&key) else {
                return Err(format!(
                    "no goal is set for session `{session_id}` (check the session id, or pass \
                     the session under whose scope the goal was created)"
                ));
            };
            if goal.profile_id != profile_id {
                return Err(format!(
                    "goal `{}` belongs to profile `{}`, not `{profile_id}`",
                    goal.goal_id, goal.profile_id
                ));
            }
            if expected_goal_id.is_some_and(|expected| expected != goal.goal_id) {
                return Err(format!(
                    "goal identity mismatch: session `{session_id}` currently owns `{}`, not `{}`",
                    goal.goal_id,
                    expected_goal_id.unwrap_or_default()
                ));
            }
            let prior_status = goal.status.clone();
            match action {
                "reopen" => {
                    match prior_status.as_str() {
                        "blocked" | "paused" | "budget_limited" => {}
                        "active" => {
                            return Err(format!(
                                "goal `{}` is already active; nothing to reopen",
                                goal.goal_id
                            ));
                        }
                        other => {
                            return Err(format!(
                                "cannot reopen goal `{gid}` from terminal status `{other}` \
                                 (reopen is only allowed from blocked|paused|budget_limited)",
                                gid = goal.goal_id
                            ));
                        }
                    }
                    if goal.token_budget > 0 && goal.tokens_used >= goal.token_budget {
                        return Err(format!(
                            "cannot reopen goal `{}`: it has exhausted its token budget \
                             ({} >= {}); raise the budget above the tokens already used first",
                            goal.goal_id, goal.tokens_used, goal.token_budget
                        ));
                    }
                    // Reopening grants a fresh wrap-up opportunity and resets the failure
                    // streak and rate window.
                    goal.wrap_up_emitted = false;
                    goal.wrap_up_generation = goal.wrap_up_generation.wrapping_add(1);
                    goal.consecutive_failed_turns = 0;
                    let now = now_ms();
                    goal.rate_window_start_ms = now;
                    goal.rate_window_count = 0;
                }
                "archive" => {
                    if prior_status == "archived" {
                        return Err(format!(
                            "goal `{}` is already archived (terminal)",
                            goal.goal_id
                        ));
                    }
                }
                _ => unreachable!("action validated above"),
            }
            // Invalidate verifier snapshots taken before the operator changed the
            // goal, even if its objective still matches.
            goal.revision = goal.revision.wrapping_add(1);
            goal.status = target_status.to_owned();
            goal.updated_at_ms = now_ms();
            let snapshot = goal.clone();
            if snapshot.status == "active" {
                enqueue_goal_continuation(&mut state, &key, &snapshot.profile_id, &snapshot);
            } else if snapshot.status == "archived" {
                // Retire queued work for this goal under the archive lock. An in-flight
                // turn can still settle its cost against the archived record.
                let queued = state
                    .continuations
                    .pending_items()
                    .filter(|item| item.reason == MasterContinuationReason::GoalContinue)
                    .filter(|item| {
                        item.goal_id
                            .as_ref()
                            .is_some_and(|goal_id| goal_id.as_str() == snapshot.goal_id)
                    })
                    .map(|item| (item.group_id.clone(), item.dedupe_key.clone()))
                    .collect::<Vec<_>>();
                for (group_id, dedupe_key) in queued {
                    cancel_pending_continuation(&mut state, &dedupe_key);
                    if let Some(store) = state.supervisor_store.as_ref() {
                        let _ = store.record_continuation_completed(
                            group_id.as_str(),
                            dedupe_key.as_str(),
                            now_ms_u64(),
                            Some("discarded:goal_archived_by_operator".into()),
                            0,
                        );
                    }
                }
            }
            persist_goal_state(&state, &key, &snapshot, false);
            snapshot
        };
        tracing::info!(
            session = %key,
            goal_id = %snapshot.goal_id,
            action = %action,
            status = %snapshot.status,
            reason = %reason,
            "operator transitioned goal (#25 reopen/archive exit)"
        );
        if let Some(data_dir) = ledger_data_dir {
            self.sync_transition_to_ledger_blocking(data_dir, &snapshot, reason, &key, true, false);
        }
        Ok(autonomy_goal_json(&snapshot))
    }

    #[cfg(any(test, feature = "transport-test-fixtures"))]
    pub(crate) fn upsert_agent(&self, upsert: AgentUpsert) -> Result<Value, RpcError> {
        let scope = WorkspaceScope::from_raw(upsert.cwd.as_deref());
        self.upsert_agent_scoped(upsert, scope)
    }

    pub(super) fn upsert_agent_scoped(
        &self,
        upsert: AgentUpsert,
        workspace_scope: Option<WorkspaceScope>,
    ) -> Result<Value, RpcError> {
        let now = now_ms();
        let mut state = self.state();
        let previous = state.agents.get(&upsert.agent_id);
        let previous_status = previous.map(|agent| agent.status.clone());
        let existing = previous.is_some();
        // Stage the candidate privately until admission succeeds.
        let mut agent = previous.cloned().unwrap_or_else(|| AutonomyAgentRecord {
            agent_id: upsert.agent_id.clone(),
            parent_agent_id: upsert.parent_agent_id.clone(),
            session_id: upsert.session_id.clone(),
            task_id: upsert.task_id.clone(),
            path: upsert.path.clone(),
            role: upsert.role.clone(),
            nickname: upsert.nickname.clone(),
            backend_kind: upsert.backend_kind.clone(),
            status: upsert.status.clone(),
            last_task: upsert.last_task.clone(),
            cwd: upsert.cwd.clone(),
            workspace_scope: workspace_scope.clone(),
            profile_id: upsert.profile_id.clone(),
            output: String::new(),
            artifacts: Vec::new(),
            created_at_ms: now,
            updated_at_ms: now,
            context_contract: None,
            restored: false,
        });
        agent.parent_agent_id = upsert.parent_agent_id;
        agent.session_id = upsert.session_id;
        agent.task_id = upsert.task_id;
        agent.path = upsert.path;
        agent.role = upsert.role;
        agent.nickname = upsert.nickname;
        agent.backend_kind = upsert.backend_kind;
        agent.status = upsert.status;
        agent.last_task = upsert.last_task;
        agent.cwd = upsert.cwd;
        agent.workspace_scope = workspace_scope;
        agent.profile_id = upsert.profile_id;
        agent.updated_at_ms = now;
        agent.restored = false;

        let cwd_hash = scatter_scope_hash(agent.workspace_scope.as_ref());
        let cohort_key = scatter_cohort_key(&agent_continuation_group_id(&agent), cwd_hash);
        // Peer handoffs do not enlarge an ordinary spawn cohort after it has
        // joined.
        let cohort = (!existing && agent.backend_kind != PEER_HANDOFF_BACKEND_KIND)
            .then(|| state.scatter_join_state.get(&cohort_key))
            .flatten()
            .filter(|join| join.last_joined_key.is_some())
            .map(|join| CohortEpochAdmission {
                cwd_hash,
                epoch: join.join_epoch.saturating_add(1),
            });
        persist_agent_admission(&state, &agent, cohort.clone())
            .map_err(|error| agent_persist_error(&agent, error))?;
        if let Some(cohort) = cohort {
            let join = state.scatter_join_state.entry(cohort_key).or_default();
            join.join_epoch = join.join_epoch.max(cohort.epoch);
        }
        let transitioned_terminal = is_agent_terminal_status(&agent.status)
            && previous_status
                .as_deref()
                .is_none_or(|status| !is_agent_terminal_status(status) || status != agent.status);
        let payload = autonomy_agent_json(&agent);
        state.agents.insert(agent.agent_id.clone(), agent.clone());
        // A carrier read can fail after the status changes. Retry same-status
        // delivery until the matching verdict has a delivered mark.
        let terminal_delivery_pending = is_agent_terminal_status(&agent.status)
            && state
                .delivered_child_marks
                .get(&child_completed_dedupe_key(
                    &agent_continuation_group_id(&agent),
                    &agent.session_id.0,
                    &agent.agent_id,
                ))
                .is_none_or(|mark| mark.status != agent.status);
        if transitioned_terminal || terminal_delivery_pending {
            enqueue_agent_terminal_continuations(&mut state, &agent);
        }
        Ok(payload)
    }

    pub(crate) async fn run_native_specialist(
        &self,
        request: NativeSpecialistLaunchRequest,
    ) -> Result<NativeSpecialistRunResult, RpcError> {
        let NativeSpecialistLaunchRequest {
            agent_id,
            parent_agent_id,
            session_id,
            profile_id,
            role,
            nickname,
            task,
            cwd,
            llm,
            memory,
            tools,
            system_prompt,
            agent_config,
            task_ledger_path,
            event_tx,
            dispatch_policy,
        } = request;

        let agent_id = agent_id.unwrap_or_else(|| format!("native-{}", uuid::Uuid::now_v7()));
        let path = format!(
            "{}/{}",
            parent_agent_id.as_deref().unwrap_or("master"),
            agent_id
        );
        if let Some(policy) = dispatch_policy.as_ref() {
            let backend = octos_agent::DispatchBackendMetadata::sandboxed(
                NATIVE_SPECIALIST_BACKEND_KIND,
                cwd.to_string_lossy().into_owned(),
            );
            let task_payload = json!({
                "task": task.as_str(),
                "cwd": cwd.to_string_lossy().into_owned(),
            });
            if let Err(denial) = octos_agent::enforce_dispatch_gates_for_backend(
                policy.as_ref(),
                &backend,
                octos_agent::DispatchTarget {
                    dispatch_id: &agent_id,
                    tool_name: NATIVE_SPECIALIST_BACKEND_KIND,
                    task: &task_payload,
                },
            )
            .await
            {
                return Err(autonomy_error(
                    kinds::AGENT_CONTROL_FORBIDDEN,
                    format!(
                        "dispatch rejected by policy ({}): {}",
                        denial.last_dispatch_outcome, denial.reason
                    ),
                    Some(&session_id),
                    Some(&profile_id),
                    Some(("agent_id", agent_id.as_str())),
                    true,
                ));
            }
        }
        // Register before publishing the running event so an immediate
        // interrupt can signal the worker before its first await.
        let cancel_token = self.register_agent_cancellation(&agent_id);

        let workspace_scope = WorkspaceScope::from_path(&cwd);
        let initial_agent = match self.upsert_agent_scoped(
            AgentUpsert {
                agent_id: agent_id.clone(),
                parent_agent_id: parent_agent_id.clone(),
                session_id: session_id.clone(),
                task_id: None,
                path,
                role: role.clone(),
                nickname: nickname.clone(),
                backend_kind: NATIVE_SPECIALIST_BACKEND_KIND.to_owned(),
                status: "running".to_owned(),
                last_task: Some(task.clone()),
                cwd: Some(cwd.to_string_lossy().into_owned()),
                profile_id: profile_id.clone(),
            },
            workspace_scope,
        ) {
            Ok(agent) => agent,
            Err(error) => {
                self.deregister_agent_cancellation(&agent_id);
                return Err(error);
            }
        };
        let supervisor = tools.supervisor();
        let raw_task_id = supervisor.register_with_lineage(
            "native_agent",
            &agent_id,
            Some(&session_id.to_string()),
            task_ledger_path.as_deref().and_then(Path::to_str),
        );
        let task_id = raw_task_id
            .parse::<TaskId>()
            .ok()
            .filter(|_| !raw_task_id.is_empty());
        if !raw_task_id.is_empty() {
            let template = RoleTemplate::for_name(&role);
            let runtime_policy_stamp = template
                .map(|template| {
                    template.runtime_policy_stamp(
                        "supervisor",
                        NATIVE_SPECIALIST_BACKEND_KIND,
                        None,
                    )
                })
                .unwrap_or_else(|| {
                    json!({
                        "template_id": "m14-c.subagent_runtime.v1",
                        "role": role.clone(),
                        "source": "supervisor",
                        "backend": NATIVE_SPECIALIST_BACKEND_KIND,
                        "tool_policy_id": "coding-v1",
                    })
                });
            supervisor.set_m13b_projection(
                &raw_task_id,
                Some("supervisor".to_owned()),
                Some(role.clone()),
                Some(task.chars().take(160).collect()),
                Some(0),
                Some(runtime_policy_stamp),
            );
            supervisor.mark_running(&raw_task_id);
            supervisor.mark_runtime_state(
                &raw_task_id,
                octos_agent::TaskRuntimeState::ExecutingTool,
                Some(
                    json!({
                        "workflow_kind": "native_specialist",
                        "current_phase": "model_run",
                        "progress_message": format!("{nickname} is running"),
                    })
                    .to_string(),
                ),
            );
        }

        if let Some(agent) = self.state().agents.get_mut(&agent_id) {
            agent.task_id = task_id.clone();
        }
        // The native specialist shares its parent's context manager, so its
        // dispatch contract describes externally managed context.
        let native_contract = DispatchContextContract::external_unmanaged(
            "native_specialist_context_not_yet_managed",
        )
        .with_backend_kind(NATIVE_SPECIALIST_BACKEND_KIND)
        .with_agent_id(agent_id.clone())
        .with_risk("medium")
        .with_parent_session_key(Some(session_id.to_string()))
        .with_child_session_key(Some(agent_id.clone()));
        let agent = self
            .set_agent_context_contract(&agent_id, &session_id, &profile_id, native_contract)
            .unwrap_or(initial_agent);
        emit_native_specialist_event(
            &event_tx,
            methods::AGENT_UPDATED,
            json!({
                "session_id": session_id.clone(),
                "agent": agent,
            }),
        );

        let mut child_tools = tools.snapshot_excluding(&[]);
        child_tools.clear_spawn_only();
        let child_tools = Arc::new(child_tools);
        let mut worker =
            Agent::new_shared(AgentId::new(agent_id.clone()), llm, child_tools, memory)
                .with_config(agent_config.unwrap_or_else(native_specialist_agent_config))
                .with_workspace_root(cwd.clone());
        if let Some(system_prompt) = system_prompt {
            worker = worker.with_system_prompt(system_prompt);
        }
        // Child registries share the catalog but the dispatcher must resolve
        // tools through the worker's own registry.
        worker.wire_mofa_make_dispatcher();

        let run = worker.process_message(&task, &[], Vec::new());
        tokio::pin!(run);
        let cancel_wait = cancel_token.notified();
        tokio::pin!(cancel_wait);
        let result = tokio::select! {
            biased;
            _ = &mut cancel_wait => {
                Err(eyre::eyre!("native specialist cancelled"))
            }
            result = &mut run => result,
        };
        let cancelled = !self.state().cancellations.contains_key(&agent_id)
            && self.agent_status_is_terminal(&agent_id);
        let outcome = crate::conversation_outcome::ConversationOutcome::from_result(result);
        let incomplete = outcome.is_incomplete();
        let (status, output, artifacts) = match outcome {
            crate::conversation_outcome::ConversationOutcome::Complete(response)
            | crate::conversation_outcome::ConversationOutcome::Incomplete { partial: response } => {
                let output = response.content.clone();
                let artifacts = native_specialist_artifacts(
                    &cwd,
                    &output,
                    response
                        .files_to_send
                        .iter()
                        .chain(response.files_modified.iter()),
                );
                (
                    if incomplete { "failed" } else { "completed" }.to_owned(),
                    crate::conversation_outcome::display_incomplete(output, incomplete),
                    artifacts,
                )
            }
            crate::conversation_outcome::ConversationOutcome::Failed(error) if cancelled => {
                let output = format!("Native specialist cancelled: {error}");
                ("interrupted".to_owned(), output, Vec::new())
            }
            crate::conversation_outcome::ConversationOutcome::Failed(error) => {
                let output = format!("Native specialist failed: {error}");
                ("failed".to_owned(), output, Vec::new())
            }
        };
        self.deregister_agent_cancellation(&agent_id);

        if !output.is_empty() {
            self.append_agent_output(&agent_id, &session_id, &profile_id, &output)?;
            emit_native_specialist_event(
                &event_tx,
                methods::AGENT_OUTPUT_DELTA,
                json!({
                    "session_id": session_id.clone(),
                    "agent_id": agent_id.clone(),
                    "cursor": OutputCursor { offset: output.len() as u64 },
                    "text": output,
                }),
            );
        }

        if !artifacts.is_empty() {
            self.set_agent_artifacts(&agent_id, &session_id, &profile_id, artifacts.clone())?;
            emit_native_specialist_event(
                &event_tx,
                methods::AGENT_ARTIFACT_UPDATED,
                json!({
                    "session_id": session_id.clone(),
                    "agent_id": agent_id.clone(),
                    "artifacts": artifacts.iter().map(agent_artifact_json).collect::<Vec<_>>(),
                }),
            );
        }

        let final_status = if self.agent_status_is_terminal(&agent_id) {
            self.agent_status(&agent_id).unwrap_or(status)
        } else {
            if !raw_task_id.is_empty() {
                if status == "completed" {
                    supervisor.mark_completed(
                        &raw_task_id,
                        artifacts
                            .iter()
                            .filter_map(|artifact| artifact.path.clone())
                            .collect(),
                    );
                    supervisor.set_m13b_projection(
                        &raw_task_id,
                        None,
                        None,
                        Some(output.chars().take(1200).collect()),
                        Some(artifacts.len() as u32),
                        None,
                    );
                } else {
                    supervisor.mark_failed(&raw_task_id, output.clone());
                    supervisor.set_m13b_projection(
                        &raw_task_id,
                        None,
                        None,
                        Some(output.chars().take(1200).collect()),
                        Some(artifacts.len() as u32),
                        None,
                    );
                }
            }
            let agent = self.set_agent_status(
                &agent_id,
                &session_id,
                &profile_id,
                &status,
                Some(output.chars().take(1200).collect()),
            )?;
            emit_native_specialist_event(
                &event_tx,
                methods::AGENT_UPDATED,
                json!({
                    "session_id": session_id.clone(),
                    "agent": agent,
                }),
            );
            status
        };

        Ok(NativeSpecialistRunResult {
            agent_id,
            task_id,
            status: final_status,
            output_len: output.len(),
            artifacts,
        })
    }

    fn agent_status(&self, agent_id: &str) -> Option<String> {
        self.state()
            .agents
            .get(agent_id)
            .map(|agent| agent.status.clone())
    }

    fn agent_status_is_terminal(&self, agent_id: &str) -> bool {
        self.agent_status(agent_id)
            .is_some_and(|status| is_agent_terminal_status(&status))
    }

    pub(crate) fn register_agent_cancellation(&self, agent_id: &str) -> Arc<tokio::sync::Notify> {
        let token = Arc::new(tokio::sync::Notify::new());
        self.state()
            .cancellations
            .insert(agent_id.to_owned(), token.clone());
        token
    }

    pub(crate) fn deregister_agent_cancellation(&self, agent_id: &str) {
        self.state().cancellations.remove(agent_id);
    }

    /// A fast interrupt can precede the worker's first await. Retaining one
    /// notification permit lets that worker observe cancellation on startup.
    pub(crate) fn signal_agent_cancellation(&self, agent_id: &str) -> bool {
        let token = self.state().cancellations.remove(agent_id);
        if let Some(token) = token {
            token.notify_one();
            true
        } else {
            false
        }
    }

    pub(crate) fn set_agent_context_contract(
        &self,
        agent_id: &str,
        session_id: &SessionKey,
        profile_id: &str,
        contract: DispatchContextContract,
    ) -> Result<Value, RpcError> {
        let mut state = self.state();
        let request = AgentRequest {
            agent_id: agent_id.to_owned(),
            session_id: Some(session_id.clone()),
            profile_id: profile_id.to_owned(),
        };
        let agent = state
            .agents
            .get_mut(agent_id)
            .ok_or_else(|| agent_not_found_error(&request))?;
        ensure_agent_control_scope(agent, Some(session_id), profile_id)?;
        agent.context_contract = Some(contract);
        agent.updated_at_ms = now_ms();
        Ok(autonomy_agent_json(agent))
    }

    pub(crate) fn set_agent_status(
        &self,
        agent_id: &str,
        session_id: &SessionKey,
        profile_id: &str,
        status: &str,
        last_task: Option<String>,
    ) -> Result<Value, RpcError> {
        let mut state = self.state();
        let request = AgentRequest {
            agent_id: agent_id.to_owned(),
            session_id: Some(session_id.clone()),
            profile_id: profile_id.to_owned(),
        };
        let agent = state
            .agents
            .get(agent_id)
            .ok_or_else(|| agent_not_found_error(&request))?;
        ensure_agent_control_scope(agent, Some(session_id), profile_id)?;
        let mut agent = agent.clone();
        agent.status = status.to_owned();
        if let Some(last_task) = last_task {
            agent.last_task = Some(last_task);
        }
        agent.updated_at_ms = now_ms();
        persist_agent_started(&state, &agent)
            .map_err(|error| agent_persist_error(&agent, error))?;
        state.agents.insert(agent_id.to_owned(), agent.clone());
        let payload = autonomy_agent_json(&agent);
        if is_agent_terminal_status(&agent.status) {
            enqueue_agent_terminal_continuations(&mut state, &agent);
        }
        Ok(payload)
    }

    // Keep optional parameters aligned with the RPC fields so this entry
    // point can accept the wire payload directly.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_agent_ping(
        &self,
        agent_id: &str,
        session_id: &SessionKey,
        profile_id: &str,
        ping_id: Option<String>,
        state_label: Option<String>,
        message: Option<String>,
        progress_percent: Option<u8>,
    ) -> Result<Value, RpcError> {
        let mut state = self.state();
        let request = AgentRequest {
            agent_id: agent_id.to_owned(),
            session_id: Some(session_id.clone()),
            profile_id: profile_id.to_owned(),
        };
        let agent = state
            .agents
            .get_mut(agent_id)
            .ok_or_else(|| agent_not_found_error(&request))?;
        ensure_agent_control_scope(agent, Some(session_id), profile_id)?;
        if !is_agent_terminal_status(&agent.status) {
            agent.status = "running".to_owned();
        }
        if let Some(message) = message.as_ref().filter(|message| !message.is_empty()) {
            agent.last_task = Some(message.clone());
        }
        agent.updated_at_ms = now_ms();
        let agent = agent.clone();
        persist_agent_heartbeat(
            &state,
            &agent,
            ping_id,
            state_label,
            message,
            progress_percent,
        );
        Ok(autonomy_agent_json(&agent))
    }

    pub(crate) fn append_agent_output(
        &self,
        agent_id: &str,
        session_id: &SessionKey,
        profile_id: &str,
        text: &str,
    ) -> Result<(), RpcError> {
        let mut state = self.state();
        let request = AgentRequest {
            agent_id: agent_id.to_owned(),
            session_id: Some(session_id.clone()),
            profile_id: profile_id.to_owned(),
        };
        let agent = state
            .agents
            .get_mut(agent_id)
            .ok_or_else(|| agent_not_found_error(&request))?;
        ensure_agent_control_scope(agent, Some(session_id), profile_id)?;
        agent.output.push_str(text);
        agent.updated_at_ms = now_ms();
        Ok(())
    }

    /// Supervisor status can be forwarded repeatedly. Fill an empty mirror
    /// once so a live specialist keeps its streamed output.
    pub(crate) fn set_agent_output_if_empty(
        &self,
        agent_id: &str,
        session_id: &SessionKey,
        profile_id: &str,
        text: &str,
    ) -> Result<bool, RpcError> {
        let mut state = self.state();
        let request = AgentRequest {
            agent_id: agent_id.to_owned(),
            session_id: Some(session_id.clone()),
            profile_id: profile_id.to_owned(),
        };
        let agent = state
            .agents
            .get_mut(agent_id)
            .ok_or_else(|| agent_not_found_error(&request))?;
        ensure_agent_control_scope(agent, Some(session_id), profile_id)?;
        if !agent.output.is_empty() {
            return Ok(false);
        }
        agent.output.push_str(text);
        agent.updated_at_ms = now_ms();
        Ok(true)
    }

    /// On terminal replay, the supervisor's final output supersedes a
    /// restored summary. Live mirrors use the fill-once path.
    pub(crate) fn set_agent_output_forced(
        &self,
        agent_id: &str,
        session_id: &SessionKey,
        profile_id: &str,
        text: &str,
    ) -> Result<bool, RpcError> {
        let mut state = self.state();
        let request = AgentRequest {
            agent_id: agent_id.to_owned(),
            session_id: Some(session_id.clone()),
            profile_id: profile_id.to_owned(),
        };
        let agent = state
            .agents
            .get_mut(agent_id)
            .ok_or_else(|| agent_not_found_error(&request))?;
        ensure_agent_control_scope(agent, Some(session_id), profile_id)?;
        agent.output.clear();
        agent.output.push_str(text);
        agent.updated_at_ms = now_ms();
        Ok(true)
    }

    pub(crate) fn set_agent_artifacts(
        &self,
        agent_id: &str,
        session_id: &SessionKey,
        profile_id: &str,
        artifacts: Vec<AgentArtifactRecord>,
    ) -> Result<Value, RpcError> {
        let mut state = self.state();
        let request = AgentRequest {
            agent_id: agent_id.to_owned(),
            session_id: Some(session_id.clone()),
            profile_id: profile_id.to_owned(),
        };
        let agent = state
            .agents
            .get_mut(agent_id)
            .ok_or_else(|| agent_not_found_error(&request))?;
        ensure_agent_control_scope(agent, Some(session_id), profile_id)?;
        agent.artifacts = artifacts;
        agent.updated_at_ms = now_ms();
        let agent = agent.clone();
        persist_agent_artifacts(&state, &agent);
        Ok(autonomy_agent_json(&agent))
    }

    #[cfg(test)]
    pub(crate) fn drain_ready_continuations_for_session(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
        runtime_state: MasterContinuationRuntimeState,
        max_items: usize,
    ) -> Vec<QueuedMasterContinuation> {
        let mut state = self.state();
        // Retry scatter persistence before draining. Popping the item removes
        // the last live opportunity to persist its join.
        retry_pending_unpersisted_scatters(&mut state);
        Self::drain_ready_continuations_locked(
            &mut state,
            session_id,
            profile_id,
            runtime_state,
            max_items,
        )
    }

    /// Pop and claim under one lock. An early claim would suppress this drain's
    /// due work, while a later claim would allow a second dispatcher in.
    pub(crate) fn drain_and_claim_ready_continuation_for_session(
        &'static self,
        session_id: &SessionKey,
        profile_id: &str,
        runtime_state: MasterContinuationRuntimeState,
        max_items: usize,
    ) -> (
        Vec<QueuedMasterContinuation>,
        Option<GoalDispatchInFlightGuard>,
    ) {
        let mut state = self.state();
        // Check occupancy before popping even prequeued work. A second guard
        // could otherwise clear the first dispatcher's claim.
        if in_flight_marker_is_held(&state, session_id) {
            return (Vec::new(), None);
        }
        // Persist outstanding scatters while the pending items still provide a
        // retry point.
        retry_pending_unpersisted_scatters(&mut state);
        let kept = Self::drain_ready_continuations_locked(
            &mut state,
            session_id,
            profile_id,
            runtime_state,
            max_items,
        );
        let guard = if kept.is_empty() {
            None
        } else {
            let generation = next_in_flight_generation();
            state.in_flight_goal_sessions.insert(
                session_id.clone(),
                InFlightMarker {
                    generation,
                    marked_at_ms: now_ms_u64(),
                },
            );
            Some(GoalDispatchInFlightGuard {
                orchestrator: self,
                session_id: session_id.clone(),
                generation,
                disarmed: false,
            })
        };
        (kept, guard)
    }

    /// The caller holds state across this drain and the optional claim, so
    /// another dispatcher cannot enqueue in between.
    fn drain_ready_continuations_locked(
        state: &mut AutonomyRuntimeState,
        session_id: &SessionKey,
        profile_id: &str,
        runtime_state: MasterContinuationRuntimeState,
        max_items: usize,
    ) -> Vec<QueuedMasterContinuation> {
        let now = now_ms();
        enqueue_due_loop_continuations(state, session_id, profile_id, runtime_state, now);
        // Post-turn accounting starts the minimum interval. Recheck due goals
        // here once that interval has elapsed.
        enqueue_due_goal_continuations(state, session_id, profile_id, runtime_state, now);
        // A fresh wake may share its queue with an older, stale item. Refill after
        // each discard so stale work cannot consume the caller's delivery budget.
        let mut kept: Vec<QueuedMasterContinuation> = Vec::with_capacity(max_items.min(32));
        while kept.len() < max_items {
            let remaining = max_items - kept.len();
            let drained = state.continuations.drain_ready_for_session_if(
                runtime_state,
                remaining,
                &session_id.to_string(),
                profile_id,
                |item| {
                    !state
                        .pending_unpersisted_scatters
                        .contains_key(item.dedupe_key.as_str())
                },
            );
            if drained.is_empty() {
                break;
            }
            for mut item in drained {
                if pending_continuation_is_schedulable(&*state, &item) {
                    // Bind unbound restored work while popping it. A goal created after
                    // enqueue is a replacement and must never receive that turn or its charge.
                    match bind_unbound_goal_continuation_at_drain(state, session_id, &mut item) {
                        UnboundGoalBinding::Keep => kept.push(item),
                        UnboundGoalBinding::Stale => {
                            if let Some(store) = state.supervisor_store.as_ref() {
                                let _ = store.record_continuation_completed(
                                    item.group_id.as_str(),
                                    item.dedupe_key.as_str(),
                                    now_ms_u64(),
                                    Some(
                                        "discarded:unbound_goal_continuation_stale (#2066)".into(),
                                    ),
                                    0,
                                );
                            }
                            tracing::debug!(
                                session_key = %session_id.0,
                                profile_id = %profile_id,
                                reason = ?item.reason,
                                continuation_id = ?item.id,
                                "dropping legacy unbound goal continuation at drain: \
                                 the live goal postdates it (#2066 round 3)"
                            );
                        }
                    }
                } else {
                    // Tombstone only work whose owner is gone. Resuming a paused owner can
                    // reuse the same key, and a completed record outranks a new queued one.
                    if stale_drop_should_tombstone(&*state, &item)
                        && let Some(store) = state.supervisor_store.as_ref()
                    {
                        let _ = store.record_continuation_completed(
                            item.group_id.as_str(),
                            item.dedupe_key.as_str(),
                            now_ms_u64(),
                            Some("discarded:stale_at_drain (#1150)".into()),
                            0,
                        );
                    }
                    tracing::debug!(
                        session_key = %session_id.0,
                        profile_id = %profile_id,
                        reason = ?item.reason,
                        continuation_id = ?item.id,
                        goal_id = ?item.goal_id,
                        loop_id = ?item.loop_id,
                        "dropping stale continuation at drain site (#1150)"
                    );
                }
            }
        }
        coalesce_terminal_continuations(state, session_id, profile_id, &mut kept);
        for item in &kept {
            retire_scatter_retry(state, item);
        }
        kept
    }

    pub(crate) fn due_loop_targets(
        &self,
        profile_filter: Option<&str>,
        max_items: usize,
    ) -> Vec<(SessionKey, String)> {
        self.due_loop_targets_with_filter(profile_filter, max_items, None)
    }

    /// Apply the workspace filter before counting targets so deferred
    /// sessions cannot exhaust the limit ahead of runnable work.
    pub(crate) fn due_loop_targets_with_filter(
        &self,
        profile_filter: Option<&str>,
        max_items: usize,
        runnable: Option<&LoopRunnableFilter<'_>>,
    ) -> Vec<(SessionKey, String)> {
        if max_items == 0 {
            return Vec::new();
        }

        let state = self.state();
        let now = now_ms();
        let now_system = SystemTime::now();
        let mut targets = Vec::new();
        for loop_record in state.loops.values() {
            // Self-paced and maintenance loops also schedule by next-run time.
            // Mode-specific decisions happen when the loop fires.
            if loop_record.status != "active"
                || loop_record.expires_at_ms <= now
                || profile_filter.is_some_and(|profile_id| loop_record.profile_id != profile_id)
                || loop_record
                    .next_run_at_ms
                    .is_none_or(|next_run_at| next_run_at > now)
            {
                continue;
            }
            let target = (
                loop_record.session_id.clone(),
                loop_record.profile_id.clone(),
            );
            if runnable.is_some_and(|is_runnable| !is_runnable(&target.0, &target.1)) {
                continue;
            }
            if !targets.contains(&target) {
                targets.push(target);
                if targets.len() >= max_items {
                    break;
                }
            }
        }
        // A due goal can be the session's only work. Visiting it lets the drain
        // enqueue the next continuation.
        if targets.len() < max_items {
            let idle_state = GoalRuntimeIdleState::idle();
            for (session_id, goal) in &state.goals {
                if profile_filter.is_some_and(|profile_id| goal.profile_id != profile_id) {
                    continue;
                }
                // A long turn can outlive the minimum interval. Its in-flight claim
                // protects it until post-turn accounting finishes.
                if in_flight_marker_is_held(&state, session_id) {
                    continue;
                }
                if !goal_policy_allows_fire(goal, idle_state, now_system, now) {
                    continue;
                }
                if runnable.is_some_and(|is_runnable| !is_runnable(session_id, &goal.profile_id)) {
                    continue;
                }
                let target = (session_id.clone(), goal.profile_id.clone());
                if !targets.contains(&target) {
                    targets.push(target);
                    if targets.len() >= max_items {
                        break;
                    }
                }
            }
        }
        // A budget-limited goal can still have a queued wrap-up. Scan pending work
        // even when neither an active goal nor a loop schedules this session.
        if targets.len() < max_items {
            let mut seen_targets: std::collections::HashSet<(SessionKey, String)> =
                targets.iter().cloned().collect();
            for item in state.continuations.pending_items() {
                if profile_filter.is_some_and(|profile_id| item.profile_id.as_str() != profile_id) {
                    continue;
                }
                if !pending_continuation_is_schedulable(&state, item) {
                    continue;
                }
                let session_key = SessionKey(item.session_id.as_str().to_owned());
                if runnable
                    .is_some_and(|is_runnable| !is_runnable(&session_key, item.profile_id.as_str()))
                {
                    continue;
                }
                let target = (session_key, item.profile_id.as_str().to_owned());
                if seen_targets.insert(target.clone()) {
                    targets.push(target);
                    if targets.len() >= max_items {
                        break;
                    }
                }
            }
        }
        targets
    }

    pub(crate) fn mark_continuation_started(&self, continuation: &QueuedMasterContinuation) {
        let mut state = self.state();
        retire_scatter_retry(&mut state, continuation);
        if let Some(store) = state.supervisor_store.as_ref() {
            // Record the revision this delivery claimed so a delayed start cannot
            // mark a newer queued attempt as running.
            let _ = store.record_continuation_started(
                continuation.group_id.as_str(),
                continuation.dedupe_key.as_str(),
                now_ms_u64(),
                continuation.persisted_attempt,
            );
        }
    }

    pub(crate) fn mark_continuation_completed(
        &self,
        continuation: &QueuedMasterContinuation,
        result: Option<String>,
    ) {
        let mut state = self.state();
        retire_scatter_retry(&mut state, continuation);
        if let Some(store) = state.supervisor_store.as_ref() {
            // A correction can enqueue a newer attempt before the old turn ends.
            // Complete only the revision that actually ran.
            let _ = store.record_continuation_completed(
                continuation.group_id.as_str(),
                continuation.dedupe_key.as_str(),
                now_ms_u64(),
                result,
                continuation.persisted_attempt,
            );
        }
    }

    /// Stamp dispatch immediately to suppress another due scan during the turn.
    /// Post-turn accounting owns the counters once actual spend is known.
    pub(crate) fn record_goal_dispatch_timestamp_only(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
    ) -> bool {
        let now = now_ms();
        let mut state = self.state();
        let Some(goal) = state.goals.get_mut(session_id) else {
            return false;
        };
        if goal.profile_id != profile_id {
            return false;
        }
        goal.last_continued_at_ms = now;
        goal.updated_at_ms = now;
        let snapshot = goal.clone();
        persist_goal_state(&state, session_id, &snapshot, false);
        true
    }

    /// Refresh only on observable output. A wedged future can still hold its
    /// guard and must eventually lose its marker.
    pub(crate) fn touch_goal_dispatch_in_flight(&self, session_id: &SessionKey) {
        if let Some(marker) = self.state().in_flight_goal_sessions.get_mut(session_id) {
            marker.marked_at_ms = now_ms_u64();
        }
    }

    /// A turn can resume producing after its marker expires. Its heartbeat
    /// must never extend a replacement turn's claim.
    pub(crate) fn touch_goal_dispatch_in_flight_generation(
        &self,
        session_id: &SessionKey,
        generation: u64,
    ) {
        let mut state = self.state();
        match state.in_flight_goal_sessions.get_mut(session_id) {
            Some(marker) if marker.generation == generation => {
                marker.marked_at_ms = now_ms_u64();
            }
            Some(marker) => {
                tracing::debug!(
                    session = %session_id,
                    held_generation = marker.generation,
                    caller_generation = generation,
                    "in-flight refresh skipped: the marker belongs to a different \
                     turn incarnation"
                );
            }
            None => {}
        }
    }

    /// Release only the caller's generation because an evicted turn may
    /// unwind after another dispatcher has claimed the session.
    pub(crate) fn clear_goal_dispatch_in_flight_generation(
        &self,
        session_id: &SessionKey,
        generation: u64,
    ) -> bool {
        let mut state = self.state();
        let owned = state
            .in_flight_goal_sessions
            .get(session_id)
            .is_some_and(|marker| marker.generation == generation);
        if owned {
            state.in_flight_goal_sessions.remove(session_id);
        }
        owned
    }

    /// The marker has one owner. An interactive turn that cannot claim it still charges
    /// its spend without acquiring a guard that could clear another turn's marker.
    pub(crate) fn try_claim_goal_in_flight(
        &'static self,
        session_id: &SessionKey,
    ) -> Option<GoalDispatchInFlightGuard> {
        let mut state = self.state();
        if in_flight_marker_is_held(&state, session_id) {
            return None;
        }
        let generation = next_in_flight_generation();
        state.in_flight_goal_sessions.insert(
            session_id.clone(),
            InFlightMarker {
                generation,
                marked_at_ms: now_ms_u64(),
            },
        );
        Some(GoalDispatchInFlightGuard {
            orchestrator: self,
            session_id: session_id.clone(),
            generation,
            disarmed: false,
        })
    }

    /// Charge the goal bound at dispatch, even if it was cleared mid-turn.
    /// Return a terminal snapshot for the caller's metadata reconciliation.
    pub(crate) fn record_goal_turn(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
        expected_goal_id: Option<&str>,
        tokens_consumed: u64,
        elapsed_seconds: u64,
        // With no ledger directory the cost still accrues in memory, with no
        // additive disk write.
        ledger_data_dir: Option<&Path>,
    ) -> Option<AutonomyGoalRecord> {
        let now = now_ms();
        let now_system = SystemTime::now();
        let mut state = self.state();
        let live_chargeable = state.goals.get(session_id).is_some_and(|goal| {
            goal.profile_id == profile_id
                && expected_goal_id.is_none_or(|goal_id| goal_id == goal.goal_id)
        });
        if !live_chargeable {
            // Only a charge bound to the cleared goal can settle its tombstone. An
            // unbound charge cannot establish ownership after a replacement.
            let settle = accrue_cleared_goal_tombstone_charge(
                &mut state,
                session_id,
                profile_id,
                expected_goal_id,
                tokens_consumed,
                elapsed_seconds,
            );
            drop(state);
            if let Some((base, ledger_data_dir, tokens_delta, time_delta)) = settle {
                Self::offload_cleared_goal_settle(base, ledger_data_dir, tokens_delta, time_delta);
            }
            return None;
        }
        let goal = state
            .goals
            .get_mut(session_id)
            .expect("live_chargeable checked the record exists under this lock");
        // Compare revisions across accounting to distinguish an intent change
        // from a turn that spent nothing and made no progress.
        let prior_revision = goal.revision;
        let wrap_up = record_goal_turn_internal(goal, tokens_consumed, elapsed_seconds, now);
        if ledger_data_dir.is_some() {
            goal.ledger_additive_tokens =
                goal.ledger_additive_tokens.saturating_add(tokens_consumed);
            goal.ledger_additive_time_seconds = goal
                .ledger_additive_time_seconds
                .saturating_add(elapsed_seconds);
        }
        let goal_snapshot = goal.clone();
        persist_goal_state(&state, session_id, &goal_snapshot, false);
        // The additive writer owns this delta. Snapshot writers exclude additive
        // counters from their base so either write order charges the turn once.
        if let Some(profile_dir) = ledger_data_dir {
            Self::offload_goal_charge_delta(
                goal_ledger_row(&goal_snapshot),
                profile_dir.to_path_buf(),
                tokens_consumed,
                elapsed_seconds,
            );
        }
        if let Some(prompt) = wrap_up {
            // Wrap-up has a separate dedupe key and prompt so a pending ordinary
            // continuation cannot absorb it.
            enqueue_goal_wrap_up(&mut state, session_id, &goal_snapshot, prompt, now_system);
        }
        // Re-arm an active goal immediately while budget remains. Consecutive
        // turns with neither spend nor a revision change eventually park the goal.
        if goal_snapshot.status == "active"
            && goal_snapshot.token_budget > 0
            && goal_snapshot.tokens_used < goal_snapshot.token_budget
        {
            let progressed = tokens_consumed > 0 || goal_snapshot.revision != prior_revision;
            {
                let live = state
                    .goals
                    .get_mut(session_id)
                    .expect("goal_snapshot was just cloned from this slot");
                if progressed {
                    live.no_progress_turns = 0;
                } else {
                    live.no_progress_turns = live.no_progress_turns.saturating_add(1);
                    if live.no_progress_turns >= GOAL_NO_PROGRESS_TURN_LIMIT {
                        live.revision = live.revision.wrapping_add(1);
                        live.status = "blocked".to_owned();
                        tracing::warn!(
                            goal_id = %live.goal_id,
                            limit = GOAL_NO_PROGRESS_TURN_LIMIT,
                            "goal parked: turn-end hook saw no progress — resuming requires the user path"
                        );
                        let parked = live.clone();
                        persist_goal_state(&state, session_id, &parked, false);
                        return Some(parked);
                    }
                }
            }
            let live = state
                .goals
                .get(session_id)
                .cloned()
                .expect("goal re-read under the same lock");
            if enqueue_goal_continuation(&mut state, session_id, profile_id, &live).is_some() {
                tracing::info!(
                    goal_id = %goal_snapshot.goal_id,
                    "goal turn-end hook re-armed a zero-delay continuation (#26b)"
                );
            }
        }
        if matches!(goal_snapshot.status.as_str(), "complete" | "blocked") {
            Some(goal_snapshot)
        } else {
            None
        }
    }

    /// Sync terminal metadata and the stable counter base without appending a
    /// decision. The additive write owns the turn's cost regardless of commit order.
    pub(crate) fn reconcile_terminal_goal_ledger(
        &self,
        decided_by: &SessionKey,
        snapshot: &AutonomyGoalRecord,
        ledger_data_dir: &std::path::Path,
    ) {
        // Reconciliation alone should not create a ledger. The additive charge
        // can create its own row when needed.
        let ledger_path = Self::goal_ledger_dir(ledger_data_dir).join(format!(
            "{}.db",
            sanitize_filename_for_ledger(&snapshot.goal_id)
        ));
        if !ledger_path.is_file() {
            return;
        }
        // A terminal metadata sync carries no new decision. Its counter base
        // can arrive before or after the additive charge.
        self.sync_transition_to_ledger_blocking(
            ledger_data_dir,
            snapshot,
            "post-turn token reconcile",
            decided_by,
            false,
            false,
        );
    }

    /// Pin the active goal at turn start so later accounting can reject a
    /// replacement and protect the bound goal while the turn runs.
    pub(crate) fn active_goal_id(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
    ) -> Option<String> {
        // Peer sessions provide a wire key. Resolve the folder scope that the
        // creating session used to store the goal.
        let key = self.scoped_goal_key(session_id);
        let state = self.state();
        let goal = state.goals.get(&key)?;
        if goal.profile_id == profile_id && goal.status == "active" {
            Some(goal.goal_id.clone())
        } else {
            None
        }
    }

    /// Peer staging uses the profile-wide count to detect concurrent goals
    /// that may need separate worktrees.
    pub(crate) fn profile_active_goal_count(&self, profile_id: &str) -> usize {
        let state = self.state();
        state
            .goals
            .values()
            .filter(|goal| goal.profile_id == profile_id && goal.status == "active")
            .count()
    }

    /// The main-tree owner records its claim in its own ledger, which may
    /// differ from the caller's. Unreadable ledgers provide no claim.
    pub(crate) fn scan_main_tree_owner(
        &self,
        profile_data_dir: &std::path::Path,
    ) -> Option<String> {
        let dir = Self::goal_ledger_dir(profile_data_dir);
        let entries = std::fs::read_dir(&dir).ok()?;
        // First-writer precedence is local to each file. Across ledgers choose the
        // earliest claim, breaking timestamp ties by goal ID for deterministic results.
        let mut earliest: Option<(i64, String)> = None;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("db") {
                continue;
            }
            let Ok(ledger) = octos_fleet::GoalLedger::open(&path) else {
                continue;
            };
            let Ok(Some((owner, claimed_at))) =
                ledger.kv_get_with_time(octos_fleet::GoalLedger::MAIN_TREE_OWNER_KEY)
            else {
                continue;
            };
            let wins = match &earliest {
                None => true,
                Some((best_at, best_owner)) => (claimed_at, &owner) < (*best_at, best_owner),
            };
            if wins {
                earliest = Some((claimed_at, owner));
            }
        }
        earliest.map(|(_, owner)| owner)
    }

    /// Record a first-writer claim in the goal's ledger so main-tree
    /// ownership survives a process restart.
    pub(crate) fn claim_main_tree_owner(&self, profile_data_dir: &std::path::Path, goal_id: &str) {
        let ledger_dir = Self::goal_ledger_dir(profile_data_dir);
        if let Err(error) = std::fs::create_dir_all(&ledger_dir) {
            tracing::warn!(%error, "main-tree owner claim: ledger dir create failed (best-effort)");
            return;
        }
        let ledger_path = Self::goal_ledger_path(profile_data_dir, goal_id);
        let ledger = match octos_fleet::GoalLedger::open(&ledger_path) {
            Ok(ledger) => ledger,
            Err(error) => {
                tracing::warn!(%error, ledger = %ledger_path.display(),
                    "main-tree owner claim: ledger open failed (best-effort)");
                return;
            }
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        match ledger.claim_main_tree_owner(goal_id, now) {
            Ok(owner) if owner != goal_id => tracing::info!(
                owner = %owner,
                claimant = %goal_id,
                "main tree already owned — claim ignored (first-writer-wins)"
            ),
            Ok(_) => tracing::info!(owner = %goal_id, "main-tree owner recorded"),
            Err(error) => tracing::warn!(%error, "main-tree owner claim failed (best-effort)"),
        }
    }

    /// Re-read the branch and ownership on each shell invocation. The process-wide
    /// provider can serve different bound goals as the shared tree changes.
    pub(crate) fn install_main_tree_sovereignty(
        profile_data_dir: std::path::PathBuf,
        main_tree_root: std::path::PathBuf,
    ) {
        let profile_data_dir_for_closure = profile_data_dir.clone();
        octos_agent::tools::shell::set_main_tree_sovereignty_provider(Some(std::sync::Arc::new(
            move |caller_goal_id: Option<&str>| {
                let root = main_tree_root.clone();
                let branch = std::process::Command::new("git")
                    .arg("-C")
                    .arg(&root)
                    .args(["symbolic-ref", "--quiet", "--short", "HEAD"])
                    .output()
                    .ok()
                    .filter(|out| out.status.success())
                    .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
                    .filter(|b| !b.is_empty());
                let orchestrator = default_agent_orchestrator();
                // A bound caller working a non-default branch can claim the main tree.
                // Existing claims keep their precedence.
                if let (Some(b), Some(goal)) = (branch.as_deref(), caller_goal_id) {
                    if b != "main" && b != "master" {
                        orchestrator.claim_main_tree_owner(&profile_data_dir_for_closure, goal);
                    }
                }
                let owner_goal_id =
                    orchestrator.scan_main_tree_owner(&profile_data_dir_for_closure);
                Some(octos_agent::tools::shell::MainTreeSovereigntyContext {
                    main_tree_root: root,
                    main_tree_branch: branch,
                    owner_goal_id,
                    caller_goal_id: caller_goal_id.map(str::to_owned),
                })
            },
        )));
    }

    /// A paused or completed goal can still own stranded task rows.
    /// Reconciliation therefore resolves the binding at any status.
    pub(crate) fn bound_goal_id(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
    ) -> Option<String> {
        let key = self.scoped_goal_key(session_id);
        let state = self.state();
        let goal = state.goals.get(&key)?;
        (goal.profile_id == profile_id).then(|| goal.goal_id.clone())
    }

    /// Interactive turns consume goal tokens and time without advancing the
    /// autonomous schedule or its hourly continuation limit.
    pub(crate) fn charge_active_goal_tokens(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
        expected_goal_id: &str,
        tokens_consumed: u64,
        elapsed_seconds: u64,
        ledger_data_dir: Option<&Path>,
    ) -> Option<Value> {
        self.charge_goal_tokens_gated(
            session_id,
            profile_id,
            expected_goal_id,
            tokens_consumed,
            elapsed_seconds,
            false,
            ledger_data_dir,
        )
    }

    /// The turn's charge can exhaust the budget before its verifier returns.
    /// Allow verifier spend to settle on that same budget-limited goal.
    #[allow(clippy::too_many_arguments)]
    fn charge_goal_tokens_gated(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
        expected_goal_id: &str,
        tokens_consumed: u64,
        elapsed_seconds: u64,
        allow_budget_limited: bool,
        ledger_data_dir: Option<&Path>,
    ) -> Option<Value> {
        if tokens_consumed == 0 && elapsed_seconds == 0 {
            return None;
        }
        // Resolve the wire ID to the folder key used at goal creation so
        // accounting reaches the turn's bound workspace.
        let key = self.scoped_goal_key(session_id);
        let now = now_ms();
        let now_system = SystemTime::now();
        let mut state = self.state();
        // Match both profile and turn-start identity. A shared wire or a
        // mid-turn replacement must never receive another goal's spend.
        let live_chargeable = state
            .goals
            .get(&key)
            .is_some_and(|goal| goal.profile_id == profile_id && goal.goal_id == expected_goal_id);
        if !live_chargeable {
            // A cleared goal can still accrue its bound turn's charge. It has no
            // live client goal to repaint or schedule.
            let settle = accrue_cleared_goal_tombstone_charge(
                &mut state,
                &key,
                profile_id,
                Some(expected_goal_id),
                tokens_consumed,
                elapsed_seconds,
            );
            drop(state);
            if let Some((base, ledger_data_dir, tokens_delta, time_delta)) = settle {
                Self::offload_cleared_goal_settle(base, ledger_data_dir, tokens_delta, time_delta);
            }
            return None;
        }
        let goal = state
            .goals
            .get_mut(&key)
            .expect("live_chargeable checked the record exists under this lock");
        let status_ok =
            goal.status == "active" || (allow_budget_limited && goal.status == "budget_limited");
        if !status_ok {
            return None;
        }
        goal.updated_at_ms = now;
        goal.tokens_used = goal.tokens_used.saturating_add(tokens_consumed);
        goal.time_used_seconds = goal.time_used_seconds.saturating_add(elapsed_seconds);
        // Drain checks the goal's status. Crossing the token cap must change
        // that status even if a continuation is already queued.
        let goal_id = goal.goal_id.clone();
        let wrap_up_prompt = {
            let exhausted = goal.token_budget > 0
                && goal.tokens_used >= goal.token_budget
                && !goal.wrap_up_emitted;
            if exhausted {
                goal.status = "budget_limited".to_owned();
                goal.wrap_up_emitted = true;
                Some(goal_budget_wrap_up_prompt(
                    &goal_id,
                    goal.tokens_used,
                    goal.token_budget,
                ))
            } else {
                None
            }
        };
        if ledger_data_dir.is_some() {
            goal.ledger_additive_tokens =
                goal.ledger_additive_tokens.saturating_add(tokens_consumed);
            goal.ledger_additive_time_seconds = goal
                .ledger_additive_time_seconds
                .saturating_add(elapsed_seconds);
        }
        let snapshot = goal.clone();
        let profile_for_event = snapshot.profile_id.clone();
        // Persist the goal and its wrap-up under the same scoped key so restore
        // and drain resolve the same record.
        persist_goal_state(&state, &key, &snapshot, false);
        // Exclude all offloaded deltas from the stable base so a later
        // transition cannot count earlier verifier or turn spend twice.
        if let Some(profile_dir) = ledger_data_dir {
            Self::offload_goal_charge_delta(
                goal_ledger_row(&snapshot),
                profile_dir.to_path_buf(),
                tokens_consumed,
                elapsed_seconds,
            );
        }
        if let Some(prompt) = wrap_up_prompt {
            enqueue_goal_wrap_up(&mut state, &key, &snapshot, prompt, now_system);
        }
        // Order updates by the scope actually charged. Several folders can
        // share the wire ID carried in the client event.
        let generation = next_goal_event_generation(&mut state, &key);
        // Goal chips use wire IDs even when their backing records have
        // folder-scoped storage keys.
        Some(json!({
            "session_id": wire_key_from_goal_key(&key),
            "profile_id": profile_for_event,
            "goal": autonomy_goal_json(&snapshot),
            "generation": generation,
            "transition_actor": "backend",
        }))
    }

    /// Charge each verifier call before applying its verdict. Completion closes
    /// accounting, and a turn that just exhausted its budget still owes verifier spend.
    pub(crate) fn charge_goal_verifier_usage(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
        expected_goal_id: Option<&str>,
        usage: &octos_llm::TokenUsage,
        ledger_data_dir: Option<&Path>,
    ) -> Option<Value> {
        let expected_goal_id = expected_goal_id?;
        let tokens = u64::from(usage.input_tokens).saturating_add(u64::from(usage.output_tokens));
        if tokens == 0 {
            return None;
        }
        self.charge_goal_tokens_gated(
            session_id,
            profile_id,
            expected_goal_id,
            tokens,
            0,
            true,
            ledger_data_dir,
        )
    }

    /// Replay verdicts for the same scope and evidence. Unreadable storage
    /// keeps the goal open, and transient failures replay only during cooldown.
    pub(crate) async fn verify_goal_completion_bounded(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
        snapshot: &GoalVerificationSnapshot,
        provider: Arc<dyn LlmProvider>,
        evidence: &str,
        data_dir: Option<&std::path::Path>,
    ) -> crate::autonomy::goal_loop_runtime::GoalVerifierOutcome {
        use crate::autonomy::goal_loop_runtime::{
            GoalCompletionVerdict, GoalVerifierFailureKind, GoalVerifierOutcome,
        };

        let digest = verifier_evidence_digest(&snapshot.objective, evidence, snapshot.revision);
        let scope = self.verifier_scope(data_dir, session_id, profile_id, &snapshot.goal_id);

        // Hold the per-scope guard from lookup through append. A waiter then observes
        // the completed record before deciding whether to spend another provider call.
        let _scope_guard = verifier_scope_guard(&scope.fingerprint).await;

        match self.verifier_gate_lookup(data_dir, &scope, &digest).await {
            VerifierGateLookup::FailClosed(diagnostic) => {
                return GoalVerifierOutcome {
                    verdict: GoalCompletionVerdict::NotDone {
                        reason: diagnostic.clone(),
                    },
                    kind: Some(GoalVerifierFailureKind::CallFailed),
                    attempts: 0,
                    replayed: false,
                    replayed_of_ts_ms: None,
                    diagnostic: Some(diagnostic),
                };
            }
            VerifierGateLookup::Replay(record) => {
                // Replaying a verdict incurs no new usage. Preserve the source
                // timestamp so callers can identify the cached result.
                return GoalVerifierOutcome {
                    verdict: record.verdict,
                    kind: record.kind,
                    attempts: 0,
                    replayed: true,
                    replayed_of_ts_ms: Some(record.ts_ms),
                    diagnostic: None,
                };
            }
            VerifierGateLookup::Miss => {}
        }

        // Check appendability before spending tokens. Repeated verification
        // against an unusable ledger should incur no provider cost.
        if let Some(data_dir) = data_dir {
            let ledger_path = verifier_ledger_path(data_dir, &scope.fingerprint);
            if let Err(diagnostic) = verifier_ledger_preflight(data_dir, &ledger_path).await {
                return GoalVerifierOutcome {
                    verdict: GoalCompletionVerdict::NotDone {
                        reason: diagnostic.clone(),
                    },
                    kind: Some(GoalVerifierFailureKind::CallFailed),
                    attempts: 0,
                    replayed: false,
                    replayed_of_ts_ms: None,
                    diagnostic: Some(diagnostic),
                };
            }
        }

        // A transient provider failure permits one retry only if the same goal
        // remains active after accounting.
        let mut attempts: u32 = 0;
        let mut usage = octos_llm::TokenUsage::default();
        let (verdict, outcome_kind, missing_evidence, call_error, record_reason);
        loop {
            attempts += 1;
            let call = run_goal_completion_verifier_with_usage(
                provider.clone(),
                &snapshot.objective,
                evidence,
            )
            .await;
            // Charge each attempt before checking the remaining budget so a retry
            // cannot spend past a newly exhausted goal.
            let _ = self.charge_goal_verifier_usage(
                session_id,
                profile_id,
                Some(&snapshot.goal_id),
                &call.usage,
                data_dir,
            );
            usage = sum_token_usage(&usage, &call.usage);
            let retry = matches!(
                call.kind,
                Some(GoalVerifierFailureKind::CallFailed)
                    | Some(GoalVerifierFailureKind::EmptyResponse)
            ) && (call.kind != Some(GoalVerifierFailureKind::CallFailed)
                || call.call_error_retryable)
                && attempts < VERIFIER_MAX_ATTEMPTS
                && self.goal_status_is_active(session_id, profile_id, snapshot);
            if retry {
                continue;
            }
            // Preserve the protocol error in the verdict reason. The missing-evidence
            // field is reserved for the verifier's evidence assessment.
            record_reason = match (&call.verdict, call.kind) {
                (
                    GoalCompletionVerdict::NotDone { reason },
                    Some(crate::autonomy::goal_loop_runtime::GoalVerifierFailureKind::InvalidResponse),
                ) => Some(reason.clone()),
                _ => None,
            };
            call_error = call.call_error;
            verdict = call.verdict;
            outcome_kind = call.kind;
            missing_evidence = call.missing_evidence;
            break;
        }

        let ts_ms = current_epoch_ms();
        if let Err(diagnostic) = self
            .verifier_ledger_append(
                data_dir,
                &scope,
                VerifierLedgerRecord {
                    version: VERIFIER_LEDGER_VERSION,
                    scope: scope.fingerprint.clone(),
                    goal_id: snapshot.goal_id.clone(),
                    ts_ms,
                    outcome: match (&verdict, outcome_kind) {
                        (GoalCompletionVerdict::Done, _) => {
                            crate::autonomy::goal_loop_runtime::GOAL_VERIFIER_OUTCOME_DONE
                                .to_owned()
                        }
                        (_, Some(kind)) => kind.as_str().to_owned(),
                        (_, None) => "invalid_response".to_owned(),
                    },
                    attempts,
                    usage: usage.clone(),
                    missing_evidence: missing_evidence.clone(),
                    reason: record_reason.clone(),
                    error: call_error.clone(),
                    evidence_digest: digest.clone(),
                    replayed: false,
                },
                CachedVerdict {
                    verdict: verdict.clone(),
                    kind: outcome_kind,
                    ts_ms,
                },
            )
            .await
        {
            // A verdict whose append failed cannot complete the goal. Cache the failure
            // locally so the same storage fault does not repeatedly incur spend.
            if data_dir.is_some() {
                verifier_memory_cache_insert(
                    &scope.fingerprint,
                    &digest,
                    CachedVerdict {
                        verdict: GoalCompletionVerdict::NotDone {
                            reason: diagnostic.clone(),
                        },
                        kind: Some(GoalVerifierFailureKind::CallFailed),
                        ts_ms,
                    },
                );
            }
            tracing::error!(goal_id = %snapshot.goal_id, %diagnostic, "verifier ledger write failed (fail-closed)");
            return GoalVerifierOutcome {
                verdict: GoalCompletionVerdict::NotDone {
                    reason: diagnostic.clone(),
                },
                kind: Some(GoalVerifierFailureKind::CallFailed),
                attempts,
                replayed: false,
                replayed_of_ts_ms: None,
                diagnostic: Some(diagnostic),
            };
        }

        GoalVerifierOutcome {
            verdict,
            kind: outcome_kind,
            attempts,
            replayed: false,
            replayed_of_ts_ms: None,
            diagnostic: None,
        }
    }

    /// Use one scope fingerprint for the file, its records, locking and replay.
    /// It includes the storage root as well as session, profile and goal.
    fn verifier_scope(
        &self,
        data_dir: Option<&std::path::Path>,
        session_id: &SessionKey,
        profile_id: &str,
        goal_id: &str,
    ) -> VerifierScope {
        let storage_identity = data_dir
            .map(verifier_storage_identity)
            .unwrap_or_else(|| "<memory>".to_owned());
        let session_scope = self.scoped_goal_key(session_id).0;
        let fingerprint =
            verifier_scope_fingerprint(&storage_identity, &session_scope, profile_id, goal_id);
        VerifierScope {
            goal_id: goal_id.to_owned(),
            fingerprint,
        }
    }

    /// Retry requires the same active goal, objective and revision. The charge result
    /// alone cannot distinguish exhaustion from other reasons to skip accounting.
    fn goal_status_is_active(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
        snapshot: &GoalVerificationSnapshot,
    ) -> bool {
        let key = self.scoped_goal_key(session_id);
        let state = self.state();
        state
            .goals
            .get(&key)
            .map(|g| {
                g.goal_id == snapshot.goal_id
                    && g.objective == snapshot.objective
                    && g.revision == snapshot.revision
                    && g.profile_id == profile_id
                    && g.status == "active"
            })
            .unwrap_or(false)
    }

    /// Look up the evidence under the scope guard so a concurrent verification's
    /// append is visible before a cache miss can start another call.
    async fn verifier_gate_lookup(
        &self,
        data_dir: Option<&std::path::Path>,
        scope: &VerifierScope,
        digest: &str,
    ) -> VerifierGateLookup {
        let Some(data_dir) = data_dir else {
            // Ephemeral sessions share the same replay and cooldown rules for the
            // lifetime of this process.
            return verifier_memory_cache_lookup(&scope.fingerprint, digest);
        };
        let path = verifier_ledger_path(data_dir, &scope.fingerprint);
        let bytes = match tokio::fs::read(&path).await {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return VerifierGateLookup::Miss;
            }
            Err(err) => {
                return VerifierGateLookup::FailClosed(format!(
                    "verifier ledger unreadable ({}): {err} — refusing to verify without the gate; repair or remove the file",
                    path.display()
                ));
            }
        };
        // Validate the entire ledger before replaying a verdict. Even an
        // unrelated corrupt record makes a cached completion unsafe to trust.
        let mut last_for_digest: Option<VerifierLedgerRecord> = None;
        for (idx, line) in bytes.split(|b| *b == b'\n').enumerate() {
            if line.is_empty() {
                continue;
            }
            let value: serde_json::Value = match serde_json::from_slice(line) {
                Ok(value) => value,
                Err(err) => {
                    return VerifierGateLookup::FailClosed(format!(
                        "verifier ledger line {} corrupt ({}): {err} — refusing to verify without the gate; repair or remove the file",
                        idx + 1,
                        path.display()
                    ));
                }
            };
            let version = value.get("version").and_then(|v| v.as_u64());
            if version != Some(u64::from(VERIFIER_LEDGER_VERSION)) {
                return VerifierGateLookup::FailClosed(format!(
                    "verifier ledger line {} has unknown version {version:?} (expected {VERIFIER_LEDGER_VERSION}, {}): refusing to verify without the gate; repair or remove the file",
                    idx + 1,
                    path.display()
                ));
            }
            let record: VerifierLedgerRecord = match serde_json::from_value(value) {
                Ok(record) => record,
                Err(err) => {
                    return VerifierGateLookup::FailClosed(format!(
                        "verifier ledger line {} invalid ({}): {err} — refusing to verify without the gate; repair or remove the file",
                        idx + 1,
                        path.display()
                    ));
                }
            };
            if record.scope != scope.fingerprint {
                // Every record must belong to the scope named by the file. A copied
                // record cannot authorize another session's completion.
                return VerifierGateLookup::FailClosed(format!(
                    "verifier ledger line {} carries a scope foreign to this ledger ({}): refusing to verify; repair or remove the file",
                    idx + 1,
                    path.display()
                ));
            }
            if record.goal_id != scope.goal_id {
                return VerifierGateLookup::FailClosed(format!(
                    "verifier ledger line {} carries goal_id {:?} foreign to this ledger ({}, {}): refusing to verify; repair or remove the file",
                    idx + 1,
                    record.goal_id,
                    scope.goal_id,
                    path.display()
                ));
            }
            if !matches!(
                record.outcome.as_str(),
                "done"
                    | "call_failed"
                    | "empty_response"
                    | "invalid_response"
                    | "insufficient_evidence"
            ) {
                return VerifierGateLookup::FailClosed(format!(
                    "verifier ledger line {} has unknown outcome {:?} ({}): refusing to verify without the gate; repair or remove the file",
                    idx + 1,
                    record.outcome,
                    path.display()
                ));
            }
            if record.evidence_digest != digest {
                continue;
            }
            // Provider failures expire so recovery permits a new attempt. Semantic
            // verdicts remain valid for the same evidence.
            if record.outcome == "call_failed" || record.outcome == "empty_response" {
                let age_ms = current_epoch_ms().saturating_sub(record.ts_ms);
                if age_ms > VERIFIER_INFRA_COOLDOWN_MS {
                    continue;
                }
            }
            last_for_digest = Some(record);
        }
        match last_for_digest {
            None => {
                // An append failure may exist only in the process cache. Honor its
                // cooldown even when disk has no replayable record.
                verifier_memory_cache_lookup(&scope.fingerprint, digest)
            }
            Some(record) => {
                let kind = match record.outcome.as_str() {
                    crate::autonomy::goal_loop_runtime::GOAL_VERIFIER_OUTCOME_DONE => None,
                    "call_failed" => Some(crate::autonomy::goal_loop_runtime::GoalVerifierFailureKind::CallFailed),
                    "empty_response" => Some(crate::autonomy::goal_loop_runtime::GoalVerifierFailureKind::EmptyResponse),
                    "invalid_response" => Some(crate::autonomy::goal_loop_runtime::GoalVerifierFailureKind::InvalidResponse),
                    // Validation above leaves insufficient evidence as the only remaining
                    // outcome.
                    _ => Some(crate::autonomy::goal_loop_runtime::GoalVerifierFailureKind::InsufficientEvidence),
                };
                let verdict = if kind.is_none() {
                    GoalCompletionVerdict::Done
                } else {
                    // Older rows can carry the explanation in missing evidence or the
                    // provider error when no separate verdict reason was recorded.
                    GoalCompletionVerdict::NotDone {
                        reason: record
                            .reason
                            .clone()
                            .or_else(|| record.missing_evidence.clone())
                            .or_else(|| record.error.clone())
                            .unwrap_or_else(|| record.outcome.clone()),
                    }
                };
                VerifierGateLookup::Replay(ReplayedVerdict {
                    verdict,
                    kind,
                    ts_ms: record.ts_ms,
                })
            }
        }
    }

    async fn verifier_ledger_append(
        &self,
        data_dir: Option<&std::path::Path>,
        scope: &VerifierScope,
        record: VerifierLedgerRecord,
        cached: CachedVerdict,
    ) -> Result<(), String> {
        let Some(data_dir) = data_dir else {
            verifier_memory_cache_insert(&scope.fingerprint, &record.evidence_digest, cached);
            return Ok(());
        };
        let path = verifier_ledger_path(data_dir, &scope.fingerprint);
        // Storage can fail between preflight and append. Propagate the failure
        // so the caller keeps the goal open after charging the real attempt.
        if let Err(err) = tokio::fs::create_dir_all(data_dir).await {
            return Err(format!(
                "verifier data dir create failed ({}): {err}",
                data_dir.display()
            ));
        }
        let dir_meta = tokio::fs::metadata(data_dir).await.map_err(|err| {
            format!(
                "verifier data dir unreadable ({}): {err}",
                data_dir.display()
            )
        })?;
        if !dir_meta.is_dir() {
            return Err(format!(
                "verifier data dir is not a directory ({})",
                data_dir.display()
            ));
        }
        if let Some(parent) = path.parent() {
            if let Err(err) = tokio::fs::create_dir_all(parent).await {
                return Err(format!(
                    "verifier ledger dir create failed ({}): {err}",
                    parent.display()
                ));
            }
        }
        let mut line = serde_json::to_vec(&record)
            .map_err(|err| format!("verifier ledger serialize failed: {err}"))?;
        line.push(b'\n');
        use tokio::io::AsyncWriteExt;
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .await
            .map_err(|err| format!("verifier ledger open failed ({}): {err}", path.display()))?;
        file.write_all(&line)
            .await
            .map_err(|err| format!("verifier ledger write failed ({}): {err}", path.display()))?;
        // Report a durable verdict only after flushing and syncing the record.
        // A buffered append can still disappear on restart.
        file.flush()
            .await
            .map_err(|err| format!("verifier ledger flush failed ({}): {err}", path.display()))?;
        file.sync_all()
            .await
            .map_err(|err| format!("verifier ledger sync failed ({}): {err}", path.display()))?;
        Ok(())
    }

    pub(crate) fn maybe_enqueue_goal_after_turn(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
        idle_state: GoalRuntimeIdleState,
    ) -> bool {
        let mut state = self.state();
        let Some(goal) = state.goals.get(session_id).cloned() else {
            return false;
        };
        if goal.profile_id != profile_id {
            return false;
        }
        enqueue_goal_continuation_with_idle(&mut state, session_id, profile_id, &goal, idle_state)
            .map(|outcome| matches!(outcome, MasterContinuationEnqueueOutcome::Queued(_)))
            .unwrap_or(false)
    }

    /// A spawn failure can outlive the turn or connection. Immediate and deferred
    /// acknowledgement paths share a task key so they schedule one recovery turn.
    pub(crate) fn enqueue_spawn_only_failure_continuation(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
        signal: &SpawnOnlyFailureSignal,
    ) -> MasterContinuationEnqueueOutcome {
        let mut request = MasterContinuationRequest::new(
            SPAWN_ONLY_FAILURE_GROUP,
            session_id.to_string(),
            profile_id.to_owned(),
            MasterContinuationReason::External(SPAWN_ONLY_FAILURE_EXTERNAL_KIND.to_owned()),
            SystemTime::now(),
        )
        .with_metadata(SPAWN_ONLY_FAILURE_META_TASK_ID, signal.task_id.clone())
        .with_metadata(SPAWN_ONLY_FAILURE_META_TOOL_NAME, signal.tool_name.clone())
        .with_metadata(
            SPAWN_ONLY_FAILURE_META_ERROR_MESSAGE,
            signal.error_message.clone(),
        )
        .with_dedupe_key(format!(
            "external/{kind}/{session}/{task}",
            kind = SPAWN_ONLY_FAILURE_EXTERNAL_KIND,
            session = session_id,
            task = signal.task_id,
        ));
        if !signal.tool_input.is_null() {
            request = request.with_metadata(
                SPAWN_ONLY_FAILURE_META_TOOL_INPUT,
                serde_json::to_string(&signal.tool_input).unwrap_or_else(|_| "{}".to_owned()),
            );
        }
        if !signal.suggested_alternatives.is_empty() {
            // The unit separator preserves alternatives containing commas when the
            // prompt renderer splits this field.
            request = request.with_metadata(
                SPAWN_ONLY_FAILURE_META_ALTERNATIVES,
                signal.suggested_alternatives.join("\u{001f}"),
            );
        }
        if let Some(cmid) = signal
            .originating_client_message_id
            .as_ref()
            .filter(|cmid| !cmid.is_empty())
        {
            request = request.with_metadata(SPAWN_ONLY_FAILURE_META_ORIGINATING_CMID, cmid.clone());
        }
        let mut state = self.state();
        enqueue_and_persist_continuation(&mut state, request)
    }

    /// Timer fires stay queued in memory when the supervisor store is
    /// unavailable.
    pub(crate) fn enqueue_cron_fire_continuation(
        &self,
        target_session: &SessionKey,
        profile_id: &str,
        job_id: &str,
        scheduled_fire_at_ms: i64,
        message: &str,
        late: bool,
    ) -> MasterContinuationEnqueueOutcome {
        let request = cron_fire_request(
            target_session,
            profile_id,
            job_id,
            scheduled_fire_at_ms,
            message,
            late,
        );
        enqueue_and_persist_continuation(&mut self.state(), request)
    }

    /// A folder batch records success only after a durable queue handoff.
    pub(crate) fn enqueue_folder_fire_continuation(
        &self,
        target_session: &SessionKey,
        profile_id: &str,
        job_id: &str,
        scheduled_fire_at_ms: i64,
        message: &str,
    ) -> std::io::Result<()> {
        let request = cron_fire_request(
            target_session,
            profile_id,
            job_id,
            scheduled_fire_at_ms,
            message,
            false,
        );
        let mut state = self.state();
        if state.supervisor_store.is_none() {
            return Err(std::io::Error::other("cron continuation store unavailable"));
        }
        if let MasterContinuationEnqueueOutcome::Queued(continuation) =
            state.continuations.enqueue(request)
            && let Err(error) = persist_continuation_queued_checked(&mut state, &continuation)
        {
            cancel_pending_continuation(&mut state, &continuation.dedupe_key);
            return Err(error);
        }
        Ok(())
    }

    /// Deduplicate by call occurrence so identical text from distinct calls still
    /// produces distinct turns. Declared input files travel with the persisted message.
    pub(crate) fn enqueue_peer_send_input_continuation(
        &self,
        target_session: &SessionKey,
        profile_id: &str,
        slug: &str,
        occurrence_id: &str,
        message: &str,
        inputs: Option<String>,
    ) -> PeerSendInputEnqueueOutcome {
        let mut request = MasterContinuationRequest::new(
            PEER_SEND_INPUT_GROUP,
            target_session.to_string(),
            profile_id.to_owned(),
            MasterContinuationReason::External(PEER_SEND_INPUT_EXTERNAL_KIND.to_owned()),
            SystemTime::now(),
        )
        .with_metadata(PEER_SEND_INPUT_META_MESSAGE, message.to_owned())
        .with_metadata(PEER_SEND_INPUT_META_SLUG, slug.to_owned())
        .with_metadata(PEER_SEND_INPUT_META_OCCURRENCE, occurrence_id.to_owned())
        .with_dedupe_key(peer_send_input_dedupe_key(target_session, occurrence_id));
        if let Some(inputs) = inputs {
            request = request.with_metadata(PEER_SEND_INPUT_META_INPUTS, inputs);
        }
        let mut state = self.state();
        match state.continuations.enqueue(request) {
            MasterContinuationEnqueueOutcome::Duplicate { .. } => {
                PeerSendInputEnqueueOutcome::Duplicate
            }
            MasterContinuationEnqueueOutcome::Queued(continuation) => {
                if let Err(err) = persist_continuation_queued_checked(&mut state, &continuation) {
                    tracing::error!(
                        ?err,
                        slug,
                        "peer_send_input durable persist failed; rolling back enqueue"
                    );
                    cancel_pending_continuation(&mut state, &continuation.dedupe_key);
                    PeerSendInputEnqueueOutcome::PersistFailed
                } else {
                    PeerSendInputEnqueueOutcome::Queued
                }
            }
        }
    }

    /// The caller checks team and profile membership. Attribute the injected
    /// turn to its sending peer so it cannot be mistaken for human input.
    pub(crate) fn enqueue_workspace_peer_message(
        &self,
        target_session: &SessionKey,
        profile_id: &str,
        occurrence_id: &str,
        envelope: &str,
    ) -> PeerSendInputEnqueueOutcome {
        let kind = crate::peers::workspace_team::MESSAGE_KIND;
        let request = MasterContinuationRequest::new(
            kind,
            target_session.to_string(),
            profile_id.to_owned(),
            MasterContinuationReason::External(kind.to_owned()),
            SystemTime::now(),
        )
        .with_metadata("envelope", envelope.to_owned())
        .with_dedupe_key(format!(
            "external/{kind}/{profile_id}/{target_session}/{occurrence_id}"
        ));
        let mut state = self.state();
        let occurrence_key = request.stable_dedupe_key().as_str().to_owned();
        if state
            .workspace_message_occurrences
            .contains(&occurrence_key)
        {
            return PeerSendInputEnqueueOutcome::Duplicate;
        }
        match state.continuations.enqueue(request) {
            MasterContinuationEnqueueOutcome::Duplicate { .. } => {
                PeerSendInputEnqueueOutcome::Duplicate
            }
            MasterContinuationEnqueueOutcome::Queued(continuation) => {
                if persist_continuation_queued_checked(&mut state, &continuation).is_err() {
                    cancel_pending_continuation(&mut state, &continuation.dedupe_key);
                    PeerSendInputEnqueueOutcome::PersistFailed
                } else {
                    state.workspace_message_occurrences.insert(occurrence_key);
                    PeerSendInputEnqueueOutcome::Queued
                }
            }
        }
    }

    /// Synthesis deduplicates per master. A lost in-memory trigger is recoverable
    /// because the master's next turn also receives the results-ready note.
    pub(crate) fn enqueue_peer_fleet_synthesis_continuation(
        &self,
        master_session: &SessionKey,
        profile_id: &str,
        owned_slugs: &[String],
        peer_count: usize,
    ) -> MasterContinuationEnqueueOutcome {
        let request = MasterContinuationRequest::new(
            PEER_FLEET_SYNTHESIS_GROUP,
            master_session.to_string(),
            profile_id.to_owned(),
            MasterContinuationReason::External(PEER_FLEET_SYNTHESIS_EXTERNAL_KIND.to_owned()),
            SystemTime::now(),
        )
        .with_metadata(PEER_FLEET_SYNTHESIS_META_PEER_COUNT, peer_count.to_string())
        // Limit gathering to the slugs owned by this master, even when other
        // fleets finish concurrently.
        .with_metadata(PEER_FLEET_SYNTHESIS_META_SLUGS, owned_slugs.join(","))
        .with_dedupe_key(peer_fleet_synthesis_dedupe_key(master_session));
        let mut state = self.state();
        state.continuations.enqueue(request)
    }

    /// Reset the recent claim along with the synthesis marker so a new fleet
    /// on the same master can complete within the claim window.
    pub(crate) fn clear_peer_fleet_synthesis_claim(&self, master_session: &SessionKey) {
        let key =
            MasterContinuationDedupeKey::from(peer_fleet_synthesis_dedupe_key(master_session));
        self.state().continuations.clear_recent_external_claim(&key);
    }

    /// A park wakes the master once per pending question. The peer can
    /// re-park after restart, so this trigger can remain in memory.
    pub(crate) fn enqueue_peer_awaiting_input_continuation(
        &self,
        master_session: &SessionKey,
        profile_id: &str,
        slug: &str,
        pending_id: &str,
        park_kind: &str,
        prompt_summary: &str,
    ) -> MasterContinuationEnqueueOutcome {
        let request = MasterContinuationRequest::new(
            PEER_AWAITING_INPUT_GROUP,
            master_session.to_string(),
            profile_id.to_owned(),
            MasterContinuationReason::External(PEER_AWAITING_INPUT_EXTERNAL_KIND.to_owned()),
            SystemTime::now(),
        )
        .with_metadata(PEER_AWAITING_INPUT_META_SLUG, slug.to_owned())
        .with_metadata(PEER_AWAITING_INPUT_META_KIND, park_kind.to_owned())
        .with_metadata(PEER_AWAITING_INPUT_META_PROMPT, prompt_summary.to_owned())
        // A reworded summary still addresses the same pending question and must
        // share its wake.
        .with_dedupe_key(peer_awaiting_input_dedupe_key(master_session, pending_id));
        let mut state = self.state();
        state.continuations.enqueue(request)
    }

    /// Each finished peer turn warrants a master wake. Retries of that turn share
    /// its identity even if another turn on the same peer has since completed.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn enqueue_goal_progress_continuation(
        &self,
        master_session: &SessionKey,
        profile_id: &str,
        goal_id: &str,
        peer_slug: &str,
        turn_count: u32,
        outcome: &str,
        content_summary: &str,
    ) -> MasterContinuationEnqueueOutcome {
        let request = MasterContinuationRequest::new(
            PEER_AWAITING_INPUT_GROUP,
            master_session.to_string(),
            profile_id.to_owned(),
            MasterContinuationReason::External(GOAL_PROGRESS_EXTERNAL_KIND.to_owned()),
            SystemTime::now(),
        )
        .with_metadata("goal_id".to_owned(), goal_id.to_owned())
        .with_metadata("peer_slug".to_owned(), peer_slug.to_owned())
        .with_metadata("outcome".to_owned(), outcome.to_owned())
        .with_metadata("content_summary".to_owned(), content_summary.to_owned())
        .with_dedupe_key(format!(
            "goal-progress:{master_session}:{goal_id}:{peer_slug}:{turn_count}"
        ));
        let mut state = self.state();
        state.continuations.enqueue(request)
    }

    /// The CLI writes steer notes in another process. Sweep the sidecars to
    /// schedule their target sessions on the running server.
    pub(crate) fn steer_inbox_sweep(&self, data_dir: &std::path::Path, profile_id: &str) {
        let inbox = data_dir.join("inbox");
        let entries = match std::fs::read_dir(&inbox) {
            Ok(entries) => entries,
            Err(error) => {
                tracing::warn!(
                    ?error,
                    inbox = %inbox.display(),
                    "steer inbox sweep: failed to read inbox dir"
                );
                return;
            }
        };
        let mut sidecars = 0usize;
        let mut enqueued = 0usize;
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.ends_with(".reviewer-notes") {
                continue;
            }
            sidecars += 1;
            let notes_path = entry.path();
            let marker_path = notes_path.with_extension("reviewer-session");
            let Ok(session_id) = std::fs::read_to_string(&marker_path) else {
                continue; // legacy steer without a marker: no way to address it
            };
            let session_id = session_id.trim();
            if session_id.is_empty() {
                continue;
            }
            let is_nonempty = std::fs::metadata(&notes_path)
                .map(|m| m.len() > 0)
                .unwrap_or(false);
            if !is_nonempty {
                continue;
            }
            // Deduplicate individual lines so appending one steer neither repeats
            // older steers nor hides another append with the same file timestamp.
            let body = std::fs::read_to_string(&notes_path).unwrap_or_default();
            for line in body.lines() {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let (ts_str, text) = match line.split_once(' ') {
                    Some((ts, text)) => (ts, text),
                    None => ("0", line),
                };
                let steer_text = text.to_owned();
                // Include the enqueue timestamp with the text and session so repeating
                // a request later receives a distinct identity.
                use std::hash::{Hash, Hasher};
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                session_id.hash(&mut hasher);
                ts_str.hash(&mut hasher);
                steer_text.hash(&mut hasher);
                let content_hash = format!("{:016x}", hasher.finish());
                let request = MasterContinuationRequest::new(
                    PEER_AWAITING_INPUT_GROUP,
                    session_id.to_owned(),
                    profile_id.to_owned(),
                    MasterContinuationReason::External(STEER_EXTERNAL_KIND.to_owned()),
                    SystemTime::now(),
                )
                .with_metadata(STEER_META_TEXT.to_owned(), steer_text)
                .with_metadata(STEER_META_ENQUEUED_TS.to_owned(), ts_str.to_owned())
                .with_metadata(STEER_META_LINE_HASH.to_owned(), content_hash.clone())
                .with_dedupe_key(format!("steer-line:{session_id}:{content_hash}"));
                let mut state = self.state();
                if matches!(
                    state.continuations.enqueue(request),
                    MasterContinuationEnqueueOutcome::Queued(_)
                ) {
                    enqueued += 1;
                }
            }
        }
        {
            use std::sync::atomic::{AtomicI64, Ordering};
            static LAST_LOG_MS: AtomicI64 = AtomicI64::new(0);
            let now = now_ms();
            let last = LAST_LOG_MS.load(Ordering::Relaxed);
            if now.saturating_sub(last) >= 60_000 {
                LAST_LOG_MS.store(now, Ordering::Relaxed);
                tracing::info!(
                    inbox = %inbox.display(),
                    sidecars,
                    enqueued,
                    "steer inbox sweep tick"
                );
            } else if enqueued > 0 {
                tracing::info!(
                    sidecars,
                    enqueued,
                    "steer inbox sweep enqueued continuation(s)"
                );
            }
        }
    }

    /// Wake the target session to consume its sidecar at turn start. This
    /// request carries only the scheduling signal.
    pub(crate) fn enqueue_steer_continuation(
        &self,
        target_session: &SessionKey,
        profile_id: &str,
    ) -> MasterContinuationEnqueueOutcome {
        let request = MasterContinuationRequest::new(
            PEER_AWAITING_INPUT_GROUP,
            target_session.to_string(),
            profile_id.to_owned(),
            MasterContinuationReason::External(STEER_EXTERNAL_KIND.to_owned()),
            SystemTime::now(),
        )
        .with_dedupe_key(format!("steer:{target_session}"));
        let mut state = self.state();
        state.continuations.enqueue(request)
    }

    /// Monitor controls use the owning session to confine operations on
    /// host-owned peers.
    pub(crate) fn monitor_session(&self, monitor_id: &str) -> Option<SessionKey> {
        self.state()
            .monitors
            .get(monitor_id)
            .map(|record| record.session_id.clone())
    }

    /// A peer with queued input can produce a newer result. Fleet synthesis
    /// must wait even when its current result is already on disk.
    pub(crate) fn has_pending_peer_send_input_for_peer(
        &self,
        profile_id: &str,
        slug: &str,
    ) -> bool {
        self.state().continuations.pending_items().any(|item| {
            matches!(&item.reason, MasterContinuationReason::External(kind)
                if kind == PEER_SEND_INPUT_EXTERNAL_KIND)
                && item.profile_id.as_str() == profile_id
                && item
                    .metadata
                    .get(PEER_SEND_INPUT_META_SLUG)
                    .map(String::as_str)
                    == Some(slug)
        })
    }

    /// Check pending before recent claims. The scheduler records a claim atomically
    /// with the pop, covering the gap before the peer turn appears active.
    pub(crate) fn peer_has_inflight_send_input(
        &self,
        profile_id: &str,
        slug: &str,
        target_session: Option<&SessionKey>,
    ) -> bool {
        if self.has_pending_peer_send_input_for_peer(profile_id, slug) {
            return true;
        }
        let Some(session) = target_session else {
            return false;
        };
        let prefix = format!("external/{PEER_SEND_INPUT_EXTERNAL_KIND}/{session}/");
        self.state()
            .continuations
            .has_recent_external_claim_with_prefix(&prefix, SystemTime::now())
    }

    /// A reopened peer can have a new wire ID. Preserve the occurrence ID
    /// when moving its pending inputs so a retry still deduplicates.
    pub(crate) fn retarget_peer_send_input_continuations(
        &self,
        profile_id: &str,
        slug: &str,
        new_session: &SessionKey,
    ) -> usize {
        let new_session_str = new_session.to_string();
        let mut state = self.state();
        let stranded: Vec<(MasterContinuationDedupeKey, String, String, Option<String>)> = state
            .continuations
            .pending_items()
            .filter(|item| {
                matches!(&item.reason, MasterContinuationReason::External(kind)
                    if kind == PEER_SEND_INPUT_EXTERNAL_KIND)
                    && item.profile_id.as_str() == profile_id
                    && item
                        .metadata
                        .get(PEER_SEND_INPUT_META_SLUG)
                        .map(String::as_str)
                        == Some(slug)
                    && item.session_id.as_str() != new_session_str
            })
            .map(|item| {
                (
                    item.dedupe_key.clone(),
                    item.metadata
                        .get(PEER_SEND_INPUT_META_OCCURRENCE)
                        .cloned()
                        .unwrap_or_default(),
                    item.metadata
                        .get(PEER_SEND_INPUT_META_MESSAGE)
                        .cloned()
                        .unwrap_or_default(),
                    item.metadata.get(PEER_SEND_INPUT_META_INPUTS).cloned(),
                )
            })
            .collect();
        let mut rehomed = 0;
        for (old_key, occurrence_id, message, inputs) in stranded {
            // Persist the new target before retiring the old record. A crash between
            // writes may leave both durable, but at least one copy remains deliverable.
            let mut request = MasterContinuationRequest::new(
                PEER_SEND_INPUT_GROUP,
                new_session_str.clone(),
                profile_id.to_owned(),
                MasterContinuationReason::External(PEER_SEND_INPUT_EXTERNAL_KIND.to_owned()),
                SystemTime::now(),
            )
            .with_metadata(PEER_SEND_INPUT_META_MESSAGE, message)
            .with_metadata(PEER_SEND_INPUT_META_SLUG, slug.to_owned())
            .with_metadata(PEER_SEND_INPUT_META_OCCURRENCE, occurrence_id.clone())
            .with_dedupe_key(peer_send_input_dedupe_key(new_session, &occurrence_id));
            if let Some(inputs) = inputs {
                request = request.with_metadata(PEER_SEND_INPUT_META_INPUTS, inputs);
            }
            let new_cont = match state.continuations.enqueue(request) {
                MasterContinuationEnqueueOutcome::Queued(cont) => cont,
                // A duplicate at the new target can still leave an old record to retire
                // after a partial retarget.
                MasterContinuationEnqueueOutcome::Duplicate { .. } => {
                    retire_old_peer_injection(
                        &mut state,
                        &old_key,
                        "retargeted_to_reopened_peer_wire",
                    );
                    rehomed += 1;
                    continue;
                }
            };
            // Roll back only the new enqueue on write failure. The old record
            // remains available for delivery or another retarget.
            if let Err(err) = persist_continuation_queued_checked(&mut state, &new_cont) {
                tracing::error!(
                    ?err,
                    slug,
                    "peer_send_input re-home persist failed; leaving the old record \
                     intact (not re-homed this pass)"
                );
                cancel_pending_continuation(&mut state, &new_cont.dedupe_key);
                continue;
            }
            retire_old_peer_injection(&mut state, &old_key, "retargeted_to_reopened_peer_wire");
            rehomed += 1;
        }
        rehomed
    }

    /// A closed peer is skipped by the drain. Retire its pending injections
    /// on every wire so they cannot remain queued indefinitely.
    pub(crate) fn cancel_peer_send_input_continuations_for_peer(
        &self,
        profile_id: &str,
        slug: &str,
    ) -> usize {
        let mut state = self.state();
        let keys: Vec<MasterContinuationDedupeKey> = state
            .continuations
            .pending_items()
            .filter(|item| {
                matches!(&item.reason, MasterContinuationReason::External(kind)
                    if kind == PEER_SEND_INPUT_EXTERNAL_KIND)
                    && item.profile_id.as_str() == profile_id
                    && item
                        .metadata
                        .get(PEER_SEND_INPUT_META_SLUG)
                        .map(String::as_str)
                        == Some(slug)
            })
            .map(|item| item.dedupe_key.clone())
            .collect();
        let cancelled = keys.len();
        for key in &keys {
            retire_old_peer_injection(&mut state, key, "retired_peer_closed");
        }
        cancelled
    }

    /// Retry undelivered input in memory while its durable row stays queued. Capping
    /// live retries lets newer work run and leaves disk replay available on restart.
    pub(crate) fn reinsert_peer_continuation(&self, continuation: QueuedMasterContinuation) {
        let slug = continuation
            .metadata
            .get(PEER_SEND_INPUT_META_SLUG)
            .cloned()
            .unwrap_or_default();
        let session = continuation.session_id.as_str().to_owned();
        let mut state = self.state();
        if state.continuations.reinsert(continuation) == ReinsertOutcome::Dropped {
            tracing::warn!(
                slug = %slug,
                session = %session,
                max_attempts = MAX_REDELIVERY_ATTEMPTS,
                "peer_send_input injection undeliverable after repeated live retries; \
                 dropped from the in-memory queue (its durable record, if a supervisor \
                 store is configured, replays on the next restart; in pure in-memory \
                 serve the drop is final)"
            );
        }
    }

    pub(crate) fn maybe_complete_goal_from_model(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
        assistant_content: &str,
        verdict: &GoalCompletionVerdict,
        // Pin the snapshot judged by the verifier. A session can replace its
        // goal or edit its objective while verification awaits the provider.
        snapshot: &GoalVerificationSnapshot,
        ledger_data_dir: Option<&std::path::Path>,
    ) -> bool {
        if !detect_goal_complete_sentinel(assistant_content) {
            return false;
        }
        // The model's completion sentinel requests verification. Only an
        // independent verdict can authorize this transition.
        if !verdict.is_done() {
            return false;
        }
        let mut state = self.state();
        let Some(goal) = state.goals.get_mut(session_id) else {
            return false;
        };
        if goal.profile_id != profile_id {
            return false;
        }
        if goal.status == "complete" {
            return false;
        }
        // Budget exhaustion can occur while verification runs. Pause or breaker
        // intervention withdraws permission to complete the goal.
        if !matches!(goal.status.as_str(), "active" | "budget_limited") {
            tracing::warn!(
                session_id = %session_id,
                goal_id = %goal.goal_id,
                status = %goal.status,
                "stale verifier verdict: goal left the completable states \
                 (active|budget_limited) during verification"
            );
            return false;
        }
        if goal.goal_id != snapshot.goal_id {
            tracing::warn!(
                session_id = %session_id,
                expected_goal_id = %snapshot.goal_id,
                actual_goal_id = %goal.goal_id,
                "stale verifier verdict: goal changed between verifier call and completion"
            );
            return false;
        }
        if goal.objective != snapshot.objective {
            tracing::warn!(
                session_id = %session_id,
                goal_id = %goal.goal_id,
                "stale verifier verdict: objective was edited between \
                 verifier call and completion"
            );
            return false;
        }
        // Revising the objective away and back preserves its text but
        // invalidates the verdict. The revision distinguishes those edits.
        if goal.revision != snapshot.revision {
            tracing::warn!(
                session_id = %session_id,
                goal_id = %goal.goal_id,
                snapshot_revision = snapshot.revision,
                current_revision = goal.revision,
                "stale verifier verdict: goal was mutated between verifier \
                 call and completion (ABA)"
            );
            return false;
        }
        goal.revision = goal.revision.wrapping_add(1);
        goal.status = "complete".to_owned();
        goal.updated_at_ms = now_ms();
        let snapshot = goal.clone();
        persist_goal_state(&state, session_id, &snapshot, false);
        // Release orchestrator state before opening or writing the ledger.
        drop(state);
        if let Some(data_dir) = ledger_data_dir {
            self.sync_transition_to_ledger_blocking(
                data_dir,
                &snapshot,
                "goal completion sentinel confirmed by verifier",
                session_id,
                true,
                false,
            );
        }
        true
    }

    /// Check for a completion claim before spending a separate verifier
    /// call.
    pub(crate) fn goal_completion_claimed(&self, content: &str) -> bool {
        detect_goal_complete_sentinel(content)
    }

    /// The post-turn accountant sends this snapshot to refresh the owning
    /// connection after an autonomous goal transition.
    pub(crate) fn session_goal_updated_event_json(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
    ) -> Option<Value> {
        let mut state = self.state();
        let goal_json = {
            let goal = state
                .goals
                .get(session_id)
                .filter(|goal| goal.profile_id == profile_id)?;
            autonomy_goal_json(goal)
        };
        // Look up the folder-scoped goal but address its chip by wire ID, the
        // identity known to the client.
        let wire_id = wire_key_from_goal_key(session_id);
        // Allocate the generation under the same scope used for lookup so a
        // clear in another folder cannot suppress this repaint.
        let generation = next_goal_event_generation(&mut state, session_id);
        Some(json!({
            "session_id": wire_id,
            "profile_id": profile_id,
            "goal": goal_json,
            "generation": generation,
            "transition_actor": "backend",
        }))
    }

    /// The send guard uses the scope captured at generation allocation.
    /// Folders sharing a wire ID need independent monotonic watermarks.
    pub(crate) fn goal_event_watermark_key(&self, generation: u64) -> Option<SessionKey> {
        if generation == 0 {
            return None;
        }
        self.state()
            .goal_event_scope_index
            .get(&generation)
            .cloned()
    }

    /// Expose the same empty goal shape for an absent goal and one owned by
    /// another profile.
    pub(crate) fn model_goal_snapshot(&self, session_id: &SessionKey, profile_id: &str) -> Value {
        let key = self.scoped_goal_key(session_id);
        let state = self.state();
        match state
            .goals
            .get(&key)
            .filter(|goal| goal.profile_id == profile_id)
        {
            Some(goal) => json!({
                "status": goal.status,
                "goal_id": goal.goal_id,
                "objective": goal.objective,
                "tokens_used": goal.tokens_used,
                "token_budget": goal.token_budget,
                "tokens_remaining": goal.token_budget.saturating_sub(goal.tokens_used),
                "time_used_seconds": goal.time_used_seconds,
                "continuations_used": goal.continuations_used,
            }),
            None => json!({ "status": "none" }),
        }
    }

    /// Peers carry their master's goal ID outside their own session. Authorize
    /// reads against the staging session and profile before exposing the goal.
    pub(crate) fn model_goal_snapshot_by_id(
        &self,
        goal_id: &str,
        profile_id: &str,
        originator_session: &str,
    ) -> Value {
        // The originator can own the goal through its current folder scope even
        // when the staged peer records only the wire session ID.
        let originator_scoped = self.scoped_goal_key(&SessionKey(originator_session.to_owned()));
        let state = self.state();
        let found = state.goals.iter().find(|(key, goal)| {
            goal.goal_id == goal_id
                && goal.profile_id == profile_id
                && (**key == originator_scoped
                    || key.to_string() == originator_session
                    || key.base_key() == originator_session)
        });
        match found {
            Some((_key, goal)) => json!({
                "status": goal.status,
                "goal_id": goal.goal_id,
                "objective": goal.objective,
                "tokens_used": goal.tokens_used,
                "token_budget": goal.token_budget,
                "tokens_remaining": goal.token_budget.saturating_sub(goal.tokens_used),
                "time_used_seconds": goal.time_used_seconds,
                "continuations_used": goal.continuations_used,
            }),
            None => json!({ "status": "none" }),
        }
    }

    /// Include staged peers that have yet to produce a result so the master
    /// can distinguish unfinished work from a missing peer.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn model_goal_peer_findings(
        &self,
        peers_root: &std::path::Path,
        goal_id: &str,
        profile_id: &str,
    ) -> Vec<Value> {
        let mut out = Vec::new();
        let Ok(read_dir) = std::fs::read_dir(peers_root) else {
            return out;
        };
        // A staged goal ID alone does not establish ownership. Collect the
        // matching profile's session identities before reading peer findings.
        let goal_owner_keys: std::collections::HashSet<String> = {
            let state = self.state();
            state
                .goals
                .iter()
                .filter(|(_key, goal)| goal.goal_id == goal_id && goal.profile_id == profile_id)
                .flat_map(|(key, _goal)| {
                    let mut set = std::collections::HashSet::new();
                    set.insert(key.to_string());
                    set.insert(key.base_key().to_owned());
                    set
                })
                .collect()
        };
        for entry in read_dir.flatten() {
            let slug = entry.file_name().to_string_lossy().into_owned();
            // Anchor reads to the staged directory and refuse symlinks so a peer
            // cannot redirect a finding outside its staging root.
            let Some(dir) = staged_peer_dir_for_ledger(peers_root, &slug) else {
                continue;
            };
            let Some(body) = read_peer_file_for_ledger(&dir, "goal") else {
                continue;
            };
            let mut lines = body.lines();
            let peer_goal_id = lines.next().map(str::trim).unwrap_or("");
            if peer_goal_id != goal_id {
                continue;
            }
            // Check the peer's recorded originator before surfacing the live
            // finding. The goal ID in staging is insufficient on its own.
            let originator = read_peer_file_for_ledger(&dir, "originator")
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let Some(originator) = originator else {
                continue;
            };
            if !goal_owner_keys.contains(&originator) {
                continue;
            }
            let peer_task_id = lines
                .next()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let result_full = read_peer_file_for_ledger(&dir, "result.md");
            let result = result_full.map(|r| {
                let trimmed = r.trim();
                let capped: String = trimmed.chars().take(500).collect();
                if capped.len() < trimmed.len() {
                    format!("{capped}…")
                } else {
                    capped
                }
            });
            let result_updated_unix = std::fs::metadata(dir.join("result.md"))
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs());
            out.push(json!({
                "peer_slug": slug,
                "task_id": peer_task_id,
                "result": result,
                "result_updated_unix": result_updated_unix,
            }));
        }
        out
    }

    /// Durable findings survive replacement of a peer's result file. Their
    /// shape matches the live view so the master can merge both sources.
    pub(crate) fn model_goal_ledger_findings(
        &self,
        profile_data_dir: &std::path::Path,
        goal_id: &str,
    ) -> Vec<Value> {
        let ledger_dir = Self::goal_ledger_dir(profile_data_dir);
        let ledger_path = ledger_dir.join(format!("{}.db", sanitize_filename_for_ledger(goal_id)));
        if !ledger_path.is_file() {
            return Vec::new();
        }
        let Ok(ledger) = octos_fleet::GoalLedger::open(&ledger_path) else {
            return Vec::new();
        };
        let findings = ledger
            .list_findings_since(goal_id, 0)
            .unwrap_or_else(|_| Vec::new());
        findings
            .into_iter()
            .map(|f| {
                json!({
                    "finding_id": f.finding_id,
                    "task_id": f.task_id,
                    "kind": f.kind,
                    "lifecycle": f.lifecycle,
                    "assertion": f.assertion,
                    "created_by": f.created_by,
                    "created_at_ms": f.created_at_ms,
                })
            })
            .collect()
    }

    /// Aggregate directly in the ledger to include findings without task
    /// IDs. An unreadable or absent ledger has no digest.
    pub(crate) fn model_goal_ledger_digest(
        &self,
        profile_data_dir: &std::path::Path,
        goal_id: &str,
    ) -> Option<Value> {
        let ledger_dir = Self::goal_ledger_dir(profile_data_dir);
        let ledger_path = ledger_dir.join(format!("{}.db", sanitize_filename_for_ledger(goal_id)));
        if !ledger_path.is_file() {
            return None;
        }
        // Opening a ledger for this read can initialize its schema and WAL.
        let ledger = octos_fleet::GoalLedger::open(&ledger_path).ok()?;
        let tasks: std::collections::BTreeMap<String, u64> = ledger
            .task_status_counts(goal_id)
            .ok()?
            .into_iter()
            .collect();
        let by_lifecycle: std::collections::BTreeMap<String, u64> = ledger
            .findings_count_by_lifecycle(goal_id)
            .ok()?
            .into_iter()
            .collect();
        let by_kind: std::collections::BTreeMap<String, u64> = ledger
            .findings_count_by_kind(goal_id)
            .ok()?
            .into_iter()
            .collect();
        let total: u64 = by_lifecycle.values().sum();
        let cost_tokens = ledger.total_cost_tokens(goal_id).ok()?;
        Some(json!({
            "tasks": tasks,
            "findings": {
                "total": total,
                "by_lifecycle": by_lifecycle,
                "by_kind": by_kind,
            },
            "cost_tokens": cost_tokens,
        }))
    }

    /// Check the verifier's snapshot under the lock that changes status. A
    /// goal can be replaced between an earlier check and the mutation.
    pub(crate) async fn model_transition_goal_guarded(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
        status: &str,
        reason: &str,
        expected_snapshot: Option<&GoalVerificationSnapshot>,
        ledger_data_dir: Option<&std::path::Path>,
    ) -> Result<Value, String> {
        let key = self.scoped_goal_key(session_id);
        self.model_transition_goal_at_key(
            &key,
            profile_id,
            status,
            reason,
            ledger_data_dir,
            None,
            expected_snapshot,
        )
        .await
    }

    /// Use the persisted storage key so a concurrent folder switch cannot redirect
    /// the transition. Recheck the caller's fleet or verifier binding under lock.
    #[allow(clippy::too_many_arguments)]
    async fn model_transition_goal_at_key(
        &self,
        key: &SessionKey,
        profile_id: &str,
        status: &str,
        reason: &str,
        ledger_data_dir: Option<&std::path::Path>,
        expected_fleet_id: Option<&str>,
        expected_snapshot: Option<&GoalVerificationSnapshot>,
    ) -> Result<Value, String> {
        if !matches!(status, "complete" | "blocked") {
            return Err(format!(
                "status `{status}` is not a model-allowed transition (only complete|blocked)"
            ));
        }
        // Persist the supervisor mutation under the lock and use its captured
        // snapshot for the subsequent ledger write.
        let (snapshot, status_changed) = {
            let mut state = self.state();
            let Some(goal) = state.goals.get_mut(key) else {
                return Err("no goal is set for this session".to_owned());
            };
            if goal.profile_id != profile_id {
                return Err("goal is outside this profile's scope".to_owned());
            }
            // Fleet evidence can arrive after a clear and re-plan. Only the fleet
            // still bound at commit can change this goal.
            if let Some(expected) = expected_fleet_id {
                if goal.fleet_id.as_deref() != Some(expected) {
                    tracing::warn!(
                        session = %key,
                        goal_id = %goal.goal_id,
                        expected_fleet = %expected,
                        bound_fleet = %goal.fleet_id.as_deref().unwrap_or("<none>"),
                        "refusing fleet-driven goal transition: the goal's fleet \
                         binding changed while the fleet state was being read \
                         (stale monitor/backstop must not terminalize the \
                         replacement goal)"
                    );
                    return Err(format!(
                        "goal is no longer driven by fleet `{expected}`; transition refused"
                    ));
                }
            }
            if goal.status == "archived" {
                return Err("goal is archived; create a new goal instead".to_owned());
            }
            if goal.status == "complete" {
                return Err("goal is already complete".to_owned());
            }
            if let Some(expected) = expected_snapshot {
                // Verification may finish after a pause or breaker action. Only active
                // or newly budget-limited goals can accept the pending verdict.
                if !matches!(goal.status.as_str(), "active" | "budget_limited") {
                    return Err(format!(
                        "goal left the completable states (active|budget_limited) \
                         during verification (now `{}`) — stale verdict rejected",
                        goal.status
                    ));
                }
                if goal.goal_id != expected.goal_id
                    || goal.objective != expected.objective
                    || goal.revision != expected.revision
                {
                    return Err(format!(
                        "goal changed during verification (verified {} rev {}, \
                         found {} rev {}) — stale verdict rejected",
                        expected.goal_id, expected.revision, goal.goal_id, goal.revision
                    ));
                }
            }
            let status_changed = goal.status != status;
            goal.revision = goal.revision.wrapping_add(1);
            goal.status = status.to_owned();
            goal.updated_at_ms = now_ms();
            let snapshot = goal.clone();
            persist_goal_state(&state, key, &snapshot, false);
            (snapshot, status_changed)
        };
        tracing::info!(
            session = %key,
            goal_id = %snapshot.goal_id,
            status = %status,
            reason = %reason,
            "model transitioned goal via goal_update tool"
        );
        // Sync the snapshot that actually changed. Await the best-effort disk
        // write so callers cannot race a still-pending sync on return.
        if let Some(data_dir) = ledger_data_dir {
            self.sync_transition_to_ledger(data_dir, &snapshot, reason, key, status_changed)
                .await;
        }
        Ok(autonomy_goal_json(&snapshot))
    }

    /// A contended SQLite open can block for seconds. Run the sync on the
    /// blocking pool and await it to preserve transition ordering for the caller.
    async fn sync_transition_to_ledger(
        &self,
        profile_data_dir: &std::path::Path,
        snapshot: &AutonomyGoalRecord,
        reason: &str,
        decided_by: &SessionKey,
        status_changed: bool,
    ) {
        let this = self.clone();
        let profile_data_dir = profile_data_dir.to_path_buf();
        let snapshot = snapshot.clone();
        let reason = reason.to_owned();
        let decided_by = decided_by.clone();
        let joined = tokio::task::spawn_blocking(move || {
            this.sync_transition_to_ledger_blocking(
                &profile_data_dir,
                &snapshot,
                &reason,
                &decided_by,
                status_changed,
                true,
            );
        })
        .await;
        if let Err(error) = joined {
            tracing::warn!(%error, "goal-ledger transition sync task failed (best-effort)");
        }
    }

    /// Sync the in-hand snapshot to its own ledger even if the wire is rebound.
    /// Append a decision only for a status change observed in the row.
    fn sync_transition_to_ledger_blocking(
        &self,
        profile_data_dir: &std::path::Path,
        snapshot: &AutonomyGoalRecord,
        reason: &str,
        decided_by: &SessionKey,
        status_changed: bool,
        retry_contended_open: bool,
    ) {
        let ledger_dir = Self::goal_ledger_dir(profile_data_dir);
        if std::fs::create_dir_all(&ledger_dir).is_err() {
            return;
        }
        let ledger_path = ledger_dir.join(format!(
            "{}.db",
            sanitize_filename_for_ledger(&snapshot.goal_id)
        ));
        let opened = if retry_contended_open {
            octos_fleet::GoalLedger::open_with_busy_retry(&ledger_path)
        } else {
            octos_fleet::GoalLedger::open(&ledger_path)
        };
        let ledger = match opened {
            Ok(ledger) => ledger,
            Err(error) => {
                tracing::warn!(%error, ledger = %ledger_path.display(),
                    "goal-ledger open failed; transition sync skipped (best-effort)");
                return;
            }
        };
        let snapshot_ts = snapshot.updated_at_ms.max(0) as u64;
        let row = goal_ledger_row(snapshot);
        let admitted = ledger.upsert_goal_counter_base(&row).unwrap_or(false);
        if !admitted && status_changed {
            // Retry a rejected transition only if the row still admits it by timestamp
            // and terminal status. An older snapshot cannot move the ledger clock back.
            if let Ok(Some(current)) = ledger.get_goal(&snapshot.goal_id) {
                let retry_admissible = snapshot_ts >= current.updated_at_ms
                    && current.status != "complete"
                    && current.status != snapshot.status;
                if retry_admissible {
                    // Compare both status and timestamp from this read. A racing write defeats the
                    // single retry even when it leaves the status unchanged but advances time.
                    let _ = ledger.cas_goal_status(
                        &snapshot.goal_id,
                        &snapshot.status,
                        &current.status,
                        current.updated_at_ms,
                        snapshot_ts,
                    );
                }
            }
        }
        if !status_changed {
            return;
        }
        // The row check and decision append are separate writes. A racing
        // transition can suppress an audit entry for a status that briefly landed.
        let row_reflects_transition = ledger
            .get_goal(&snapshot.goal_id)
            .ok()
            .flatten()
            .is_some_and(|current| current.status == snapshot.status);
        if !row_reflects_transition {
            tracing::warn!(
                goal_id = %snapshot.goal_id,
                intended_status = %snapshot.status,
                "goal ledger sync: the guarded goals-row did not admit this status \
                 transition (terminal row wins); no decision appended"
            );
            return;
        }
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let decision = octos_fleet::Decision {
            decision_id: format!("dec-{}-{}", snapshot.goal_id, uuid::Uuid::now_v7()),
            goal_id: snapshot.goal_id.clone(),
            task_id: None,
            question: format!("transition goal to `{}`", snapshot.status),
            options_considered: None,
            choice: snapshot.status.clone(),
            rationale: reason.chars().take(1000).collect(),
            based_on_findings: None,
            based_on_rev: 0,
            decided_at_ms: now_ms,
            decided_by: decided_by.to_string(),
        };
        let _ = ledger.append_decision(&decision);
        crate::obs_events::append_obs_event(
            profile_data_dir,
            &crate::obs_events::ObsEvent::new(
                "goal_transition",
                &format!("goal transitioned to `{}`", snapshot.status),
            )
            .goal_id(Some(&snapshot.goal_id)),
        );
    }

    /// Snapshots and charges share a counter base so either write order
    /// preserves spend. Each delta requires single delivery.
    fn offload_goal_charge_delta(
        base_snapshot: octos_fleet::Goal,
        ledger_data_dir: std::path::PathBuf,
        tokens_delta: u64,
        time_delta: u64,
    ) {
        // Ledger I/O runs off the accountant's executor thread. Plain-thread
        // callers can settle inline.
        offload_goal_ledger_io(move || {
            let goal_id = base_snapshot.goal_id.clone();
            let ledger_dir = Self::goal_ledger_dir(&ledger_data_dir);
            if std::fs::create_dir_all(&ledger_dir).is_err() {
                return;
            }
            let ledger_path =
                ledger_dir.join(format!("{}.db", sanitize_filename_for_ledger(&goal_id)));
            // A transient lock can otherwise discard the only delivery of this
            // charge.
            let ledger = match octos_fleet::GoalLedger::open(&ledger_path) {
                Ok(ledger) => ledger,
                Err(first_error) => {
                    match octos_fleet::GoalLedger::open_with_busy_retry(&ledger_path) {
                        Ok(ledger) => ledger,
                        Err(error) => {
                            tracing::warn!(%error, %first_error, ledger = %ledger_path.display(),
                                "goal charge delta: goal-ledger open failed after busy retry (best-effort; charge dropped)");
                            return;
                        }
                    }
                }
            };
            match ledger.charge_goal_counters(&base_snapshot, tokens_delta, time_delta) {
                Ok(true) | Ok(false) => {}
                Err(first_error) => {
                    if let Err(error) =
                        ledger.charge_goal_counters(&base_snapshot, tokens_delta, time_delta)
                    {
                        tracing::warn!(%error, %first_error,
                            goal_id = %goal_id,
                            tokens_delta,
                            time_delta,
                            "goal charge delta: write failed after retry (best-effort; charge dropped)");
                    }
                }
            }
        });
    }

    // A cleared goal can receive both turn and verifier charges. Each
    // settles against the frozen counter base.
    fn offload_cleared_goal_settle(
        base_snapshot: AutonomyGoalRecord,
        ledger_data_dir: std::path::PathBuf,
        tokens_delta: u64,
        time_delta: u64,
    ) {
        offload_goal_ledger_io(move || {
            let ledger_dir = Self::goal_ledger_dir(&ledger_data_dir);
            if std::fs::create_dir_all(&ledger_dir).is_err() {
                return;
            }
            let ledger_path = ledger_dir.join(format!(
                "{}.db",
                sanitize_filename_for_ledger(&base_snapshot.goal_id)
            ));
            let ledger = match octos_fleet::GoalLedger::open(&ledger_path) {
                Ok(ledger) => ledger,
                Err(first_error) => {
                    match octos_fleet::GoalLedger::open_with_busy_retry(&ledger_path) {
                        Ok(ledger) => ledger,
                        Err(error) => {
                            tracing::warn!(%error, %first_error, ledger = %ledger_path.display(),
                                "post-clear settle: goal-ledger open failed after busy retry (best-effort; charge dropped)");
                            return;
                        }
                    }
                }
            };
            // Seed only missing rows. An existing row may already include a
            // later charge or status.
            let base = goal_ledger_row(&base_snapshot);
            let _ = ledger.create_goal_if_absent(&base);
            // The ledger can lag behind the frozen base. Taking the maximum
            // before adding the delta preserves spend even if the clear stamp
            // arrives last.
            match ledger.settle_cleared_goal_cost_delta(
                &base_snapshot.goal_id,
                base.tokens_used,
                tokens_delta,
                base.time_used_seconds,
                time_delta,
                now_ms_u64(),
            ) {
                Ok(true) => {}
                Ok(false) => tracing::warn!(
                    goal_id = %base_snapshot.goal_id,
                    tokens_delta,
                    time_delta,
                    "post-clear settle: no goals row matched even after \
                     create-if-absent; charge dropped"
                ),
                Err(first_error) => {
                    match ledger.settle_cleared_goal_cost_delta(
                        &base_snapshot.goal_id,
                        base.tokens_used,
                        tokens_delta,
                        base.time_used_seconds,
                        time_delta,
                        now_ms_u64(),
                    ) {
                        Ok(true) => {}
                        Ok(false) => tracing::warn!(
                            goal_id = %base_snapshot.goal_id,
                            tokens_delta,
                            time_delta,
                            "post-clear settle: no goals row matched after retry; charge dropped"
                        ),
                        Err(error) => tracing::warn!(%error, %first_error,
                            goal_id = %base_snapshot.goal_id,
                            tokens_delta,
                            time_delta,
                            "post-clear settle: delta write failed after retry (best-effort; charge dropped)"),
                    }
                }
            }
        });
    }

    /// Merge counter maxima independently of status so a late clear stamp
    /// preserves settled charges.
    fn stamp_goal_cleared_blocking(
        &self,
        profile_data_dir: &std::path::Path,
        snapshot: &AutonomyGoalRecord,
        decided_by: &SessionKey,
    ) {
        let ledger_dir = Self::goal_ledger_dir(profile_data_dir);
        if std::fs::create_dir_all(&ledger_dir).is_err() {
            return;
        }
        let ledger_path = ledger_dir.join(format!(
            "{}.db",
            sanitize_filename_for_ledger(&snapshot.goal_id)
        ));
        let ledger = match octos_fleet::GoalLedger::open(&ledger_path) {
            Ok(ledger) => ledger,
            Err(error) => {
                tracing::warn!(%error, ledger = %ledger_path.display(),
                    "goal-ledger open failed; clear stamp skipped (best-effort)");
                return;
            }
        };
        let row = goal_ledger_row(snapshot);
        let stored = match ledger.stamp_goal_cleared(&row) {
            Ok(stored) => stored,
            Err(error) => {
                tracing::warn!(%error, goal_id = %snapshot.goal_id,
                    "goal-ledger clear stamp failed (best-effort)");
                return;
            }
        };
        if stored != "cleared" {
            // A completed goal keeps its status. Record a clear decision only
            // when the row actually became cleared.
            tracing::warn!(
                goal_id = %snapshot.goal_id,
                stored_status = %stored,
                "goal ledger clear stamp: the row kept its terminal status; \
                 no cleared decision appended"
            );
            return;
        }
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let decision = octos_fleet::Decision {
            decision_id: format!("dec-{}-{}", snapshot.goal_id, uuid::Uuid::now_v7()),
            goal_id: snapshot.goal_id.clone(),
            task_id: None,
            question: "transition goal to `cleared`".to_owned(),
            options_considered: None,
            choice: "cleared".to_owned(),
            rationale: "goal cleared by user".to_owned(),
            based_on_findings: None,
            based_on_rev: 0,
            decided_at_ms: now_ms,
            decided_by: decided_by.to_string(),
        };
        let _ = ledger.append_decision(&decision);
    }

    /// Recheck after claiming the slot. A clear or replacement can
    /// invalidate the prompt between drain and claim.
    pub(crate) fn goal_dispatch_target_matches(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
        expected_goal_id: Option<&str>,
    ) -> bool {
        let state = self.state();
        state.goals.get(session_id).is_some_and(|goal| {
            goal.profile_id == profile_id
                && expected_goal_id.is_none_or(|goal_id| goal_id == goal.goal_id)
        })
    }

    /// Hold the state lock through removal, persistence and event
    /// sequencing. Fleet cancellation and ledger I/O run after release.
    fn clear_goal_impl(
        &self,
        request: GoalSessionRequest,
        ledger_data_dir: Option<&Path>,
    ) -> Result<Value, RpcError> {
        // The same wire session can have a different goal in each workspace.
        let key = self.scoped_goal_key(&request.session_id);
        // Declare this guard outside the lock scope so unwinding drops the
        // mutex before the guard reacquires it.
        let mut clear_claim_guard: Option<ClearDispatchClaimGuard> = None;
        let (removed, generation, fleet_store) = {
            let mut state = self.state();
            let removed = match state.goals.get(&key) {
                Some(goal) if goal.profile_id == request.profile_id => state.goals.remove(&key),
                Some(_) => {
                    return Err(autonomy_error(
                        kinds::GOAL_UNAVAILABLE,
                        "goal is outside the requested profile scope",
                        Some(&request.session_id),
                        Some(&request.profile_id),
                        None,
                        true,
                    ));
                }
                None => None,
            };
            if let Some(goal) = removed.as_ref() {
                persist_goal_cleared(&state, &key, &request.profile_id);
                // Claim under the removal lock to exclude a dispatch until the clear
                // stamp lands. A running turn retains its own claim.
                clear_claim_guard = claim_clear_dispatch_slot(&mut state, &key).map(|generation| {
                    ClearDispatchClaimGuard {
                        orchestrator: self.clone(),
                        key: key.clone(),
                        generation,
                    }
                });
                // The running turn learns its spend at completion. Keep the removed
                // goal as its settlement target.
                if clear_claim_guard.is_none() {
                    if let Some(data_dir) = ledger_data_dir {
                        park_cleared_goal_tombstone(&mut state, &key, goal, data_dir);
                    }
                }
            }
            // Allocate under the removal lock so clients can discard older
            // updates for this workspace.
            let generation = next_goal_event_generation(&mut state, &key);
            let fleet_store = state.fleet_store.clone();
            (removed, generation, fleet_store)
        };
        let cleared = removed.is_some();
        if let Some(goal) = removed {
            if let (Some(fleet_id), Some(store)) = (goal.fleet_id.clone(), fleet_store) {
                match tokio::runtime::Handle::try_current() {
                    Ok(handle) => {
                        let goal_id = goal.goal_id.clone();
                        handle.spawn(async move {
                            match store.cancel_fleet(&fleet_id, now_ms_u64()).await {
                                Ok(true) => tracing::info!(
                                    fleet_id = %fleet_id,
                                    goal_id = %goal_id,
                                    "goal_clear: terminalized the cleared goal's fleet (Cancelled)"
                                ),
                                Ok(false) => {}
                                Err(error) => tracing::warn!(
                                    fleet_id = %fleet_id,
                                    goal_id = %goal_id,
                                    %error,
                                    "goal_clear: failed to terminalize the cleared goal's fleet; \
                                     it stays live in the kernel store (boot-resume will skip it \
                                     as orphaned)"
                                ),
                            }
                        });
                    }
                    // Fleet cancellation is best effort. Boot recovery skips fleets
                    // whose goals are gone.
                    Err(_) => tracing::warn!(
                        fleet_id = %fleet_id,
                        "goal_clear: no async runtime to terminalize the cleared goal's fleet"
                    ),
                }
            }
            if let Some(data_dir) = ledger_data_dir {
                let mut snapshot = goal;
                snapshot.status = "cleared".to_owned();
                snapshot.updated_at_ms = now_ms();
                self.stamp_goal_cleared_blocking(data_dir, &snapshot, &request.session_id);
            }
        }
        // Hold the claim through the durable stamp. Its generation limits
        // release to this clear.
        drop(clear_claim_guard);
        Ok(json!({
            "session_id": request.session_id,
            "profile_id": request.profile_id,
            "cleared": cleared,
            "goal": Value::Null,
            "generation": generation,
            "transition_actor": "user"
        }))
    }

    /// Freeze the peer's result in the ledger. Return the master's
    /// scheduling eligibility after the charge.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn model_goal_record_peer_finding(
        &self,
        profile_data_dir: &std::path::Path,
        goal_id: &str,
        profile_id: &str,
        originator_session: &str,
        peer_slug: &str,
        task_id: Option<&str>,
        content: &str,
        cost_tokens: u64,
    ) -> Result<(String, bool), String> {
        // Compare scoped keys. The originator's wire ID alone cannot
        // distinguish workspaces sharing a session.
        let originator_scoped = self.scoped_goal_key(&SessionKey(originator_session.to_owned()));
        // Charge the master's budget under the ownership check. Peer elapsed
        // time overlaps the master's and would be counted twice.
        let goal_row = {
            let mut state = self.state();
            let now = now_ms();
            let now_system = SystemTime::now();
            let charged = state
                .goals
                .iter_mut()
                .find(|(key, goal)| {
                    goal.goal_id == goal_id
                        && goal.profile_id == profile_id
                        && (**key == originator_scoped
                            || key.to_string() == originator_session
                            || key.base_key() == originator_session)
                })
                .map(|(key, goal)| {
                    goal.tokens_used = goal.tokens_used.saturating_add(cost_tokens);
                    goal.ledger_additive_tokens =
                        goal.ledger_additive_tokens.saturating_add(cost_tokens);
                    goal.updated_at_ms = now;
                    // A late peer still incurs spend, but only an active goal may
                    // transition on exhaustion.
                    let exhausted = goal.status == "active"
                        && goal.token_budget > 0
                        && goal.tokens_used >= goal.token_budget
                        && !goal.wrap_up_emitted;
                    let wrap_up_prompt = if exhausted {
                        goal.status = "budget_limited".to_owned();
                        goal.wrap_up_emitted = true;
                        Some(goal_budget_wrap_up_prompt(
                            &goal.goal_id,
                            goal.tokens_used,
                            goal.token_budget,
                        ))
                    } else {
                        None
                    };
                    (key.clone(), goal.clone(), wrap_up_prompt)
                });
            charged.map(|(owning_key, snapshot, wrap_up_prompt)| {
                persist_goal_state(&state, &owning_key, &snapshot, false);
                if let Some(prompt) = wrap_up_prompt {
                    enqueue_goal_wrap_up(&mut state, &owning_key, &snapshot, prompt, now_system);
                }
                // Exclude this charge from the snapshot because the additive writer
                // owns it.
                goal_ledger_row(&snapshot)
            })
        };
        let Some(goal_row) = goal_row else {
            return Err(format!(
                "goal `{goal_id}` is not owned by originator session `{originator_session}` \
                 under profile `{profile_id}` — refusing to record peer finding into a \
                 foreign goal's ledger"
            ));
        };
        let ledger_dir = Self::goal_ledger_dir(profile_data_dir);
        std::fs::create_dir_all(&ledger_dir).map_err(|e| {
            format!(
                "failed to create goal ledger dir {}: {e}",
                ledger_dir.display()
            )
        })?;
        let ledger_path = ledger_dir.join(format!("{}.db", sanitize_filename_for_ledger(goal_id)));
        let ledger = octos_fleet::GoalLedger::open(&ledger_path)
            .map_err(|e| format!("failed to open goal ledger {}: {e}", ledger_path.display()))?;
        // The finding needs a goal parent. Refresh its metadata before
        // applying the peer's cost once.
        let _ = ledger.upsert_goal_counter_base(&goal_row);
        ledger
            .charge_goal_counters(&goal_row, cost_tokens, 0)
            .map_err(|error| format!("failed to settle peer goal charge: {error}"))?;
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        // A task-scoped finding needs a task parent even if registration is
        // pending. Preserve any existing terminal row.
        if let Some(task_id_str) = task_id {
            let task_stub = octos_fleet::Task {
                task_id: task_id_str.to_owned(),
                goal_id: goal_id.to_owned(),
                title: String::new(), // unknown at this layer
                detail: String::new(),
                status: "running".to_owned(),
                assigned_peer: Some(peer_slug.to_owned()),
                created_at_ms: now_ms,
                updated_at_ms: now_ms,
            };
            let _ = ledger.create_task_if_absent(&task_stub);
        }
        let finding_id = format!("peer-{}-{}", peer_slug, uuid::Uuid::now_v7());
        let finding = octos_fleet::Finding {
            rowid: None,
            finding_id: finding_id.clone(),
            seq: 0, // assigned by store on insert
            task_id: task_id.map(str::to_owned),
            goal_id: goal_id.to_owned(),
            kind: "observation".to_owned(),
            lifecycle: "observed".to_owned(),
            confidence: "medium".to_owned(),
            review_state: "unreviewed".to_owned(),
            assertion: octos_core::truncated_utf8(
                content,
                MAX_PEER_FINDING_ASSERTION_CHARS,
                " …[truncated]",
            ),
            evidence: None,
            config_version: None,
            derived_from: None,
            supersedes: Vec::new(),
            // Failed peer turns can report zero usage when the terminal error
            // carries no token counts.
            cost_tokens,
            created_at_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
            created_by: format!("peer:{peer_slug}"),
        };
        ledger
            .append_finding(&finding)
            .map_err(|e| format!("failed to append peer finding: {e}"))?;
        // A budget flip queues its own wrap-up, so the caller must suppress
        // the ordinary master wake.
        Ok((finding_id, goal_row.status == "active"))
    }

    /// The host enforces the grant before reporting the denial. Recording
    /// this finding is best effort and incurs no model charge.
    pub(crate) fn record_fleet_write_grant_denial(
        &self,
        profile_data_dir: &std::path::Path,
        profile_id: &str,
        workspace: &std::path::Path,
        detail: &str,
    ) {
        // Worker directories end in fleet-work/<fleet_id>/<task_id>.
        let mut components = workspace.components().rev();
        let task_id = components
            .next()
            .map(|c| c.as_os_str().to_string_lossy().into_owned());
        let fleet_id = components
            .next()
            .map(|c| c.as_os_str().to_string_lossy().into_owned());
        let (Some(task_id), Some(fleet_id)) = (task_id, fleet_id) else {
            tracing::warn!(
                workspace = %workspace.display(),
                "write-grant denial: could not recover fleet/task from workspace path; dropping finding"
            );
            return;
        };
        // Resolve ownership within the emitting profile before selecting the
        // ledger.
        let goal_row = {
            let state = self.state();
            state
                .goals
                .values()
                .find(|goal| {
                    goal.fleet_id.as_deref() == Some(fleet_id.as_str())
                        && goal.profile_id == profile_id
                })
                .map(goal_ledger_row)
        };
        let Some(goal_row) = goal_row else {
            tracing::warn!(
                %fleet_id,
                %profile_id,
                "write-grant denial: no goal binds this fleet; dropping finding (tool already refused)"
            );
            return;
        };
        let goal_id = goal_row.goal_id.clone();
        let ledger_dir = Self::goal_ledger_dir(profile_data_dir);
        if let Err(e) = std::fs::create_dir_all(&ledger_dir) {
            tracing::warn!(error = %e, "write-grant denial: cannot create ledger dir; dropping finding");
            return;
        }
        let ledger_path = ledger_dir.join(format!("{}.db", sanitize_filename_for_ledger(&goal_id)));
        let Ok(ledger) = octos_fleet::GoalLedger::open(&ledger_path) else {
            tracing::warn!(path = %ledger_path.display(), "write-grant denial: cannot open ledger; dropping finding");
            return;
        };
        // Create both foreign-key parents before appending the denial.
        let _ = ledger.upsert_goal_counter_base(&goal_row);
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let task_stub = octos_fleet::Task {
            task_id: task_id.clone(),
            goal_id: goal_id.clone(),
            title: String::new(),
            detail: String::new(),
            status: "running".to_owned(),
            assigned_peer: None,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
        };
        let _ = ledger.create_task_if_absent(&task_stub);
        let finding = octos_fleet::Finding {
            rowid: None,
            finding_id: format!("denied-{fleet_id}-{}", uuid::Uuid::now_v7()),
            seq: 0,
            task_id: Some(task_id),
            goal_id,
            kind: "constraint".to_owned(),
            lifecycle: "observed".to_owned(),
            confidence: "high".to_owned(),
            review_state: "unreviewed".to_owned(),
            assertion: detail.chars().take(500).collect(),
            evidence: None,
            config_version: None,
            derived_from: None,
            supersedes: Vec::new(),
            cost_tokens: 0,
            created_at_ms: now_ms,
            created_by: "host:write-grant".to_owned(),
        };
        if let Err(e) = ledger.append_finding(&finding) {
            tracing::warn!(error = %e, "write-grant denial: append_finding failed; dropping");
        }
    }

    /// An escalation parks the peer mid-turn. Its terminal finding
    /// accounts for the whole turn's spend.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn model_goal_record_peer_escalation(
        &self,
        profile_data_dir: &std::path::Path,
        goal_id: &str,
        profile_id: &str,
        originator_session: &str,
        peer_slug: &str,
        task_id: Option<&str>,
        question: &str,
    ) -> Result<String, String> {
        // Scope the originator to the owning workspace before authorizing
        // the write.
        let originator_scoped = self.scoped_goal_key(&SessionKey(originator_session.to_owned()));
        let goal_row = {
            let state = self.state();
            state
                .goals
                .iter()
                .find(|(key, goal)| {
                    goal.goal_id == goal_id
                        && goal.profile_id == profile_id
                        && (**key == originator_scoped
                            || key.to_string() == originator_session
                            || key.base_key() == originator_session)
                })
                .map(|(_, goal)| goal_ledger_row(goal))
        };
        let Some(goal_row) = goal_row else {
            return Err(format!(
                "goal `{goal_id}` is not owned by originator session `{originator_session}` \
                 under profile `{profile_id}` — refusing to record peer escalation into a \
                 foreign goal's ledger"
            ));
        };
        let ledger_dir = Self::goal_ledger_dir(profile_data_dir);
        std::fs::create_dir_all(&ledger_dir).map_err(|e| {
            format!(
                "failed to create goal ledger dir {}: {e}",
                ledger_dir.display()
            )
        })?;
        let ledger_path = ledger_dir.join(format!("{}.db", sanitize_filename_for_ledger(goal_id)));
        let ledger = octos_fleet::GoalLedger::open(&ledger_path)
            .map_err(|e| format!("failed to open goal ledger {}: {e}", ledger_path.display()))?;
        let _ = ledger.upsert_goal_counter_base(&goal_row);
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        // Create only a missing task parent. A late escalation must preserve
        // the task's settled status.
        if let Some(task_id_str) = task_id {
            let task_stub = octos_fleet::Task {
                task_id: task_id_str.to_owned(),
                goal_id: goal_id.to_owned(),
                title: String::new(),
                detail: String::new(),
                status: "running".to_owned(),
                assigned_peer: Some(peer_slug.to_owned()),
                created_at_ms: now_ms,
                updated_at_ms: now_ms,
            };
            let _ = ledger.create_task_if_absent(&task_stub);
        }
        let escalation_id = format!("esc-{}-{}", peer_slug, uuid::Uuid::now_v7());
        let escalation = octos_fleet::Escalation {
            escalation_id: escalation_id.clone(),
            goal_id: goal_id.to_owned(),
            task_id: task_id.map(str::to_owned),
            peer_id: peer_slug.to_owned(),
            question: question.chars().take(500).collect(),
            context: None,
            status: "open".to_owned(),
            default_action: None,
            default_after_secs: None,
            created_at_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
            resolved_at_ms: None,
            resolved_by: None,
            resolution: None,
        };
        ledger
            .append_escalation(&escalation)
            .map_err(|e| format!("failed to append peer escalation: {e}"))?;
        crate::obs_events::append_obs_event(
            profile_data_dir,
            &crate::obs_events::ObsEvent::new("escalation", &escalation.question)
                .goal_id(Some(goal_id))
                .slug(Some(peer_slug)),
        );
        // The gateway needs a configured channel to notify the operator. The
        // escalation itself is already durable.
        crate::autonomy::escalation_notify::maybe_notify_escalation(
            profile_data_dir,
            profile_id,
            goal_id,
            peer_slug,
            &escalation.question,
        );
        Ok(escalation_id)
    }

    /// A peer may never have opened an escalation. Resolving it should
    /// leave a missing ledger absent.
    pub(crate) fn model_goal_resolve_peer_escalation(
        &self,
        profile_data_dir: &std::path::Path,
        goal_id: &str,
        peer_slug: &str,
        resolution: &str,
        resolved_by: &str,
    ) -> Result<usize, String> {
        let ledger_path = Self::goal_ledger_dir(profile_data_dir)
            .join(format!("{}.db", sanitize_filename_for_ledger(goal_id)));
        if !ledger_path.exists() {
            return Ok(0);
        }
        let ledger = octos_fleet::GoalLedger::open(&ledger_path)
            .map_err(|e| format!("failed to open goal ledger {}: {e}", ledger_path.display()))?;
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        ledger
            .resolve_escalation(peer_slug, resolution, resolved_by, now_ms)
            .map_err(|e| format!("failed to resolve peer escalation: {e}"))
    }

    /// The caller authorizes the goal. An unavailable ledger yields an
    /// empty snapshot.
    pub(crate) fn model_goal_ledger_open_escalations(
        &self,
        profile_data_dir: &std::path::Path,
        goal_id: &str,
    ) -> Vec<Value> {
        let ledger_dir = Self::goal_ledger_dir(profile_data_dir);
        let ledger_path = ledger_dir.join(format!("{}.db", sanitize_filename_for_ledger(goal_id)));
        if !ledger_path.is_file() {
            return Vec::new();
        }
        let Ok(ledger) = octos_fleet::GoalLedger::open(&ledger_path) else {
            return Vec::new();
        };
        let now_ms = now_ms_u64();
        ledger
            .list_open_escalations(goal_id)
            .unwrap_or_default()
            .into_iter()
            .map(|e| {
                // The snapshot's character limit includes the ellipsis.
                let question = if e.question.chars().nth(300).is_some() {
                    let capped: String = e.question.chars().take(299).collect();
                    format!("{capped}…")
                } else {
                    e.question
                };
                json!({
                    "escalation_id": e.escalation_id,
                    "peer_id": e.peer_id,
                    "task_id": e.task_id,
                    "question": question,
                    "created_at_ms": e.created_at_ms,
                    "age_seconds": now_ms.saturating_sub(e.created_at_ms) / 1000,
                    "default_action": e.default_action,
                    "default_after_secs": e.default_after_secs,
                })
            })
            .collect()
    }

    /// Expiry closes the audit row only. A live peer stays parked until
    /// an answer or cancellation reaches it.
    pub(crate) fn sweep_escalation_timeouts(&self, profile_data_dir: &std::path::Path) -> usize {
        let ledger_dir = Self::goal_ledger_dir(profile_data_dir);
        let Ok(entries) = std::fs::read_dir(&ledger_dir) else {
            return 0;
        };
        let now_ms = now_ms();
        let mut resolved = 0usize;
        for entry in entries.flatten() {
            let path = entry.path();
            // Ignore SQLite's WAL and shared-memory sidecars.
            if path.extension().and_then(|e| e.to_str()) != Some("db") {
                continue;
            }
            // Opening a ledger can change its schema and journal mode. Skip
            // links that could redirect the sweep outside the profile.
            let is_symlink = std::fs::symlink_metadata(&path)
                .map(|meta| meta.file_type().is_symlink())
                .unwrap_or(true);
            if is_symlink {
                tracing::warn!(
                    path = %path.display(),
                    "escalation sweep skipping symlinked/unstatable goal-ledger entry"
                );
                continue;
            }
            let Ok(ledger) = octos_fleet::GoalLedger::open(&path) else {
                continue;
            };
            let Ok(candidates) = ledger.list_expired_open_escalations(now_ms) else {
                continue;
            };
            for esc in candidates {
                // Answer delivery precedes its ledger update. A timeout in that gap
                // can win the recorded resolution even after delivery.
                let resolution = escalation_timeout_resolution(esc.default_action.as_deref());
                match ledger.resolve_escalation_by_id(
                    &esc.escalation_id,
                    &resolution,
                    "system:escalation-timeout",
                ) {
                    Ok(true) => {
                        resolved += 1;
                        tracing::info!(
                            escalation_id = %esc.escalation_id,
                            goal_id = %esc.goal_id,
                            peer_id = %esc.peer_id,
                            resolution = %resolution,
                            "escalation timeout sweep resolved an expired escalation"
                        );
                    }
                    // An answer or close can win between selection and update.
                    Ok(false) => {}
                    Err(err) => {
                        tracing::warn!(
                            escalation_id = %esc.escalation_id,
                            error = %err,
                            "escalation timeout sweep failed to resolve a row"
                        );
                    }
                }
            }
        }
        resolved
    }

    fn goal_ledger_dir(profile_data_dir: &std::path::Path) -> std::path::PathBuf {
        profile_data_dir.join("goal-ledgers")
    }

    pub(crate) fn goal_ledger_path(
        profile_data_dir: &std::path::Path,
        goal_id: &str,
    ) -> std::path::PathBuf {
        Self::goal_ledger_dir(profile_data_dir)
            .join(format!("{}.db", sanitize_filename_for_ledger(goal_id)))
    }

    /// Continuations carry the goal's storage key. Applying the wire
    /// session scope again would change the lookup.
    pub(crate) fn active_goal_id_under_goal_key(
        &self,
        goal_session_key: &SessionKey,
        profile_id: &str,
    ) -> Option<String> {
        let state = self.state();
        let goal = state.goals.get(goal_session_key)?;
        (goal.profile_id == profile_id && goal.status == "active").then(|| goal.goal_id.clone())
    }

    /// Restore also repairs tasks for paused or budget-limited goals.
    pub(crate) fn bound_goal_id_under_goal_key(
        &self,
        goal_session_key: &SessionKey,
        profile_id: &str,
    ) -> Option<String> {
        let state = self.state();
        let goal = state.goals.get(goal_session_key)?;
        (goal.profile_id == profile_id).then(|| goal.goal_id.clone())
    }

    /// Publish the binding synchronously so an immediate terminal event
    /// can find it. Row creation can race settlement.
    pub(crate) fn record_goal_task_registration(
        &self,
        profile_data_dir: &Path,
        profile_id: &str,
        goal_id: &str,
        task: &octos_agent::BackgroundTask,
    ) {
        self.purge_expired_goal_task_bindings();
        // Seed the goal only if absent. A delayed registration snapshot can
        // share a timestamp with a newer status.
        let Some(goal_row) = self.goal_ledger_row_snapshot(profile_id, goal_id) else {
            tracing::debug!(
                goal_id,
                profile_id,
                task_id = %task.id,
                "goal task-row registration skipped: goal record no longer present"
            );
            return;
        };
        let mut binding =
            GoalTaskLedgerBinding::for_task(goal_row, task, profile_data_dir.to_path_buf());
        // A fresh generation invalidates settle retries for earlier
        // registrations of the same task.
        binding.generation = self.stash_goal_task_binding(&task.id, binding.clone());
        let task_id = task.id.clone();
        offload_goal_ledger_io(move || {
            Self::record_goal_task_row_blocking(&binding, &task_id);
        });
    }

    /// Capture both counter bases for the foreign-key parent. Pending
    /// additive writes may reach the ledger in either order.
    fn goal_ledger_row_snapshot(
        &self,
        profile_id: &str,
        goal_id: &str,
    ) -> Option<octos_fleet::Goal> {
        let state = self.state();
        state
            .goals
            .values()
            .find(|goal| goal.goal_id == goal_id && goal.profile_id == profile_id)
            .map(goal_ledger_row)
    }

    fn stash_goal_task_binding(&self, task_id: &str, binding: GoalTaskLedgerBinding) -> u64 {
        self.stash_goal_task_binding_inner(task_id, binding, true)
            .expect("a replacing stash always installs an entry")
    }

    /// Restore can run while a task is live. Replacing its binding would
    /// invalidate the settle chain.
    fn stash_goal_task_binding_if_absent(
        &self,
        task_id: &str,
        binding: GoalTaskLedgerBinding,
    ) -> Option<u64> {
        self.stash_goal_task_binding_inner(task_id, binding, false)
    }

    /// Allocate generations process-wide so removing and reusing a task
    /// ID cannot revive a stale writer.
    fn stash_goal_task_binding_inner(
        &self,
        task_id: &str,
        mut binding: GoalTaskLedgerBinding,
        replace_existing: bool,
    ) -> Option<u64> {
        let mut bindings = self
            .shared
            .goal_task_ledger_bindings
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !replace_existing && bindings.contains_key(task_id) {
            return None;
        }
        let generation = next_goal_task_binding_generation();
        binding.generation = generation;
        binding.in_flight = 0;
        bindings.insert(task_id.to_owned(), binding);
        Some(generation)
    }

    /// Insert missing parents and tasks only. Settlement may have
    /// committed a terminal verdict before registration reaches SQLite.
    fn record_goal_task_row_blocking(binding: &GoalTaskLedgerBinding, task_id: &str) {
        let ledger_dir = Self::goal_ledger_dir(&binding.profile_data_dir);
        if let Err(error) = std::fs::create_dir_all(&ledger_dir) {
            tracing::debug!(
                goal_id = %binding.goal_row.goal_id,
                task_id,
                path = %ledger_dir.display(),
                %error,
                "goal task-row registration skipped: ledger dir unavailable"
            );
            return;
        }
        let now = now_ms_u64();
        let row = octos_fleet::Task {
            task_id: task_id.to_owned(),
            goal_id: binding.goal_row.goal_id.clone(),
            title: binding.title.clone(),
            detail: String::new(),
            status: "running".to_owned(),
            assigned_peer: binding.assigned_peer.clone(),
            created_at_ms: now,
            updated_at_ms: now,
        };
        let written = octos_fleet::GoalLedger::open_with_busy_retry(binding.ledger_path())
            .and_then(|ledger| {
                ledger.create_goal_if_absent(&binding.goal_row)?;
                ledger.create_task_if_absent(&row)
            });
        if let Err(error) = written {
            tracing::debug!(
                goal_id = %binding.goal_row.goal_id,
                task_id,
                %error,
                "goal task-row registration write failed; settle will converge if the task finishes"
            );
        }
    }

    /// Restore bypasses change callbacks. Repair open or provisional
    /// ledger rows using terminal verdicts from this supervisor.
    pub(crate) fn reconcile_goal_task_rows_after_restore(
        &self,
        profile_data_dir: &Path,
        profile_id: &str,
        goal_id: &str,
        restored: &[octos_agent::BackgroundTask],
    ) {
        // Only restored terminal tasks can supply evidence for a correction.
        let terminal: HashMap<String, octos_agent::BackgroundTask> = restored
            .iter()
            .filter(|task| terminal_settle_authority(task).is_some())
            .map(|task| (task.id.clone(), task.clone()))
            .collect();
        if terminal.is_empty() {
            return;
        }
        // Cleared or replaced goals lack a current binding from which
        // restore could select their ledger.
        let Some(goal_row) = self.goal_ledger_row_snapshot(profile_id, goal_id) else {
            tracing::debug!(
                goal_id,
                profile_id,
                "goal task-row reconcile skipped: goal record no longer present"
            );
            return;
        };
        let this = self.clone();
        let data_dir = profile_data_dir.to_path_buf();
        let goal_id = goal_id.to_owned();
        offload_goal_ledger_io(move || {
            this.reconcile_goal_task_rows_blocking(&data_dir, &goal_id, goal_row, terminal);
        });
    }

    /// The retrying open also migrates older ledgers before the candidate
    /// query reads their authority column.
    fn reconcile_goal_task_rows_blocking(
        &self,
        profile_data_dir: &Path,
        goal_id: &str,
        goal_row: octos_fleet::Goal,
        terminal: HashMap<String, octos_agent::BackgroundTask>,
    ) {
        let ledger_path = Self::goal_ledger_path(profile_data_dir, &goal_row.goal_id);
        if !ledger_path.exists() {
            // Opening a missing ledger would create an empty file on every
            // restore.
            return;
        }
        // Exclude settled rows even if restore reports a higher rank. Orphan
        // recovery can report failure for an already committed completion.
        let candidates = match octos_fleet::GoalLedger::open_with_busy_retry(&ledger_path)
            .and_then(|ledger| ledger.tasks_open_to_correction(goal_id))
        {
            Ok(candidates) => candidates,
            Err(error) => {
                tracing::debug!(
                    goal_id,
                    %error,
                    "goal task-row reconcile skipped: ledger unreadable"
                );
                return;
            }
        };
        let mut settled = 0usize;
        for (row, stored_authority) in candidates {
            let Some(task) = terminal.get(&row.task_id) else {
                // Child supervisors share the ledger. Absence from this table gives
                // no evidence about their tasks.
                continue;
            };
            // Skip equal or lower ranks before scheduling I/O. The SQL guard
            // repeats the check against concurrent writes.
            let Some((authority, _)) = terminal_settle_authority(task) else {
                continue;
            };
            if authority.rank() <= stored_authority {
                continue;
            }
            let binding = GoalTaskLedgerBinding::for_task(
                goal_row.clone(),
                task,
                profile_data_dir.to_owned(),
            );
            if self
                .stash_goal_task_binding_if_absent(&row.task_id, binding)
                .is_none()
            {
                // A live settle already owns this binding and its generation.
                continue;
            }
            // Use the change-feed writer so repair inherits its retry and
            // authority rules.
            self.settle_goal_task_row_from_change(task);
            settled += 1;
        }
        if settled > 0 {
            tracing::info!(
                goal_id,
                settled,
                "goal task-row boot reconcile re-drove stranded terminal deliveries"
            );
        }
    }

    /// Observe changes to catch cancellations and corrections to
    /// provisional failures. Settlement must never enqueue a wake.
    pub(crate) fn settle_goal_task_row_from_change(&self, task: &octos_agent::BackgroundTask) {
        let Some((authority, remove_on_success)) = terminal_settle_authority(task) else {
            return;
        };
        // Mark the flight while fetching the binding. Worker liveness can
        // disappear before its terminal change arrives.
        let fetched = {
            let mut bindings = self
                .shared
                .goal_task_ledger_bindings
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match bindings.get_mut(&task.id) {
                Some(entry) => {
                    entry.in_flight += 1;
                    let flight = GoalTaskSettleFlightGuard {
                        orchestrator: self.clone(),
                        task_id: task.id.clone(),
                        generation: entry.generation,
                    };
                    Some((entry.clone(), flight))
                }
                None => None,
            }
        };
        // Purge after acquiring the hold so an expired binding can still
        // deliver its queued correction.
        self.purge_expired_goal_task_bindings();
        let Some((binding, flight)) = fetched else {
            return;
        };
        let this = self.clone();
        let task_id = task.id.clone();
        offload_goal_ledger_io(move || {
            this.settle_goal_task_row_blocking(
                &binding,
                &task_id,
                authority,
                remove_on_success,
                0,
                flight,
            );
        });
    }

    /// A task ID can be registered again. Release only holds owned by
    /// this generation.
    fn release_goal_task_settle_flight(&self, task_id: &str, generation: u64) {
        let mut bindings = self
            .shared
            .goal_task_ledger_bindings
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = bindings.get_mut(task_id)
            && entry.generation == generation
        {
            entry.in_flight = entry.in_flight.saturating_sub(1);
        }
    }

    /// The guard owns one attempt from enqueue onward, including time
    /// spent waiting in the pool or retry timer.
    fn acquire_goal_task_settle_flight(
        &self,
        task_id: &str,
        generation: u64,
    ) -> Option<GoalTaskSettleFlightGuard> {
        let mut bindings = self
            .shared
            .goal_task_ledger_bindings
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match bindings.get_mut(task_id) {
            Some(entry) if entry.generation == generation => {
                entry.in_flight += 1;
                Some(GoalTaskSettleFlightGuard {
                    orchestrator: self.clone(),
                    task_id: task_id.to_owned(),
                    generation,
                })
            }
            _ => None,
        }
    }

    /// Seed missing rows before applying the ranked verdict. Settlement
    /// can reach SQLite ahead of registration.
    fn settle_goal_task_row_blocking(
        &self,
        binding: &GoalTaskLedgerBinding,
        task_id: &str,
        authority: octos_fleet::TaskSettleAuthority,
        remove_on_success: bool,
        attempt: u32,
        flight: GoalTaskSettleFlightGuard,
    ) {
        // Keep the hold until the attempt exits, including unwind. Dropping
        // an unstarted closure releases it too.
        let _flight_guard = flight;
        // Recheck on each retry. Removal or re-registration while the timer
        // slept invalidates the captured binding.
        {
            let bindings = self
                .shared
                .goal_task_ledger_bindings
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if bindings.get(task_id).map(|entry| entry.generation) != Some(binding.generation) {
                tracing::debug!(
                    task_id,
                    goal_id = %binding.goal_row.goal_id,
                    attempt,
                    "goal task-row settle chain is stale (binding removed or re-stashed); dying"
                );
                return;
            }
        }
        let ledger_dir = Self::goal_ledger_dir(&binding.profile_data_dir);
        let now = now_ms_u64();
        let seed_row = octos_fleet::Task {
            task_id: task_id.to_owned(),
            goal_id: binding.goal_row.goal_id.clone(),
            title: binding.title.clone(),
            detail: String::new(),
            status: "running".to_owned(),
            assigned_peer: binding.assigned_peer.clone(),
            created_at_ms: now,
            updated_at_ms: now,
        };
        let written = std::fs::create_dir_all(&ledger_dir)
            .map_err(|error| eyre::eyre!("ledger dir unavailable: {error}"))
            .and_then(|()| octos_fleet::GoalLedger::open_with_busy_retry(binding.ledger_path()))
            .and_then(|ledger| {
                ledger.create_goal_if_absent(&binding.goal_row)?;
                ledger.create_task_if_absent(&seed_row)?;
                ledger.settle_task_status(task_id, authority, now)
            });
        match written {
            Ok(moved) => {
                let mut bindings = self
                    .shared
                    .goal_task_ledger_bindings
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                // A new registration can arrive during the write. Its binding and
                // flight count belong to a different settle chain.
                match bindings.get_mut(task_id) {
                    Some(entry) if entry.generation == binding.generation => {
                        if remove_on_success {
                            bindings.remove(task_id);
                        } else {
                            // Keep provisional failures open for correction. Redelivery must not
                            // extend their retention deadline.
                            entry
                                .retained_since
                                .get_or_insert_with(std::time::Instant::now);
                        }
                    }
                    _ => {}
                }
                drop(bindings);
                tracing::debug!(
                    task_id,
                    goal_id = %binding.goal_row.goal_id,
                    authority = ?authority,
                    moved,
                    remove_on_success,
                    attempt,
                    "goal task-row terminal settle"
                );
            }
            Err(error) => {
                let next_attempt = attempt + 1;
                if next_attempt >= GOAL_TASK_SETTLE_ATTEMPTS {
                    tracing::debug!(
                        task_id,
                        goal_id = %binding.goal_row.goal_id,
                        authority = ?authority,
                        attempt,
                        %error,
                        "goal task-row terminal settle failed; retry budget exhausted"
                    );
                    return;
                }
                // Acquire the retry's hold before releasing this one. A zero count
                // during backoff would let retention discard a pending correction.
                let Some(next_flight) =
                    self.acquire_goal_task_settle_flight(task_id, binding.generation)
                else {
                    tracing::debug!(
                        task_id,
                        goal_id = %binding.goal_row.goal_id,
                        attempt,
                        "goal task-row settle chain lost its binding at re-arm; dying"
                    );
                    return;
                };
                tracing::debug!(
                    task_id,
                    goal_id = %binding.goal_row.goal_id,
                    authority = ?authority,
                    attempt,
                    %error,
                    "goal task-row terminal settle failed; re-scheduling"
                );
                let this = self.clone();
                let binding = binding.clone();
                let task_id = task_id.to_owned();
                let backoff = goal_task_settle_backoff(attempt);
                match tokio::runtime::Handle::try_current() {
                    Ok(handle) => {
                        // Cancellation may emit only one change. Retry contention without
                        // sleeping on a blocking-pool worker.
                        let blocking_handle = handle.clone();
                        handle.spawn(async move {
                            tokio::time::sleep(backoff).await;
                            blocking_handle.spawn_blocking(move || {
                                this.settle_goal_task_row_blocking(
                                    &binding,
                                    &task_id,
                                    authority,
                                    remove_on_success,
                                    next_attempt,
                                    next_flight,
                                );
                            });
                        });
                    }
                    Err(_) => {
                        // Without an executor the caller's thread runs the bounded retry
                        // inline.
                        std::thread::sleep(backoff);
                        this.settle_goal_task_row_blocking(
                            &binding,
                            &task_id,
                            authority,
                            remove_on_success,
                            next_attempt,
                            next_flight,
                        );
                    }
                }
            }
        }
    }

    /// Keep a provisional verdict correctable while its worker is live,
    /// even past the retention deadline.
    fn purge_expired_goal_task_bindings(&self) {
        self.shared
            .goal_task_ledger_bindings
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|task_id, binding| {
                // The worker can exit before its correction commits. A queued or
                // backing-off attempt still owns the binding.
                if binding.in_flight > 0 {
                    return true;
                }
                match binding.retained_since {
                    Some(retained_since) => {
                        retained_since.elapsed() < PROVISIONAL_CORRECTION_RETENTION
                            || octos_agent::task_is_live(task_id)
                    }
                    None => true,
                }
            });
    }

    /// Persist workspace root and runtime-hint provenance from the same
    /// snapshot so the fleet inherits the controller's workspace policy.
    pub(crate) fn set_goal_workspace_binding(
        &self,
        goal_session_key: &SessionKey,
        binding: Option<(String, bool)>,
    ) -> bool {
        let Some((root, has_runtime_hint)) = binding else {
            return false;
        };
        let mut state = self.state();
        let Some(goal) = state.goals.get_mut(goal_session_key) else {
            return false;
        };
        if goal.controller_workspace_root.as_deref() == Some(root.as_str())
            && goal.controller_workspace_has_runtime_hint == Some(has_runtime_hint)
        {
            return true;
        }
        goal.controller_workspace_root = Some(root);
        goal.controller_workspace_has_runtime_hint = Some(has_runtime_hint);
        goal.updated_at_ms = now_ms();
        let snapshot = goal.clone();
        persist_goal_state(&state, goal_session_key, &snapshot, false);
        true
    }

    /// A stale fleet ID can name another controller. Both its scoped
    /// session and its profile must match.
    async fn fleet_belongs_to_goal(
        store: &FleetKernelStore,
        fleet_id: &str,
        expected_controller: &SessionKey,
        expected_profile: &str,
    ) -> Result<(), String> {
        match store.get_fleet(fleet_id).await {
            Ok(Some(rec)) => {
                if &rec.controller_session_key == expected_controller
                    && rec.profile_id == expected_profile
                {
                    Ok(())
                } else {
                    Err(format!(
                        "fleet `{fleet_id}` does not belong to this goal (controller/profile \
                         mismatch); refusing to bind an unrelated fleet"
                    ))
                }
            }
            Ok(None) => Err(format!("fleet `{fleet_id}` not found; refusing to bind")),
            Err(e) => Err(format!(
                "failed to load fleet `{fleet_id}` for validation: {e}"
            )),
        }
    }

    async fn resolve_owned_fleet(
        store: Arc<FleetKernelStore>,
        fleet_id: &str,
        expected_controller: &SessionKey,
        expected_profile: &str,
    ) -> Result<Fleet, String> {
        Self::fleet_belongs_to_goal(&store, fleet_id, expected_controller, expected_profile)
            .await?;
        Ok(Fleet::bind(store, fleet_id))
    }

    /// The fleet controller already carries the storage key. Boot
    /// recovery uses this lookup to skip orphaned fleets.
    pub(crate) fn goal_bound_fleet_id(&self, controller: &SessionKey) -> Option<String> {
        self.state()
            .goals
            .get(controller)
            .and_then(|goal| goal.fleet_id.clone())
    }

    /// Bind against the goal ID, revision and fleet ID captured before
    /// creation. A competing plan can bind at the same revision.
    fn bind_fleet_to_goal(
        &self,
        key: &SessionKey,
        expected_goal_id: &str,
        expected_revision: u64,
        expected_fleet_id: Option<&str>,
        fleet_id: &str,
        now_ms: u64,
    ) -> Result<(), String> {
        let mut state = self.state();
        let refusal = match state.goals.get_mut(key) {
            None => Some(("cleared", String::new(), 0_u64)),
            Some(goal)
                if goal.goal_id != expected_goal_id || goal.revision != expected_revision =>
            {
                Some(("replaced or mutated", goal.goal_id.clone(), goal.revision))
            }
            // Binding a fleet does not advance the goal revision. Compare
            // occupancy to catch a concurrent planner at the same revision.
            Some(goal) if goal.fleet_id.as_deref() != expected_fleet_id => Some((
                "bound to another fleet (concurrent goal_plan)",
                goal.goal_id.clone(),
                goal.revision,
            )),
            Some(goal) => {
                goal.fleet_id = Some(fleet_id.to_owned());
                goal.updated_at_ms = now_ms as i64;
                let snapshot = goal.clone();
                persist_goal_state(&state, key, &snapshot, false);
                None
            }
        };
        if let Some((how, current_goal_id, current_revision)) = refusal {
            tracing::warn!(
                fleet_id = %fleet_id,
                expected_goal_id = %expected_goal_id,
                expected_revision,
                current_goal_id = %current_goal_id,
                current_revision,
                "goal_plan bind refused: goal was {how} during planning — the \
                 unbound fleet is inert (goal_dispatch resolves via goal.fleet_id)"
            );
            return Err("goal changed during planning — re-run goal_plan".to_owned());
        }
        Ok(())
    }

    /// A fleet's controller key also routes child completion wakes back
    /// to the owning workspace.
    pub(crate) async fn model_create_fleet_plan(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
        tasks: Vec<TaskSpec>,
        now_ms: u64,
    ) -> Result<Value, String> {
        if tasks.is_empty() {
            return Err("goal_plan requires at least one task".to_owned());
        }
        let key = self.scoped_goal_key(session_id);
        // The pool runs under one keeper's model and sandbox. Fetch its
        // handle before taking the separate state lock.
        let pool = self.fleet_pool();
        let (
            existing_fleet,
            root,
            workspace_has_runtime_hint,
            objective,
            token_budget,
            goal_id,
            goal_revision,
        ) = {
            let state = self.state();
            let Some(goal) = state.goals.get(&key) else {
                return Err("no goal is set for this session".to_owned());
            };
            if goal.profile_id != profile_id {
                return Err("goal is outside this profile's scope".to_owned());
            }
            if let Some(pool) = &pool {
                if goal.profile_id != pool.keeper_profile_id() {
                    return Err(format!(
                        "fleet dispatch is only available for the keeper profile `{}` in v1 \
                         (this goal is on profile `{}`)",
                        pool.keeper_profile_id(),
                        goal.profile_id,
                    ));
                }
            }
            (
                goal.fleet_id.clone(),
                goal.controller_workspace_root.clone(),
                goal.controller_workspace_has_runtime_hint,
                goal.objective.clone(),
                goal.token_budget,
                goal.goal_id.clone(),
                // The revision detects edits to the same goal while fleet creation
                // awaits the store.
                goal.revision,
            )
        };
        if let Some(fleet_id) = existing_fleet.as_deref() {
            // Even an existing plan needs its ownership checked before returning
            // its fleet ID.
            let Some(store) = self.fleet_store() else {
                return Err(
                    "fleet kernel store is not available (serve boot did not open it)".to_owned(),
                );
            };
            Self::resolve_owned_fleet(Arc::new(store), fleet_id, &key, profile_id).await?;
            return Ok(json!({
                "status": "already_planned",
                "fleet_id": fleet_id,
            }));
        }
        let Some(root) = root else {
            // Only goal turns capture a workspace binding for the controller.
            return Err(
                "workspace root not resolved for this goal, so `goal_plan` cannot run here. \
                 The controller root is captured at GOAL-TURN start (it is required so a \
                 fleet-completion wake can rehydrate the keeper after a restart), and an \
                 INTERACTIVE turn never captures it — so calling `goal_plan` directly from \
                 chat always fails, however live the session is. Start the goal instead \
                 (`session/goal/set`, or `/goal` in the TUI) and let the keeper call \
                 `goal_plan` on its own turn."
                    .to_owned(),
            );
        };
        let Some(store) = self.fleet_store() else {
            return Err(
                "fleet kernel store is not available (serve boot did not open it)".to_owned(),
            );
        };
        let store = Arc::new(store);
        // A goal sequence number can recur across restarts. A fleet needs a
        // distinct identity even if an orphan still exists.
        let fleet_id = format!("{goal_id}-{}", uuid::Uuid::now_v7());
        let budget = FleetBudget {
            token_budget,
            tokens_reserved: 0,
            tokens_committed: 0,
            hard: false,
        };
        let task_count = tasks.len();
        let reattached = match Fleet::create_with_workspace_provenance(
            store.clone(),
            fleet_id.clone(),
            key.clone(),
            Some(root),
            workspace_has_runtime_hint,
            profile_id,
            budget,
            objective,
            tasks,
            now_ms,
        )
        .await
        {
            Ok(_) => false,
            // Creation and binding are separate transactions. A duplicate can be
            // reattached only after checking the stored owner.
            Err(e) if e.to_string().contains("already exists") => {
                Self::fleet_belongs_to_goal(&store, &fleet_id, &key, profile_id).await?;
                tracing::warn!(
                    fleet_id = %fleet_id,
                    "goal_plan: fleet already exists AND validated as this goal's; re-attaching",
                );
                true
            }
            Err(e) => return Err(format!("failed to create fleet plan: {e}")),
        };
        // Refusal leaves the new fleet inert because dispatch can reach it
        // only through the goal's binding.
        self.bind_fleet_to_goal(
            &key,
            &goal_id,
            goal_revision,
            existing_fleet.as_deref(),
            &fleet_id,
            now_ms,
        )?;
        tracing::info!(
            session = %session_id,
            fleet_id = %fleet_id,
            tasks = task_count,
            reattached,
            "goal keeper created a fleet plan via goal_plan tool"
        );
        let mut result = json!({
            "status": if reattached { "reattached" } else { "planned" },
            "fleet_id": fleet_id,
            "tasks": task_count,
        });
        // If the entire budget cannot fund one projected attempt, every
        // launch will be rejected.
        if let Some(pool) = &pool {
            let projected = pool.projected_tokens();
            if token_budget < projected {
                result["budget_warning"] = json!(format!(
                    "goal token budget {token_budget} is below the per-task projection \
                     {projected}; tasks will be rejected for budget until the budget is raised"
                ));
            }
        }
        Ok(result)
    }

    pub(crate) async fn model_dispatch_fleet(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
        now_ms: u64,
    ) -> Result<Value, String> {
        let key = self.scoped_goal_key(session_id);
        // Keep the pool lookup outside the state lock and use the same
        // handle for the ownership check and dispatch.
        let pool = self.fleet_pool();
        let fleet_id = {
            let state = self.state();
            let Some(goal) = state.goals.get(&key) else {
                return Err("no goal is set for this session".to_owned());
            };
            if goal.profile_id != profile_id {
                return Err("goal is outside this profile's scope".to_owned());
            }
            if let Some(pool) = &pool {
                if goal.profile_id != pool.keeper_profile_id() {
                    return Err(format!(
                        "fleet dispatch is only available for the keeper profile `{}` in v1 \
                         (this goal is on profile `{}`)",
                        pool.keeper_profile_id(),
                        goal.profile_id,
                    ));
                }
            }
            goal.fleet_id.clone().ok_or_else(|| {
                "this goal has no fleet plan yet — call goal_plan first".to_owned()
            })?
        };
        let Some(pool) = pool else {
            return Err(
                "fleet worker pool is not available (serve boot did not build it)".to_owned(),
            );
        };
        let Some(store) = self.fleet_store() else {
            return Err("fleet kernel store is not available".to_owned());
        };
        // Completion wakes target the fleet's stored controller, so a stale
        // binding could wake an unrelated session.
        let fleet = Self::resolve_owned_fleet(Arc::new(store), &fleet_id, &key, profile_id).await?;
        let ready = fleet
            .ready_tasks(now_ms)
            .await
            .map_err(|e| format!("failed to resolve ready tasks: {e}"))?;
        let mut dispatched = Vec::new();
        let mut rejected = Vec::new();
        for task_id in ready {
            match pool.dispatch(&fleet_id, &task_id).await {
                // The settle monitor owns the background handle so a terminal
                // attempt can update its goal without a keeper poll.
                Ok(d) => match d.launch {
                    LaunchOutcome::Launched { attempt_id } => {
                        self.spawn_fleet_settle_monitor(&key, profile_id, &fleet_id, d.handle);
                        dispatched.push(json!({
                            "task_id": task_id,
                            "attempt_id": attempt_id,
                        }));
                    }
                    other => rejected.push(json!({
                        "task_id": task_id,
                        "reason": format!("{other:?}"),
                    })),
                },
                Err(e) => rejected.push(json!({
                    "task_id": task_id,
                    "error": e.to_string(),
                })),
            }
        }
        let dispatched_count = dispatched.len();
        let rejected_count = rejected.len();
        let budget_label = format!("{:?}", LaunchOutcome::RejectedBudgetExceeded);
        let budget_rejected = rejected
            .iter()
            .filter(|r| r.get("reason").and_then(|v| v.as_str()) == Some(budget_label.as_str()))
            .count();
        let mut result = json!({
            "fleet_id": fleet_id,
            "dispatched": dispatched,
            "rejected": rejected,
            "dispatched_count": dispatched_count,
            "rejected_count": rejected_count,
        });
        if budget_rejected > 0 {
            result["budget_exhausted"] = json!(true);
            result["summary"] = json!(format!(
                "{dispatched_count} task(s) launched, {budget_rejected} rejected: fleet token \
                 budget exhausted — raise the goal budget to launch the remaining task(s)"
            ));
        }
        Ok(result)
    }

    /// The keeper chooses the effective grant. A fresh attempt rebuilds
    /// its worker permissions after the edit commits.
    pub(crate) async fn model_grant_escalation(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
        task_id: &str,
        grant: Option<WorkerGrant>,
        now_ms: u64,
    ) -> Result<Value, String> {
        let key = self.scoped_goal_key(session_id);
        let pool = self.fleet_pool();
        let fleet_id = {
            let state = self.state();
            let Some(goal) = state.goals.get(&key) else {
                return Err("no goal is set for this session".to_owned());
            };
            if goal.profile_id != profile_id {
                return Err("goal is outside this profile's scope".to_owned());
            }
            if let Some(pool) = &pool {
                if goal.profile_id != pool.keeper_profile_id() {
                    return Err(format!(
                        "fleet grants are only available for the keeper profile `{}` in v1 \
                         (this goal is on profile `{}`)",
                        pool.keeper_profile_id(),
                        goal.profile_id,
                    ));
                }
            }
            goal.fleet_id
                .clone()
                .ok_or_else(|| "this goal has no fleet plan yet — nothing to grant".to_owned())?
        };
        let Some(store) = self.fleet_store() else {
            return Err("fleet kernel store is not available".to_owned());
        };
        let fleet = Self::resolve_owned_fleet(Arc::new(store), &fleet_id, &key, profile_id).await?;

        let view = fleet
            .view()
            .await
            .map_err(|e| format!("failed to read fleet: {e}"))?;
        let Some(task) = view.tasks.iter().find(|t| t.task_id == task_id) else {
            return Err(format!("task `{task_id}` is not in this goal's fleet"));
        };
        // The view is only an early check. The write transaction must still
        // require Blocked to arbitrate a concurrent denial.
        if task.status != octos_fleet::ChildStatus::Blocked {
            return Err(format!(
                "task `{task_id}` is not Blocked on an escalation (status {:?}) — nothing to grant",
                task.status
            ));
        }
        let Some(requested) = task.pending_escalation.as_ref().map(|e| &e.requested_grant) else {
            return Err(format!(
                "task `{task_id}` has no pending escalation to grant (status {:?})",
                task.status
            ));
        };
        // The requested grant is advisory. Validate the keeper's choice even
        // when it accepts the request verbatim.
        let chosen = grant.unwrap_or_else(|| requested.clone());
        chosen
            .validate()
            .map_err(|e| format!("invalid grant: {e}"))?;

        // Fence the edit with the viewed revision so a stale approval cannot
        // change a newer plan.
        match fleet
            .apply_edit(
                PlanEdit::SetGrant {
                    task_id: task_id.to_owned(),
                    grant: chosen,
                },
                view.revision,
                now_ms,
            )
            .await
        {
            Ok(PlanMutateOutcome::Mutated { revision }) => {
                let dispatch = self
                    .model_dispatch_fleet(session_id, profile_id, now_ms)
                    .await?;
                Ok(json!({
                    "status": "granted",
                    "fleet_id": fleet_id,
                    "task_id": task_id,
                    "revision": revision,
                    "dispatch": dispatch,
                }))
            }
            Ok(PlanMutateOutcome::RevisionMismatch { actual }) => Err(format!(
                "the fleet plan changed under this grant (expected revision {}, found {actual}); \
                 re-read with goal_get and retry",
                view.revision
            )),
            // A competing grant or denial consumed the pending escalation first.
            Ok(PlanMutateOutcome::RejectedNotBlocked { .. }) => Err(format!(
                "task `{task_id}` is no longer Blocked (a deny or another grant won the race); \
                 the grant was NOT applied — re-read with goal_get"
            )),
            Ok(other) => Err(format!("unexpected grant outcome: {other:?}")),
            Err(e) => Err(format!("failed to apply grant: {e}")),
        }
    }

    /// Denial must terminalize the child. Leaving it blocked would keep
    /// the fleet waiting indefinitely.
    pub(crate) async fn model_deny_escalation(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
        task_id: &str,
        reason: &str,
        now_ms: u64,
        ledger_data_dir: Option<&std::path::Path>,
    ) -> Result<Value, String> {
        let key = self.scoped_goal_key(session_id);
        let pool = self.fleet_pool();
        let fleet_id = {
            let state = self.state();
            let Some(goal) = state.goals.get(&key) else {
                return Err("no goal is set for this session".to_owned());
            };
            if goal.profile_id != profile_id {
                return Err("goal is outside this profile's scope".to_owned());
            }
            if let Some(pool) = &pool {
                if goal.profile_id != pool.keeper_profile_id() {
                    return Err(format!(
                        "fleet denials are only available for the keeper profile `{}` in v1 \
                         (this goal is on profile `{}`)",
                        pool.keeper_profile_id(),
                        goal.profile_id,
                    ));
                }
            }
            goal.fleet_id
                .clone()
                .ok_or_else(|| "this goal has no fleet plan yet — nothing to deny".to_owned())?
        };
        let Some(store) = self.fleet_store() else {
            return Err("fleet kernel store is not available".to_owned());
        };
        let fleet = Self::resolve_owned_fleet(Arc::new(store), &fleet_id, &key, profile_id).await?;
        match fleet
            .store()
            .deny_escalation(&fleet_id, task_id, reason, now_ms)
            .await
        {
            Ok(DenyEscalationOutcome {
                settled: CompleteOutcome::Completed,
                fleet_un_completable,
            }) => {
                // Use completability from the denial transaction. A separate read
                // could fail after the child is already terminal.
                if fleet_un_completable {
                    // Recheck the fleet binding under the goal lock because the deny
                    // operation awaited the store.
                    let _ = self
                        .model_transition_goal_at_key(
                            &key,
                            profile_id,
                            "blocked",
                            &format!(
                                "fleet cannot complete — task `{task_id}` was denied and will \
                                 not re-run without a replan",
                            ),
                            ledger_data_dir,
                            Some(&fleet_id),
                            None,
                        )
                        .await;
                }
                Ok(json!({
                    "status": "denied",
                    "fleet_id": fleet_id,
                    "task_id": task_id,
                    "task_status": "Failed",
                }))
            }
            Ok(DenyEscalationOutcome {
                settled: CompleteOutcome::Superseded,
                ..
            }) => Err(format!(
                "task `{task_id}` has no pending escalation to deny (it is not Blocked)"
            )),
            Err(e) => Err(format!("failed to deny escalation: {e}")),
        }
    }

    /// Accepted tasks supply completion evidence. A terminal failure
    /// strands its dependents and blocks the goal.
    async fn drive_goal_terminal_transition(
        &self,
        key: &SessionKey,
        profile_id: &str,
        complete: bool,
        failed_tasks: &[&str],
        ledger_data_dir: Option<&std::path::Path>,
        expected_fleet_id: Option<&str>,
    ) -> bool {
        let un_completable = !complete && !failed_tasks.is_empty();
        if complete {
            let _ = self
                .model_transition_goal_at_key(
                    key,
                    profile_id,
                    "complete",
                    "all fleet tasks accepted",
                    ledger_data_dir,
                    expected_fleet_id,
                    // Kernel acceptance already verifies this work, so no model
                    // completion verdict is needed.
                    None,
                )
                .await;
        // A failed prerequisite can leave dependent tasks planned forever.
        // Waiting for every child to finish would strand the goal.
        } else if un_completable {
            let _ = self
                .model_transition_goal_at_key(
                    key,
                    profile_id,
                    "blocked",
                    &format!(
                        "fleet cannot complete — task(s) failed and will not re-run without a \
                         replan: {}",
                        failed_tasks.join(", ")
                    ),
                    ledger_data_dir,
                    expected_fleet_id,
                    None,
                )
                .await;
        }
        un_completable
    }

    /// Check ownership in both directions. An orphaned fleet retains its
    /// controller key after the goal binds another fleet.
    pub(crate) async fn reconcile_fleet_goal_terminal(
        &self,
        key: &SessionKey,
        profile_id: &str,
        fleet_id: &str,
    ) {
        if self.goal_bound_fleet_id(key).as_deref() != Some(fleet_id) {
            return;
        }
        let Some(store) = self.fleet_store() else {
            return;
        };
        let Ok(fleet) = Self::resolve_owned_fleet(Arc::new(store), fleet_id, key, profile_id).await
        else {
            return;
        };
        let Ok(view) = fleet.view().await else {
            return;
        };
        let complete = fleet.is_complete().await.unwrap_or(false);
        let failed_tasks: Vec<&str> = view
            .tasks
            .iter()
            .filter(|t| t.status == octos_fleet::ChildStatus::Failed)
            .map(|t| t.task_id.as_str())
            .collect();
        let ledger_data_dir = self.fleet_ledger_data_dir();
        self.drive_goal_terminal_transition(
            key,
            profile_id,
            complete,
            &failed_tasks,
            ledger_data_dir.as_deref(),
            // Fence the transition again because the fleet reads above yielded
            // after the first binding check.
            Some(fleet_id),
        )
        .await;
    }

    /// An attempt returns after committing its terminal state. Joining it
    /// makes the new verdict visible to reconciliation.
    fn spawn_fleet_settle_monitor(
        &self,
        key: &SessionKey,
        profile_id: &str,
        fleet_id: &str,
        handle: Option<tokio::task::JoinHandle<octos_fleet_worker::AttemptOutcome>>,
    ) {
        let Some(handle) = handle else { return };
        let orchestrator = self.clone();
        let key = key.clone();
        let profile_id = profile_id.to_owned();
        let fleet_id = fleet_id.to_owned();
        tokio::spawn(async move {
            let joined = handle.await;
            orchestrator
                .reconcile_fleet_goal_terminal(&key, &profile_id, &fleet_id)
                .await;
            // An aborted attempt settles through a separately spawned drop
            // guard. Its write can still be pending when the join returns.
            if let Err(join_error) = joined {
                tracing::warn!(
                    %fleet_id,
                    error = %join_error,
                    "fleet attempt task did not settle cleanly (panic/abort); \
                     scheduling one delayed goal reconcile for the drop-guard settle"
                );
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                orchestrator
                    .reconcile_fleet_goal_terminal(&key, &profile_id, &fleet_id)
                    .await;
            }
        });
    }

    /// Reading a fleet snapshot also reconciles the goal, covering
    /// completed attempts whose settle monitor missed delivery.
    pub(crate) async fn model_fleet_snapshot(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
        ledger_data_dir: Option<&std::path::Path>,
    ) -> Result<Option<Value>, String> {
        let key = self.scoped_goal_key(session_id);
        let fleet_id = {
            let state = self.state();
            let Some(goal) = state
                .goals
                .get(&key)
                .filter(|goal| goal.profile_id == profile_id)
            else {
                return Ok(None);
            };
            match goal.fleet_id.clone() {
                Some(id) => id,
                None => return Ok(None),
            }
        };
        let Some(store) = self.fleet_store() else {
            return Ok(None);
        };
        // Validate before reading task data or applying its completion
        // evidence to the goal.
        let fleet = Self::resolve_owned_fleet(Arc::new(store), &fleet_id, &key, profile_id).await?;
        let Ok(view) = fleet.view().await else {
            return Ok(None);
        };
        let summary = fleet.summary().await.ok();
        let ready = fleet.ready_tasks(now_ms_u64()).await.unwrap_or_default();
        let complete = fleet.is_complete().await.unwrap_or(false);
        let failed_tasks: Vec<&str> = view
            .tasks
            .iter()
            .filter(|t| t.status == octos_fleet::ChildStatus::Failed)
            .map(|t| t.task_id.as_str())
            .collect();
        // Scope the transition to the fleet that supplied the evidence. A
        // replan may finish during these reads.
        let un_completable = self
            .drive_goal_terminal_transition(
                &key,
                profile_id,
                complete,
                &failed_tasks,
                ledger_data_dir,
                Some(&fleet_id),
            )
            .await;
        let tasks: Vec<Value> = view
            .tasks
            .iter()
            .map(|t| {
                let verdict = match &t.verdict {
                    Some(AcceptanceVerdict::Accepted { .. }) => "accepted",
                    Some(AcceptanceVerdict::Rejected { .. }) => "rejected",
                    Some(AcceptanceVerdict::Terminated { .. }) => "terminated",
                    None => "",
                };
                let mut task = json!({
                    "task_id": t.task_id,
                    "title": t.title,
                    "status": format!("{:?}", t.status),
                    "verdict": verdict,
                });
                if let Some(esc) = &t.pending_escalation {
                    task["pending_escalation"] = json!({
                        "reason": esc.reason,
                        "requested_grant": grant_to_json(&esc.requested_grant),
                        "decision_needed": "call goal_grant (widen + resume) or goal_deny (fail the task)",
                    });
                }
                task
            })
            .collect();
        Ok(Some(json!({
            "fleet_id": fleet_id,
            "objective": view.objective,
            "status": format!("{:?}", view.status),
            "complete": complete,
            "un_completable": un_completable,
            "failed_tasks": failed_tasks,
            "ready": ready,
            "tasks": tasks,
            "counts": summary.map(|s| json!({
                "total": s.total,
                "planned": s.planned,
                "ready": s.ready,
                "running": s.running,
                "blocked": s.blocked,
                "succeeded": s.succeeded,
                "failed": s.failed,
                "cancelled": s.cancelled,
            })),
        })))
    }

    fn goal_status_is_terminal(status: &str) -> bool {
        matches!(status, "complete" | "archived")
    }

    pub(crate) fn model_create_goal(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
        objective: &str,
        token_budget: Option<u64>,
    ) -> Result<Value, String> {
        let trimmed = objective.trim();
        if trimmed.is_empty() || trimmed.len() > MAX_OBJECTIVE_BYTES {
            return Err("objective is empty or exceeds the backend policy limit".to_owned());
        }
        if token_budget.is_some_and(|budget| budget > GOAL_MAX_TOKEN_BUDGET) {
            return Err("token budget exceeds the backend policy limit".to_owned());
        }
        // Release the state lock before delegating to set_goal, which
        // acquires it again.
        let key = self.scoped_goal_key(session_id);
        {
            let mut state = self.state();
            if let Some(existing) = state.goals.get(&key) {
                if existing.profile_id != profile_id {
                    return Err(
                        "a goal outside this profile's scope already exists for this session"
                            .to_owned(),
                    );
                }
                if !Self::goal_status_is_terminal(&existing.status) {
                    return Err(format!(
                        "cannot create a new goal because this session has an unfinished goal \
                         (status `{}`); complete or clear the existing goal first",
                        existing.status
                    ));
                }
            }
            // Remove the finished record so set_goal allocates a new ledger
            // identity, fresh counters and distinct continuations.
            state.goals.remove(&key);
        }
        self.set_goal(GoalSetRequest {
            session_id: session_id.clone(),
            profile_id: profile_id.to_owned(),
            objective: trimmed.to_owned(),
            status: Some("active".to_owned()),
            token_budget,
            transition_actor: Some("model".to_owned()),
        })
        .map(|value| value.get("goal").cloned().unwrap_or(value))
        .map_err(|err| err.message)
    }

    /// Count live children and runnable continuations to keep the
    /// indicator active until the master can resume.
    pub(crate) fn session_orchestration_counts(&self, session_id: &SessionKey) -> (u32, u32) {
        let state = self.state();
        let state = &*state;
        let running_agents = state
            .agents
            .values()
            .filter(|agent| {
                agent.session_id == *session_id && !is_agent_terminal_status(&agent.status)
            })
            .count() as u32;
        let session_str = session_id.to_string();
        let pending_continuations = state
            .continuations
            .pending_items()
            .filter(|item| {
                item.session_id.as_str() == session_str
                    && pending_continuation_is_schedulable(state, item)
            })
            .count() as u32;
        (running_agents, pending_continuations)
    }

    /// The UI combines these sessions with its in-flight turns. A paused
    /// loop's queued item alone cannot keep a session active.
    pub(crate) fn sessions_with_active_orchestration(
        &self,
    ) -> std::collections::HashSet<SessionKey> {
        let state = self.state();
        let state = &*state;
        let mut sessions = std::collections::HashSet::new();
        for agent in state.agents.values() {
            if !is_agent_terminal_status(&agent.status) {
                sessions.insert(agent.session_id.clone());
            }
        }
        for item in state.continuations.pending_items() {
            if !pending_continuation_is_schedulable(state, item) {
                continue;
            }
            // Subscribers use wire IDs even when the continuation belongs to a
            // workspace-scoped goal.
            sessions.insert(wire_key_from_goal_key(&SessionKey(
                item.session_id.as_str().to_owned(),
            )));
        }
        sessions
    }

    /// Take the root, scope and runtime hint from one continuation.
    /// Mixing candidates could run a keeper in a sibling workspace.
    pub(crate) fn pending_fleet_keeper_seeds(&self) -> Vec<FleetKeeperSeed> {
        // Snapshot candidates under the lock so directory checks can run
        // after release.
        let raw: Vec<(SessionKey, Option<String>, String, Option<bool>)> = {
            let state = self.state();
            state
                .continuations
                .pending_items()
                .filter(|it| {
                    matches!(
                        &it.reason,
                        MasterContinuationReason::External(kind) if kind == FLEET_KEEPER_EXTERNAL_KIND
                    )
                })
                .filter_map(|it| {
                    let root = it.metadata.get(FLEET_KEEPER_META_WORKSPACE_ROOT)?.clone();
                    let has_runtime_hint = it
                        .metadata
                        .get(FLEET_KEEPER_META_WORKSPACE_HAS_RUNTIME_HINT)
                        .and_then(|value| value.parse::<bool>().ok());
                    let (wire, scope) = match it.session_id.as_str().split_once("\u{0}~cwd-") {
                        Some((wire, scope)) => {
                            (SessionKey(wire.to_owned()), Some(scope.to_owned()))
                        }
                        None => (SessionKey(it.session_id.as_str().to_owned()), None),
                    };
                    Some((wire, scope, root, has_runtime_hint))
                })
                .collect()
        };

        // Validate before assigning the wire's slot. An invalid root must
        // leave room for a valid candidate on the same wire.
        let mut out: Vec<FleetKeeperSeed> = Vec::new();
        for (wire, scope, root, workspace_has_runtime_hint) in raw {
            if !std::path::Path::new(&root).is_dir() {
                tracing::warn!(
                    target = "octos::fleet",
                    wire_key = %wire.0,
                    root = %root,
                    "fleet-keeper seed: root is not an existing directory; dropping candidate"
                );
                continue;
            }
            if let Some(existing) = out.iter().find(|s| s.wire == wire) {
                if existing.root != root
                    || existing.scope != scope
                    || existing.workspace_has_runtime_hint != workspace_has_runtime_hint
                {
                    tracing::warn!(
                        target = "octos::fleet",
                        wire_key = %wire.0,
                        first_root = %existing.root,
                        first_scope = ?existing.scope,
                        conflicting_root = %root,
                        conflicting_scope = ?scope,
                        first_has_runtime_hint = ?existing.workspace_has_runtime_hint,
                        conflicting_has_runtime_hint = ?workspace_has_runtime_hint,
                        "fleet-keeper seed: two candidates for one wire key; keeping the first"
                    );
                }
                continue;
            }
            out.push(FleetKeeperSeed {
                wire,
                scope,
                root,
                workspace_has_runtime_hint,
            });
            if out.len() >= FLEET_KEEPER_SEED_CAP {
                // Overflow stays pending for a later drain tick.
                tracing::warn!(
                    target = "octos::fleet",
                    cap = FLEET_KEEPER_SEED_CAP,
                    "fleet-keeper seeds hit the per-tick cap; remaining valid keepers deferred to a later drain tick"
                );
                break;
            }
        }
        out
    }

    #[cfg(test)]
    pub(crate) fn pending_continuation_count_for_session_for_test(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
    ) -> usize {
        self.state()
            .continuations
            .pending_count_for_session(&session_id.to_string(), profile_id)
    }

    /// Returns the delay parsed from the response. A missing sentinel
    /// schedules the default delay for eligible loops.
    pub(crate) fn apply_self_paced_response(
        &self,
        loop_id: &str,
        profile_id: &str,
        response: &str,
    ) -> Result<Option<Duration>, RpcError> {
        let mut state = self.state();
        let supervisor_store = state.supervisor_store.clone();
        let Some(loop_record) = state.loops.get_mut(loop_id) else {
            return Err(autonomy_error(
                kinds::LOOP_NOT_FOUND,
                "loop not found",
                None,
                Some(profile_id),
                Some(("loop_id", loop_id)),
                true,
            ));
        };
        if loop_record.profile_id != profile_id {
            return Err(autonomy_error(
                kinds::LOOP_POLICY_DENIED,
                "loop is outside the requested profile scope",
                Some(&loop_record.session_id),
                Some(profile_id),
                Some(("loop_id", loop_id)),
                true,
            ));
        }
        if loop_record.mode != "self_paced" && loop_record.mode != "maintenance" {
            return Ok(None);
        }
        let parsed = parse_self_paced_next_delay(response);
        let delay = parsed.unwrap_or_else(|| Duration::from_secs(SELF_PACED_DEFAULT_DELAY_SECONDS));
        let now = now_ms();
        let delay_ms = i64::try_from(delay.as_millis().min(i64::MAX as u128))
            .unwrap_or(LOOP_MAX_INTERVAL_SECONDS as i64 * 1_000);
        loop_record.next_run_at_ms = now.checked_add(delay_ms);
        loop_record.updated_at_ms = now;
        persist_loop_state_with_store(supervisor_store.as_ref(), loop_record);
        Ok(parsed)
    }
}

impl AgentOrchestrator for InProcessAgentOrchestrator {
    fn list_agents(&self, request: AgentListRequest) -> Result<Value, RpcError> {
        let state = self.state();
        let scoped_profile_id = request
            .connection_profile_id
            .as_deref()
            .unwrap_or(&request.profile_id);
        let agents = state
            .agents
            .values()
            // Restored agents remain individually queryable. Listing them here
            // would repopulate the live roster after every restart.
            .filter(|agent| !agent.restored)
            .filter(|agent| {
                request
                    .session_id
                    .as_ref()
                    .is_none_or(|session_id| session_controls_target(session_id, &agent.session_id))
            })
            .filter(|agent| {
                // Bare session IDs carry no profile. Authorize against the agent's
                // owner even for those sessions.
                request.connection_profile_id.is_none() || agent.profile_id == scoped_profile_id
            })
            .map(autonomy_agent_json)
            .collect::<Vec<_>>();
        Ok(json!({
            "session_id": request.session_id,
            "profile_id": request.profile_id,
            "agents": agents
        }))
    }

    fn read_agent_status(&self, request: AgentRequest) -> Result<Value, RpcError> {
        let state = self.state();
        let agent = get_agent(&state, &request)?;
        Ok(json!({
            "session_id": agent.session_id,
            "agent": autonomy_agent_json(agent)
        }))
    }

    fn read_agent_output(&self, request: AgentOutputRequest) -> Result<Value, RpcError> {
        let state = self.state();
        let profile_id = request.profile_id.clone();
        let cursor = request.cursor;
        let limit = request.limit;
        let agent = get_agent(
            &state,
            &AgentRequest {
                agent_id: request.agent_id,
                session_id: request.session_id,
                profile_id,
            },
        )?;
        let window = agent_output_window(&agent.output, cursor.as_ref(), limit);
        Ok(json!({
            "agent_id": agent.agent_id,
            "session_id": agent.session_id,
            "source": "runtime",
            "text": window.text,
            "messages": [],
            "cursor": { "offset": window.start_offset },
            "next_cursor": { "offset": window.end_offset },
            "has_more": window.end_offset < agent.output.len(),
            "complete": matches!(agent.status.as_str(), "completed" | "failed" | "interrupted" | "closed")
        }))
    }

    fn list_agent_artifacts(
        &self,
        request: AgentRequest,
        task_id: Option<&str>,
    ) -> Result<Value, RpcError> {
        let state = self.state();
        let agent = get_agent(&state, &request)?;
        let mut result = json!({
            "agent_id": agent.agent_id,
            "session_id": agent.session_id,
            "artifacts": agent.artifacts.iter().map(agent_artifact_json).collect::<Vec<_>>()
        });
        if let Some(task_id) = task_id {
            let session = request
                .session_id
                .as_ref()
                .ok_or_else(|| RpcError::invalid_params("task_id requires session_id"))?;
            let bound_id = agent.task_id.as_ref().map(ToString::to_string);
            if bound_id.as_deref() != Some(task_id) {
                return Err(RpcError::invalid_params(
                    "task_id does not match the resolved agent",
                ));
            }
            result["session_id"] = json!(session);
            result["task_id"] = json!(task_id);
        }
        Ok(result)
    }

    fn read_agent_artifact(&self, request: AgentArtifactReadRequest) -> Result<Value, RpcError> {
        if request.artifact_id.is_none() && request.path.is_none() {
            return Err(agent_invalid_params_error(
                AGENT_ARTIFACT_SELECTOR_INVALID,
                "agent artifact read requires artifact_id or path",
                request.session_id.as_ref(),
                Some(&request.profile_id),
                Some(("agent_id", request.agent_id.as_str())),
            ));
        }
        let state = self.state();
        let agent = get_agent(
            &state,
            &AgentRequest {
                agent_id: request.agent_id,
                session_id: request.session_id,
                profile_id: request.profile_id.clone(),
            },
        )?;
        let requested_id = request
            .artifact_id
            .as_deref()
            .or(request.path.as_deref())
            .unwrap_or("unknown");
        if let Some(artifact) = agent.artifacts.iter().find(|artifact| {
            request
                .artifact_id
                .as_ref()
                .is_some_and(|id| id == &artifact.id)
                || request
                    .path
                    .as_ref()
                    .is_some_and(|path| artifact.path.as_ref() == Some(path))
        }) {
            // Parent access to an artifact can cross session boundaries, so
            // redact credentials before returning its contents.
            let content = artifact
                .content
                .as_deref()
                .map(|raw| redact_artifact_secrets(raw).into_owned());
            return Ok(json!({
                "agent_id": agent.agent_id,
                "session_id": agent.session_id,
                "artifact": agent_artifact_json(artifact),
                "content": content,
            }));
        }
        Err(autonomy_error(
            kinds::AGENT_ARTIFACT_DENIED,
            "agent artifact is not available",
            Some(&agent.session_id),
            Some(&request.profile_id),
            Some(("artifact_id", requested_id)),
            true,
        ))
    }

    fn interrupt_agent(&self, request: AgentRequest) -> Result<Value, RpcError> {
        // Authorize and publish terminal state before waking the worker. It
        // may observe the cancellation immediately.
        let agent_id = request.agent_id.clone();
        let result = update_agent_terminal_status(self, request, "interrupted", true, false)?;
        self.signal_agent_cancellation(&agent_id);
        Ok(result)
    }

    fn close_agent(&self, request: AgentRequest) -> Result<Value, RpcError> {
        // Closing observes the same publish-before-signal ordering as
        // interruption.
        let agent_id = request.agent_id.clone();
        let result = update_agent_terminal_status(self, request, "closed", false, true)?;
        self.signal_agent_cancellation(&agent_id);
        Ok(result)
    }

    fn get_goal(&self, request: GoalSessionRequest) -> Result<Value, RpcError> {
        // Resolve storage by workspace because multiple goals can share the
        // wire ID echoed in the response.
        let key = self.scoped_goal_key(&request.session_id);
        let state = self.state();
        let goal = state
            .goals
            .get(&key)
            .filter(|goal| goal.profile_id == request.profile_id)
            .map(autonomy_goal_json);
        Ok(json!({
            "session_id": request.session_id,
            "profile_id": request.profile_id,
            "goal": goal
        }))
    }

    fn set_goal(&self, request: GoalSetRequest) -> Result<Value, RpcError> {
        let objective = request.objective.trim();
        if objective.is_empty() || objective.len() > MAX_OBJECTIVE_BYTES {
            return Err(autonomy_error(
                kinds::GOAL_INVALID_STATE,
                "goal objective is empty or exceeds backend policy limit",
                Some(&request.session_id),
                Some(&request.profile_id),
                None,
                true,
            ));
        }
        let requested_status = request.status.as_deref();
        // Archiving requires the operator transition path.
        if requested_status.is_some_and(|status| {
            !matches!(
                status,
                "active" | "paused" | "budget_limited" | "complete" | "blocked"
            )
        }) {
            return Err(autonomy_error(
                kinds::GOAL_INVALID_STATE,
                "unsupported goal status",
                Some(&request.session_id),
                Some(&request.profile_id),
                None,
                true,
            ));
        }
        let transition_actor = request.transition_actor.as_deref().unwrap_or("user");
        if !matches!(transition_actor, "user" | "backend" | "model") {
            return Err(autonomy_error(
                kinds::GOAL_INVALID_STATE,
                "unsupported goal transition actor",
                Some(&request.session_id),
                Some(&request.profile_id),
                None,
                true,
            ));
        }
        if request
            .token_budget
            .is_some_and(|token_budget| token_budget > GOAL_MAX_TOKEN_BUDGET)
        {
            return Err(autonomy_error(
                kinds::AUTONOMY_QUOTA_EXCEEDED,
                "goal token budget exceeds backend policy limit",
                Some(&request.session_id),
                Some(&request.profile_id),
                None,
                true,
            ));
        }
        // A zero budget is immediately exhausted and cannot support an
        // active goal.
        if request.token_budget == Some(0) {
            return Err(autonomy_error(
                kinds::GOAL_INVALID_STATE,
                "goal token budget must be greater than zero",
                Some(&request.session_id),
                Some(&request.profile_id),
                None,
                true,
            ));
        }
        let now = now_ms();
        // Resolve the workspace before acquiring the state lock. All
        // mutations and persistence must use the same key.
        let key = self.scoped_goal_key(&request.session_id);
        let mut state = self.state();
        let mut pending_wrap_up: Option<String> = None;
        // Replacing a terminal goal requires fresh counters and a new
        // ledger. A repeated completion keeps the existing identity.
        if requested_status != Some("complete")
            && state.goals.get(&key).is_some_and(|g| {
                Self::goal_status_is_terminal(&g.status) && g.profile_id == request.profile_id
            })
        {
            state.goals.remove(&key);
        }
        let goal = if let Some(goal) = state.goals.get_mut(&key) {
            if goal.profile_id != request.profile_id {
                return Err(autonomy_error(
                    kinds::GOAL_UNAVAILABLE,
                    "goal is outside the requested profile scope",
                    Some(&request.session_id),
                    Some(&request.profile_id),
                    None,
                    true,
                ));
            }
            // Recheck model creation under the write lock. Another creator can
            // insert an unfinished goal after the caller's precheck.
            if transition_actor == "model" && goal.status != "complete" {
                return Err(autonomy_error(
                    kinds::GOAL_INVALID_STATE,
                    "cannot create a new goal because this session has an unfinished goal; \
                     complete or clear the existing goal first",
                    Some(&request.session_id),
                    Some(&request.profile_id),
                    None,
                    true,
                ));
            }
            let prior_status = goal.status.clone();
            // Evaluate reactivation against the proposed budget so one request
            // can raise the limit and resume the goal.
            let effective_budget = request.token_budget.unwrap_or(goal.token_budget);
            let reactivating = requested_status == Some("active") && prior_status != "active";
            if reactivating && effective_budget > 0 && goal.tokens_used >= effective_budget {
                return Err(autonomy_error(
                    kinds::AUTONOMY_QUOTA_EXCEEDED,
                    "cannot re-activate a goal that has exhausted its token budget; \
                     resume by raising the token budget above the tokens already used",
                    Some(&request.session_id),
                    Some(&request.profile_id),
                    None,
                    true,
                ));
            }
            // Even an edit that restores identical text must invalidate a
            // verifier result based on the earlier revision.
            goal.revision = goal.revision.wrapping_add(1);
            goal.objective = objective.to_owned();
            if let Some(status) = requested_status {
                goal.status = status.to_owned();
            }
            if let Some(token_budget) = request.token_budget {
                goal.token_budget = token_budget;
            }
            goal.updated_at_ms = now;
            if goal.status == "active" && prior_status != "active" {
                goal.wrap_up_emitted = false;
                // Mint a new wrap-up key on reactivation. A tombstone for the last
                // key would suppress its replacement on replay.
                goal.wrap_up_generation = goal.wrap_up_generation.wrapping_add(1);
                // An explicit resume starts a new run of attempts for failure and
                // progress tracking.
                goal.consecutive_failed_turns = 0;
                goal.no_progress_turns = 0;
                if goal.tokens_used < goal.token_budget {
                    goal.rate_window_start_ms = now;
                    goal.rate_window_count = 0;
                }
            }
            // Reducing the budget can exhaust an already active goal even when
            // the request leaves its status unchanged.
            if goal.status == "active"
                && goal.token_budget > 0
                && goal.tokens_used >= goal.token_budget
            {
                goal.status = "budget_limited".to_owned();
                if !goal.wrap_up_emitted {
                    goal.wrap_up_emitted = true;
                    pending_wrap_up = Some(goal_budget_wrap_up_prompt(
                        &goal.goal_id,
                        goal.tokens_used,
                        goal.token_budget,
                    ));
                }
            }
            goal.clone()
        } else {
            // Keep the cleared goal's tombstone for its outstanding turn. Late
            // charges carry a goal ID that distinguishes the replacement.
            if let Some(tombstone) = state.cleared_goal_tombstones.get(&key) {
                tracing::debug!(
                    session = %key,
                    cleared_goal_id = %tombstone.snapshot.goal_id,
                    "creating a new goal while the cleared predecessor's settle \
                     tombstone is still parked (its in-flight turn may still charge)"
                );
            }
            state.next_goal_seq += 1;
            let goal = AutonomyGoalRecord {
                profile_id: request.profile_id.clone(),
                goal_id: format!("goal_{:02}", state.next_goal_seq),
                objective: objective.to_owned(),
                status: requested_status.unwrap_or("active").to_owned(),
                token_budget: request.token_budget.unwrap_or(GOAL_DEFAULT_TOKEN_BUDGET),
                tokens_used: 0,
                time_used_seconds: 0,
                ledger_additive_tokens: 0,
                ledger_additive_time_seconds: 0,
                created_at_ms: now,
                updated_at_ms: now,
                continuations_used: 0,
                last_continued_at_ms: 0,
                rate_window_start_ms: now,
                rate_window_count: 0,
                wrap_up_emitted: false,
                consecutive_failed_turns: 0,
                no_progress_turns: 0,
                fleet_id: None,
                controller_workspace_root: None,
                controller_workspace_has_runtime_hint: None,
                revision: 0,
                wrap_up_generation: 0,
            };
            state.goals.insert(key.clone(), goal.clone());
            goal
        };
        if goal.status == "active" {
            enqueue_goal_continuation(&mut state, &key, &request.profile_id, &goal);
        }
        if let Some(prompt) = pending_wrap_up {
            enqueue_goal_wrap_up(&mut state, &key, &goal, prompt, SystemTime::now());
        }
        persist_goal_state(&state, &key, &goal, false);
        // Allocate under the mutation lock so a clear can order its event
        // against this update in the same workspace.
        let generation = next_goal_event_generation(&mut state, &key);
        Ok(json!({
            "session_id": request.session_id,
            "profile_id": request.profile_id,
            "goal": autonomy_goal_json(&goal),
            "generation": generation,
            "transition_actor": transition_actor
        }))
    }

    fn clear_goal(&self, request: GoalSessionRequest) -> Result<Value, RpcError> {
        self.clear_goal_impl(request, None)
    }

    fn operator_transition_goal_with_ledger_sync(
        &self,
        request: GoalSessionRequest,
        goal_id: &str,
        action: &str,
        reason: &str,
        ledger_data_dir: Option<&Path>,
    ) -> Result<Value, RpcError> {
        let goal = self
            .operator_transition_goal(
                &request.session_id,
                &request.profile_id,
                Some(goal_id),
                action,
                reason,
                ledger_data_dir,
            )
            .map_err(|message| {
                autonomy_error(
                    kinds::GOAL_UNAVAILABLE,
                    message,
                    Some(&request.session_id),
                    Some(&request.profile_id),
                    Some(("goal_id", goal_id)),
                    true,
                )
            })?;
        Ok(json!({
            "session_id": request.session_id,
            "profile_id": request.profile_id,
            "goal": goal,
            "transition_actor": "operator"
        }))
    }

    fn clear_goal_with_ledger_sync(
        &self,
        request: GoalSessionRequest,
        ledger_data_dir: Option<&Path>,
    ) -> Result<Value, RpcError> {
        self.clear_goal_impl(request, ledger_data_dir)
    }

    fn create_loop(&self, request: LoopCreateRequest) -> Result<Value, RpcError> {
        let parsed = parse_loop_create(&request)?;
        let now = now_ms();
        let mut state = self.state();
        let active_count = state
            .loops
            .values()
            .filter(|loop_record| {
                loop_record.session_id == request.session_id
                    && loop_record.profile_id == request.profile_id
                    && loop_record.status != "deleted"
            })
            .count();
        if active_count >= MAX_LOOPS_PER_SESSION {
            return Err(autonomy_error(
                kinds::AUTONOMY_QUOTA_EXCEEDED,
                "session has reached the backend loop limit",
                Some(&request.session_id),
                Some(&request.profile_id),
                None,
                true,
            ));
        }
        state.next_loop_seq += 1;
        let loop_record = AutonomyLoopRecord {
            loop_id: format!("loop_{:02}", state.next_loop_seq),
            session_id: request.session_id.clone(),
            profile_id: request.profile_id.clone(),
            prompt: parsed.prompt,
            mode: parsed.mode,
            interval_seconds: parsed.interval_seconds,
            status: "active".into(),
            // The due scan skips unscheduled loops. A self-paced loop needs a
            // first fire before its model can request another delay.
            next_run_at_ms: parsed
                .interval_seconds
                .and_then(|seconds| {
                    i64::try_from(seconds)
                        .ok()
                        .and_then(|seconds| seconds.checked_mul(1_000))
                })
                .or_else(|| {
                    i64::try_from(SELF_PACED_DEFAULT_DELAY_SECONDS)
                        .ok()
                        .and_then(|seconds| seconds.checked_mul(1_000))
                })
                .and_then(|delay_ms| now.checked_add(delay_ms)),
            last_run_at_ms: None,
            expires_at_ms: now + LOOP_MAX_AGE_DAYS * 24 * 60 * 60 * 1_000,
            created_at_ms: now,
            updated_at_ms: now,
            fires_used: 0,
        };
        state
            .loops
            .insert(loop_record.loop_id.clone(), loop_record.clone());
        persist_loop_state(&state, &loop_record);
        Ok(json!({
            "session_id": request.session_id,
            "profile_id": request.profile_id,
            "loop_id": loop_record.loop_id,
            "loop": autonomy_loop_json(&loop_record),
            "ok": true,
            "status": loop_record.status,
            "created": true,
            "fire": {
                "queued": false,
                "reason": "waiting_for_schedule",
                "message": "loop created; it will queue a master continuation when due or when loop/fire_now is called"
            }
        }))
    }

    fn list_loops(&self, request: LoopListRequest) -> Result<Value, RpcError> {
        let state = self.state();
        let loops = state
            .loops
            .values()
            .filter(|loop_record| loop_record.status != "deleted")
            .filter(|loop_record| loop_record.profile_id == request.profile_id)
            .filter(|loop_record| {
                request.session_id.as_ref().is_none_or(|session_id| {
                    session_controls_target(session_id, &loop_record.session_id)
                })
            })
            .map(autonomy_loop_json)
            .collect::<Vec<_>>();
        Ok(json!({
            "session_id": request.session_id,
            "profile_id": request.profile_id,
            "loops": loops
        }))
    }

    fn control_loop(&self, request: LoopControlRequest) -> Result<Value, RpcError> {
        let mut state = self.state();
        let supervisor_store = state.supervisor_store.clone();
        let cron_service = state.cron_service.clone();
        let Some(loop_record) = state.loops.get_mut(&request.loop_id) else {
            return Err(autonomy_error(
                kinds::LOOP_NOT_FOUND,
                "loop not found",
                request.session_id.as_ref(),
                Some(&request.profile_id),
                Some(("loop_id", request.loop_id.as_str())),
                true,
            ));
        };
        ensure_loop_scope(
            loop_record,
            request.session_id.as_ref(),
            &request.profile_id,
        )?;
        if loop_record.status == "deleted" {
            return Err(autonomy_error(
                kinds::LOOP_NOT_FOUND,
                "loop not found",
                request
                    .session_id
                    .as_ref()
                    .or(Some(&loop_record.session_id)),
                Some(&request.profile_id),
                Some(("loop_id", loop_record.loop_id.as_str())),
                true,
            ));
        }
        let now = now_ms();
        match request.kind {
            LoopControlKind::Delete => {
                loop_record.status = "deleted".into();
                loop_record.updated_at_ms = now;
                persist_loop_state_with_store(supervisor_store.as_ref(), loop_record);
                // Loop-owned cron jobs keep launching turns independently until the
                // loop's deletion also reaps them.
                let reaped = cron_service
                    .as_ref()
                    .map(|svc| svc.remove_jobs_for_loop(&request.loop_id))
                    .unwrap_or_default();
                if !reaped.is_empty() {
                    tracing::info!(
                        loop_id = %request.loop_id,
                        count = reaped.len(),
                        "reaped cron jobs belonging to deleted loop"
                    );
                }
                Ok(json!({
                    "loop_id": loop_record.loop_id,
                    "session_id": loop_record.session_id,
                    "deleted": true,
                    "ok": true,
                    "status": loop_record.status,
                    "reaped_cron_job_ids": reaped,
                    "loop": autonomy_loop_json(loop_record)
                }))
            }
            LoopControlKind::Pause => {
                loop_record.status = "paused".into();
                loop_record.updated_at_ms = now;
                persist_loop_state_with_store(supervisor_store.as_ref(), loop_record);
                Ok(json!({
                    "session_id": loop_record.session_id,
                    "loop_id": loop_record.loop_id,
                    "loop": autonomy_loop_json(loop_record),
                    "ok": true,
                    "status": loop_record.status
                }))
            }
            LoopControlKind::Resume => {
                loop_record.status = "active".into();
                // Pause can fall between a fire and its reschedule. The due scan
                // needs a deadline to resume a self-paced loop.
                if loop_record.next_run_at_ms.is_none() {
                    loop_record.next_run_at_ms = Some(
                        loop_record
                            .interval_seconds
                            .and_then(|seconds| i64::try_from(seconds).ok())
                            .and_then(|seconds| seconds.checked_mul(1_000))
                            .and_then(|delay_ms| now.checked_add(delay_ms))
                            .unwrap_or(now),
                    );
                }
                loop_record.updated_at_ms = now;
                persist_loop_state_with_store(supervisor_store.as_ref(), loop_record);
                Ok(json!({
                    "session_id": loop_record.session_id,
                    "loop_id": loop_record.loop_id,
                    "loop": autonomy_loop_json(loop_record),
                    "ok": true,
                    "status": loop_record.status
                }))
            }
            LoopControlKind::FireNow => {
                // Manual fire authorizes the immediate slash invocation while
                // preserving the loop's runtime policy checks.
                let runtime = loop_runtime_view(loop_record);
                let fire_context = LoopFireContext::idle()
                    .with_slash_authorization(SlashCommandAuthorization::authorized_now());
                let decision =
                    runtime.decide_fire(SystemTime::now(), LoopFireTrigger::FireNow, fire_context);
                match decision {
                    LoopFireDecision::Denied(reason) | LoopFireDecision::Exhausted { reason } => {
                        return Err(loop_runtime_denied_error(loop_record, &reason));
                    }
                    LoopFireDecision::WaitUntil(wait) => {
                        return Err(loop_runtime_wait_error(loop_record, &wait));
                    }
                    LoopFireDecision::Fire(_plan) => {}
                }

                // Resolve the maintenance file at each fire so edits take effect
                // without recreating the loop.
                let (resolved_prompt, prompt_source_label) =
                    if matches!(runtime.invocation, LoopInvocation::MaintenancePrompt) {
                        let resolution = resolve_maintenance_prompt_at_fire_time();
                        (
                            resolution.prompt,
                            maintenance_prompt_source_label(resolution.source),
                        )
                    } else {
                        (loop_record.prompt.clone(), "record")
                    };

                let session_id = loop_record.session_id.clone();
                let profile_id = loop_record.profile_id.clone();
                let loop_id = loop_record.loop_id.clone();
                let interval_seconds = loop_record.interval_seconds;
                loop_record.last_run_at_ms = Some(now);
                loop_record.next_run_at_ms = interval_seconds.and_then(|seconds| {
                    i64::try_from(seconds)
                        .ok()
                        .and_then(|seconds| seconds.checked_mul(1_000))
                        .and_then(|delay_ms| now.checked_add(delay_ms))
                });
                loop_record.updated_at_ms = now;
                // Record the attempted fire's timestamps even if its continuation
                // merges with a pending fire.
                persist_loop_state_with_store(supervisor_store.as_ref(), loop_record);

                let continuation = MasterContinuationRequest::new(
                    "coding-autonomy",
                    session_id.to_string(),
                    profile_id.clone(),
                    MasterContinuationReason::LoopFire,
                    SystemTime::now(),
                )
                .with_loop_id(loop_id.clone())
                // Manual and scheduled fires share a key. Their metadata can differ
                // even when both represent the same pending fire.
                .with_dedupe_key(loop_fire_dedupe_key(
                    "coding-autonomy",
                    &profile_id,
                    &loop_id,
                ))
                .with_metadata("prompt", resolved_prompt)
                .with_metadata("prompt_source", prompt_source_label);
                let outcome = enqueue_and_persist_continuation(&mut state, continuation);
                // Charge the fire budget once per new continuation so repeated
                // clicks cannot exhaust it while a fire is pending.
                let newly_queued = matches!(outcome, MasterContinuationEnqueueOutcome::Queued(_));
                if newly_queued {
                    let loop_record = state
                        .loops
                        .get_mut(&loop_id)
                        .expect("loop record still present");
                    loop_record.fires_used = loop_record.fires_used.saturating_add(1);
                    persist_loop_state_with_store(supervisor_store.as_ref(), loop_record);
                }
                let loop_json = state
                    .loops
                    .get(&loop_id)
                    .map(autonomy_loop_json)
                    .unwrap_or(Value::Null);
                let fire = master_continuation_enqueue_json(outcome);

                Ok(json!({
                    "session_id": session_id,
                    "profile_id": profile_id,
                    "loop_id": loop_id,
                    "loop": loop_json,
                    "ok": true,
                    "status": "queued",
                    "fire": fire
                }))
            }
        }
    }

    /// The drain reconciles watchers from durable records, so creation
    /// also works without an executor.
    fn create_monitor(&self, request: MonitorCreateRequest) -> Result<Value, RpcError> {
        if let Err(err) = request.spec.validate() {
            return Err(autonomy_error(
                kinds::MONITOR_INVALID_SPEC,
                err.to_string(),
                Some(&request.session_id),
                Some(&request.profile_id),
                None,
                true,
            ));
        }
        let now = now_ms();
        let mut state = self.state();
        let active_count = state
            .monitors
            .values()
            .filter(|record| {
                record.session_id == request.session_id
                    && record.profile_id == request.profile_id
                    && record.status != "deleted"
            })
            .count();
        if active_count >= MAX_MONITORS_PER_SESSION {
            return Err(autonomy_error(
                kinds::AUTONOMY_QUOTA_EXCEEDED,
                "session has reached the backend monitor limit",
                Some(&request.session_id),
                Some(&request.profile_id),
                None,
                true,
            ));
        }
        state.next_monitor_seq += 1;
        let spec = request.spec;
        let expires_at_ms = if spec.persistent {
            None
        } else {
            let timeout_secs = spec
                .timeout_secs
                .unwrap_or(crate::autonomy::monitor_runtime::MONITOR_DEFAULT_TIMEOUT_SECS);
            i64::try_from(timeout_secs)
                .ok()
                .and_then(|secs| secs.checked_mul(1_000))
                .and_then(|delay_ms| now.checked_add(delay_ms))
        };
        let record = AutonomyMonitorRecord {
            monitor_id: format!("monitor_{:02}", state.next_monitor_seq),
            session_id: request.session_id.clone(),
            profile_id: request.profile_id.clone(),
            name: spec.name.trim().to_owned(),
            argv: spec.argv,
            filter_regex: spec.filter_regex,
            mode: spec.mode.as_str().to_owned(),
            interval_seconds: spec.mode.interval_secs(),
            batch_ms: spec.batch_ms,
            max_events_per_hour: spec.max_events_per_hour,
            persistent: spec.persistent,
            status: "active".into(),
            pause_reason: None,
            goal_id: spec.goal_id,
            cwd: spec
                .cwd
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
            data_dir: request
                .data_dir
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
            last_emit_hash: None,
            rate_window_start_ms: 0,
            rate_window_count: 0,
            last_fired_at_ms: None,
            fires_used: 0,
            expires_at_ms,
            created_at_ms: now,
            updated_at_ms: now,
        };
        state
            .monitors
            .insert(record.monitor_id.clone(), record.clone());
        persist_monitor_state(&state, &record);
        Ok(json!({
            "session_id": request.session_id,
            "profile_id": request.profile_id,
            "monitor_id": record.monitor_id,
            "monitor": autonomy_monitor_json(&record),
            "ok": true,
            "status": record.status,
            "created": true,
        }))
    }

    fn list_monitors(&self, request: MonitorListRequest) -> Result<Value, RpcError> {
        let state = self.state();
        let mut monitors: Vec<&AutonomyMonitorRecord> = state
            .monitors
            .values()
            .filter(|record| record.status != "deleted")
            .filter(|record| record.profile_id == request.profile_id)
            .filter(|record| {
                request.session_id.as_ref().is_none_or(|session_id| {
                    session_controls_target(session_id, &record.session_id)
                })
            })
            .collect();
        monitors.sort_by(|a, b| a.monitor_id.cmp(&b.monitor_id));
        let monitors: Vec<Value> = monitors.into_iter().map(autonomy_monitor_json).collect();
        Ok(json!({
            "session_id": request.session_id,
            "profile_id": request.profile_id,
            "monitors": monitors
        }))
    }

    fn control_monitor(&self, request: MonitorControlRequest) -> Result<Value, RpcError> {
        let mut state = self.state();
        let supervisor_store = state.supervisor_store.clone();
        let Some(record) = state.monitors.get_mut(&request.monitor_id) else {
            return Err(autonomy_error(
                kinds::MONITOR_NOT_FOUND,
                "monitor not found",
                request.session_id.as_ref(),
                Some(&request.profile_id),
                Some(("monitor_id", request.monitor_id.as_str())),
                true,
            ));
        };
        ensure_monitor_scope(record, request.session_id.as_ref(), &request.profile_id)?;
        if record.status == "deleted" {
            return Err(autonomy_error(
                kinds::MONITOR_NOT_FOUND,
                "monitor not found",
                request.session_id.as_ref().or(Some(&record.session_id)),
                Some(&request.profile_id),
                Some(("monitor_id", record.monitor_id.as_str())),
                true,
            ));
        }
        let now = now_ms();
        match request.kind {
            MonitorControlKind::Pause => {
                record.status = "paused".into();
                record.pause_reason = Some("user".into());
            }
            MonitorControlKind::Resume => {
                // Paused monitors skip expiry sweeps. Check the deadline on resume
                // to avoid rearming an already expired watch.
                if record.expires_at_ms.is_some_and(|at| at <= now) {
                    return Err(autonomy_error(
                        kinds::MONITOR_INVALID_STATE,
                        format!(
                            "monitor `{}` ({}) expired and cannot be resumed; \
                             re-create it if the watch is still needed",
                            record.name, record.monitor_id
                        ),
                        request.session_id.as_ref().or(Some(&record.session_id)),
                        Some(&request.profile_id),
                        Some(("monitor_id", record.monitor_id.as_str())),
                        true,
                    ));
                }
                record.status = "active".into();
                record.pause_reason = None;
                // Time spent paused throttles the monitor, so resume starts a fresh
                // flood window.
                record.rate_window_start_ms = now;
                record.rate_window_count = 0;
            }
            MonitorControlKind::Delete => {
                record.status = "deleted".into();
            }
        }
        record.updated_at_ms = now;
        persist_monitor_state_with_store(supervisor_store.as_ref(), record);
        let deleted = request.kind == MonitorControlKind::Delete;
        let response = json!({
            "session_id": record.session_id,
            "profile_id": record.profile_id,
            "monitor_id": record.monitor_id,
            "monitor": autonomy_monitor_json(record),
            "ok": true,
            "status": record.status,
            "deleted": deleted,
        });
        Ok(response)
    }
}

/// A stale marker can stall every continuation for a session.
/// Supervised work can keep the claim live beyond this horizon.
pub(crate) const IN_FLIGHT_STALE_AFTER_MS: u64 = 30 * 60 * 1_000;

/// Generation distinguishes successive claims on one session. A late
/// drop must preserve a replacement turn's marker.
#[derive(Debug, Clone, Copy)]
struct InFlightMarker {
    generation: u64,
    marked_at_ms: u64,
}

static IN_FLIGHT_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn next_in_flight_generation() -> u64 {
    IN_FLIGHT_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

fn in_flight_marker_is_live(
    markers: &std::collections::HashMap<SessionKey, InFlightMarker>,
    session_id: &SessionKey,
) -> bool {
    markers.get(session_id).is_some_and(|marker| {
        now_ms_u64().saturating_sub(marker.marked_at_ms) < IN_FLIGHT_STALE_AFTER_MS
    })
}

enum UnboundGoalBinding {
    Keep,
    /// Discard without launching when ownership at enqueue time cannot be
    /// established.
    Stale,
}

/// Use the original creation time, which survives replay. A
/// same-millisecond tie cannot distinguish a replacement goal.
fn bind_unbound_goal_continuation_at_drain(
    state: &AutonomyRuntimeState,
    session_id: &SessionKey,
    item: &mut QueuedMasterContinuation,
) -> UnboundGoalBinding {
    if !matches!(
        item.reason,
        MasterContinuationReason::GoalContinue | MasterContinuationReason::GoalWrapUp
    ) {
        return UnboundGoalBinding::Keep;
    }
    if item.goal_id.is_some() {
        return UnboundGoalBinding::Keep;
    }
    let Some(goal) = state.goals.get(session_id) else {
        return UnboundGoalBinding::Stale;
    };
    if goal.profile_id != item.profile_id.as_str() {
        return UnboundGoalBinding::Stale;
    }
    let item_created_ms = item
        .created_at
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok());
    match item_created_ms {
        Some(created_ms) if goal.created_at_ms < created_ms => {
            item.goal_id = Some(
                crate::autonomy::master_continuation_scheduler::GoalId::from(goal.goal_id.as_str()),
            );
            UnboundGoalBinding::Keep
        }
        _ => UnboundGoalBinding::Stale,
    }
}

/// Keep tombstones after the first charge because turn and verifier
/// usage can arrive separately.
const MAX_CLEARED_GOAL_TOMBSTONES: usize = 16;

/// Use the dispatch abandonment horizon for settlement. A live claim
/// can still protect an older tombstone.
const CLEARED_GOAL_TOMBSTONE_TTL_MS: u64 = IN_FLIGHT_STALE_AFTER_MS;

#[derive(Debug, Clone)]
struct ClearedGoalTombstone {
    /// Frozen counter base at clear time. Each later charge is written
    /// separately as an additive delta.
    snapshot: AutonomyGoalRecord,
    ledger_data_dir: std::path::PathBuf,
    parked_at_ms: u64,
    /// Cumulative spend for eviction diagnostics. Settlement uses the
    /// individual deltas.
    settled_tokens: u64,
    settled_time_seconds: u64,
}

/// An expired tombstone can still receive spend from a live turn.
/// Purge only after the dispatch marker loses both proofs of life.
fn purge_stale_cleared_goal_tombstones(state: &mut AutonomyRuntimeState) {
    let now = now_ms_u64();
    let expired: Vec<SessionKey> = state
        .cleared_goal_tombstones
        .iter()
        .filter(|(_, tombstone)| {
            now.saturating_sub(tombstone.parked_at_ms) >= CLEARED_GOAL_TOMBSTONE_TTL_MS
        })
        .map(|(key, _)| key.clone())
        .collect();
    for key in expired {
        if in_flight_marker_is_held(state, &key) {
            continue;
        }
        if let Some(dropped) = state.cleared_goal_tombstones.remove(&key) {
            tracing::debug!(
                session = %key,
                goal_id = %dropped.snapshot.goal_id,
                settled_tokens = dropped.settled_tokens,
                settled_time_seconds = dropped.settled_time_seconds,
                "cleared-goal tombstone aged past the settle horizon with no \
                 live in-flight marker; dropping it"
            );
        }
    }
}

/// Claim while removing the goal to exclude dispatch through the
/// clear stamp. A running turn retains its own claim.
fn claim_clear_dispatch_slot(state: &mut AutonomyRuntimeState, key: &SessionKey) -> Option<u64> {
    if in_flight_marker_is_held(state, key) {
        return None;
    }
    let generation = next_in_flight_generation();
    state.in_flight_goal_sessions.insert(
        key.clone(),
        InFlightMarker {
            generation,
            marked_at_ms: now_ms_u64(),
        },
    );
    Some(generation)
}

/// Release the clear's generation on unwind. Releasing by session
/// alone could drop a replacement claim.
#[must_use = "the clear's dispatch claim is released on drop"]
struct ClearDispatchClaimGuard {
    orchestrator: InProcessAgentOrchestrator,
    key: SessionKey,
    generation: u64,
}

impl Drop for ClearDispatchClaimGuard {
    fn drop(&mut self) {
        self.orchestrator
            .clear_goal_dispatch_in_flight_generation(&self.key, self.generation);
    }
}

/// Only the latest clear on a workspace key can receive late charges
/// through its tombstone.
fn park_cleared_goal_tombstone(
    state: &mut AutonomyRuntimeState,
    key: &SessionKey,
    goal: &AutonomyGoalRecord,
    ledger_data_dir: &Path,
) {
    purge_stale_cleared_goal_tombstones(state);
    if state.cleared_goal_tombstones.len() >= MAX_CLEARED_GOAL_TOMBSTONES
        && !state.cleared_goal_tombstones.contains_key(key)
    {
        // The cap is soft while all parked turns are live. Evicting one
        // could discard spend that its accountant has yet to report.
        let oldest = state
            .cleared_goal_tombstones
            .iter()
            .filter(|(session, _)| !in_flight_marker_is_held(state, session))
            .min_by_key(|(_, tombstone)| tombstone.parked_at_ms)
            .map(|(key, _)| key.clone());
        if let Some(oldest) = oldest {
            if let Some(dropped) = state.cleared_goal_tombstones.remove(&oldest) {
                tracing::debug!(
                    session = %oldest,
                    goal_id = %dropped.snapshot.goal_id,
                    settled_tokens = dropped.settled_tokens,
                    settled_time_seconds = dropped.settled_time_seconds,
                    "cleared-goal tombstone cap reached; evicting the oldest entry \
                     whose turn is provably dead (its marker is gone)"
                );
            }
        } else {
            tracing::debug!(
                count = state.cleared_goal_tombstones.len(),
                "cleared-goal tombstone cap reached but every entry's turn is still \
                 provably alive; growing past the cap rather than dropping live charges"
            );
        }
    }
    let mut snapshot = goal.clone();
    snapshot.status = "cleared".to_owned();
    snapshot.updated_at_ms = now_ms();
    state.cleared_goal_tombstones.insert(
        key.clone(),
        ClearedGoalTombstone {
            snapshot,
            ledger_data_dir: ledger_data_dir.to_path_buf(),
            parked_at_ms: now_ms_u64(),
            settled_tokens: 0,
            settled_time_seconds: 0,
        },
    );
}

/// Return the frozen base and this charge's deltas. Keeping the base
/// fixed lets turn and verifier charges settle in either order.
fn accrue_cleared_goal_tombstone_charge(
    state: &mut AutonomyRuntimeState,
    key: &SessionKey,
    profile_id: &str,
    expected_goal_id: Option<&str>,
    tokens_consumed: u64,
    elapsed_seconds: u64,
) -> Option<(AutonomyGoalRecord, std::path::PathBuf, u64, u64)> {
    // A workspace key alone cannot identify which goal incurred a late
    // charge after replacement.
    let expected_goal_id = expected_goal_id?;
    if tokens_consumed == 0 && elapsed_seconds == 0 {
        return None;
    }
    purge_stale_cleared_goal_tombstones(state);
    let tombstone = state.cleared_goal_tombstones.get_mut(key)?;
    if tombstone.snapshot.profile_id != profile_id {
        return None;
    }
    if expected_goal_id != tombstone.snapshot.goal_id {
        return None;
    }
    tombstone.settled_tokens = tombstone.settled_tokens.saturating_add(tokens_consumed);
    tombstone.settled_time_seconds = tombstone
        .settled_time_seconds
        .saturating_add(elapsed_seconds);
    Some((
        tombstone.snapshot.clone(),
        tombstone.ledger_data_dir.clone(),
        tokens_consumed,
        elapsed_seconds,
    ))
}

/// A turn waiting for its children can be silent. Peers live
/// independently of the master and cannot establish its liveness.
fn session_has_live_supervised_work(state: &AutonomyRuntimeState, session_id: &SessionKey) -> bool {
    state.agents.values().any(|agent| {
        agent.session_id == *session_id
            && !is_agent_terminal_status(&agent.status)
            && agent.backend_kind != PEER_HANDOFF_BACKEND_KIND
    })
}

/// Peer handoffs appear in the master's supervisor table even after
/// its own turn ends.
pub(crate) const PEER_HANDOFF_BACKEND_KIND: &str = "task_supervisor:peer_handoff";

/// Supervised children extend an existing claim. Their presence alone
/// cannot create one.
fn in_flight_marker_is_held(state: &AutonomyRuntimeState, session_id: &SessionKey) -> bool {
    in_flight_marker_is_live(&state.in_flight_goal_sessions, session_id)
        || (state.in_flight_goal_sessions.contains_key(session_id)
            && session_has_live_supervised_work(state, session_id))
}

/// Hold through post-turn accounting so an abort or early return also
/// releases the dispatch claim.
#[must_use = "GoalDispatchInFlightGuard clears the in-flight marker on drop; hold it for the duration of the goal turn"]
pub(crate) struct GoalDispatchInFlightGuard {
    orchestrator: &'static InProcessAgentOrchestrator,
    session_id: SessionKey,
    /// A stale guard can outlive eviction and reclaim. Its generation
    /// scopes release and heartbeat updates.
    generation: u64,
    disarmed: bool,
}

impl GoalDispatchInFlightGuard {
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }
}

impl Drop for GoalDispatchInFlightGuard {
    fn drop(&mut self) {
        if !self.disarmed {
            self.orchestrator
                .clear_goal_dispatch_in_flight_generation(&self.session_id, self.generation);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MonitorBatchOutcome {
    /// A monitor's first poll establishes its baseline without consuming
    /// a master turn.
    Baseline,
    DedupedUnchanged,
    /// A false queued flag means the event merged with a pending wake.
    Fired {
        queued: bool,
    },
    Flooded,
    /// Wake persistence failed. The watcher must retry with the baseline
    /// and flood count still at their prior values.
    WakeUndelivered,
    /// Stop the watcher when its durable record can no longer receive
    /// observations.
    NotActive,
}

impl InProcessAgentOrchestrator {
    /// Commit the wake before advancing the baseline or flood count.
    /// Replay can then retry a missing wake or deduplicate a durable one.
    pub(crate) fn handle_monitor_batch(
        &self,
        monitor_id: &str,
        lines: &[String],
        observed: usize,
    ) -> MonitorBatchOutcome {
        let now = now_ms();
        let batch_hash = monitor_batch_hash(lines);
        enum Phase1 {
            Flood {
                data_dir: Option<String>,
                session_id: SessionKey,
                name: String,
                window_count: u32,
                max_events_per_hour: u32,
            },
            Fire {
                data_dir: Option<String>,
                session_id: SessionKey,
                profile_id: String,
                name: String,
                goal_id: Option<String>,
                /// Carry the increment across the unlocked gap so a concurrent resume
                /// can reset the window.
                events: u32,
            },
        }
        // Classify under the lock. Only outcomes that require no wake may
        // update durable state at this point.
        let phase1 = {
            let mut state = self.state();
            let store = state.supervisor_store.clone();
            let Some(record) = state.monitors.get_mut(monitor_id) else {
                return MonitorBatchOutcome::NotActive;
            };
            if record.status != "active" {
                return MonitorBatchOutcome::NotActive;
            }
            let is_poll = record.mode == "poll";
            if is_poll && record.last_emit_hash.as_deref() == Some(batch_hash.as_str()) {
                return MonitorBatchOutcome::DedupedUnchanged;
            }
            if is_poll && record.last_emit_hash.is_none() {
                record.last_emit_hash = Some(batch_hash.clone());
                record.updated_at_ms = now;
                persist_monitor_state_with_store(store.as_ref(), record);
                return MonitorBatchOutcome::Baseline;
            }
            if lines.is_empty() {
                // Clearing a poll condition changes its baseline without producing
                // an event for the master.
                record.last_emit_hash = Some(batch_hash.clone());
                record.updated_at_ms = now;
                persist_monitor_state_with_store(store.as_ref(), record);
                return MonitorBatchOutcome::Baseline;
            }
            // The payload can be truncated. Flood protection counts all observed
            // events even when their lines were omitted.
            let mut window = MonitorRateWindow {
                window_start_ms: record.rate_window_start_ms,
                window_count: record.rate_window_count,
            };
            let events = u32::try_from(observed.max(lines.len())).unwrap_or(u32::MAX);
            let decision = window.record(events, now, record.max_events_per_hour);
            if matches!(decision, MonitorRateDecision::Flooded { .. }) {
                // Flooding ends delivery for this batch, so the pause and count can
                // commit together.
                record.rate_window_start_ms = window.window_start_ms;
                record.rate_window_count = window.window_count;
                record.status = "paused".into();
                record.pause_reason = Some("flooded".into());
                record.updated_at_ms = now;
                persist_monitor_state_with_store(store.as_ref(), record);
                Phase1::Flood {
                    data_dir: record.data_dir.clone(),
                    session_id: record.session_id.clone(),
                    name: record.name.clone(),
                    window_count: window.window_count,
                    max_events_per_hour: record.max_events_per_hour,
                }
            } else {
                Phase1::Fire {
                    data_dir: record.data_dir.clone(),
                    session_id: record.session_id.clone(),
                    profile_id: record.profile_id.clone(),
                    name: record.name.clone(),
                    goal_id: record.goal_id.clone(),
                    events,
                }
            }
        };
        let (data_dir, session_id, profile_id, name, goal_id, events) = match phase1 {
            Phase1::Flood {
                data_dir,
                session_id,
                name,
                window_count,
                max_events_per_hour,
            } => {
                self.stage_monitor_note(
                    data_dir.as_deref(),
                    &session_id,
                    &format!(
                        "monitor `{name}` ({monitor_id}) AUTO-PAUSED (flood control): \
                         {window_count} events in the last hour exceeded \
                         max_events_per_hour={max_events_per_hour}. Resume it with \
                         monitor/resume once the source calms down."
                    ),
                );
                return MonitorBatchOutcome::Flooded;
            }
            Phase1::Fire {
                data_dir,
                session_id,
                profile_id,
                name,
                goal_id,
                events,
            } => (data_dir, session_id, profile_id, name, goal_id, events),
        };

        let mut preview = lines.join("\n");
        if preview.len() > MONITOR_LINES_PREVIEW_CAP {
            octos_core::truncate_utf8(&mut preview, MONITOR_LINES_PREVIEW_CAP, " [...]");
        }
        let mut request = MasterContinuationRequest::new(
            MONITOR_FIRED_GROUP,
            session_id.to_string(),
            profile_id.clone(),
            MasterContinuationReason::External(MONITOR_FIRED_EXTERNAL_KIND.to_owned()),
            SystemTime::now(),
        )
        .with_metadata(MONITOR_META_ID, monitor_id.to_owned())
        .with_metadata(MONITOR_META_NAME, name.clone())
        .with_metadata(
            MONITOR_META_LINE_COUNT,
            observed.max(lines.len()).to_string(),
        )
        .with_metadata(MONITOR_META_LINES_PREVIEW, preview);
        if let Some(goal_id) = goal_id {
            request = request.with_metadata(MONITOR_META_GOAL_ID, goal_id);
        }
        request = request.with_dedupe_key(monitor_fired_dedupe_key(
            &session_id,
            monitor_id,
            &batch_hash,
        ));
        // Persist before acknowledging the event. On failure, remove the
        // in-memory enqueue so the watcher can retry.
        let queued = {
            let mut state = self.state();
            let store = state.supervisor_store.clone();
            let enqueue_outcome = state.continuations.enqueue(request);
            let durable = match &enqueue_outcome {
                // A duplicate already has a durable wake and can safely advance the
                // observation.
                MasterContinuationEnqueueOutcome::Duplicate { .. } => true,
                MasterContinuationEnqueueOutcome::Queued(continuation) => {
                    match persist_continuation_queued_checked(&mut state, continuation) {
                        Ok(()) => true,
                        Err(err) => {
                            tracing::error!(
                                ?err,
                                monitor_id,
                                "monitor wake durable persist failed; rolling back enqueue \
                                 (event will re-fire / re-inject, no accounting advanced)"
                            );
                            cancel_pending_continuation(&mut state, &continuation.dedupe_key);
                            false
                        }
                    }
                }
            };
            if !durable {
                return MonitorBatchOutcome::WakeUndelivered;
            }
            // Apply the increment to the current window under lock so a resume
            // during wake preparation takes effect.
            if let Some(record) = state.monitors.get_mut(monitor_id) {
                record.last_emit_hash = Some(batch_hash.clone());
                record.last_fired_at_ms = Some(now);
                record.fires_used = record.fires_used.saturating_add(1);
                let mut window = MonitorRateWindow {
                    window_start_ms: record.rate_window_start_ms,
                    window_count: record.rate_window_count,
                };
                // Each monitor has one watcher. A concurrent resume can only lower
                // the count between classification and commit.
                let _ = window.record(events, now, record.max_events_per_hour);
                record.rate_window_start_ms = window.window_start_ms;
                record.rate_window_count = window.window_count;
                record.updated_at_ms = now;
                persist_monitor_state_with_store(store.as_ref(), record);
            }
            matches!(enqueue_outcome, MasterContinuationEnqueueOutcome::Queued(_))
        };
        // Stage notes after enqueue. The continuation's preview survives a
        // crash before the sidecar write.
        for line in lines {
            self.stage_monitor_note(
                data_dir.as_deref(),
                &session_id,
                &format!("[{name}] {line}"),
            );
            // Route the human notification to the monitor's owner even if the
            // client has switched sessions.
            crate::autonomy::human_events::emit_background_activity(
                crate::autonomy::human_events::background_activity(
                    &session_id,
                    Some(profile_id.as_str()),
                    crate::autonomy::human_events::ORIGIN_KIND_MONITOR,
                    monitor_id,
                    Some(name.as_str()),
                    line.clone(),
                ),
            );
        }
        MonitorBatchOutcome::Fired { queued }
    }

    /// Rebuild the desired watcher set from durable status each tick. The
    /// same pass rearms active monitors after restart.
    pub(crate) fn monitor_reconcile_pass(&self) -> Vec<MonitorWatchConfig> {
        let now = now_ms();
        let mut expired: Vec<(Option<String>, SessionKey, String, MonitorExpiredEvent)> =
            Vec::new();
        let mut desired = Vec::new();
        {
            let mut state = self.state();
            let supervisor_store = state.supervisor_store.clone();
            for record in state.monitors.values_mut() {
                if record.status == "active"
                    && !record.persistent
                    && record.expires_at_ms.is_some_and(|at| at <= now)
                {
                    record.status = "expired".into();
                    record.updated_at_ms = now;
                    persist_monitor_state_with_store(supervisor_store.as_ref(), record);
                    expired.push((
                        record.data_dir.clone(),
                        record.session_id.clone(),
                        format!(
                            "monitor `{}` ({}) EXPIRED after its timeout and was disarmed. \
                             Re-create it if the watch is still needed.",
                            record.name, record.monitor_id
                        ),
                        monitor_expired_event(record, "timeout"),
                    ));
                    continue;
                }
                if record.status == "active" {
                    desired.push(monitor_watch_config(record));
                }
            }
        }
        // Emit notes and wire events after releasing the lock and committing
        // expiry.
        for (data_dir, session_id, note, event) in expired {
            self.stage_monitor_note(data_dir.as_deref(), &session_id, &note);
            emit_monitor_expired(event);
        }
        desired
    }

    /// The watcher deadline races the periodic sweep. Only the first
    /// active-to-expired transition emits an event.
    pub(crate) fn expire_monitor(&self, monitor_id: &str, reason: &str) {
        let (note, event) = {
            let mut state = self.state();
            let supervisor_store = state.supervisor_store.clone();
            let Some(record) = state.monitors.get_mut(monitor_id) else {
                return;
            };
            if record.status != "active" {
                return;
            }
            record.status = "expired".into();
            record.updated_at_ms = now_ms();
            persist_monitor_state_with_store(supervisor_store.as_ref(), record);
            (
                (
                    record.data_dir.clone(),
                    record.session_id.clone(),
                    format!(
                        "monitor `{}` ({}) EXPIRED ({reason}) and was disarmed.",
                        record.name, record.monitor_id
                    ),
                ),
                monitor_expired_event(record, reason),
            )
        };
        self.stage_monitor_note(note.0.as_deref(), &note.1, &note.2);
        emit_monitor_expired(event);
    }

    /// Pausing on exit avoids repeatedly spawning a crashing stream
    /// probe. An explicit resume starts a fresh process.
    pub(crate) fn pause_monitor_on_process_exit(&self, monitor_id: &str, exit_code: Option<i32>) {
        let note = {
            let mut state = self.state();
            let supervisor_store = state.supervisor_store.clone();
            let Some(record) = state.monitors.get_mut(monitor_id) else {
                return;
            };
            if record.status != "active" || record.mode != "stream" {
                return;
            }
            record.status = "paused".into();
            record.pause_reason = Some("process_exited".into());
            record.updated_at_ms = now_ms();
            persist_monitor_state_with_store(supervisor_store.as_ref(), record);
            (
                record.data_dir.clone(),
                record.session_id.clone(),
                format!(
                    "monitor `{}` ({}) stream probe exited (code {}); monitor PAUSED. \
                     Resume it to spawn a fresh probe (an expired monitor must be \
                     re-created instead).",
                    record.name,
                    record.monitor_id,
                    exit_code.map_or("unknown".to_owned(), |code| code.to_string())
                ),
            )
        };
        self.stage_monitor_note(note.0.as_deref(), &note.1, &note.2);
    }

    /// The wake carries its own preview in case writing the prompt
    /// sidecar fails.
    fn stage_monitor_note(&self, data_dir: Option<&str>, session_id: &SessionKey, message: &str) {
        let Some(data_dir) = data_dir else {
            return;
        };
        if let Err(err) = append_monitor_note(Path::new(data_dir), &session_id.0, message) {
            tracing::warn!(session = %session_id, error = %err, "monitor note append failed");
        }
    }
}

fn monitor_watch_config(record: &AutonomyMonitorRecord) -> MonitorWatchConfig {
    let mode = if record.mode == "stream" {
        MonitorMode::Stream
    } else {
        MonitorMode::Poll {
            interval_secs: record.interval_seconds.unwrap_or(3),
        }
    };
    MonitorWatchConfig {
        monitor_id: record.monitor_id.clone(),
        argv: record.argv.clone(),
        filter_regex: record.filter_regex.clone(),
        batch_ms: record.batch_ms,
        mode,
        expires_at: record.expires_at_ms.and_then(|at_ms| {
            u64::try_from(at_ms)
                .ok()
                .map(|at_ms| UNIX_EPOCH + Duration::from_millis(at_ms))
        }),
        cwd: record.cwd.as_ref().map(PathBuf::from),
        sandbox: monitor_sandbox_config(record),
    }
}

/// Load the owning profile's sandbox and require a backend. A missing
/// profile or backend must never permit host execution.
fn monitor_sandbox_config(record: &AutonomyMonitorRecord) -> octos_agent::SandboxConfig {
    // Monitor sessions have no chat workspace access, including other
    // profiles' reserved folders.
    octos_agent::SandboxConfig {
        hidden_folders: Some(crate::runtime::chat_workspace::reserved_folders()),
        ..profile_monitor_sandbox_config(record)
    }
}

fn profile_monitor_sandbox_config(record: &AutonomyMonitorRecord) -> octos_agent::SandboxConfig {
    use octos_agent::SandboxConfig;
    let Some(root) = monitor_profile_registry_root(record) else {
        return SandboxConfig {
            fail_closed: true,
            ..SandboxConfig::default()
        };
    };
    let Ok(store) = crate::profiles::ProfileStore::open(&root, &root) else {
        return SandboxConfig {
            fail_closed: true,
            ..SandboxConfig::default()
        };
    };
    match store.get(&record.profile_id) {
        Ok(Some(profile)) => SandboxConfig {
            fail_closed: true,
            ..profile.config.sandbox
        },
        _ => SandboxConfig {
            fail_closed: true,
            ..SandboxConfig::default()
        },
    }
}

/// Find the registry above the profile data directory recorded with
/// the monitor.
fn monitor_profile_registry_root(record: &AutonomyMonitorRecord) -> Option<PathBuf> {
    let data_dir = record.data_dir.as_deref()?;
    let mut dir = PathBuf::from(data_dir);
    loop {
        if dir.join("profiles").is_dir() {
            return Some(dir);
        }
        dir = dir.parent()?.to_path_buf();
    }
}

pub(crate) struct OrchestratorMonitorSink;

impl MonitorSink for OrchestratorMonitorSink {
    fn monitor_batch(
        &self,
        monitor_id: &str,
        lines: &[String],
        observed: usize,
    ) -> MonitorBatchDirective {
        match default_agent_orchestrator().handle_monitor_batch(monitor_id, lines, observed) {
            MonitorBatchOutcome::Flooded | MonitorBatchOutcome::NotActive => {
                MonitorBatchDirective::Stop
            }
            MonitorBatchOutcome::Baseline
            | MonitorBatchOutcome::DedupedUnchanged
            | MonitorBatchOutcome::Fired { .. } => MonitorBatchDirective::Delivered,
            // A stream retries the retained batch. A poll can observe the
            // unchanged baseline again on its next tick.
            MonitorBatchOutcome::WakeUndelivered => MonitorBatchDirective::Retry,
        }
    }

    fn monitor_deadline(&self, monitor_id: &str) {
        default_agent_orchestrator().expire_monitor(monitor_id, "timeout");
    }

    fn monitor_process_exited(&self, monitor_id: &str, exit_code: Option<i32>) {
        default_agent_orchestrator().pause_monitor_on_process_exit(monitor_id, exit_code);
    }
}

pub(crate) fn default_agent_orchestrator() -> &'static InProcessAgentOrchestrator {
    static ORCHESTRATOR: OnceLock<InProcessAgentOrchestrator> = OnceLock::new();
    ORCHESTRATOR.get_or_init(InProcessAgentOrchestrator::default)
}

/// Expiry has already committed when this optional wire sink runs.
/// Consumers can recover status from the durable record.
pub(crate) type MonitorExpiredSink = Arc<dyn Fn(MonitorExpiredEvent) + Send + Sync>;

fn monitor_expired_sink_slot() -> &'static StdMutex<Option<MonitorExpiredSink>> {
    static SLOT: OnceLock<StdMutex<Option<MonitorExpiredSink>>> = OnceLock::new();
    SLOT.get_or_init(|| StdMutex::new(None))
}

/// The sink runs on the producer's thread, which may be a watcher
/// task. Delivery must be nonblocking.
pub(crate) fn set_monitor_expired_sink(sink: MonitorExpiredSink) {
    let mut slot = monitor_expired_sink_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *slot = Some(sink);
}

/// Limit admission per owning session so one burst of expirations
/// cannot fill the shared sink queue.
pub(crate) const MONITOR_EXPIRED_WINDOW: Duration = Duration::from_secs(60);
pub(crate) const MONITOR_EXPIRED_MAX_PER_WINDOW: u32 = 40;

fn monitor_expired_budget_slot() -> &'static StdMutex<HashMap<String, OriginBudget>> {
    static BUDGETS: OnceLock<StdMutex<HashMap<String, OriginBudget>>> = OnceLock::new();
    BUDGETS.get_or_init(|| StdMutex::new(HashMap::new()))
}

/// Suppression affects wire delivery only. Warnings and counters make
/// dropped expiry frames observable.
fn emit_monitor_expired(event: MonitorExpiredEvent) {
    let sink = monitor_expired_sink_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    let Some(sink) = sink else {
        tracing::trace!(
            monitor_id = %event.monitor_id,
            "monitor/expired dropped: no sink installed"
        );
        return;
    };
    // Without a sink there is no queue to protect or admission budget to
    // charge.
    let decision = {
        let key = event.session_id.0.clone();
        let mut budgets = monitor_expired_budget_slot()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cap_admit(
            &mut budgets,
            &key,
            Instant::now(),
            MONITOR_EXPIRED_WINDOW,
            MONITOR_EXPIRED_MAX_PER_WINDOW,
        )
    };
    match decision {
        CapDecision::Admit { .. } => sink(event),
        CapDecision::Marker { dropped } => {
            metrics::counter!("ws.monitor_expired.budget_drop").increment(1);
            tracing::warn!(
                session = %event.session_id.0,
                monitor_id = %event.monitor_id,
                dropped,
                "monitor/expired suppressed: session exceeded its per-window sink \
                 budget; durable transitions and notes are unaffected"
            );
        }
        CapDecision::Drop => {
            metrics::counter!("ws.monitor_expired.budget_drop").increment(1);
            tracing::debug!(
                session = %event.session_id.0,
                monitor_id = %event.monitor_id,
                "monitor/expired suppressed: session budget already marked this window"
            );
        }
    }
}

#[derive(Debug, Default)]
struct AutonomyRuntimeState {
    agents: HashMap<String, AutonomyAgentRecord>,
    /// Workspace cohorts within a group have independent join epochs.
    /// Admitting a child after a join starts another epoch.
    scatter_join_state: HashMap<String, ScatterJoinState>,
    /// Keep delivered verdicts beyond queue removal to suppress restart
    /// replays. A different terminal status can still correct the mark.
    delivered_child_marks: HashMap<String, DeliveredChildMark>,
    /// Queueing, correction and coalescing share one event-ID sequence.
    /// Advance its revision only after persistence succeeds.
    continuation_revisions: HashMap<String, u64>,
    // Rebuild from durable records so accepted workspace messages stay
    // deduplicated after completion.
    workspace_message_occurrences: HashSet<String>,
    /// Restore the latest joined epoch per cohort. Evicting its mark
    /// could deliver the same join again on replay.
    delivered_scatter_marks: HashMap<String, String>,
    /// Failed scatter writes stay discoverable but cannot be dispatched.
    /// Retry the current pending payload only while its item ID matches.
    pending_unpersisted_scatters: std::collections::HashMap<String, QueuedMasterContinuation>,
    goals: HashMap<SessionKey, AutonomyGoalRecord>,
    loops: HashMap<String, AutonomyLoopRecord>,
    /// The watcher registry converges on active records here, including
    /// after restart.
    monitors: HashMap<String, AutonomyMonitorRecord>,
    continuations: MasterContinuationScheduler,
    supervisor_store: Option<SupervisorStore>,
    /// Serve installs the kernel store for fleet outbox delivery into the
    /// continuation scheduler.
    fleet_store: Option<FleetKernelStore>,
    /// Loop deletion uses the profile's cron service to retire schedules
    /// owned by the loop.
    cron_service: Option<std::sync::Arc<octos_bus::CronService>>,
    fleet_pool: Option<Arc<FleetWorkerPool>>,
    /// Settle monitors need the keeper's persistent data directory to
    /// update the same ledger as interactive goal transitions.
    fleet_ledger_data_dir: Option<std::path::PathBuf>,
    next_goal_seq: u64,
    next_loop_seq: u64,
    next_monitor_seq: u64,
    /// Allocate under the state lock so a client can reject an older
    /// repaint delivered after a clear.
    goal_event_generation: u64,
    /// Transport watermarks follow the workspace of the event at
    /// allocation. Sibling workspaces may share one wire session.
    goal_event_scope_index: HashMap<u64, SessionKey>,
    goal_event_scope_fifo: std::collections::VecDeque<u64>,
    /// Workers wait on the registered handle alongside their work so a
    /// terminal RPC can interrupt execution.
    cancellations: HashMap<String, Arc<tokio::sync::Notify>>,
    /// Keep a claim through post-turn accounting. A later scheduler tick
    /// could otherwise redispatch a turn whose usage is still pending.
    in_flight_goal_sessions: std::collections::HashMap<SessionKey, InFlightMarker>,
    /// A durable clear precedes the turn's final usage report. Retain the
    /// removed goal's settlement context by workspace.
    cleared_goal_tombstones: std::collections::HashMap<SessionKey, ClearedGoalTombstone>,
}

impl InProcessAgentOrchestrator {
    /// Suppress a matching verdict only when restart replay supplied the
    /// mark. In-process refreshes and status corrections still pass.
    pub(crate) fn should_skip_stale_terminal_upsert(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
        agent_id: &str,
        status: &str,
    ) -> bool {
        let state = self.state();
        let group_id = format!("agent-group:{profile_id}:{session_id}:master");
        let child_key = child_completed_dedupe_key(&group_id, &session_id.0, agent_id);
        state
            .delivered_child_marks
            .get(&child_key)
            .is_some_and(|mark| mark.seeded_from_store && mark.status == status)
    }

    /// A crash can separate the final child wake from its scatter join.
    /// Recheck the join even when child replay is suppressed.
    pub(crate) fn reconcile_scatter_for_existing_group(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
        workspace_scope: Option<&WorkspaceScope>,
    ) {
        let mut state = self.state();
        // Retry failed writes before deriving the join so a recovered store
        // can finish the pending delivery.
        retry_pending_unpersisted_scatters(&mut state);
        let group_id = format!("agent-group:{}:{}:master", profile_id, session_id);
        let siblings = state
            .agents
            .values()
            .filter(|candidate| {
                candidate.session_id == *session_id
                    && candidate.backend_kind != PEER_HANDOFF_BACKEND_KIND
                    && candidate.profile_id == profile_id
                    && candidate.parent_agent_id.as_deref() == Some("master")
                    && candidate.workspace_scope.as_ref() == workspace_scope
            })
            .cloned()
            .collect::<Vec<_>>();
        if siblings.len() < 2
            || !siblings
                .iter()
                .all(|candidate| is_agent_terminal_status(&candidate.status))
        {
            return;
        }
        let Some(agent) = siblings.first().cloned() else {
            return;
        };
        let cwd_hash = scatter_scope_hash(agent.workspace_scope.as_ref());
        // Sibling workspaces sharing a group can reach their all-terminal
        // edges independently.
        let join_group_key = scatter_cohort_key(group_id.as_str(), cwd_hash);
        let join_epoch = state
            .scatter_join_state
            .get(&join_group_key)
            .map(|join_state| join_state.join_epoch)
            .unwrap_or(0);
        let join_key = format!(
            "scatter_join/{group}/{session}/{profile}/{cwd_hash}/{epoch}",
            group = group_id.as_str(),
            session = agent.session_id.0,
            profile = agent.profile_id,
            cwd_hash = cwd_hash,
            epoch = join_epoch,
        );
        let already_joined =
            state
                .scatter_join_state
                .get(&join_group_key)
                .is_some_and(|join_state| {
                    join_state.last_joined_key.as_deref() == Some(join_key.as_str())
                })
                || state.delivered_scatter_marks.contains_key(&join_key);
        if already_joined {
            return;
        }
        reconcile_missing_scatter(
            &mut state,
            &agent,
            group_id,
            join_group_key,
            join_key,
            join_epoch,
            siblings.len(),
        );
    }

    /// Stop terminal re-entry for this profile, session and workspace. A
    /// bare session ID can also name work in another scope.
    pub(crate) fn clear_pending_terminal_continuations_for_session(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
        workspace: Option<&str>,
        reason: &str,
    ) -> usize {
        self.clear_terminal_continuations(session_id, profile_id, workspace, reason, false)
    }

    /// Revocation applies to the whole profile/session grant, including
    /// terminal work in sibling workspaces.
    pub(crate) fn clear_revoked_ingress_continuations(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
    ) -> usize {
        self.clear_terminal_continuations(
            session_id,
            profile_id,
            None,
            "session_ingress_revoked",
            true,
        )
    }

    fn clear_terminal_continuations(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
        workspace: Option<&str>,
        reason: &str,
        all_workspaces: bool,
    ) -> usize {
        let mut state = self.state();
        let scope = match workspace.map(WorkspaceScope::from_argument).transpose() {
            Ok(scope) => scope.flatten(),
            Err(error) => {
                tracing::warn!(%error, "invalid workspace purge argument; nothing cleared");
                return 0;
            }
        };
        let workspace = scope.as_ref().map(WorkspaceScope::key);
        let targets: Vec<QueuedMasterContinuation> = state
            .continuations
            .pending_items()
            .chain(state.pending_unpersisted_scatters.values().filter(|retry| {
                state
                    .continuations
                    .pending_item(&retry.dedupe_key)
                    .is_none()
            }))
            .filter(|item| {
                item.session_id.as_str() == session_id.0
                    && item.profile_id.as_str() == profile_id
                    && (all_workspaces || item_workspace(item) == workspace)
                    && (matches!(
                        item.reason,
                        MasterContinuationReason::ChildCompleted
                            | MasterContinuationReason::ScatterJoinComplete
                    ) || (all_workspaces
                        && matches!(
                            &item.reason, MasterContinuationReason::External(kind)
                                if kind == "spawn_only_failure"
                        )))
            })
            .map(|item| (item.dedupe_key.clone(), item.clone()))
            .collect::<std::collections::HashMap<_, _>>()
            .into_values()
            .collect();
        // A stale retry may name a replacement in another scope. Only
        // pending items and genuine orphans can nominate a cancellation.
        state.pending_unpersisted_scatters.retain(|_, item| {
            !(item.session_id.as_str() == session_id.0
                && item.profile_id.as_str() == profile_id
                && (all_workspaces || item_workspace(item) == workspace))
        });
        if targets.is_empty() {
            return 0;
        }
        let now = now_ms_u64();
        let mut entries: Vec<CoalescedTombstoneEntry> = Vec::with_capacity(targets.len());
        let mut purged = 0usize;
        for item in &targets {
            cancel_pending_continuation(&mut state, &item.dedupe_key);
            purged += 1;
            entries.push(CoalescedTombstoneEntry {
                group_id: item.group_id.as_str().to_owned(),
                continuation_id: item.dedupe_key.as_str().to_owned(),
                completed_at_ms: now,
                result: format!("discarded: {reason}"),
                // Attempt zero tombstones whichever revision currently owns this
                // key.
                attempt: 0,
            });
            // Retain the verdict so a repeated terminal notification cannot undo
            // the user's stop.
            match &item.reason {
                MasterContinuationReason::ChildCompleted => {
                    if let Some(status) = item
                        .metadata
                        .get("status")
                        .filter(|status| !status.is_empty())
                    {
                        // Preserve an existing revision. A later correction must outrank
                        // every durable attempt, including this tombstone.
                        let fallback_revision = state
                            .continuation_revisions
                            .get(item.dedupe_key.as_str())
                            .copied()
                            .unwrap_or(1);
                        let mark = state
                            .delivered_child_marks
                            .entry(item.dedupe_key.as_str().to_owned())
                            .or_insert_with(|| DeliveredChildMark {
                                status: status.clone(),
                                revision: fallback_revision,
                                // Only marks restored from storage gate cross-restart upserts. This
                                // stop belongs to the current process.
                                seeded_from_store: false,
                            });
                        mark.status = status.clone();
                        mark.seeded_from_store = false;
                    }
                }
                MasterContinuationReason::ScatterJoinComplete => {
                    let hash = scatter_cwd_hash(&item_workspace(item).map(str::to_owned));
                    let proof_key = scatter_proof_key(item.dedupe_key.as_str(), hash);
                    state
                        .delivered_scatter_marks
                        .insert(proof_key.clone(), "joined".to_owned());
                    state
                        .scatter_join_state
                        .entry(scatter_cohort_key(item.group_id.as_str(), hash))
                        .or_default()
                        .last_joined_key = Some(proof_key);
                }
                _ => {}
            }
        }
        if entries.is_empty() {
            return 0;
        }
        if let Some(store) = state.supervisor_store.as_ref() {
            // Retry the same batch with its original timestamps. Stable event
            // IDs make a partial first append safe to replay.
            let first_attempt_failed = match store.record_continuations_coalesced(&entries) {
                Ok(()) => false,
                Err(err) => {
                    // The in-memory purge holds even if the append fails. Uncommitted
                    // tombstones can allow redelivery after restart.
                    tracing::warn!(
                        ?err,
                        session_key = %session_id.0,
                        count = entries.len(),
                        reason,
                        "/stop purge tombstone batch failed; retrying the batch once \
                         (already-persisted entries dedup on replay)"
                    );
                    true
                }
            };
            if first_attempt_failed && let Err(err) = store.record_continuations_coalesced(&entries)
            {
                tracing::warn!(
                    ?err,
                    session_key = %session_id.0,
                    count = entries.len(),
                    reason,
                    "/stop purge tombstone batch retry also failed; the purged continuations may \
                     re-appear after a restart (safe direction — duplicate, not loss)"
                );
            }
        }
        if purged > 0 {
            tracing::info!(
                session_key = %session_id.0,
                profile_id,
                workspace = workspace.unwrap_or("none"),
                count = purged,
                reason,
                "/stop purged pending terminal continuations (tombstoned + marks stamped)"
            );
        }
        purged
    }
}

#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
struct ScatterJoinState {
    join_epoch: u64,
    last_joined_key: Option<String>,
}

/// Persisted join keys and in-memory cohort keys must hash the same
/// optional workspace spelling.
fn scatter_cwd_hash(cwd: &Option<String>) -> u64 {
    let mut cwd_hasher = std::collections::hash_map::DefaultHasher::new();
    std::hash::Hash::hash(cwd, &mut cwd_hasher);
    std::hash::Hasher::finish(&cwd_hasher)
}

fn scatter_scope_hash(scope: Option<&WorkspaceScope>) -> u64 {
    scatter_cwd_hash(&scope.map(|scope| scope.key().to_owned()))
}

// Only the hash in the runtime proof key changes. Parse from the right
// because group and session IDs may contain slashes.
fn scatter_proof_key(key: &str, hash: u64) -> String {
    let Some((prefix, epoch)) = key.rsplit_once('/') else {
        return key.to_owned();
    };
    let Some((prefix, _)) = prefix.rsplit_once('/') else {
        return key.to_owned();
    };
    format!("{prefix}/{hash}/{epoch}")
}

/// Restore-time aliases connect durable workspace hashes to canonical
/// scopes. Conflicting evidence makes restoration ambiguous.
#[derive(Default)]
struct WorkspaceCompat {
    children: HashMap<String, Option<WorkspaceScope>>,
    aliases: HashMap<(String, u64), Option<WorkspaceScope>>,
    peers: std::collections::HashSet<String>,
}

// A peer can carry a child-session backend stamp. Its server-assigned
// role and tool label identify the peer.
fn legacy_peer_workspace_provenance(child: &ChildAgentRecord) -> bool {
    match supervisor_metadata_str(&child.metadata, "backend_kind") {
        Some("task_supervisor:peer_handoff") => true,
        Some("spawn_child_session")
            if supervisor_metadata_str(&child.metadata, "role") == Some("background_task") =>
        {
            [
                child.label.as_deref(),
                supervisor_metadata_str(&child.metadata, "nickname"),
            ]
            .into_iter()
            .flatten()
            .any(|label| label == "peer_handoff" || label.starts_with("peer_handoff "))
        }
        _ => false,
    }
}

fn workspace_scope_for_child(child: &ChildAgentRecord) -> std::io::Result<Option<WorkspaceScope>> {
    match supervisor_metadata_str(&child.metadata, "workspace_scope") {
        Some(key) => WorkspaceScope::from_key(key),
        None if legacy_peer_workspace_provenance(child) => child
            .workspace_path
            .as_deref()
            .map(WorkspaceScope::from_peer_stamp)
            .transpose()
            .map(Option::flatten),
        None => Ok(WorkspaceScope::from_raw(child.workspace_path.as_deref())),
    }
}

impl WorkspaceCompat {
    fn build(snapshot: &SupervisorState) -> std::io::Result<Self> {
        let mut compat = Self::default();
        for (key, child) in &snapshot.children {
            let peer = legacy_peer_workspace_provenance(child);
            let explicit = supervisor_metadata_str(&child.metadata, "workspace_scope");
            let scope = workspace_scope_for_child(child)?;
            compat.add(
                child.group_id.as_str(),
                scatter_scope_hash(scope.as_ref()),
                scope.clone(),
            )?;
            if explicit.is_none() {
                compat.add(
                    child.group_id.as_str(),
                    scatter_cwd_hash(&child.workspace_path),
                    scope.clone(),
                )?;
            }
            if peer {
                compat.peers.insert(key.clone());
            }
            compat.children.insert(key.clone(), scope);
        }
        // A child ID can move between workspaces. Its recorded observations
        // keep earlier joins attached to the workspace that produced them.
        for child in snapshot.children.values() {
            for observation in child
                .metadata
                .get("workspace_history")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let mut historical = ChildAgentRecord::new(&child.group_id, &child.child_id, 0);
                historical.workspace_path = observation
                    .get("workspace_path")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                historical.label = observation
                    .get("label")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                for key in ["workspace_scope", "backend_kind", "role", "nickname"] {
                    if let Some(value) = observation.get(key) {
                        historical.metadata.insert(key.into(), value.clone());
                    }
                }
                let scope = workspace_scope_for_child(&historical)?;
                compat.add(
                    &child.group_id,
                    scatter_scope_hash(scope.as_ref()),
                    scope.clone(),
                )?;
                if supervisor_metadata_str(&historical.metadata, "workspace_scope").is_none() {
                    compat.add(
                        &child.group_id,
                        scatter_cwd_hash(&historical.workspace_path),
                        scope,
                    )?;
                }
            }
        }
        for record in snapshot.continuations.values() {
            if supervisor_metadata_str(&record.metadata, "reason") != Some("scatter_join_complete")
            {
                continue;
            }
            let hash = cwd_hash_from_join_key(&record.continuation_id);
            let explicit = supervisor_metadata_str(&record.metadata, "payload:workspace_scope");
            // Preserve an unidentified cohort. Treating it as unscoped could
            // suppress a different roster's join.
            if explicit.is_none()
                && supervisor_metadata_str(&record.metadata, "payload:workspace")
                    .is_none_or(str::is_empty)
                && !compat
                    .aliases
                    .contains_key(&(record.group_id.clone(), hash))
            {
                continue;
            }
            let scope = match explicit {
                Some(key) => WorkspaceScope::from_key(key)?,
                None => match compat.aliases.get(&(record.group_id.to_string(), hash)) {
                    Some(scope) => scope.clone(),
                    None => {
                        let raw = supervisor_metadata_str(&record.metadata, "payload:workspace");
                        // A peer's wire spelling is also a valid native path. Both the child
                        // provenance and the persisted hash must agree.
                        let peer_scope = snapshot.children.iter().find_map(|(key, child)| {
                            let scope = compat.children.get(key)?.as_ref()?;
                            (child.group_id == record.group_id
                                && compat.peers.contains(key)
                                && raw == Some(scope.legacy_hex().as_str())
                                && hash == scatter_cwd_hash(&raw.map(str::to_owned)))
                            .then(|| scope.clone())
                        });
                        peer_scope.or_else(|| WorkspaceScope::from_raw(raw))
                    }
                },
            };
            compat.add(record.group_id.as_str(), hash, scope)?;
        }
        // An admission still binds the hash to a child after that child
        // acquires a canonical scope.
        for group in snapshot.groups.values() {
            for (key, value) in &group.metadata {
                let Some(hash) = key
                    .strip_prefix("admissions#")
                    .and_then(|hash| hash.parse::<u64>().ok())
                else {
                    continue;
                };
                for entry in value.as_str().unwrap_or("").split(',') {
                    let Some((id, _)) = entry.rsplit_once(':') else {
                        continue;
                    };
                    let child_key = format!("{}/{id}", group.group_id);
                    if compat.peers.contains(&child_key)
                        && let Some(Some(scope)) = compat.children.get(&child_key).cloned()
                        && hash != scatter_scope_hash(Some(&scope))
                        && hash == scatter_cwd_hash(&Some(scope.legacy_hex()))
                    {
                        compat.add(&group.group_id, hash, Some(scope))?;
                    }
                }
            }
        }
        // Bare epoch markers have no child binding. Infer an alias from a
        // proven peer only if the hash has no established scope.
        for group in snapshot.groups.values() {
            for key in group.metadata.keys() {
                let Some(hash) = key
                    .strip_prefix("join_epoch#")
                    .and_then(|hash| hash.parse::<u64>().ok())
                else {
                    continue;
                };
                if compat.aliases.contains_key(&(group.group_id.clone(), hash)) {
                    continue;
                }
                for (child_key, child) in &snapshot.children {
                    if child.group_id == group.group_id
                        && compat.peers.contains(child_key)
                        && let Some(Some(scope)) = compat.children.get(child_key).cloned()
                        && hash == scatter_cwd_hash(&Some(scope.legacy_hex()))
                    {
                        compat.add(&group.group_id, hash, Some(scope))?;
                    }
                }
            }
        }
        Ok(compat)
    }

    fn add(
        &mut self,
        group: &str,
        hash: u64,
        scope: Option<WorkspaceScope>,
    ) -> std::io::Result<()> {
        let key = (group.to_owned(), hash);
        if self
            .aliases
            .get(&key)
            .is_some_and(|existing| existing != &scope)
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "ambiguous legacy workspace cohort identity",
            ));
        }
        self.aliases.insert(key, scope);
        Ok(())
    }

    fn hash(&self, group: &str, old_hash: u64) -> u64 {
        self.aliases
            .get(&(group.to_owned(), old_hash))
            .map_or(old_hash, |scope| scatter_scope_hash(scope.as_ref()))
    }

    fn request_scope(
        &self,
        record: &PendingContinuationRecord,
    ) -> std::io::Result<Option<WorkspaceScope>> {
        if let Some(key) = supervisor_metadata_str(&record.metadata, "payload:workspace_scope") {
            return WorkspaceScope::from_key(key);
        }
        if let Some(child) = &record.child_id
            && let Some(scope) = self.children.get(&format!("{}/{child}", record.group_id))
        {
            if let Some(raw) = supervisor_metadata_str(&record.metadata, "payload:workspace") {
                return if self.peers.contains(&format!("{}/{child}", record.group_id)) {
                    WorkspaceScope::from_peer_stamp(raw)
                } else {
                    Ok(WorkspaceScope::from_raw(Some(raw)))
                };
            }
            return Ok(scope.clone());
        }
        if supervisor_metadata_str(&record.metadata, "reason") == Some("scatter_join_complete")
            && let Some(scope) = self.aliases.get(&(
                record.group_id.to_string(),
                cwd_hash_from_join_key(&record.continuation_id),
            ))
        {
            return Ok(scope.clone());
        }
        Ok(WorkspaceScope::from_raw(supervisor_metadata_str(
            &record.metadata,
            "payload:workspace",
        )))
    }
}

/// Each workspace in a group advances its own join epoch.
fn scatter_cohort_key(group_id: &str, cwd_hash: u64) -> String {
    format!("{group_id}#{cwd_hash}")
}

/// Only the final hash and epoch have fixed positions. An unreadable
/// hash falls back to the unscoped cohort.
fn cwd_hash_from_join_key(join_key: &str) -> u64 {
    join_key
        .rsplit('/')
        .nth(1)
        .and_then(|segment| segment.parse::<u64>().ok())
        .unwrap_or_else(|| scatter_cwd_hash(&None))
}

fn enqueue_due_loop_continuations(
    state: &mut AutonomyRuntimeState,
    session_id: &SessionKey,
    profile_id: &str,
    runtime_state: MasterContinuationRuntimeState,
    now: i64,
) -> usize {
    if !runtime_state.is_idle_eligible() {
        return 0;
    }

    let mut due = Vec::new();
    let mut updated_loops = Vec::new();
    for loop_record in state.loops.values_mut() {
        // A persisted due time can wake any active loop mode.
        if loop_record.status != "active"
            || loop_record.profile_id != profile_id
            || !session_controls_target(session_id, &loop_record.session_id)
            || loop_record.expires_at_ms <= now
        {
            continue;
        }
        let Some(next_run_at_ms) = loop_record.next_run_at_ms else {
            continue;
        };
        if next_run_at_ms > now {
            continue;
        }
        // Response-driven modes can omit an interval because the reply
        // supplies the next delay.
        if loop_record.mode == "fixed_interval" && loop_record.interval_seconds.is_none() {
            continue;
        }
        // A scheduled tick carries only creation-time authorization. Slash
        // commands may require a new user gesture.
        let runtime = loop_runtime_view(loop_record);
        let fire_context = LoopFireContext::idle()
            .with_slash_authorization(SlashCommandAuthorization::authorized_at_creation_only());
        match runtime.decide_fire(
            SystemTime::now(),
            LoopFireTrigger::ScheduledDue,
            fire_context,
        ) {
            LoopFireDecision::Fire(_plan) => {}
            LoopFireDecision::Denied(_)
            | LoopFireDecision::Exhausted { .. }
            | LoopFireDecision::WaitUntil(_) => {
                continue;
            }
        }
        // Resolve maintenance prompts at fire time so edits apply on the next tick.
        let (fire_prompt, fire_prompt_source) = if loop_record.mode == "maintenance" {
            let resolution = resolve_maintenance_prompt_at_fire_time();
            (resolution.prompt, Some(resolution.source))
        } else {
            (loop_record.prompt.clone(), None)
        };
        due.push(DueLoopFire {
            session_id: loop_record.session_id.clone(),
            profile_id: loop_record.profile_id.clone(),
            loop_id: loop_record.loop_id.clone(),
            prompt: fire_prompt,
            scheduled_for_ms: next_run_at_ms,
            prompt_source: fire_prompt_source,
        });
        loop_record.last_run_at_ms = Some(now);
        // Response-driven loops clear their due time until the reply supplies
        // a delay. Otherwise another tick could enqueue the same fire.
        if loop_record.mode == "fixed_interval" {
            if let Some(interval_seconds) = loop_record.interval_seconds {
                loop_record.next_run_at_ms = next_loop_run_at(now, interval_seconds);
            }
        } else {
            loop_record.next_run_at_ms = None;
        }
        loop_record.updated_at_ms = now;
        updated_loops.push(loop_record.clone());
    }

    for loop_record in &updated_loops {
        persist_loop_state(state, loop_record);
    }

    let mut queued = 0;
    for fire in due {
        let prompt_source_label = fire
            .prompt_source
            .map(maintenance_prompt_source_label)
            .unwrap_or("record");
        let loop_id_for_increment = fire.loop_id.clone();
        let continuation = MasterContinuationRequest::new(
            "coding-autonomy",
            fire.session_id.to_string(),
            fire.profile_id.clone(),
            MasterContinuationReason::LoopFire,
            SystemTime::now(),
        )
        // Manual and scheduled fires share a pending key. Including the
        // timestamp would let both enqueue for the same due moment.
        .with_dedupe_key(loop_fire_dedupe_key(
            "coding-autonomy",
            &fire.profile_id,
            &fire.loop_id,
        ))
        .with_loop_id(fire.loop_id)
        .with_metadata("prompt", fire.prompt)
        .with_metadata("prompt_source", prompt_source_label)
        .with_metadata("scheduled_for_ms", fire.scheduled_for_ms.to_string());
        let outcome = enqueue_and_persist_continuation(state, continuation);
        // A duplicate consumes no budget because it leaves the existing fire
        // pending without scheduling another turn.
        if outcome.queued().is_some() {
            let snapshot = state
                .loops
                .get_mut(&loop_id_for_increment)
                .map(|loop_record| {
                    loop_record.fires_used = loop_record.fires_used.saturating_add(1);
                    loop_record.clone()
                });
            if let Some(snapshot) = snapshot {
                persist_loop_state(state, &snapshot);
            }
            queued += 1;
        }
    }
    queued
}

fn next_loop_run_at(now: i64, interval_seconds: u64) -> Option<i64> {
    i64::try_from(interval_seconds)
        .ok()
        .and_then(|seconds| seconds.checked_mul(1_000))
        .and_then(|delay_ms| now.checked_add(delay_ms))
}

fn update_agent_terminal_status(
    orchestrator: &InProcessAgentOrchestrator,
    request: AgentRequest,
    status: &str,
    interrupted: bool,
    closed: bool,
) -> Result<Value, RpcError> {
    let mut state = orchestrator.state();
    let Some(agent) = state.agents.get_mut(&request.agent_id) else {
        return Err(agent_not_found_error(&request));
    };
    ensure_agent_control_scope(agent, request.session_id.as_ref(), &request.profile_id)?;
    if agent.status == status {
        return Ok(json!({
            "agent_id": agent.agent_id,
            "session_id": agent.session_id,
            "status": agent.status,
            "ok": true,
            "interrupted": interrupted,
            "closed": closed,
            "already_terminal": true
        }));
    }
    if is_agent_terminal_status(&agent.status) {
        let mut error = autonomy_error(
            kinds::AGENT_CONTROL_UNAVAILABLE,
            "agent is already terminal",
            request.session_id.as_ref().or(Some(&agent.session_id)),
            Some(&request.profile_id),
            Some(("agent_id", agent.agent_id.as_str())),
            true,
        );
        if let Some(Value::Object(data)) = error.data.as_mut() {
            data.insert("current_status".into(), json!(agent.status));
            data.insert("requested_status".into(), json!(status));
        }
        return Err(error);
    }
    agent.status = status.into();
    agent.updated_at_ms = now_ms();
    let agent = agent.clone();
    enqueue_agent_terminal_continuations(&mut state, &agent);
    Ok(json!({
        "agent_id": agent.agent_id,
        "session_id": agent.session_id,
        "status": agent.status,
        "ok": true,
        "interrupted": interrupted,
        "closed": closed,
        "already_terminal": false
    }))
}

fn get_agent<'a>(
    state: &'a AutonomyRuntimeState,
    request: &AgentRequest,
) -> Result<&'a AutonomyAgentRecord, RpcError> {
    // A task ID can alias an agent ID. Require a session for alias lookup
    // so the ownership check cannot fall back to profile scope.
    let direct = state.agents.get(&request.agent_id);
    let agent = if let Some(found) = direct {
        found
    } else if request.session_id.is_some() {
        match state.agents.values().find(|candidate| {
            candidate
                .task_id
                .as_ref()
                .is_some_and(|task| task.to_string() == request.agent_id)
        }) {
            Some(found) => found,
            None => return Err(agent_not_found_error(request)),
        }
    } else {
        return Err(agent_not_found_error(request));
    };
    ensure_agent_control_scope(agent, request.session_id.as_ref(), &request.profile_id)?;
    Ok(agent)
}

/// A regular brief.md distinguishes a staged peer from another
/// directory under the peer root.
fn staged_peer_dir_for_ledger(
    peers_root: &std::path::Path,
    slug: &str,
) -> Option<std::path::PathBuf> {
    if slug.is_empty()
        || slug.contains('/')
        || slug.contains('\\')
        || slug.contains("..")
        || slug.starts_with('.')
    {
        return None;
    }
    let dir = peers_root.join(slug);
    let meta = std::fs::symlink_metadata(&dir).ok()?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return None;
    }
    let brief = dir.join("brief.md");
    let brief_meta = std::fs::symlink_metadata(&brief).ok()?;
    if !brief_meta.is_file() || brief_meta.file_type().is_symlink() {
        return None;
    }
    Some(dir)
}

/// Skip unreadable or oversized peer files so one peer cannot prevent
/// the ledger snapshot.
fn read_peer_file_for_ledger(peer_dir: &std::path::Path, leaf: &str) -> Option<String> {
    const CAP: usize = 64 * 1024;
    let path = peer_dir.join(leaf);
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.file_type().is_symlink() {
        return None;
    }
    if meta.len() > CAP as u64 {
        return None;
    }
    std::fs::read_to_string(&path).ok()
}

/// Use the goal_grant wire format so a keeper can reuse a surfaced
/// grant request.
fn grant_to_json(grant: &WorkerGrant) -> Value {
    use octos_fleet::{FsGrant, NetworkGrant};
    let network = match &grant.network {
        NetworkGrant::None => json!({ "mode": "none" }),
        NetworkGrant::Full => json!({ "mode": "full" }),
        NetworkGrant::Hosts(hosts) => json!({ "mode": "hosts", "hosts": hosts }),
    };
    let fs = match grant.fs {
        FsGrant::Workspace => "workspace",
        FsGrant::Host => "host",
    };
    json!({
        "network": network,
        "tools": grant.tools,
        "fs": fs,
    })
}

fn session_controls_target(requested: &SessionKey, target: &SessionKey) -> bool {
    requested == target || requested.base_key() == target.base_key()
}

/// Reject access to an entity owned by another profile or by a session the
/// requester does not control.
#[allow(clippy::too_many_arguments)]
fn ensure_entity_scope(
    kind: &'static str,
    noun: &str,
    entity: (&str, &str),
    owner_profile_id: &str,
    owner_session_id: &SessionKey,
    requested_session_id: Option<&SessionKey>,
    profile_id: &str,
) -> Result<(), RpcError> {
    let scope = if owner_profile_id != profile_id {
        "profile"
    } else if requested_session_id
        .is_some_and(|requested| !session_controls_target(requested, owner_session_id))
    {
        "session"
    } else {
        return Ok(());
    };
    Err(autonomy_error(
        kind,
        format!("{noun} is outside the requested {scope} scope"),
        requested_session_id.or(Some(owner_session_id)),
        Some(profile_id),
        Some(entity),
        true,
    ))
}

fn ensure_agent_control_scope(
    agent: &AutonomyAgentRecord,
    requested_session_id: Option<&SessionKey>,
    profile_id: &str,
) -> Result<(), RpcError> {
    ensure_entity_scope(
        kinds::AGENT_CONTROL_FORBIDDEN,
        "agent",
        ("agent_id", &agent.agent_id),
        &agent.profile_id,
        &agent.session_id,
        requested_session_id,
        profile_id,
    )
}

fn ensure_monitor_scope(
    record: &AutonomyMonitorRecord,
    requested_session_id: Option<&SessionKey>,
    profile_id: &str,
) -> Result<(), RpcError> {
    ensure_entity_scope(
        kinds::MONITOR_POLICY_DENIED,
        "monitor",
        ("monitor_id", &record.monitor_id),
        &record.profile_id,
        &record.session_id,
        requested_session_id,
        profile_id,
    )
}

fn ensure_loop_scope(
    loop_record: &AutonomyLoopRecord,
    requested_session_id: Option<&SessionKey>,
    profile_id: &str,
) -> Result<(), RpcError> {
    ensure_entity_scope(
        kinds::LOOP_POLICY_DENIED,
        "loop",
        ("loop_id", &loop_record.loop_id),
        &loop_record.profile_id,
        &loop_record.session_id,
        requested_session_id,
        profile_id,
    )
}

fn cron_fire_request(
    target_session: &SessionKey,
    profile_id: &str,
    job_id: &str,
    scheduled_fire_at_ms: i64,
    message: &str,
    late: bool,
) -> MasterContinuationRequest {
    MasterContinuationRequest::new(
        CRON_FIRE_GROUP,
        target_session.to_string(),
        profile_id.to_owned(),
        MasterContinuationReason::External(CRON_FIRE_EXTERNAL_KIND.to_owned()),
        SystemTime::now(),
    )
    .with_metadata(CRON_FIRE_META_JOB_ID, job_id.to_owned())
    .with_metadata(CRON_FIRE_META_MESSAGE, message.to_owned())
    .with_metadata(CRON_FIRE_META_LATE, late.to_string())
    .with_dedupe_key(format!(
        "external/{CRON_FIRE_EXTERNAL_KIND}/{target_session}/{job_id}/{scheduled_fire_at_ms}"
    ))
}

fn enqueue_and_persist_continuation(
    state: &mut AutonomyRuntimeState,
    request: MasterContinuationRequest,
) -> MasterContinuationEnqueueOutcome {
    let outcome = state.continuations.enqueue(request);
    if let MasterContinuationEnqueueOutcome::Queued(continuation) = &outcome {
        persist_continuation_queued(state, continuation);
    }
    outcome
}

/// Recheck the owner at drain time because its status can change while
/// work is queued.
fn pending_continuation_is_schedulable(
    state: &AutonomyRuntimeState,
    item: &QueuedMasterContinuation,
) -> bool {
    match &item.reason {
        MasterContinuationReason::LoopFire => {
            let Some(loop_id) = item.loop_id.as_ref() else {
                return true;
            };
            let Some(loop_record) = state.loops.get(loop_id.as_str()) else {
                return false;
            };
            matches!(loop_record.status.as_str(), "active")
        }
        MasterContinuationReason::GoalContinue => {
            let session_key = SessionKey(item.session_id.as_str().to_owned());
            let Some(goal) = state.goals.get(&session_key) else {
                return false;
            };
            // Check identity before admitting wrap-ups. A replacement goal can
            // occupy the same session slot.
            if let Some(item_goal_id) = item.goal_id.as_ref() {
                if item_goal_id.as_str() != goal.goal_id {
                    return false;
                }
            }
            // Persisted GoalContinue entries with wrap-up metadata follow the
            // terminal-turn policy.
            if item.metadata.contains_key("wrap_up_prompt") || item.metadata.contains_key("wrap_up")
            {
                return matches!(goal.status.as_str(), "active" | "budget_limited");
            }
            matches!(goal.status.as_str(), "active")
        }
        MasterContinuationReason::GoalWrapUp => {
            let session_key = SessionKey(item.session_id.as_str().to_owned());
            let Some(goal) = state.goals.get(&session_key) else {
                return false;
            };
            if let Some(item_goal_id) = item.goal_id.as_ref() {
                if item_goal_id.as_str() != goal.goal_id {
                    return false;
                }
            }
            // Budget exhaustion still permits the final turn. A goal that has
            // since stopped must stay quiet.
            matches!(goal.status.as_str(), "active" | "budget_limited")
        }
        // A monitor can expire or be silenced between enqueue and drain.
        MasterContinuationReason::External(kind) if kind == MONITOR_FIRED_EXTERNAL_KIND => {
            match item.metadata.get(MONITOR_META_ID) {
                Some(monitor_id) => state
                    .monitors
                    .get(monitor_id)
                    .is_some_and(|record| record.status == "active"),
                None => true,
            }
        }
        _ => true,
    }
}

/// Completed outranks Queued on replay. A tombstone for paused
/// recurring work would also suppress its next enqueue after resume.
fn stale_drop_should_tombstone(
    state: &AutonomyRuntimeState,
    item: &QueuedMasterContinuation,
) -> bool {
    match &item.reason {
        MasterContinuationReason::LoopFire => {
            let Some(loop_id) = item.loop_id.as_ref() else {
                return false;
            };
            // Deleted loops can retain a record in the loop map.
            match state.loops.get(loop_id.as_str()) {
                None => true,
                Some(loop_record) => loop_record.status == "deleted",
            }
        }
        MasterContinuationReason::GoalContinue | MasterContinuationReason::GoalWrapUp => {
            let session_key = SessionKey(item.session_id.as_str().to_owned());
            let Some(goal) = state.goals.get(&session_key) else {
                return true;
            };
            if let Some(item_goal_id) = item.goal_id.as_ref() {
                if item_goal_id.as_str() != goal.goal_id {
                    return true;
                }
            }
            // Admission and disposal share the state lock. Tombstone the refused
            // wrap-up so resuming the goal cannot revive it after restart.
            let is_wrap_up = matches!(item.reason, MasterContinuationReason::GoalWrapUp)
                || item.metadata.contains_key("wrap_up_prompt")
                || item.metadata.contains_key("wrap_up");
            if is_wrap_up {
                return !matches!(goal.status.as_str(), "active" | "budget_limited");
            }
            // Resuming this goal can reuse the same continuation key.
            false
        }
        _ => false,
    }
}

fn enqueue_due_goal_continuations(
    state: &mut AutonomyRuntimeState,
    session_id: &SessionKey,
    profile_id: &str,
    runtime_state: MasterContinuationRuntimeState,
    now: i64,
) -> usize {
    if !runtime_state.is_idle_eligible() {
        return 0;
    }
    // A loop tick can also drain goal work for this session. Every enqueue
    // path must honor the in-flight goal marker.
    if in_flight_marker_is_held(state, session_id) {
        return 0;
    }
    let Some(goal) = state.goals.get(session_id).cloned() else {
        return 0;
    };
    if goal.profile_id != profile_id {
        return 0;
    }
    // The session actor reaches this drain only when no turn is active.
    let idle_state = GoalRuntimeIdleState::idle();
    let now_system = system_time_from_ms(now).unwrap_or_else(SystemTime::now);
    if !goal_policy_allows_fire(&goal, idle_state, now_system, now) {
        return 0;
    }
    match enqueue_goal_continuation_with_idle(state, session_id, profile_id, &goal, idle_state) {
        Some(MasterContinuationEnqueueOutcome::Queued(_)) => 1,
        _ => 0,
    }
}

fn enqueue_goal_continuation(
    state: &mut AutonomyRuntimeState,
    session_id: &SessionKey,
    profile_id: &str,
    goal: &AutonomyGoalRecord,
) -> Option<MasterContinuationEnqueueOutcome> {
    enqueue_goal_continuation_with_idle(
        state,
        session_id,
        profile_id,
        goal,
        GoalRuntimeIdleState::idle(),
    )
}

/// All goal enqueue paths share the runtime's idle policy and the
/// orchestrator's hourly cap.
fn enqueue_goal_continuation_with_idle(
    state: &mut AutonomyRuntimeState,
    session_id: &SessionKey,
    profile_id: &str,
    goal: &AutonomyGoalRecord,
    idle_state: GoalRuntimeIdleState,
) -> Option<MasterContinuationEnqueueOutcome> {
    let now_system = SystemTime::now();
    let now = now_ms();
    if !goal_policy_allows_fire(goal, idle_state, now_system, now) {
        return None;
    }
    let continuation = MasterContinuationRequest::new(
        "coding-autonomy-goal",
        session_id.to_string(),
        profile_id.to_owned(),
        MasterContinuationReason::GoalContinue,
        now_system,
    )
    .with_goal_id(goal.goal_id.clone())
    .with_metadata("objective", goal.objective.clone())
    .with_metadata("status", goal.status.clone());
    Some(enqueue_and_persist_continuation(state, continuation))
}

fn goal_runtime_view(goal: &AutonomyGoalRecord) -> GoalRuntime {
    let total_budget = goal_total_continuation_budget(goal);
    let mut runtime = GoalRuntime::new(
        goal.goal_id.clone(),
        goal.objective.clone(),
        GoalRuntimePolicy::fixed_interval(
            std::time::Duration::from_millis(GOAL_MIN_CONTINUATION_INTERVAL_MS as u64),
            total_budget,
        ),
    );
    runtime.continuations_used = goal.continuations_used;
    runtime.state = match goal.status.as_str() {
        "paused" => GoalRuntimeState::Paused,
        "complete" | "completed" | "cleared" => GoalRuntimeState::Completed,
        _ => GoalRuntimeState::Active,
    };
    if goal.last_continued_at_ms > 0 {
        let due_at = goal
            .last_continued_at_ms
            .saturating_add(GOAL_MIN_CONTINUATION_INTERVAL_MS);
        if let Some(system_time) = system_time_from_ms(due_at) {
            runtime.next_due = NextDueState::ScheduledAt(system_time);
        }
    }
    runtime
}

/// Estimate a turn allowance from the token budget for the runtime's
/// continuation-count limit.
fn goal_total_continuation_budget(goal: &AutonomyGoalRecord) -> u32 {
    const TOKENS_PER_TURN_ESTIMATE: u64 = 2_500;
    if goal.token_budget == 0 {
        return 0;
    }
    goal.token_budget
        .div_ceil(TOKENS_PER_TURN_ESTIMATE)
        .min(u32::MAX as u64) as u32
}

fn system_time_from_ms(ms: i64) -> Option<SystemTime> {
    if ms <= 0 {
        return None;
    }
    UNIX_EPOCH.checked_add(std::time::Duration::from_millis(ms as u64))
}

fn goal_policy_allows_fire(
    goal: &AutonomyGoalRecord,
    idle_state: GoalRuntimeIdleState,
    now_system: SystemTime,
    now_ms_value: i64,
) -> bool {
    if goal.status != "active" {
        return false;
    }
    if goal.tokens_used >= goal.token_budget && goal.token_budget > 0 {
        return false;
    }
    let runtime = goal_runtime_view(goal);
    match runtime.decide_when_idle(now_system, idle_state) {
        GoalPolicyDecision::ContinueNow { .. } => {}
        _ => return false,
    }
    let window_age = now_ms_value.saturating_sub(goal.rate_window_start_ms);
    if window_age < GOAL_RATE_WINDOW_MS && goal.rate_window_count >= GOAL_MAX_CONTINUATIONS_PER_HOUR
    {
        return false;
    }
    true
}

fn goal_budget_wrap_up_prompt(goal_id: &str, tokens_used: u64, token_budget: u64) -> String {
    format!(
        "Goal `{goal_id}` has exhausted its token budget (used {tokens_used} / {token_budget} \
         tokens). Summarize the current state, call out the remaining work, and stop starting \
         new work. Then tell the user how to resume: reply `/goal <objective> --budget <N>` (with \
         N greater than {tokens_used}) to raise the budget and continue, or `/goal stop` to end \
         the goal."
    )
}

/// Absolute snapshots exclude deltas owned by the additive ledger
/// writer. Including them here would count the same charge twice.
fn goal_ledger_row(snapshot: &AutonomyGoalRecord) -> octos_fleet::Goal {
    octos_fleet::Goal {
        goal_id: snapshot.goal_id.clone(),
        objective: snapshot.objective.clone(),
        status: snapshot.status.clone(),
        tokens_used: snapshot
            .tokens_used
            .saturating_sub(snapshot.ledger_additive_tokens),
        token_budget: snapshot.token_budget,
        time_used_seconds: snapshot
            .time_used_seconds
            .saturating_sub(snapshot.ledger_additive_time_seconds),
        continuations_used: snapshot.continuations_used,
        revision: 0,
        created_at_ms: snapshot.created_at_ms.max(0) as u64,
        updated_at_ms: snapshot.updated_at_ms.max(0) as u64,
    }
}

fn record_goal_turn_internal(
    goal: &mut AutonomyGoalRecord,
    tokens_consumed: u64,
    elapsed_seconds: u64,
    now_ms_value: i64,
) -> Option<String> {
    goal.continuations_used = goal.continuations_used.saturating_add(1);
    goal.last_continued_at_ms = now_ms_value;
    goal.updated_at_ms = now_ms_value;
    goal.tokens_used = goal.tokens_used.saturating_add(tokens_consumed);
    goal.time_used_seconds = goal.time_used_seconds.saturating_add(elapsed_seconds);
    // Zero-token failures cannot exhaust a token budget. Bound the streak
    // to stop a permanently failing goal.
    if tokens_consumed == 0 {
        goal.consecutive_failed_turns = goal.consecutive_failed_turns.saturating_add(1);
        if goal.consecutive_failed_turns >= GOAL_MAX_CONSECUTIVE_FAILED_TURNS
            && goal.status == "active"
        {
            // Blocking invalidates outstanding verifier verdicts. Ordinary
            // accounting and budget exhaustion preserve their revision.
            goal.revision = goal.revision.wrapping_add(1);
            goal.status = "blocked".to_owned();
            return None;
        }
    } else {
        goal.consecutive_failed_turns = 0;
    }
    let window_age = now_ms_value.saturating_sub(goal.rate_window_start_ms);
    if window_age >= GOAL_RATE_WINDOW_MS {
        goal.rate_window_start_ms = now_ms_value;
        goal.rate_window_count = 1;
    } else {
        goal.rate_window_count = goal.rate_window_count.saturating_add(1);
    }
    // A turn can complete or block the goal before its final charge.
    // Preserve that decision when the charge crosses the budget.
    let budget_exhausted = goal.status == "active"
        && goal.token_budget > 0
        && goal.tokens_used >= goal.token_budget
        && !goal.wrap_up_emitted;
    if budget_exhausted {
        goal.status = "budget_limited".to_owned();
        goal.wrap_up_emitted = true;
        Some(goal_budget_wrap_up_prompt(
            &goal.goal_id,
            goal.tokens_used,
            goal.token_budget,
        ))
    } else {
        None
    }
}

fn enqueue_goal_wrap_up(
    state: &mut AutonomyRuntimeState,
    session_id: &SessionKey,
    // A fresh wrap-up generation needs a distinct key so a tombstone from
    // a paused generation cannot suppress it on replay.
    goal: &AutonomyGoalRecord,
    wrap_up_prompt: String,
    now_system: SystemTime,
) {
    let wrap_up_request = MasterContinuationRequest::new(
        "coding-autonomy-goal",
        session_id.to_string(),
        goal.profile_id.clone(),
        MasterContinuationReason::GoalWrapUp,
        now_system,
    )
    .with_goal_id(goal.goal_id.clone())
    .with_metadata("objective", goal.objective.clone())
    .with_metadata("status", "budget_limited".to_owned())
    .with_metadata("wrap_up", "true".to_owned())
    .with_metadata("wrap_up_prompt", wrap_up_prompt)
    .with_dedupe_key(format!(
        "coding-autonomy-goal/wrap_up/{}/{}/{}",
        goal.profile_id, goal.goal_id, goal.wrap_up_generation
    ));
    enqueue_and_persist_continuation(state, wrap_up_request);
}

fn detect_goal_complete_sentinel(content: &str) -> bool {
    // Only the trailing declaration counts because replies can discuss the
    // sentinel in prose or code.
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    let last_line = lower
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .map(str::trim)
        .unwrap_or("");
    GOAL_COMPLETE_SENTINELS
        .iter()
        .any(|sentinel| last_line == *sentinel || last_line.ends_with(sentinel))
}

/// One provider attempt and its usage. The orchestrator owns retries
/// and charges each attempt against the goal budget.
pub(crate) struct SingleVerifierCall {
    pub verdict: GoalCompletionVerdict,
    pub kind: Option<crate::autonomy::goal_loop_runtime::GoalVerifierFailureKind>,
    pub missing_evidence: Option<String>,
    /// Only classified transient provider failures qualify for a retry.
    /// Authentication and quota failures end the attempt sequence.
    pub call_error_retryable: bool,
    pub call_error: Option<String>,
    pub usage: octos_llm::TokenUsage,
}

pub(crate) const VERIFIER_MAX_ATTEMPTS: u32 = 2;

pub(crate) const VERIFIER_CALL_ERROR_CHARS: usize = 400;

pub(crate) async fn run_goal_completion_verifier_with_usage(
    provider: Arc<dyn LlmProvider>,
    objective: &str,
    evidence: &str,
) -> SingleVerifierCall {
    let prompt = format!(
        "You are an INDEPENDENT completion verifier. Do not assume the work is \
done just because the agent said so.\n\nGOAL OBJECTIVE:\n{objective}\n\nThe \
agent's final reply (which claims the goal is complete):\n{evidence}\n\nJudge \
ONLY whether the objective is genuinely and fully satisfied by concrete \
evidence in the reply. If anything required is missing, unverified, or merely \
asserted, it is NOT done.\n\nAnswer with EXACTLY one line:\n`DONE` if the \
objective is fully met, or `NOT_DONE: <short reason>` otherwise."
    );
    let config = octos_llm::ChatConfig {
        // Reasoning tokens and the visible verdict share this limit.
        max_tokens: Some(2048),
        temperature: Some(0.0),
        tool_choice: Default::default(),
        stop_sequences: Vec::new(),
        reasoning_effort: None,
        response_format: None,
        context_management: None,
        sampling_params: None,
        // Each prompt contains one goal's evidence and will not be reused.
        cache_retention: octos_llm::CacheRetention::None,
        prompt_cache_context: None,
        media_scope_root: None,
    };
    let messages = vec![octos_core::Message::user(prompt)];
    match provider.chat(&messages, &[], &config).await {
        Ok(response) => {
            let reasoning_present = response
                .reasoning_content
                .as_deref()
                .is_some_and(|r| !r.trim().is_empty());
            let parsed = crate::autonomy::goal_loop_runtime::classify_verifier_reply(
                response.content.as_deref(),
                reasoning_present,
            );
            if matches!(
                parsed.kind,
                Some(crate::autonomy::goal_loop_runtime::GoalVerifierFailureKind::EmptyResponse)
            ) {
                tracing::warn!(
                    provider = %provider.provider_name(),
                    model = %provider.model_id(),
                    usage_in = response.usage.input_tokens,
                    usage_out = response.usage.output_tokens,
                    stop_reason = ?response.stop_reason,
                    "goal completion verifier returned EMPTY content (Ok but no text)"
                );
            }
            SingleVerifierCall {
                verdict: parsed.verdict,
                kind: parsed.kind,
                missing_evidence: parsed.missing_evidence,
                call_error_retryable: false,
                call_error: None,
                usage: response.usage,
            }
        }
        Err(error) => {
            tracing::warn!(
                provider = %provider.provider_name(),
                model = %provider.model_id(),
                error = %error,
                "goal completion verifier call failed"
            );
            // Provider errors without a typed retry policy are terminal for this
            // verification.
            let retryable = error
                .chain()
                .filter_map(|cause| cause.downcast_ref::<octos_llm::LlmError>())
                .next()
                .is_some_and(|llm| llm.is_retryable());
            // Bound the shared diagnostic by characters so both the ledger and the
            // caller receive valid UTF-8.
            let text: String = error
                .to_string()
                .chars()
                .take(VERIFIER_CALL_ERROR_CHARS)
                .collect();
            SingleVerifierCall {
                verdict: GoalCompletionVerdict::NotDone {
                    reason: format!("verifier call failed: {text}"),
                },
                kind: Some(crate::autonomy::goal_loop_runtime::GoalVerifierFailureKind::CallFailed),
                missing_evidence: None,
                call_error_retryable: retryable,
                call_error: Some(text),
                usage: octos_llm::TokenUsage::default(),
            }
        }
    }
}

/// The checkpoint is a report from the later call. Only numeric usage
/// accumulates.
pub(crate) fn sum_token_usage(
    a: &octos_llm::TokenUsage,
    b: &octos_llm::TokenUsage,
) -> octos_llm::TokenUsage {
    octos_llm::TokenUsage {
        input_tokens: a.input_tokens.saturating_add(b.input_tokens),
        output_tokens: a.output_tokens.saturating_add(b.output_tokens),
        reasoning_tokens: a.reasoning_tokens.saturating_add(b.reasoning_tokens),
        cache_read_tokens: a.cache_read_tokens.saturating_add(b.cache_read_tokens),
        cache_write_tokens: a.cache_write_tokens.saturating_add(b.cache_write_tokens),
        semantic_checkpoint: b.semantic_checkpoint.clone(),
    }
}

/// Transient failures expire so a recovered provider can retry.
/// Semantic verdicts remain valid for identical evidence.
pub(crate) const VERIFIER_INFRA_COOLDOWN_MS: u64 = 10 * 60 * 1000;

const VERIFIER_DIGEST_DOMAIN: &str = "octos-goal-verifier-evidence-v1";

/// Length prefixes separate fields. The revision distinguishes goal replacements
/// even when their text and evidence match.
pub(crate) fn verifier_evidence_digest(objective: &str, evidence: &str, revision: u64) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(VERIFIER_DIGEST_DOMAIN.as_bytes());
    hasher.update(format!("\0obj:{}\0", objective.len()).as_bytes());
    hasher.update(objective.as_bytes());
    hasher.update(format!("\0ev:{}\0", evidence.len()).as_bytes());
    hasher.update(evidence.as_bytes());
    hasher.update(format!("\0rev:{revision}\0").as_bytes());
    format!("{:x}", hasher.finalize())
}

/// Each ledger line preserves a verdict for replay in one scope.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct VerifierLedgerRecord {
    /// An unknown or missing version must fail closed because its verdict
    /// semantics may differ.
    pub version: u32,
    /// The record must match the scope that names its file. A copied record
    /// could otherwise replay a verdict for a different goal.
    pub scope: String,
    pub goal_id: String,
    pub ts_ms: u64,
    pub outcome: String,
    pub attempts: u32,
    /// Usage is an audit copy. The goal row already accounts for these
    /// tokens per attempt.
    pub usage: octos_llm::TokenUsage,
    #[serde(default)]
    pub missing_evidence: Option<String>,
    /// Preserve the diagnostic across replay, including invalid-response
    /// details that the outcome alone cannot express.
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    pub evidence_digest: String,
    #[serde(default)]
    pub replayed: bool,
}

pub(crate) enum VerifierGateLookup {
    Miss,
    Replay(ReplayedVerdict),
    /// An unreadable ledger cannot establish whether a provider call is
    /// safe to repeat.
    FailClosed(String),
}

pub(crate) struct ReplayedVerdict {
    verdict: GoalCompletionVerdict,
    kind: Option<crate::autonomy::goal_loop_runtime::GoalVerifierFailureKind>,
    ts_ms: u64,
}

pub(crate) const VERIFIER_LEDGER_VERSION: u32 = 3;

const VERIFIER_SCOPE_DOMAIN: &str = "octos-goal-verifier-scope-v1";

/// The ledger, mutex and verdict cache share one identity across the
/// storage root, workspace-scoped session, profile and goal.
struct VerifierScope {
    goal_id: String,
    fingerprint: String,
}

fn verifier_scope_fingerprint(
    storage_identity: &str,
    session_scope: &str,
    profile_id: &str,
    goal_id: &str,
) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(VERIFIER_SCOPE_DOMAIN.as_bytes());
    for field in [storage_identity, session_scope, profile_id, goal_id] {
        hasher.update(format!("\0f:{}\0", field.len()).as_bytes());
        hasher.update(field.as_bytes());
    }
    format!("{:x}", hasher.finalize())
}

/// Resolve the existing ancestor and replay the missing suffix so
/// creating the ledger directory cannot change its scope.
fn verifier_storage_identity(data_dir: &std::path::Path) -> String {
    let anchored = if data_dir.is_absolute() {
        data_dir.to_path_buf()
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(data_dir),
            Err(_) => data_dir.to_path_buf(),
        }
    };
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cursor = anchored.clone();
    let mut canon: std::path::PathBuf = loop {
        if let Ok(c) = cursor.canonicalize() {
            break c;
        }
        let Some(back) = cursor.components().next_back() else {
            return anchored.to_string_lossy().into_owned();
        };
        use std::path::Component;
        match back {
            Component::Normal(name) => tail.push(name.to_os_string()),
            Component::CurDir => tail.push(".".to_owned().into()),
            Component::ParentDir => tail.push("..".to_owned().into()),
            _ => break cursor.clone(),
        }
        if !cursor.pop() {
            return anchored.to_string_lossy().into_owned();
        }
    };
    for part in tail.iter().rev() {
        if part == "." {
            continue;
        }
        if part == ".." {
            canon.pop();
            continue;
        }
        canon.push(part);
        // A parent component can lead back into existing directories. Resume
        // filesystem resolution there to honor symlinks.
        if let Ok(resolved) = canon.canonicalize() {
            canon = resolved;
        }
    }
    canon.to_string_lossy().into_owned()
}

/// Release the registry lock before awaiting the scope mutex.
/// Hold the scope guard through lookup, provider calls and append so a waiter can replay the verdict.
async fn verifier_scope_guard(scope: &str) -> tokio::sync::OwnedMutexGuard<()> {
    let mutex = {
        static REGISTRY: OnceLock<StdMutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
            OnceLock::new();
        let registry = REGISTRY.get_or_init(|| StdMutex::new(HashMap::new()));
        let mut map = registry.lock().expect("verifier scope registry poisoned");
        map.entry(scope.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    };
    mutex.lock_owned().await
}

/// Sessions without a data directory keep verdicts for the lifetime of
/// this process.
fn verifier_memory_cache() -> &'static StdMutex<HashMap<String, HashMap<String, CachedVerdict>>> {
    static CACHE: OnceLock<StdMutex<HashMap<String, HashMap<String, CachedVerdict>>>> =
        OnceLock::new();
    CACHE.get_or_init(|| StdMutex::new(HashMap::new()))
}

#[derive(Debug, Clone)]
struct CachedVerdict {
    verdict: GoalCompletionVerdict,
    kind: Option<crate::autonomy::goal_loop_runtime::GoalVerifierFailureKind>,
    /// Replays retain the original verdict time so repeated reads cannot
    /// extend a transient failure's cooldown.
    ts_ms: u64,
}

/// The memory cache also covers failed durable appends, avoiding
/// repeated calls while storage is unavailable.
fn verifier_memory_cache_lookup(scope_key: &str, digest: &str) -> VerifierGateLookup {
    let cache = verifier_memory_cache();
    let cache = cache.lock().expect("verifier memory cache poisoned");
    match cache.get(scope_key).and_then(|m| m.get(digest)) {
        None => VerifierGateLookup::Miss,
        Some(record) => {
            let is_infra = matches!(
                record.kind,
                Some(crate::autonomy::goal_loop_runtime::GoalVerifierFailureKind::CallFailed)
                    | Some(
                        crate::autonomy::goal_loop_runtime::GoalVerifierFailureKind::EmptyResponse
                    )
            );
            if is_infra
                && current_epoch_ms().saturating_sub(record.ts_ms) > VERIFIER_INFRA_COOLDOWN_MS
            {
                VerifierGateLookup::Miss
            } else {
                VerifierGateLookup::Replay(ReplayedVerdict {
                    verdict: record.verdict.clone(),
                    kind: record.kind,
                    ts_ms: record.ts_ms,
                })
            }
        }
    }
}

fn verifier_memory_cache_insert(scope_key: &str, digest: &str, cached: CachedVerdict) {
    let cache = verifier_memory_cache();
    let mut cache = cache.lock().expect("verifier memory cache poisoned");
    cache
        .entry(scope_key.to_owned())
        .or_default()
        .insert(digest.to_owned(), cached);
}

fn verifier_ledger_path(data_dir: &std::path::Path, scope_fingerprint: &str) -> std::path::PathBuf {
    data_dir
        .join("goal-verifier-ledgers")
        .join(format!("{scope_fingerprint}.jsonl"))
}

/// Test append access and sync while holding the scope guard.
/// Unusable storage must close the gate before a provider call spends tokens.
async fn verifier_ledger_preflight(
    data_dir: &std::path::Path,
    ledger_path: &std::path::Path,
) -> Result<(), String> {
    tokio::fs::create_dir_all(data_dir).await.map_err(|err| {
        format!(
            "verifier data dir create failed ({}): {err}",
            data_dir.display()
        )
    })?;
    let dir_meta = tokio::fs::metadata(data_dir).await.map_err(|err| {
        format!(
            "verifier data dir unreadable ({}): {err}",
            data_dir.display()
        )
    })?;
    if !dir_meta.is_dir() {
        return Err(format!(
            "verifier data dir is not a directory ({})",
            data_dir.display()
        ));
    }
    if let Some(parent) = ledger_path.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(|err| {
            format!(
                "verifier ledger dir create failed ({}): {err}",
                parent.display()
            )
        })?;
    }
    let file = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(ledger_path)
        .await
        .map_err(|err| {
            format!(
                "verifier ledger not appendable before any provider call ({}): {err} — refusing to spend",
                ledger_path.display()
            )
        })?;
    file.sync_all().await.map_err(|err| {
        format!(
            "verifier ledger sync failed before any provider call ({}): {err} — refusing to spend",
            ledger_path.display()
        )
    })?;
    Ok(())
}

fn current_epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// A stop tombstone may lack payload after a failed first write. Match
/// its reserved key against a child in the same group.
fn is_bare_completed_scatter(
    record: &PendingContinuationRecord,
    snapshot: &SupervisorState,
) -> bool {
    if record.status != ContinuationStatus::Completed
        || !record.group_id.starts_with("agent-group:")
    {
        return false;
    }
    snapshot.children.values().any(|child| {
        if child.group_id != record.group_id {
            return false;
        }
        let Some(session) = supervisor_metadata_str(&child.metadata, "session_id") else {
            return false;
        };
        let Some(profile) =
            supervisor_metadata_str(&child.metadata, "profile_id").or(child.profile_id.as_deref())
        else {
            return false;
        };
        let prefix = format!("scatter_join/{}/{session}/{profile}/", record.group_id);
        let Some((hash, epoch)) = record
            .continuation_id
            .strip_prefix(&prefix)
            .and_then(|suffix| suffix.split_once('/'))
        else {
            return false;
        };
        [hash, epoch].iter().all(|part| {
            part.bytes().all(|byte| byte.is_ascii_digit()) && part.parse::<u64>().is_ok()
        })
    })
}

/// Restore child delivery and scatter joins independently. A crash
/// between their writes can leave an entire join to reconstruct.
fn seed_delivered_terminal_marks(
    state: &mut AutonomyRuntimeState,
    supervisor_state: &SupervisorState,
    workspace_compat: &WorkspaceCompat,
) {
    // A group's workspaces advance independently. Only the newest joined
    // epoch in each cohort can be derived again.
    let mut max_epoch_per_cohort: HashMap<String, (u64, String)> = HashMap::new();
    for record in supervisor_state.continuations.values() {
        // Seed from every persisted attempt so a correction or fold after
        // restart receives a distinct replay event ID.
        let revision = state
            .continuation_revisions
            .entry(record.continuation_id.clone())
            .or_insert(0);
        *revision = (*revision).max(u64::from(record.attempt));
        let reason = supervisor_metadata_str(&record.metadata, "reason").or_else(|| {
            is_bare_completed_scatter(record, supervisor_state).then_some("scatter_join_complete")
        });
        match reason {
            Some("child_completed") => {
                let status = supervisor_metadata_str(&record.metadata, "payload:status")
                    .unwrap_or("completed")
                    .to_owned();
                // Only Completed proves delivery. A pending child can still refresh
                // its artifacts and trigger scatter reconciliation.
                let delivered = record.status == ContinuationStatus::Completed;
                state.delivered_child_marks.insert(
                    record.continuation_id.clone(),
                    DeliveredChildMark {
                        status,
                        revision: u64::from(record.attempt),
                        seeded_from_store: delivered,
                    },
                );
            }
            Some("scatter_join_complete") => {
                let epoch = record
                    .continuation_id
                    .rsplit('/')
                    .next()
                    .and_then(|segment| segment.parse::<u64>().ok())
                    .unwrap_or(0);
                let cohort_key = scatter_cohort_key(
                    record.group_id.as_str(),
                    workspace_compat.hash(
                        record.group_id.as_str(),
                        cwd_hash_from_join_key(&record.continuation_id),
                    ),
                );
                let join_state = state
                    .scatter_join_state
                    .entry(cohort_key.clone())
                    .or_default();
                join_state.join_epoch = join_state.join_epoch.max(epoch);
                let proof_key = scatter_proof_key(
                    &record.continuation_id,
                    workspace_compat.hash(
                        record.group_id.as_str(),
                        cwd_hash_from_join_key(&record.continuation_id),
                    ),
                );
                let entry = max_epoch_per_cohort
                    .entry(cohort_key)
                    .or_insert((epoch, proof_key.clone()));
                if epoch > entry.0 {
                    *entry = (epoch, proof_key.clone());
                }
            }
            _ => {}
        }
    }
    // A restored join lets the next new child advance the epoch. Restoring
    // an existing roster member must leave the epoch alone.
    for (cohort, (_epoch, key)) in max_epoch_per_cohort {
        let join_state = state.scatter_join_state.entry(cohort).or_default();
        join_state.last_joined_key = Some(key.clone());
        state
            .delivered_scatter_marks
            .insert(key, "joined".to_owned());
    }
    // An admission can outlive an unwritten scatter. Keep the last joined key
    // when advancing the epoch so reconciliation finds the missing join.
    for group in supervisor_state.groups.values() {
        for (metadata_key, value) in &group.metadata {
            let Some(cwd_hash) = metadata_key
                .strip_prefix("admissions#")
                .and_then(|segment| segment.parse::<u64>().ok())
            else {
                continue;
            };
            let Some(list) = value.as_str() else {
                continue;
            };
            let mut max_admitted_epoch = 0u64;
            for entry in list.split(',').filter(|e| !e.is_empty()) {
                let mut parts = entry.rsplitn(2, ':');
                let (Some(epoch_str), Some(child_id)) = (parts.next(), parts.next()) else {
                    continue;
                };
                let Ok(epoch) = epoch_str.parse::<u64>() else {
                    continue;
                };
                // An admission whose child never reached storage must not create a
                // join for a phantom roster member.
                let child_store_key = format!("{}/{child_id}", group.group_id.as_str());
                if supervisor_state.children.contains_key(&child_store_key) {
                    max_admitted_epoch = max_admitted_epoch.max(epoch);
                }
            }
            if max_admitted_epoch > 0 {
                let cohort_key = scatter_cohort_key(
                    group.group_id.as_str(),
                    workspace_compat.hash(group.group_id.as_str(), cwd_hash),
                );
                let join_state = state.scatter_join_state.entry(cohort_key).or_default();
                join_state.join_epoch = join_state.join_epoch.max(max_admitted_epoch);
            }
        }
    }
    // Epoch markers also cover stores with no admission list.
    for group in supervisor_state.groups.values() {
        for (metadata_key, value) in &group.metadata {
            // A bare epoch marker belongs to the unscoped cohort.
            let Some(cwd_hash) = metadata_key
                .strip_prefix("join_epoch#")
                .map(|segment| {
                    segment
                        .parse::<u64>()
                        .unwrap_or_else(|_| scatter_cwd_hash(&None))
                })
                .or_else(|| (metadata_key == "join_epoch").then(|| scatter_cwd_hash(&None)))
            else {
                continue;
            };
            let Some(marker_epoch) = value.as_u64() else {
                continue;
            };
            let cohort_key = scatter_cohort_key(
                group.group_id.as_str(),
                workspace_compat.hash(group.group_id.as_str(), cwd_hash),
            );
            let join_state = state.scatter_join_state.entry(cohort_key).or_default();
            join_state.join_epoch = join_state.join_epoch.max(marker_epoch);
        }
    }
}

const COALESCED_CHILDREN_MAX_CHARS: usize = 6_000;
const COALESCED_CHILD_SUMMARY_CHARS: usize = 160;
/// Listed and omitted counts cover observed child reports, including
/// repeats. Scatter and correction control rows contribute zero.
const COALESCED_CHILD_IDS_MAX: usize = 512;
const COALESCED_CHILDREN_MAX_LINES: usize = 1024;
const COALESCED_CHILDREN_MAX_BYTES: usize = 256 * 1024;
const COALESCED_CHILD_IDS_MAX_BYTES: usize = 64 * 1024;

#[derive(Clone)]
struct CoalescedRow {
    text: String,
    child: bool,
}

/// Claimed carriers may still own folded reports. Completed carriers
/// have already delivered theirs.
fn durable_correction_carrier_metadata(
    snapshot: &SupervisorState,
    agent: &AutonomyAgentRecord,
    group_id: &str,
    child_key: &str,
) -> std::io::Result<Option<std::collections::BTreeMap<String, String>>> {
    let compat = WorkspaceCompat::build(snapshot)?;
    for record in snapshot.continuations.values() {
        if record.status == ContinuationStatus::Completed || record.continuation_id != child_key {
            continue;
        }
        let Some(request) = master_continuation_request_from_persisted(record) else {
            continue;
        };
        if request.session_id.as_str() != agent.session_id.0
            || request.profile_id.as_str() != agent.profile_id
            || request.group_id.as_str() != group_id
            || !matches!(
                request.reason,
                MasterContinuationReason::ChildCompleted
                    | MasterContinuationReason::ScatterJoinComplete
            )
            || !request.metadata.contains_key("coalesced_child_ids")
            || compat.request_scope(record)? != agent.workspace_scope
        {
            continue;
        }
        return Ok(Some(request.metadata));
    }
    Ok(None)
}

fn coalesced_rows(metadata: &std::collections::BTreeMap<String, String>) -> Vec<CoalescedRow> {
    let kinds = metadata.get("coalesced_row_kinds").map(String::as_bytes);
    metadata
        .get("coalesced_children")
        .into_iter()
        .flat_map(|text| text.split(" | ").filter(|line| !line.is_empty()))
        .enumerate()
        .map(|(index, text)| CoalescedRow {
            text: text.to_owned(),
            // The type mask distinguishes reports from lookalike control text.
            // Without a mask, use the generated reason marker.
            child: kinds.and_then(|kinds| kinds.get(index)).map_or_else(
                || {
                    text.split_once(" [")
                        .is_some_and(|(_, reason)| reason.starts_with("child_completed "))
                },
                |kind| *kind == b'c',
            ),
        })
        .collect()
}

fn coalesced_omitted_children(metadata: &std::collections::BTreeMap<String, String>) -> usize {
    metadata
        .get("omitted_child_count")
        .and_then(|value| value.parse().ok())
        .unwrap_or_else(|| {
            // Infer missing omission counts from child rows alone.
            let total = metadata
                .get("coalesced_count")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(0);
            total.saturating_sub(
                coalesced_rows(metadata)
                    .iter()
                    .filter(|row| row.child)
                    .count(),
            )
        })
}

fn json_string_body_bytes(text: &str) -> usize {
    serde_json::to_string(text)
        .expect("string serialization")
        .len()
        - 2
}

fn store_coalesced_rows(
    metadata: &mut std::collections::BTreeMap<String, String>,
    rows: Vec<CoalescedRow>,
    previously_omitted: usize,
) {
    let observed = previously_omitted.saturating_add(rows.iter().filter(|row| row.child).count());
    let mut text = String::new();
    let mut kinds = String::new();
    let mut serialized_bytes = 2; // JSON string quotes count toward the cap.
    let mut listed = 0usize;
    let mut truncated = false;
    for row in rows {
        // Escape the separator prefix so even overlapping separators survive
        // another serialization and fold.
        let line = row.text.replace(" |", " \\|");
        let separator_bytes = if kinds.is_empty() { 0 } else { 3 };
        let next_bytes = serialized_bytes + separator_bytes + json_string_body_bytes(&line);
        if truncated
            || kinds.len() >= COALESCED_CHILDREN_MAX_LINES
            || next_bytes > COALESCED_CHILDREN_MAX_BYTES
        {
            truncated = true;
            continue;
        }
        if !kinds.is_empty() {
            text.push_str(" | ");
        }
        text.push_str(&line);
        kinds.push(if row.child { 'c' } else { 's' });
        listed += usize::from(row.child);
        serialized_bytes = next_bytes;
    }
    metadata.insert("coalesced_children".into(), text);
    metadata.insert("coalesced_row_kinds".into(), kinds);
    metadata.insert("coalesced_count".into(), observed.to_string());
    metadata.insert("coalesced_count_kind".into(), "observed".into());
    metadata.insert("listed_child_count".into(), listed.to_string());
    metadata.insert(
        "omitted_child_count".into(),
        observed.saturating_sub(listed).to_string(),
    );
    if truncated {
        metadata.insert("coalesced_children_truncated".into(), "true".into());
    }
    // Truncation is permanent because a later fold cannot recover
    // discarded rows.
}

fn store_coalesced_ids(
    metadata: &mut std::collections::BTreeMap<String, String>,
    ids: std::collections::HashSet<String>,
) {
    let mut ids: Vec<_> = ids.into_iter().collect();
    ids.sort();
    let mut text = String::new();
    let mut serialized_bytes = 2;
    for (index, id) in ids.iter().enumerate() {
        let separator_bytes = usize::from(index > 0);
        let next_bytes = serialized_bytes + separator_bytes + json_string_body_bytes(id);
        if index >= COALESCED_CHILD_IDS_MAX || next_bytes > COALESCED_CHILD_IDS_MAX_BYTES {
            metadata.insert("coalesced_child_ids_truncated".into(), "true".into());
            break; // Never keep a partial identity or split UTF-8.
        }
        if index > 0 {
            text.push(',');
        }
        text.push_str(id);
        serialized_bytes = next_bytes;
    }
    metadata.insert("coalesced_child_ids".into(), text);
}

fn is_terminal_kind_continuation(item: &QueuedMasterContinuation) -> bool {
    matches!(
        item.reason,
        MasterContinuationReason::ChildCompleted | MasterContinuationReason::ScatterJoinComplete
    )
}

/// Fold terminal reports into one delivery for the carrier's session,
/// profile, group and workspace. Other scopes drain separately.
fn coalesce_terminal_continuations(
    state: &mut AutonomyRuntimeState,
    session_id: &SessionKey,
    profile_id: &str,
    kept: &mut Vec<QueuedMasterContinuation>,
) {
    if !kept.iter().any(is_terminal_kind_continuation) {
        return;
    }
    let carrier_pos = kept
        .iter()
        .position(|item| item.reason == MasterContinuationReason::ScatterJoinComplete)
        .or_else(|| kept.iter().position(is_terminal_kind_continuation))
        .expect("terminal item present");
    let carrier_group = kept[carrier_pos].group_id.as_str().to_owned();
    let carrier_workspace = item_workspace(&kept[carrier_pos]).map(str::to_owned);
    let same_scope = |item: &QueuedMasterContinuation| {
        is_terminal_kind_continuation(item)
            && item.group_id.as_str() == carrier_group.as_str()
            && item_workspace(item) == carrier_workspace.as_deref()
    };
    // Keep a single child's completion and scatter as two deliveries.
    // Folding starts with multiple child reports.
    let child_reports = kept
        .iter()
        .filter(|item| item.reason == MasterContinuationReason::ChildCompleted && same_scope(item))
        .count()
        + state.continuations.pending_child_completed_count_for_scope(
            &session_id.to_string(),
            profile_id,
            carrier_group.as_str(),
            carrier_workspace.as_deref(),
        );
    if child_reports < 2 {
        return;
    }
    let extras = state.continuations.take_pending_terminal_for_scope(
        &session_id.to_string(),
        profile_id,
        carrier_group.as_str(),
        carrier_workspace.as_deref(),
        |item| {
            !state
                .pending_unpersisted_scatters
                .contains_key(item.dedupe_key.as_str())
        },
    );
    // Taking extras removes them from the scheduler. An aborted fold must
    // restore them without spending a redelivery attempt.
    let requeue_taken = |state: &mut AutonomyRuntimeState, items: Vec<QueuedMasterContinuation>| {
        for item in items {
            state.continuations.requeue_taken(item);
        }
    };
    let mut batch: Vec<QueuedMasterContinuation> = Vec::new();
    let mut others: Vec<QueuedMasterContinuation> = Vec::new();
    let mut primary_slot: Option<usize> = None;
    for item in kept.drain(..) {
        if same_scope(&item) {
            if primary_slot.is_none() {
                primary_slot = Some(others.len());
            }
            batch.push(item);
        } else {
            others.push(item);
        }
    }
    batch.extend(extras);
    let slot = primary_slot.unwrap_or(0);
    if batch.len() < 2 {
        let mut rest = batch;
        if let Some(only) = rest.pop() {
            others.insert(slot, only);
        }
        requeue_taken(state, rest);
        *kept = others;
        return;
    }
    // The latest scatter carries the current terminal roster. An older
    // carrier would present a superseded epoch to the master.
    let primary_idx = batch
        .iter()
        .enumerate()
        .filter(|(_, item)| item.reason == MasterContinuationReason::ScatterJoinComplete)
        .max_by_key(|(_, item)| item.sequence)
        .map(|(idx, _)| idx)
        .unwrap_or(0);
    let mut primary = batch.remove(primary_idx);
    let now = now_ms_u64();
    // Persist the fold generation with its payload. The event ID uses the
    // revision shared with status corrections.
    let generation: u64 = primary
        .metadata
        .get("coalesce_generation")
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0)
        .saturating_add(1);
    let original_metadata = primary.metadata.clone();
    // Preserve the latest correction separately because the bounded
    // display can omit both its control row and its child report.
    let correction_note = std::iter::once(&primary)
        .chain(batch.iter())
        .filter_map(|item| {
            item.metadata
                .get("coalesced_correction_note")
                .map(|note| (item.sequence, note))
        })
        .max_by_key(|(sequence, _)| *sequence)
        .map(|(_, note)| note.clone());
    if let Some(note) = correction_note {
        primary
            .metadata
            .insert("coalesced_correction_note".into(), note);
    }
    let mut lines = Vec::<CoalescedRow>::new();
    let mut inherited_lines = std::collections::HashMap::new();
    let mut counted_children = std::collections::HashSet::new();
    let mut omitted_children = 0usize;
    let mut omitted = 0usize;
    // Merge overlapping carriers by maximum row multiplicity so repeated
    // observations survive. Omitted rows have no identity left to match.
    let mut ids_truncated = false;
    let mut children_truncated = false;
    for item in std::iter::once(&primary).chain(batch.iter()) {
        let mut carrier_lines = std::collections::HashMap::new();
        for row in coalesced_rows(&item.metadata) {
            let key = (row.text.clone(), row.child);
            let count = carrier_lines.entry(key.clone()).or_insert(0usize);
            *count += 1;
            let inherited = inherited_lines.entry(key).or_insert(0usize);
            if *count > *inherited {
                *inherited = *count;
                lines.push(row);
            }
        }
        if let Some(ids) = item.metadata.get("coalesced_child_ids") {
            counted_children.extend(
                ids.split(',')
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned),
            );
        }
        omitted_children =
            omitted_children.saturating_add(coalesced_omitted_children(&item.metadata));
        omitted = omitted.saturating_add(
            item.metadata
                .get("omitted_summary_count")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(0),
        );
        ids_truncated |= item
            .metadata
            .get("coalesced_child_ids_truncated")
            .is_some_and(|v| v == "true");
        children_truncated |= item
            .metadata
            .get("coalesced_children_truncated")
            .is_some_and(|v| v == "true");
    }
    let mut rendered: usize = lines.iter().map(|row| row.text.len()).sum();
    let mut folded_keys = Vec::new();
    for item in &batch {
        match item.reason {
            MasterContinuationReason::ScatterJoinComplete => {
                let join_key = item.dedupe_key.as_str();
                let join_key_short = join_key.strip_prefix("scatter_join/").unwrap_or(join_key);
                lines.push(CoalescedRow {
                    text: format!("{join_key_short} [scatter_join joined] [group {group}] [workspace {workspace}]",
                        group = item.group_id.as_str(), workspace = item_workspace(item).unwrap_or("none")),
                    child: false,
                });
            }
            MasterContinuationReason::ChildCompleted => {
                let child = item
                    .child_agent_id
                    .as_ref()
                    .map(|id| id.as_str())
                    .unwrap_or_else(|| item.group_id.as_str());
                counted_children.insert(child.to_owned());
                let status = item
                    .metadata
                    .get("status")
                    .map(String::as_str)
                    .unwrap_or_default();
                let skeleton = format!(
                    "{child} [{reason} {status}] [group {group}] [workspace {workspace}]",
                    reason = master_continuation_reason_wire_name(&item.reason),
                    group = item.group_id.as_str(),
                    workspace = item_workspace(item).unwrap_or("none")
                );
                let summary: String = item
                    .metadata
                    .get("summary")
                    .map(|text| text.chars().take(COALESCED_CHILD_SUMMARY_CHARS).collect())
                    .unwrap_or_default();
                let text = if summary.is_empty() {
                    skeleton
                } else if rendered + skeleton.len() + 1 + summary.len()
                    <= COALESCED_CHILDREN_MAX_CHARS
                {
                    rendered += skeleton.len() + 1 + summary.len();
                    format!("{skeleton} {summary}")
                } else {
                    omitted += 1;
                    skeleton
                };
                lines.push(CoalescedRow { text, child: true });
            }
            _ => {}
        }
        folded_keys.push(item.dedupe_key.as_str().to_owned());
    }
    if ids_truncated {
        primary
            .metadata
            .insert("coalesced_child_ids_truncated".into(), "true".into());
    }
    if children_truncated {
        primary
            .metadata
            .insert("coalesced_children_truncated".into(), "true".into());
    }
    store_coalesced_rows(&mut primary.metadata, lines, omitted_children);
    store_coalesced_ids(&mut primary.metadata, counted_children);
    let folded = primary.metadata["coalesced_count"].clone();
    primary
        .metadata
        .insert("coalesce_generation".into(), generation.to_string());
    if omitted > 0 {
        primary
            .metadata
            .insert("omitted_summary_count".into(), omitted.to_string());
    } else {
        primary.metadata.remove("omitted_summary_count");
    }
    // Persist the merged carrier before tombstoning extras. If the write fails,
    // restore the original items while each still has its own durable record.
    if state.supervisor_store.is_some()
        && let Err(err) = persist_continuation_coalesced_checked(state, &primary)
    {
        tracing::warn!(
            ?err,
            session_key = %session_id.0,
            profile_id = %profile_id,
            carrier = %primary.dedupe_key.as_str(),
            folded,
            "coalesced-carrier persist failed; aborting the fold and delivering \
             the batch as-is (no extras were tombstoned)"
        );
        primary.metadata = original_metadata;
        others.insert(slot, primary);
        requeue_taken(state, batch);
        *kept = others;
        return;
    }
    for item in &batch {
        retire_scatter_retry(state, item);
    }
    retire_scatter_retry(state, &primary);
    if let Some(store) = state.supervisor_store.as_ref() {
        let result = format!("coalesced into {}", primary.dedupe_key.as_str());
        let entries: Vec<CoalescedTombstoneEntry> = folded_keys
            .iter()
            .map(|key| CoalescedTombstoneEntry {
                group_id: carrier_group.clone(),
                continuation_id: key.clone(),
                completed_at_ms: now,
                result: result.clone(),
                // Attempt zero retires the folded key across revisions once the
                // carrier owns its payload.
                attempt: 0,
            })
            .collect();
        if let Err(err) = store.record_continuations_coalesced(&entries) {
            tracing::warn!(
                ?err,
                session_key = %session_id.0,
                profile_id = %profile_id,
                carrier = %primary.dedupe_key.as_str(),
                count = entries.len(),
                "folded-extra tombstone batch failed; retrying the batch once \
                 (already-persisted entries dedup on replay)"
            );
            if let Err(err) = store.record_continuations_coalesced(&entries) {
                tracing::warn!(
                    ?err,
                    session_key = %session_id.0,
                    profile_id = %profile_id,
                    carrier = %primary.dedupe_key.as_str(),
                    count = entries.len(),
                    "folded-extra tombstone batch retry also failed; the extras may \
                     re-appear after a restart (safe direction — duplicate, not loss)"
                );
            }
        }
    }
    tracing::info!(
        session_key = %session_id.0,
        profile_id = %profile_id,
        carrier = %primary.dedupe_key.as_str(),
        folded,
        "coalesced terminal child continuations into one master re-entry"
    );
    // The carrier has left the queue. Stamp the delivered copy so its
    // lifecycle events match the revision now in storage.
    primary.persisted_attempt = primary.persisted_attempt.max(
        u32::try_from(
            state
                .continuation_revisions
                .get(primary.dedupe_key.as_str())
                .copied()
                .unwrap_or(0),
        )
        .unwrap_or(u32::MAX),
    );
    others.insert(slot, primary);
    *kept = others;
}

fn enqueue_agent_terminal_continuations(
    state: &mut AutonomyRuntimeState,
    agent: &AutonomyAgentRecord,
) {
    // A pending duplicate cannot recreate a missing durable write. Retry
    // outstanding writes when another child reports.
    retry_pending_unpersisted_scatters(state);
    // Closing a peer ends its lifetime. Its per-turn results already
    // reached the master through the peer round gate.
    let is_peer = agent.backend_kind == PEER_HANDOFF_BACKEND_KIND;
    if is_peer && matches!(agent.status.as_str(), "completed" | "closed") {
        persist_agent_terminal(state, agent);
        return;
    }
    let group_id = agent_continuation_group_id(agent);
    let child_key = child_completed_dedupe_key(&group_id, &agent.session_id.0, &agent.agent_id);
    let prior_mark = state.delivered_child_marks.get(&child_key).cloned();
    match &prior_mark {
        Some(mark) if mark.status == agent.status => {
            // The child and scatter persist independently. A delivered child
            // can still trigger recovery of a missing join.
            tracing::debug!(
                agent_id = %agent.agent_id,
                status = %agent.status,
                "child terminal mark already delivered; skipping only the \
                 ChildCompleted re-enqueue (scatter join still evaluated)"
            );
        }
        Some(_mark) => {
            // Corrections and folds share one event-ID namespace. Advance the mark
            // after enqueue and persistence so a failed correction remains retryable.
            let revision = next_continuation_attempt(state, &child_key);
            let mut child = build_child_terminal_request(agent, &group_id, &child_key);
            // A claimed carrier has left the queue. Recover its undelivered folded
            // siblings from the durable record for the same scope.
            let carrier_scope = |pending: &QueuedMasterContinuation| {
                pending.session_id.as_str() == agent.session_id.0.as_str()
                    && pending.profile_id.as_str() == agent.profile_id.as_str()
                    && matches!(
                        pending.reason,
                        MasterContinuationReason::ChildCompleted
                            | MasterContinuationReason::ScatterJoinComplete
                    )
                    && pending.group_id.as_str() == group_id.as_str()
                    && item_workspace(pending)
                        == agent.workspace_scope.as_ref().map(WorkspaceScope::key)
            };
            let mut carried_coalesced = state
                .continuations
                .pending_items()
                .find(|pending| {
                    pending.dedupe_key.as_str() == child_key
                        && carrier_scope(pending)
                        && pending.metadata.contains_key("coalesced_child_ids")
                })
                .map(|pending| pending.metadata.clone());
            if carried_coalesced.is_none()
                && let Some(store) = state.supervisor_store.as_ref()
            {
                let snapshot = store.load_state();
                match snapshot.and_then(|snapshot| {
                    durable_correction_carrier_metadata(&snapshot, agent, &group_id, &child_key)
                }) {
                    Ok(metadata) => carried_coalesced = metadata,
                    Err(err) => {
                        tracing::warn!(?err, agent_id = %agent.agent_id,
                                "deferring correction until its executing carrier metadata can be recovered");
                        return;
                    }
                }
            }
            if let Some(carried) = carried_coalesced {
                for key in COALESCED_METADATA_KEYS {
                    if let Some(value) = carried.get(*key) {
                        child = child.with_metadata(*key, value.clone());
                    }
                }
                let note = format!(
                    "carrier child {child_key} verdict corrected: {}",
                    agent.status
                );
                let mut rows = coalesced_rows(&carried);
                rows.push(CoalescedRow {
                    text: note.clone(),
                    child: false,
                });
                store_coalesced_rows(
                    &mut child.metadata,
                    rows,
                    coalesced_omitted_children(&carried),
                );
                let ids = carried
                    .get("coalesced_child_ids")
                    .into_iter()
                    .flat_map(|ids| {
                        ids.split(',')
                            .filter(|id| !id.is_empty())
                            .map(str::to_owned)
                    })
                    .collect();
                store_coalesced_ids(&mut child.metadata, ids);
                // A correction must remain visible even when its row does not fit.
                child = child.with_metadata("coalesced_correction_note", note);
            }
            let outcome = state.continuations.replace_pending_payload(child);
            let mut delivered = false;
            match &outcome {
                MasterContinuationEnqueueOutcome::Queued(continuation) => {
                    match persist_continuation_queued_with_attempt(state, continuation, revision) {
                        Ok(()) => delivered = true,
                        Err(err) => tracing::warn!(
                            ?err,
                            agent_id = %agent.agent_id,
                            status = %agent.status,
                            revision,
                            "terminal-status correction persisted failed; the mark \
                             stays at the old status so a later re-forward retries"
                        ),
                    }
                }
                MasterContinuationEnqueueOutcome::Duplicate { .. } => {
                    tracing::warn!(
                        agent_id = %agent.agent_id,
                        status = %agent.status,
                        revision,
                        "terminal-status correction collapsed as Duplicate after \
                         payload replacement; the mark stays at the old status"
                    );
                }
            }
            if delivered {
                let revision = u64::from(revision);
                state
                    .continuation_revisions
                    .insert(child_key.clone(), revision);
                state.delivered_child_marks.insert(
                    child_key.clone(),
                    DeliveredChildMark {
                        status: agent.status.clone(),
                        revision,
                        seeded_from_store: false,
                    },
                );
            }
            persist_agent_terminal(state, agent);
        }
        None => {
            // First delivery establishes the revision floor for later corrections.
            // Publish the mark only once its record is durable.
            let attempt = next_continuation_attempt(state, &child_key);
            let child = build_child_terminal_request(agent, &group_id, &child_key);
            let outcome = state.continuations.enqueue(child);
            let mut delivered = false;
            match &outcome {
                MasterContinuationEnqueueOutcome::Queued(continuation) => {
                    match persist_continuation_queued_with_attempt(state, continuation, attempt) {
                        Ok(()) => delivered = true,
                        Err(err) => tracing::warn!(
                            ?err,
                            agent_id = %agent.agent_id,
                            status = %agent.status,
                            "first-delivery terminal persist failed; the mark \
                             stays unset so a later re-forward retries"
                        ),
                    }
                }
                MasterContinuationEnqueueOutcome::Duplicate { .. } => {}
            }
            if delivered {
                state
                    .continuation_revisions
                    .insert(child_key.clone(), u64::from(attempt));
                state.delivered_child_marks.insert(
                    child_key.clone(),
                    DeliveredChildMark {
                        status: agent.status.clone(),
                        revision: u64::from(attempt),
                        seeded_from_store: false,
                    },
                );
            }
            persist_agent_terminal(state, agent);
        }
    }
    // Abnormal peer closure can produce a child diagnostic but never
    // counts toward a spawn join.
    if is_peer {
        return;
    }

    // The same wire session can serve different workspaces. Only members
    // of this roster count toward its join.
    let siblings = state
        .agents
        .values()
        .filter(|candidate| {
            candidate.session_id == agent.session_id
                && candidate.backend_kind != PEER_HANDOFF_BACKEND_KIND
                && candidate.profile_id == agent.profile_id
                && candidate.parent_agent_id == agent.parent_agent_id
                && candidate.workspace_scope == agent.workspace_scope
        })
        .collect::<Vec<_>>();
    // A singleton already delivers its result through its child notification.
    if siblings.len() < 2
        || !siblings
            .iter()
            .all(|candidate| is_agent_terminal_status(&candidate.status))
    {
        return;
    }
    // Identify a join by its admission epoch. Changes to summary metadata
    // or the reported count must not trigger another delivery.
    let group_id = agent_continuation_group_id(agent);
    let cwd_hash = scatter_scope_hash(agent.workspace_scope.as_ref());
    let join_group_key = scatter_cohort_key(group_id.as_str(), cwd_hash);
    let join_epoch = state
        .scatter_join_state
        .get(&join_group_key)
        .map(|join_state| join_state.join_epoch)
        .unwrap_or(0);
    let join_key = format!(
        "scatter_join/{group}/{session}/{profile}/{cwd_hash}/{epoch}",
        group = group_id.as_str(),
        session = agent.session_id.0,
        profile = agent.profile_id,
        cwd_hash = cwd_hash,
        epoch = join_epoch,
    );
    let already_joined = state
        .scatter_join_state
        .get(&join_group_key)
        .is_some_and(|join_state| join_state.last_joined_key.as_deref() == Some(join_key.as_str()))
        || state.delivered_scatter_marks.contains_key(&join_key);
    if already_joined {
        return;
    }
    // Live delivery and restore use the same checked write so both
    // establish the same durable proof.
    reconcile_missing_scatter(
        state,
        agent,
        group_id,
        join_group_key,
        join_key,
        join_epoch,
        siblings.len(),
    );
}

/// Publish join marks only after the scatter is durable. A failed write
/// must remain eligible for retry or restart reconciliation.
fn reconcile_missing_scatter(
    state: &mut AutonomyRuntimeState,
    agent: &AutonomyAgentRecord,
    group_id: String,
    join_group_key: String,
    join_key: String,
    join_epoch: u64,
    terminal_children: usize,
) {
    let scatter = MasterContinuationRequest::new(
        group_id,
        agent.session_id.to_string(),
        agent.profile_id.clone(),
        MasterContinuationReason::ScatterJoinComplete,
        SystemTime::now(),
    )
    .with_dedupe_key(join_key.clone())
    .with_metadata(
        "parent_agent_id",
        agent
            .parent_agent_id
            .clone()
            .unwrap_or_else(|| "master".to_owned()),
    )
    .with_metadata("terminal_children", terminal_children.to_string());
    let scatter = match agent.cwd.as_deref().filter(|value| !value.is_empty()) {
        Some(cwd) => scatter.with_metadata("workspace", cwd.to_owned()),
        None => scatter,
    };
    let scatter = match agent.workspace_scope.as_ref() {
        Some(scope) => scatter.with_metadata("workspace_scope", scope.key().to_owned()),
        None => scatter,
    };
    let scatter_outcome = state.continuations.enqueue(scatter);
    let continuation = match &scatter_outcome {
        MasterContinuationEnqueueOutcome::Queued(continuation) => continuation.clone(),
        MasterContinuationEnqueueOutcome::Duplicate { .. } => {
            persist_pending_scatter(state, &join_key, true);
            return;
        }
    };
    if state.supervisor_store.is_some() {
        // A stop can tombstone a key after its first write fails. Rebuilding
        // that key must still honor the tombstone.
        state
            .pending_unpersisted_scatters
            .insert(join_key.clone(), continuation);
        persist_pending_scatter(state, &join_key, false);
    } else {
        let attempt = next_continuation_attempt(state, &join_key);
        advance_scatter_marks_after_persist(state, &join_group_key, &join_key, join_epoch, attempt);
    }
}

fn advance_scatter_marks_after_persist(
    state: &mut AutonomyRuntimeState,
    join_group_key: &str,
    join_key: &str,
    join_epoch: u64,
    attempt: u32,
) {
    state
        .continuation_revisions
        .insert(join_key.to_owned(), u64::from(attempt));
    let proof_key = scatter_proof_key(
        join_key,
        join_group_key
            .rsplit_once('#')
            .and_then(|(_, hash)| hash.parse().ok())
            .unwrap_or_else(|| cwd_hash_from_join_key(join_key)),
    );
    let join_state = state
        .scatter_join_state
        .entry(join_group_key.to_owned())
        .or_default();
    // An older pending write can finish after the cohort advances. Keep
    // the newest epoch paired with its own proof key.
    if join_epoch >= join_state.join_epoch {
        join_state.join_epoch = join_epoch;
        join_state.last_joined_key = Some(proof_key.clone());
    }
    // A durable child notification alone cannot establish that its scatter
    // was written.
    state
        .delivered_scatter_marks
        .insert(proof_key, "joined".to_owned());
}

/// Reconcile after restoring the roster, delivery marks and pending
/// queue so replayed joins deduplicate against rebuilt ones.
fn reconcile_missing_scatters_on_restore(state: &mut AutonomyRuntimeState) {
    if state.supervisor_store.is_none() {
        return;
    }
    // Match the live sibling scope and visit cohorts in sorted order so
    // repeated boots reproduce delivery order.
    type ScatterCohortKey = (String, String, String, Option<String>, Option<String>);
    let mut cohorts: std::collections::BTreeMap<ScatterCohortKey, Vec<AutonomyAgentRecord>> =
        std::collections::BTreeMap::new();
    for agent in state.agents.values() {
        let group_id = agent_continuation_group_id(agent);
        if !group_id.starts_with("agent-group:") || agent.backend_kind == PEER_HANDOFF_BACKEND_KIND
        {
            continue;
        }
        cohorts
            .entry((
                group_id,
                agent.session_id.0.clone(),
                agent.profile_id.clone(),
                agent
                    .workspace_scope
                    .as_ref()
                    .map(|scope| scope.key().to_owned()),
                agent.parent_agent_id.clone(),
            ))
            .or_default()
            .push(agent.clone());
    }
    for ((group_id, _session, _profile, _cwd, _parent), siblings) in cohorts {
        if siblings.len() < 2
            || !siblings
                .iter()
                .all(|candidate| is_agent_terminal_status(&candidate.status))
        {
            continue;
        }
        let Some(agent) = siblings.first().cloned() else {
            continue;
        };
        let cwd_hash = scatter_scope_hash(agent.workspace_scope.as_ref());
        // Each workspace in a shared group must rebuild with its own epoch.
        let join_group_key = scatter_cohort_key(group_id.as_str(), cwd_hash);
        let join_epoch = state
            .scatter_join_state
            .get(&join_group_key)
            .map(|join_state| join_state.join_epoch)
            .unwrap_or(0);
        let join_key = format!(
            "scatter_join/{group}/{session}/{profile}/{cwd_hash}/{epoch}",
            group = group_id.as_str(),
            session = agent.session_id.0,
            profile = agent.profile_id,
            cwd_hash = cwd_hash,
            epoch = join_epoch,
        );
        let already_joined =
            state
                .scatter_join_state
                .get(&join_group_key)
                .is_some_and(|join_state| {
                    join_state.last_joined_key.as_deref() == Some(join_key.as_str())
                })
                || state.delivered_scatter_marks.contains_key(&join_key);
        if already_joined {
            continue;
        }
        reconcile_missing_scatter(
            state,
            &agent,
            group_id,
            join_group_key,
            join_key,
            join_epoch,
            siblings.len(),
        );
    }
}

/// The scheduler owns delivery. A failed-write entry applies only to
/// the same queued item.
fn retire_scatter_retry(state: &mut AutonomyRuntimeState, item: &QueuedMasterContinuation) {
    if state
        .pending_unpersisted_scatters
        .get(item.dedupe_key.as_str())
        .is_some_and(|retry| retry.id == item.id)
    {
        state
            .pending_unpersisted_scatters
            .remove(item.dedupe_key.as_str());
    }
}

fn cancel_pending_continuation(
    state: &mut AutonomyRuntimeState,
    key: &MasterContinuationDedupeKey,
) -> Option<QueuedMasterContinuation> {
    state.pending_unpersisted_scatters.remove(key.as_str());
    state.continuations.cancel(key)
}

fn retry_pending_unpersisted_scatters(state: &mut AutonomyRuntimeState) {
    let mut keys: Vec<_> = state.pending_unpersisted_scatters.keys().cloned().collect();
    keys.sort();
    for key in keys {
        persist_pending_scatter(state, &key, true);
    }
}

fn persist_pending_scatter(state: &mut AutonomyRuntimeState, join_key: &str, _is_retry: bool) {
    let Some(retry) = state.pending_unpersisted_scatters.get(join_key) else {
        return;
    };
    let key = retry.dedupe_key.clone();
    let Some(item) = state
        .continuations
        .pending_item(&key)
        .filter(|item| {
            item.id == retry.id && item.reason == MasterContinuationReason::ScatterJoinComplete
        })
        .cloned()
    else {
        state.pending_unpersisted_scatters.remove(join_key);
        return;
    };
    let Some(store) = state.supervisor_store.as_ref() else {
        return;
    };
    let attempt = next_continuation_attempt(state, join_key);
    let outcome = store
        .record_continuation_queued_if_not_completed(queued_continuation_record(&item, attempt));
    let hash = scatter_cwd_hash(&item_workspace(&item).map(str::to_owned));
    let cohort = scatter_cohort_key(item.group_id.as_str(), hash);
    let epoch = join_key
        .rsplit('/')
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    match outcome {
        Ok(ContinuationQueueOutcome::Written(_)) => {
            state.continuations.stamp_persisted_attempt(&key, attempt);
            advance_scatter_marks_after_persist(state, &cohort, join_key, epoch, attempt);
            retire_scatter_retry(state, &item);
        }
        Ok(ContinuationQueueOutcome::AlreadyCompleted(record)) => {
            cancel_pending_continuation(state, &key);
            let revision = state
                .continuation_revisions
                .entry(join_key.to_owned())
                .or_default();
            *revision = (*revision).max(u64::from(record.attempt));
            let proof = scatter_proof_key(join_key, hash);
            state
                .delivered_scatter_marks
                .insert(proof.clone(), "joined".into());
            let joined = state.scatter_join_state.entry(cohort).or_default();
            if epoch >= joined.join_epoch {
                joined.join_epoch = epoch;
                joined.last_joined_key = Some(proof);
            }
        }
        Err(error) => {
            tracing::warn!(%error, join_key, "scatter retry failed; retaining pending ownership until storage recovers");
        }
    }
}

fn background_task_session_id(task: &octos_agent::BackgroundTask) -> Option<SessionKey> {
    task.session_key
        .as_deref()
        .or(task.parent_session_key.as_deref())
        .or(task.child_session_key.as_deref())
        .filter(|value| !value.is_empty())
        .map(|value| SessionKey(value.to_owned()))
}

fn background_task_agent_id(task: &octos_agent::BackgroundTask) -> String {
    task.child_session_key
        .as_deref()
        .filter(|value| !value.is_empty())
        .map(|value| {
            format!(
                "task-{}",
                value
                    .chars()
                    .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
                    .collect::<String>()
            )
        })
        .unwrap_or_else(|| format!("task-{}", task.id))
}

fn background_task_agent_status(task: &octos_agent::BackgroundTask) -> String {
    match &task.status {
        octos_agent::TaskStatus::Spawned | octos_agent::TaskStatus::Running => "running",
        octos_agent::TaskStatus::Completed => "completed",
        octos_agent::TaskStatus::Failed => "failed",
        octos_agent::TaskStatus::Cancelled => "interrupted",
        // A parked task is awaiting reattachment and has no verdict.
        octos_agent::TaskStatus::Parked => "parked",
    }
    .to_owned()
}

fn background_task_backend_kind(task: &octos_agent::BackgroundTask) -> String {
    // Peers also receive child session keys. Their tool identity
    // distinguishes lifetime records from spawned turns.
    if task.tool_name == "peer_handoff" {
        PEER_HANDOFF_BACKEND_KIND.to_owned()
    } else if task.child_session_key.is_some() {
        "spawn_child_session".to_owned()
    } else {
        format!("task_supervisor:{}", task.tool_name)
    }
}

fn background_task_nickname(task: &octos_agent::BackgroundTask) -> String {
    let phase = task
        .runtime_detail
        .as_deref()
        .and_then(|detail| serde_json::from_str::<Value>(detail).ok())
        .and_then(|detail| {
            detail
                .get("workflow_kind")
                .and_then(Value::as_str)
                .or_else(|| detail.get("current_phase").and_then(Value::as_str))
                .map(str::to_owned)
        });
    match phase {
        Some(phase) if !phase.is_empty() => format!("{} {}", task.tool_name, phase),
        _ => task.tool_name.clone(),
    }
}

fn background_task_last_task(task: &octos_agent::BackgroundTask) -> Option<String> {
    if let Some(error) = task.error.as_deref().filter(|error| !error.is_empty()) {
        return Some(error.chars().take(1200).collect());
    }
    if let Some(message) = task
        .runtime_detail
        .as_deref()
        .and_then(|detail| serde_json::from_str::<Value>(detail).ok())
        .and_then(|detail| {
            detail
                .get("progress_message")
                .and_then(Value::as_str)
                .or_else(|| detail.get("current_phase").and_then(Value::as_str))
                .map(str::to_owned)
        })
        .filter(|message| !message.is_empty())
    {
        return Some(message.chars().take(1200).collect());
    }
    if !task.output_files.is_empty() {
        return Some(format!(
            "{} completed with {} output file(s)",
            task.tool_name,
            task.output_files.len()
        ));
    }
    Some(format!("{} {}", task.tool_name, task.status.as_str()))
}

fn background_task_workspace(
    task: &octos_agent::BackgroundTask,
) -> std::io::Result<(Option<String>, Option<WorkspaceScope>)> {
    let scope = match task
        .workspace_root
        .as_deref()
        .filter(|value| !value.is_empty())
    {
        Some(stamp) if task.tool_name == "peer_handoff" => WorkspaceScope::from_peer_stamp(stamp)?,
        Some(root) => WorkspaceScope::from_argument(root)?,
        None => task
            .output_files
            .first()
            .and_then(|path| Path::new(path).parent())
            .and_then(WorkspaceScope::from_path),
    };
    Ok((scope.as_ref().map(WorkspaceScope::display_path), scope))
}

fn background_task_artifacts(task: &octos_agent::BackgroundTask) -> Vec<AgentArtifactRecord> {
    task.output_files
        .iter()
        .enumerate()
        .map(|(index, path)| {
            let title = Path::new(path)
                .file_name()
                .and_then(|name| name.to_str())
                .filter(|name| !name.is_empty())
                .unwrap_or(path)
                .to_owned();
            AgentArtifactRecord {
                id: format!("output-{:02}", index + 1),
                title,
                kind: "file".to_owned(),
                status: "ready".to_owned(),
                path: Some(path.clone()),
                content: None,
            }
        })
        .collect()
}

fn agent_persist_error(agent: &AutonomyAgentRecord, error: std::io::Error) -> RpcError {
    tracing::warn!(agent_id = %agent.agent_id, session = %agent.session_id,
        profile = %agent.profile_id, %error, "agent admission/child snapshot persist failed; publication blocked");
    autonomy_error(
        kinds::AGENT_CONTROL_UNAVAILABLE,
        format!("agent admission/child snapshot persist failed: {error}"),
        Some(&agent.session_id),
        Some(&agent.profile_id),
        Some(("agent_id", agent.agent_id.as_str())),
        true,
    )
}

fn persist_agent_admission(
    state: &AutonomyRuntimeState,
    agent: &AutonomyAgentRecord,
    cohort: Option<CohortEpochAdmission>,
) -> std::io::Result<()> {
    let Some(store) = state.supervisor_store.as_ref() else {
        return Ok(());
    };
    let group_id = agent_continuation_group_id(agent);
    let observed_at_ms = now_ms_u64();
    let mut group = SupervisedGroupRecord::new(group_id.clone(), observed_at_ms);
    group.parent_session_id = Some(agent.session_id.to_string());
    group.objective = agent.last_task.clone();
    let mut child = ChildAgentRecord::new(group_id, agent.agent_id.clone(), observed_at_ms);
    child.label = Some(agent.nickname.clone());
    child.profile_id = Some(agent.profile_id.clone());
    child.task = agent.last_task.clone();
    child.workspace_path = agent.cwd.clone();
    child.metadata = supervisor_metadata_for_agent(agent);
    child.terminal = match agent.status.as_str() {
        "completed" => Some(TerminalState::completed(
            observed_at_ms,
            agent.last_task.clone(),
        )),
        "failed" => Some(TerminalState::failed(
            observed_at_ms,
            None,
            agent.last_task.clone(),
        )),
        "interrupted" | "closed" => Some(TerminalState::cancelled(
            observed_at_ms,
            agent.last_task.clone(),
        )),
        _ => None,
    };
    child.status = match agent.status.as_str() {
        "completed" => ChildStatus::Completed,
        "failed" => ChildStatus::Failed,
        "interrupted" | "closed" => ChildStatus::Cancelled,
        _ => ChildStatus::Running,
    };
    store.record_agent_admitted(group, child, cohort)?;
    Ok(())
}

fn persist_agent_started(
    state: &AutonomyRuntimeState,
    agent: &AutonomyAgentRecord,
) -> std::io::Result<()> {
    persist_agent_admission(state, agent, None)
}

fn persist_agent_terminal(state: &AutonomyRuntimeState, agent: &AutonomyAgentRecord) {
    if let Err(error) = persist_agent_started(state, agent) {
        tracing::warn!(agent_id = %agent.agent_id, %error, "terminal child snapshot persist failed");
    }
}

fn persist_agent_heartbeat(
    state: &AutonomyRuntimeState,
    agent: &AutonomyAgentRecord,
    ping_id: Option<String>,
    state_label: Option<String>,
    message: Option<String>,
    progress_percent: Option<u8>,
) {
    let Some(store) = state.supervisor_store.as_ref() else {
        return;
    };
    if let Err(error) = persist_agent_started(state, agent) {
        tracing::warn!(agent_id = %agent.agent_id, %error, "heartbeat child snapshot persist failed");
        return;
    }
    let group_id = agent_continuation_group_id(agent);
    let mut metadata = SupervisorMetadata::new();
    metadata.insert("backend_kind".into(), json!(agent.backend_kind));
    let _ = store.record_heartbeat(HeartbeatPing {
        group_id,
        child_id: agent.agent_id.clone(),
        ping_id,
        observed_at_ms: now_ms_u64(),
        state: state_label,
        message,
        progress_percent,
        metadata,
    });
}

fn persist_agent_artifacts(state: &AutonomyRuntimeState, agent: &AutonomyAgentRecord) {
    let Some(store) = state.supervisor_store.as_ref() else {
        return;
    };
    let group_id = agent_continuation_group_id(agent);
    for artifact in &agent.artifacts {
        let Some(path) = artifact.path.clone() else {
            continue;
        };
        let _ = store.record_artifact_updated(SupervisorArtifactRecord {
            group_id: group_id.clone(),
            child_id: Some(agent.agent_id.clone()),
            artifact_id: artifact.id.clone(),
            kind: artifact.kind.clone(),
            path,
            display_name: Some(artifact.title.clone()),
            version: now_ms_u64(),
            updated_at_ms: now_ms_u64(),
            sha256: None,
            bytes: artifact
                .content
                .as_ref()
                .and_then(|content| content.len().try_into().ok()),
            metadata: SupervisorMetadata::new(),
        });
    }
}

/// Folds and status corrections share a continuation's event-ID
/// namespace and must allocate attempts from one revision counter.
fn next_continuation_attempt(state: &AutonomyRuntimeState, dedupe_key: &str) -> u32 {
    state
        .continuation_revisions
        .get(dedupe_key)
        .copied()
        .unwrap_or(0)
        .saturating_add(1)
        .min(u64::from(u32::MAX)) as u32
}

fn persist_continuation_queued(
    state: &mut AutonomyRuntimeState,
    continuation: &QueuedMasterContinuation,
) {
    let _ = persist_continuation_queued_checked(state, continuation);
}

/// Replay of a first enqueue must reproduce attempt one so its event
/// deduplicates. Only a superseding payload takes a new attempt.
fn persist_continuation_queued_checked(
    state: &mut AutonomyRuntimeState,
    continuation: &QueuedMasterContinuation,
) -> std::io::Result<()> {
    let result = persist_continuation_queued_with_attempt(state, continuation, 1);
    if result.is_ok() {
        let revision = state
            .continuation_revisions
            .entry(continuation.dedupe_key.as_str().to_owned())
            .or_insert(0);
        *revision = (*revision).max(1);
    }
    result
}

/// Persist the merged carrier before retiring its extras. Each fold
/// needs a fresh attempt so replay retains the newest payload.
fn persist_continuation_coalesced_checked(
    state: &mut AutonomyRuntimeState,
    carrier: &QueuedMasterContinuation,
) -> std::io::Result<()> {
    let attempt = next_continuation_attempt(state, carrier.dedupe_key.as_str());
    let result = persist_continuation_queued_with_attempt(state, carrier, attempt);
    if result.is_ok() {
        // The carrier has already left the queue. Its caller needs this
        // revision to stamp the local copy before delivery.
        state
            .continuation_revisions
            .insert(carrier.dedupe_key.as_str().to_owned(), u64::from(attempt));
    }
    result
}

fn persist_continuation_queued_with_attempt(
    state: &mut AutonomyRuntimeState,
    continuation: &QueuedMasterContinuation,
    attempt: u32,
) -> std::io::Result<()> {
    let Some(store) = state.supervisor_store.as_ref() else {
        return Ok(());
    };
    // Lifecycle events for superseded attempts are ignored. Carry the
    // store attempt on the queued item through drain.
    if attempt > 0 {
        state
            .continuations
            .stamp_persisted_attempt(&continuation.dedupe_key, attempt);
    }
    store
        .record_continuation_queued(queued_continuation_record(continuation, attempt))
        .map(|_| ())
}

fn queued_continuation_record(
    continuation: &QueuedMasterContinuation,
    attempt: u32,
) -> PendingContinuationRecord {
    let mut metadata = SupervisorMetadata::new();
    meta!(
        metadata,
        "session_id" => continuation.session_id.as_str(),
        "profile_id" => continuation.profile_id.as_str(),
        "reason" => master_continuation_reason_wire_name(&continuation.reason),
        "dedupe_key" => continuation.dedupe_key.as_str(),
        "priority" => continuation.priority.rank(),
    );
    if let Some(goal_id) = continuation.goal_id.as_ref() {
        metadata.insert("goal_id".into(), json!(goal_id.as_str()));
    }
    if let Some(loop_id) = continuation.loop_id.as_ref() {
        metadata.insert("loop_id".into(), json!(loop_id.as_str()));
    }
    for (key, value) in &continuation.metadata {
        metadata.insert(format!("payload:{key}"), json!(value));
    }
    PendingContinuationRecord {
        group_id: continuation.group_id.as_str().to_owned(),
        continuation_id: continuation.dedupe_key.as_str().to_owned(),
        child_id: continuation
            .child_agent_id
            .as_ref()
            .map(|child_id| child_id.as_str().to_owned()),
        prompt: None,
        status: ContinuationStatus::Queued,
        queued_at_ms: now_ms_u64(),
        started_at_ms: None,
        completed_at_ms: None,
        result: None,
        attempt,
        metadata,
    }
}

/// Tombstone the old wire's injection when moving it. A failed tombstone
/// leaves a replayable entry subject to the wire freshness check.
fn retire_old_peer_injection(
    state: &mut AutonomyRuntimeState,
    old_key: &MasterContinuationDedupeKey,
    reason: &str,
) {
    cancel_pending_continuation(state, old_key);
    if let Some(store) = state.supervisor_store.as_ref() {
        if let Err(err) = store.record_continuation_completed(
            PEER_SEND_INPUT_GROUP,
            old_key.as_str(),
            now_ms_u64(),
            Some(reason.to_owned()),
            0,
        ) {
            tracing::error!(
                ?err,
                key = old_key.as_str(),
                "peer_send_input old-record tombstone write failed"
            );
        }
    }
}

/// Order restored scatters by admission epoch. A missing or unreadable
/// epoch sorts with the oldest records.
fn restart_reenqueue_join_epoch(continuation: &PendingContinuationRecord) -> u64 {
    if supervisor_metadata_str(&continuation.metadata, "reason") != Some("scatter_join_complete") {
        return 0;
    }
    continuation
        .continuation_id
        .rsplit('/')
        .next()
        .and_then(|segment| segment.parse::<u64>().ok())
        .unwrap_or(0)
}

fn master_continuation_request_from_persisted(
    continuation: &PendingContinuationRecord,
) -> Option<MasterContinuationRequest> {
    let session_id = supervisor_metadata_str(&continuation.metadata, "session_id")?;
    let profile_id = supervisor_metadata_str(&continuation.metadata, "profile_id")?;
    let reason = master_continuation_reason_from_wire_name(supervisor_metadata_str(
        &continuation.metadata,
        "reason",
    )?)?;
    let dedupe_key = supervisor_metadata_str(&continuation.metadata, "dedupe_key")
        .unwrap_or(&continuation.continuation_id);
    // Bind goals using the original enqueue time. On overflow, the epoch
    // keeps an old item from binding to a newer goal.
    let restored_created_at = SystemTime::UNIX_EPOCH
        .checked_add(std::time::Duration::from_millis(continuation.queued_at_ms))
        .unwrap_or_else(|| {
            tracing::debug!(
                queued_at_ms = continuation.queued_at_ms,
                "restored continuation timestamp overflows SystemTime; clamping \
                 to UNIX_EPOCH (item will classify stale)"
            );
            SystemTime::UNIX_EPOCH
        });
    let mut request = MasterContinuationRequest::new(
        continuation.group_id.clone(),
        session_id.to_owned(),
        profile_id.to_owned(),
        reason,
        restored_created_at,
    )
    .with_dedupe_key(dedupe_key.to_owned());
    if let Some(child_id) = continuation.child_id.clone() {
        request = request.with_child_agent_id(child_id);
    }
    if let Some(goal_id) = supervisor_metadata_str(&continuation.metadata, "goal_id") {
        request = request.with_goal_id(goal_id.to_owned());
    }
    if let Some(loop_id) = supervisor_metadata_str(&continuation.metadata, "loop_id") {
        request = request.with_loop_id(loop_id.to_owned());
    }
    for (key, value) in &continuation.metadata {
        let Some(payload_key) = key.strip_prefix("payload:") else {
            continue;
        };
        if let Some(value) = value.as_str() {
            request = request.with_metadata(payload_key.to_owned(), value.to_owned());
        }
    }
    Some(request)
}

fn restore_runtime_from_supervisor_state(
    state: &mut AutonomyRuntimeState,
    supervisor_state: &SupervisorState,
    workspace_compat: &WorkspaceCompat,
) {
    restore_autonomy_records_from_supervisor_state(state, supervisor_state);
    restore_agents_from_supervisor_state(state, supervisor_state, workspace_compat);
}

fn restore_autonomy_records_from_supervisor_state(
    state: &mut AutonomyRuntimeState,
    supervisor_state: &SupervisorState,
) {
    for group in supervisor_state.groups.values() {
        match supervisor_metadata_str(&group.metadata, AUTONOMY_RECORD_KIND) {
            Some(AUTONOMY_RECORD_GOAL) => restore_goal_from_group(state, group),
            Some(AUTONOMY_RECORD_LOOP) => restore_loop_from_group(state, group),
            Some(AUTONOMY_RECORD_MONITOR) => restore_monitor_from_group(state, group),
            _ => {}
        }
    }
}

/// Restore the change baseline before re-arming the monitor so its
/// first poll can detect changes across downtime.
/// Typed reads over a supervisor metadata bag, with the defaults restore uses.
struct MetaReader<'a>(&'a SupervisorMetadata);

impl<'a> MetaReader<'a> {
    fn str(&self, key: &str) -> Option<&'a str> {
        supervisor_metadata_str(self.0, key)
    }
    fn string(&self, key: &str) -> Option<String> {
        self.str(key).map(str::to_owned)
    }
    fn string_or(&self, key: &str, default: &str) -> String {
        self.str(key).unwrap_or(default).to_owned()
    }
    fn u64(&self, key: &str) -> Option<u64> {
        supervisor_metadata_u64(self.0, key)
    }
    fn i64(&self, key: &str) -> Option<i64> {
        supervisor_metadata_i64(self.0, key)
    }
    fn bool(&self, key: &str) -> Option<bool> {
        supervisor_metadata_bool(self.0, key)
    }
    fn u32_or(&self, key: &str, default: u32) -> u32 {
        self.u64(key)
            .unwrap_or(u64::from(default))
            .min(u64::from(u32::MAX)) as u32
    }
    /// Millisecond timestamp, falling back to a group timestamp.
    fn ms_or(&self, key: &str, fallback: u64) -> i64 {
        self.i64(key)
            .unwrap_or(fallback.try_into().unwrap_or(i64::MAX))
    }
}

fn restore_monitor_from_group(state: &mut AutonomyRuntimeState, group: &SupervisedGroupRecord) {
    let md = MetaReader(&group.metadata);
    let (Some(session_id), Some(profile_id), Some(monitor_id)) = (
        md.str("session_id"),
        md.str("profile_id"),
        md.str("monitor_id"),
    ) else {
        return;
    };
    let argv: Vec<String> = group
        .metadata
        .get("argv")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if argv.is_empty() {
        return;
    }
    use crate::autonomy::monitor_runtime::{
        MONITOR_DEFAULT_BATCH_MS, MONITOR_DEFAULT_MAX_EVENTS_PER_HOUR,
    };
    let record = AutonomyMonitorRecord {
        monitor_id: monitor_id.to_owned(),
        session_id: SessionKey(session_id.to_owned()),
        profile_id: profile_id.to_owned(),
        name: md.string_or("name", monitor_id),
        argv,
        filter_regex: md.string("filter_regex"),
        mode: md.string_or("mode", "poll"),
        interval_seconds: md.u64("interval_seconds"),
        batch_ms: md.u32_or("batch_ms", MONITOR_DEFAULT_BATCH_MS),
        max_events_per_hour: md.u32_or("max_events_per_hour", MONITOR_DEFAULT_MAX_EVENTS_PER_HOUR),
        persistent: md.bool("persistent").unwrap_or(false),
        status: md.string_or("status", "paused"),
        pause_reason: md.string("pause_reason"),
        goal_id: md.string("goal_id"),
        cwd: md.string("cwd"),
        data_dir: md.string("data_dir"),
        last_emit_hash: md.string("last_emit_hash"),
        rate_window_start_ms: md.i64("rate_window_start_ms").unwrap_or(0),
        rate_window_count: md.u32_or("rate_window_count", 0),
        last_fired_at_ms: md.i64("last_fired_at_ms"),
        fires_used: md.u32_or("fires_used", 0),
        expires_at_ms: md.i64("expires_at_ms"),
        created_at_ms: md.ms_or("created_at_ms", group.created_at_ms),
        updated_at_ms: md.ms_or("updated_at_ms", group.updated_at_ms),
    };
    state.next_monitor_seq = state
        .next_monitor_seq
        .max(sequence_suffix(&record.monitor_id));
    state.monitors.insert(record.monitor_id.clone(), record);
}

fn restore_goal_from_group(state: &mut AutonomyRuntimeState, group: &SupervisedGroupRecord) {
    let md = MetaReader(&group.metadata);
    let Some(session_id) = md.str("session_id") else {
        return;
    };
    let session_id = SessionKey(session_id.to_owned());
    if md.bool(AUTONOMY_GOAL_CLEARED).unwrap_or(false) {
        // Cleared goals still occupy IDs in durable ledgers. Count them before
        // the early return to prevent ID reuse.
        if let Some(goal_id) = md.str("goal_id") {
            state.next_goal_seq = state.next_goal_seq.max(sequence_suffix(goal_id));
        }
        state.goals.remove(&session_id);
        return;
    }
    let (Some(profile_id), Some(goal_id)) = (md.str("profile_id"), md.str("goal_id")) else {
        return;
    };
    let restored_tokens = md.u64("tokens_used").unwrap_or(0);
    let restored_time = md.u64("time_used_seconds").unwrap_or(0);
    // Detached writes can outlive rehydration. Preserve additive ownership
    // and monotonic totals only for the same goal incarnation.
    let (tokens_used, time_used_seconds, ledger_additive_tokens, ledger_additive_time_seconds) =
        state
            .goals
            .get(&session_id)
            .filter(|previous| previous.goal_id == goal_id)
            .map(|previous| {
                (
                    restored_tokens.max(previous.tokens_used),
                    restored_time.max(previous.time_used_seconds),
                    previous.ledger_additive_tokens,
                    previous.ledger_additive_time_seconds,
                )
            })
            .unwrap_or((restored_tokens, restored_time, 0, 0));
    let goal = AutonomyGoalRecord {
        profile_id: profile_id.to_owned(),
        goal_id: goal_id.to_owned(),
        no_progress_turns: 0,
        objective: md.string_or("objective", ""),
        status: md.string_or("status", "paused"),
        token_budget: md.u64("token_budget").unwrap_or(GOAL_DEFAULT_TOKEN_BUDGET),
        tokens_used,
        time_used_seconds,
        ledger_additive_tokens,
        ledger_additive_time_seconds,
        created_at_ms: md.ms_or("created_at_ms", group.created_at_ms),
        updated_at_ms: md.ms_or("updated_at_ms", group.updated_at_ms),
        continuations_used: md.u32_or("continuations_used", 0),
        last_continued_at_ms: md.i64("last_continued_at_ms").unwrap_or(0),
        rate_window_start_ms: md.i64("rate_window_start_ms").unwrap_or(0),
        rate_window_count: md.u32_or("rate_window_count", 0),
        wrap_up_emitted: md.bool("wrap_up_emitted").unwrap_or(false),
        consecutive_failed_turns: md.u32_or("consecutive_failed_turns", 0),
        fleet_id: md.string("fleet_id"),
        controller_workspace_root: md.string("controller_workspace_root"),
        controller_workspace_has_runtime_hint: md.bool("controller_workspace_has_runtime_hint"),
        revision: md.u64("revision").unwrap_or(0),
        wrap_up_generation: md.u32_or("wrap_up_generation", 0),
    };
    state.next_goal_seq = state.next_goal_seq.max(sequence_suffix(&goal.goal_id));
    state.goals.insert(session_id, goal);
}

fn restore_loop_from_group(state: &mut AutonomyRuntimeState, group: &SupervisedGroupRecord) {
    let md = MetaReader(&group.metadata);
    let (Some(session_id), Some(profile_id), Some(loop_id)) = (
        md.str("session_id"),
        md.str("profile_id"),
        md.str("loop_id"),
    ) else {
        return;
    };
    let loop_record = AutonomyLoopRecord {
        loop_id: loop_id.to_owned(),
        session_id: SessionKey(session_id.to_owned()),
        profile_id: profile_id.to_owned(),
        prompt: md.string_or("prompt", ""),
        mode: md.string_or("mode", "self_paced"),
        interval_seconds: md.u64("interval_seconds"),
        status: md.string_or("status", "paused"),
        next_run_at_ms: md.i64("next_run_at_ms"),
        last_run_at_ms: md.i64("last_run_at_ms"),
        expires_at_ms: md.ms_or("expires_at_ms", group.updated_at_ms),
        created_at_ms: md.ms_or("created_at_ms", group.created_at_ms),
        updated_at_ms: md.ms_or("updated_at_ms", group.updated_at_ms),
        fires_used: md.u32_or("fires_used", 0),
    };
    state.next_loop_seq = state
        .next_loop_seq
        .max(sequence_suffix(&loop_record.loop_id));
    state.loops.insert(loop_record.loop_id.clone(), loop_record);
}

fn restore_agents_from_supervisor_state(
    state: &mut AutonomyRuntimeState,
    supervisor_state: &SupervisorState,
    workspace_compat: &WorkspaceCompat,
) {
    for child in supervisor_state.children.values() {
        let Some((session_id, profile_id)) =
            restored_agent_scope(child, supervisor_state.groups.get(&child.group_id))
        else {
            continue;
        };
        let artifacts = supervisor_state
            .artifacts
            .values()
            .filter(|artifact| {
                artifact.group_id == child.group_id
                    && artifact.child_id.as_deref() == Some(child.child_id.as_str())
            })
            .map(restored_agent_artifact)
            .collect::<Vec<_>>();
        let status = restored_agent_status(child);
        let updated_at_ms = child.updated_at_ms.try_into().unwrap_or(i64::MAX);
        let created_at_ms = child.started_at_ms.try_into().unwrap_or(i64::MAX);
        let agent = AutonomyAgentRecord {
            agent_id: child.child_id.clone(),
            parent_agent_id: supervisor_metadata_str(&child.metadata, "parent_agent_id")
                .map(str::to_owned),
            session_id,
            task_id: None,
            path: supervisor_metadata_str(&child.metadata, "path")
                .map(str::to_owned)
                .unwrap_or_else(|| format!("{}/{}", child.group_id, child.child_id)),
            role: supervisor_metadata_str(&child.metadata, "role")
                .unwrap_or("worker")
                .to_owned(),
            nickname: child
                .label
                .clone()
                .or_else(|| supervisor_metadata_str(&child.metadata, "nickname").map(str::to_owned))
                .unwrap_or_else(|| child.child_id.clone()),
            // Peer provenance preserves lifetime identity even when a child
            // session key is present, keeping peers out of scatter rosters.
            backend_kind: if legacy_peer_workspace_provenance(child) {
                PEER_HANDOFF_BACKEND_KIND.to_owned()
            } else {
                supervisor_metadata_str(&child.metadata, "backend_kind")
                    .unwrap_or("restored")
                    .to_owned()
            },
            status,
            last_task: restored_agent_last_task(child),
            cwd: workspace_compat
                .children
                .get(&format!("{}/{}", child.group_id, child.child_id))
                .and_then(|scope| scope.as_ref())
                .map(WorkspaceScope::display_path),
            workspace_scope: workspace_compat
                .children
                .get(&format!("{}/{}", child.group_id, child.child_id))
                .cloned()
                .flatten(),
            profile_id,
            output: restored_agent_output(child),
            artifacts,
            created_at_ms,
            updated_at_ms,
            context_contract: None,
            restored: true,
        };
        // Restoring a roster member repeats an existing admission. Only a
        // newly admitted child can advance the join epoch.
        state.agents.insert(agent.agent_id.clone(), agent);
    }
}

fn restored_agent_scope(
    child: &ChildAgentRecord,
    group: Option<&SupervisedGroupRecord>,
) -> Option<(SessionKey, String)> {
    let session_id = supervisor_metadata_str(&child.metadata, "session_id")
        .or_else(|| group.and_then(|group| group.parent_session_id.as_deref()))?;
    let session_key = SessionKey(session_id.to_owned());
    let profile_id = child
        .profile_id
        .clone()
        .or_else(|| supervisor_metadata_str(&child.metadata, "profile_id").map(str::to_owned))
        .or_else(|| session_key.profile_id().map(str::to_owned))?;
    Some((session_key, profile_id))
}

fn restored_agent_status(child: &ChildAgentRecord) -> String {
    if let Some(terminal) = child.terminal.as_ref() {
        return match &terminal.kind {
            TerminalKind::Completed => "completed",
            TerminalKind::Failed => "failed",
            TerminalKind::Cancelled => "interrupted",
        }
        .to_owned();
    }
    match &child.status {
        // In-process children cannot outlive the server. A running snapshot at
        // boot represents an interrupted task.
        ChildStatus::Starting | ChildStatus::Running => "interrupted",
        ChildStatus::Completed => "completed",
        ChildStatus::Failed => "failed",
        ChildStatus::Cancelled => "interrupted",
    }
    .to_owned()
}

fn restored_agent_last_task(child: &ChildAgentRecord) -> Option<String> {
    child
        .terminal
        .as_ref()
        .and_then(|terminal| terminal.message.clone().or_else(|| terminal.reason.clone()))
        .or_else(|| child.task.clone())
}

fn restored_agent_output(child: &ChildAgentRecord) -> String {
    restored_agent_last_task(child)
        .map(|summary| format!("{summary}\n"))
        .unwrap_or_default()
}

fn restored_agent_artifact(artifact: &SupervisorArtifactRecord) -> AgentArtifactRecord {
    AgentArtifactRecord {
        id: artifact.artifact_id.clone(),
        title: artifact
            .display_name
            .clone()
            .unwrap_or_else(|| artifact.artifact_id.clone()),
        kind: artifact.kind.clone(),
        status: "ready".to_owned(),
        path: Some(artifact.path.clone()),
        content: None,
    }
}

/// Capture the scoped goal key under the state lock so the send guard
/// orders each workspace's updates against its own clears.
fn next_goal_event_generation(state: &mut AutonomyRuntimeState, watermark_key: &SessionKey) -> u64 {
    const GOAL_EVENT_SCOPE_INDEX_CAP: usize = 4096;
    state.goal_event_generation += 1;
    let generation = state.goal_event_generation;
    state
        .goal_event_scope_index
        .insert(generation, watermark_key.clone());
    state.goal_event_scope_fifo.push_back(generation);
    while state.goal_event_scope_fifo.len() > GOAL_EVENT_SCOPE_INDEX_CAP {
        if let Some(evicted) = state.goal_event_scope_fifo.pop_front() {
            state.goal_event_scope_index.remove(&evicted);
        }
    }
    generation
}

fn persist_goal_state(
    state: &AutonomyRuntimeState,
    session_id: &SessionKey,
    goal: &AutonomyGoalRecord,
    cleared: bool,
) {
    persist_goal_state_with_store(state.supervisor_store.as_ref(), session_id, goal, cleared);
}

fn group_status_for_goal(status: &str) -> GroupStatus {
    match status {
        "active" => GroupStatus::Running,
        "complete" | "completed" | "cleared" => GroupStatus::Completed,
        // A blocked, paused or budget-limited goal can resume. Preserve its
        // status on the roster.
        "blocked" => GroupStatus::Blocked,
        "budget_limited" => GroupStatus::BudgetLimited,
        "paused" => GroupStatus::Paused,
        // Archiving is an operator-driven terminal transition.
        "archived" => GroupStatus::Completed,
        _ => GroupStatus::Cancelled,
    }
}

fn persist_goal_cleared(state: &AutonomyRuntimeState, session_id: &SessionKey, profile_id: &str) {
    let now = now_ms();
    let goal = AutonomyGoalRecord {
        profile_id: profile_id.to_owned(),
        goal_id: format!("cleared_{}", now.max(0)),
        objective: String::new(),
        status: "cleared".to_owned(),
        token_budget: GOAL_DEFAULT_TOKEN_BUDGET,
        tokens_used: 0,
        time_used_seconds: 0,
        ledger_additive_tokens: 0,
        ledger_additive_time_seconds: 0,
        created_at_ms: now,
        updated_at_ms: now,
        continuations_used: 0,
        last_continued_at_ms: 0,
        rate_window_start_ms: now,
        rate_window_count: 0,
        wrap_up_emitted: false,
        consecutive_failed_turns: 0,
        no_progress_turns: 0,
        fleet_id: None,
        controller_workspace_root: None,
        controller_workspace_has_runtime_hint: None,
        revision: 0,
        wrap_up_generation: 0,
    };
    persist_goal_state(state, session_id, &goal, true);
}

fn persist_goal_state_with_store(
    store: Option<&SupervisorStore>,
    session_id: &SessionKey,
    goal: &AutonomyGoalRecord,
    cleared: bool,
) {
    let Some(store) = store else {
        return;
    };
    let now = now_ms_u64();
    let mut group = SupervisedGroupRecord::new(autonomy_goal_group_id(session_id), now);
    group.parent_session_id = Some(session_id.to_string());
    group.objective = (!goal.objective.is_empty()).then(|| goal.objective.clone());
    group.status = if cleared {
        GroupStatus::Completed
    } else {
        group_status_for_goal(&goal.status)
    };
    group.updated_at_ms = now;
    meta!(
        group.metadata,
        AUTONOMY_RECORD_KIND => AUTONOMY_RECORD_GOAL,
        AUTONOMY_GOAL_CLEARED => cleared,
        "session_id" => session_id.to_string(),
        "profile_id" => goal.profile_id,
        "goal_id" => goal.goal_id,
        "objective" => goal.objective,
        "status" => goal.status,
        "token_budget" => goal.token_budget,
        "tokens_used" => goal.tokens_used,
        "time_used_seconds" => goal.time_used_seconds,
        "created_at_ms" => goal.created_at_ms,
        "updated_at_ms" => goal.updated_at_ms,
        "continuations_used" => goal.continuations_used as u64,
        "last_continued_at_ms" => goal.last_continued_at_ms,
        "rate_window_start_ms" => goal.rate_window_start_ms,
        "rate_window_count" => goal.rate_window_count as u64,
        "wrap_up_emitted" => goal.wrap_up_emitted,
        "consecutive_failed_turns" => goal.consecutive_failed_turns,
        "revision" => goal.revision,
        "wrap_up_generation" => goal.wrap_up_generation as u64,
    );
    // Optional bindings travel in the metadata bag so records without
    // fleet ownership restore with empty bindings.
    meta!(
        group.metadata,
        "fleet_id" => goal.fleet_id,
        "controller_workspace_root" => goal.controller_workspace_root,
        "controller_workspace_has_runtime_hint" => goal.controller_workspace_has_runtime_hint,
    );
    let event_id = format!(
        "autonomy_goal_state:{}:{}",
        group.group_id,
        unique_event_suffix()
    );
    let _ = store.append_event(event_id, SupervisorEvent::GroupRegistered { group });
}

fn persist_loop_state(state: &AutonomyRuntimeState, loop_record: &AutonomyLoopRecord) {
    persist_loop_state_with_store(state.supervisor_store.as_ref(), loop_record);
}

fn persist_loop_state_with_store(
    store: Option<&SupervisorStore>,
    loop_record: &AutonomyLoopRecord,
) {
    let Some(store) = store else {
        return;
    };
    let now = now_ms_u64();
    let mut group = SupervisedGroupRecord::new(autonomy_loop_group_id(loop_record), now);
    group.parent_session_id = Some(loop_record.session_id.to_string());
    group.objective = Some(loop_record.prompt.clone());
    group.status = if loop_record.status == "deleted" {
        GroupStatus::Completed
    } else {
        GroupStatus::Running
    };
    group.updated_at_ms = now;
    meta!(
        group.metadata,
        AUTONOMY_RECORD_KIND => AUTONOMY_RECORD_LOOP,
        "session_id" => loop_record.session_id.to_string(),
        "profile_id" => loop_record.profile_id,
        "loop_id" => loop_record.loop_id,
        "prompt" => loop_record.prompt,
        "mode" => loop_record.mode,
        "interval_seconds" => loop_record.interval_seconds,
        "status" => loop_record.status,
        "next_run_at_ms" => loop_record.next_run_at_ms,
        "last_run_at_ms" => loop_record.last_run_at_ms,
        "expires_at_ms" => loop_record.expires_at_ms,
        "created_at_ms" => loop_record.created_at_ms,
        "updated_at_ms" => loop_record.updated_at_ms,
    );
    // Persist lifetime usage with the schedule so a daemon restart cannot
    // renew the loop's fire allowance.
    group
        .metadata
        .insert("fires_used".into(), json!(loop_record.fires_used as u64));
    let event_id = format!(
        "autonomy_loop_state:{}:{}",
        group.group_id,
        unique_event_suffix()
    );
    let _ = store.append_event(event_id, SupervisorEvent::GroupRegistered { group });
}

/// A monitor's group metadata is a complete snapshot for
/// last-write-wins restore.
fn persist_monitor_state(state: &AutonomyRuntimeState, record: &AutonomyMonitorRecord) {
    persist_monitor_state_with_store(state.supervisor_store.as_ref(), record);
}

fn persist_monitor_state_with_store(
    store: Option<&SupervisorStore>,
    record: &AutonomyMonitorRecord,
) {
    let Some(store) = store else {
        return;
    };
    let now = now_ms_u64();
    let mut group = SupervisedGroupRecord::new(autonomy_monitor_group_id(record), now);
    group.parent_session_id = Some(record.session_id.to_string());
    group.objective = Some(record.name.clone());
    group.status = if record.status == "deleted" || record.status == "expired" {
        GroupStatus::Completed
    } else {
        GroupStatus::Running
    };
    group.updated_at_ms = now;
    meta!(
        group.metadata,
        AUTONOMY_RECORD_KIND => AUTONOMY_RECORD_MONITOR,
        "session_id" => record.session_id.to_string(),
        "profile_id" => record.profile_id,
        "monitor_id" => record.monitor_id,
        "name" => record.name,
        "argv" => record.argv,
        "filter_regex" => record.filter_regex,
        "mode" => record.mode,
        "interval_seconds" => record.interval_seconds,
        "batch_ms" => record.batch_ms,
        "max_events_per_hour" => record.max_events_per_hour,
        "persistent" => record.persistent,
        "status" => record.status,
        "pause_reason" => record.pause_reason,
        "goal_id" => record.goal_id,
        "cwd" => record.cwd,
        "data_dir" => record.data_dir,
    );
    // The first poll after re-arm compares against the persisted baseline
    // so an unchanged value cannot wake the master.
    meta!(
        group.metadata,
        "last_emit_hash" => record.last_emit_hash,
        "rate_window_start_ms" => record.rate_window_start_ms,
        "rate_window_count" => record.rate_window_count,
        "last_fired_at_ms" => record.last_fired_at_ms,
        "fires_used" => record.fires_used as u64,
        "expires_at_ms" => record.expires_at_ms,
        "created_at_ms" => record.created_at_ms,
        "updated_at_ms" => record.updated_at_ms,
    );
    let event_id = format!(
        "autonomy_monitor_state:{}:{}",
        group.group_id,
        unique_event_suffix()
    );
    let _ = store.append_event(event_id, SupervisorEvent::GroupRegistered { group });
}

fn autonomy_monitor_group_id(record: &AutonomyMonitorRecord) -> String {
    format!(
        "autonomy-monitor:{}:{}",
        record.session_id, record.monitor_id
    )
}

/// The notification bridge deserializes this snapshot directly as
/// UiMonitorRecord.
fn autonomy_monitor_json(record: &AutonomyMonitorRecord) -> Value {
    json!({
        "monitor_id": record.monitor_id,
        "session_id": record.session_id,
        "profile_id": record.profile_id,
        "name": record.name,
        "argv": record.argv,
        "filter_regex": record.filter_regex,
        "mode": record.mode,
        "interval_seconds": record.interval_seconds,
        "batch_ms": record.batch_ms,
        "max_events_per_hour": record.max_events_per_hour,
        "persistent": record.persistent,
        "status": record.status,
        "pause_reason": record.pause_reason,
        "goal_id": record.goal_id,
        "last_fired_at_ms": record.last_fired_at_ms,
        "fires_used": record.fires_used,
        "expires_at_ms": record.expires_at_ms,
        "created_at_ms": record.created_at_ms,
        "updated_at_ms": record.updated_at_ms,
    })
}

fn monitor_expired_event(record: &AutonomyMonitorRecord, reason: &str) -> MonitorExpiredEvent {
    MonitorExpiredEvent {
        session_id: record.session_id.clone(),
        profile_id: Some(record.profile_id.clone()),
        monitor_id: record.monitor_id.clone(),
        monitor_state: serde_json::from_value(autonomy_monitor_json(record)).ok(),
        status: Some(record.status.clone()),
        expired_at_ms: Some(record.updated_at_ms),
        reason: Some(reason.to_owned()),
    }
}

struct AgentOutputWindow {
    start_offset: usize,
    end_offset: usize,
    text: String,
}

fn agent_output_window(
    text: &str,
    cursor: Option<&OutputCursor>,
    limit: Option<usize>,
) -> AgentOutputWindow {
    let start_offset = agent_output_cursor_offset(cursor, text);
    let limit = limit.unwrap_or(usize::MAX);
    let mut end_offset = start_offset.saturating_add(limit).min(text.len());
    while end_offset > start_offset && !text.is_char_boundary(end_offset) {
        end_offset -= 1;
    }

    AgentOutputWindow {
        start_offset,
        end_offset,
        text: text[start_offset..end_offset].to_owned(),
    }
}

fn agent_output_cursor_offset(cursor: Option<&OutputCursor>, text: &str) -> usize {
    let Some(cursor) = cursor else {
        return 0;
    };
    let mut offset = usize::try_from(cursor.offset)
        .unwrap_or(usize::MAX)
        .min(text.len());
    while offset < text.len() && !text.is_char_boundary(offset) {
        offset += 1;
    }
    offset
}

fn autonomy_agent_json(agent: &AutonomyAgentRecord) -> Value {
    // Keep context_refs array-shaped on the wire even when a child has
    // only one reference.
    let context_mode = agent
        .context_contract
        .as_ref()
        .map(|contract| contract.mode.clone());
    let context_refs: Vec<String> = agent
        .context_contract
        .as_ref()
        .and_then(|contract| contract.context_ref.clone())
        .map(|context_ref| vec![context_ref])
        .unwrap_or_default();
    let context_contract = agent
        .context_contract
        .as_ref()
        .and_then(|contract| serde_json::to_value(contract).ok());
    json!({
        "agent_id": agent.agent_id,
        "parent_agent_id": agent.parent_agent_id,
        "session_id": agent.session_id,
        "task_id": agent.task_id.as_ref().map(ToString::to_string),
        "path": agent.path,
        "role": agent.role,
        "nickname": agent.nickname,
        "title": agent.nickname,
        "backend_kind": agent.backend_kind,
        "status": agent.status,
        "last_task": agent.last_task,
        "summary": agent.last_task,
        "output_tail": if agent.output.is_empty() {
            None
        } else {
            Some(agent.output.chars().rev().take(1200).collect::<Vec<_>>().into_iter().rev().collect::<String>())
        },
        "cwd": agent.cwd,
        "profile_id": agent.profile_id,
        "runtime_policy_stamp": {
            "profile_id": agent.profile_id,
            "sandbox": "workspace-write",
            "approval_policy": "on-request",
            "tool_policy_id": "coding-v1"
        },
        "artifact_count": agent.artifacts.len(),
        "artifacts": agent.artifacts.iter().map(agent_artifact_json).collect::<Vec<_>>(),
        "context_mode": context_mode,
        "context_refs": context_refs,
        "context_contract": context_contract,
        "created_at_ms": agent.created_at_ms,
        "updated_at_ms": agent.updated_at_ms,
    })
}

fn agent_artifact_json(artifact: &AgentArtifactRecord) -> Value {
    json!({
        "id": artifact.id,
        "title": artifact.title,
        "kind": artifact.kind,
        "status": artifact.status,
    })
}

/// Match recognizable credentials so encoded artifact data and
/// hexadecimal evidence survive redaction.
fn redact_artifact_secrets(input: &str) -> std::borrow::Cow<'_, str> {
    use regex::Regex;
    use std::sync::LazyLock;

    /// Handle the specific key prefix before the generic sk- matcher.
    static ANTHROPIC_KEY_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"sk-ant-[A-Za-z0-9_-]{20,}").unwrap());
    static OPENAI_KEY_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"sk-[A-Za-z0-9_-]{20,}").unwrap());
    static AWS_KEY_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"AKIA[0-9A-Z]{16}").unwrap());
    static GITHUB_TOKEN_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?:ghp_|gho_|ghs_|ghr_|github_pat_)[A-Za-z0-9_]{20,}").unwrap()
    });
    static GITLAB_TOKEN_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"glpat-[A-Za-z0-9_-]{20,}").unwrap());
    static BEARER_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"Bearer\s+[A-Za-z0-9_.+/=-]{20,}").unwrap());
    static SECRET_ASSIGN_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?i)(?:password|secret|api_key|apikey|access_token|auth_token|private_key)\s*[=:]\s*["']?[A-Za-z0-9_.+/=-]{8,}["']?"#,
        )
        .unwrap()
    });

    fn redact(text: &str) -> String {
        let prefix: String = text.chars().take(4).collect();
        format!("{prefix}...[credential-redacted]")
    }

    let after_anth = ANTHROPIC_KEY_RE
        .replace_all(input, |caps: &regex::Captures<'_>| redact(&caps[0]))
        .into_owned();
    let after_openai = OPENAI_KEY_RE
        .replace_all(&after_anth, |caps: &regex::Captures<'_>| redact(&caps[0]))
        .into_owned();
    let after_aws = AWS_KEY_RE
        .replace_all(&after_openai, |caps: &regex::Captures<'_>| redact(&caps[0]))
        .into_owned();
    let after_gh = GITHUB_TOKEN_RE
        .replace_all(&after_aws, |caps: &regex::Captures<'_>| redact(&caps[0]))
        .into_owned();
    let after_gl = GITLAB_TOKEN_RE
        .replace_all(&after_gh, |caps: &regex::Captures<'_>| redact(&caps[0]))
        .into_owned();
    let after_bearer = BEARER_RE
        .replace_all(&after_gl, |caps: &regex::Captures<'_>| redact(&caps[0]))
        .into_owned();
    let after_assign = SECRET_ASSIGN_RE
        .replace_all(&after_bearer, |caps: &regex::Captures<'_>| redact(&caps[0]))
        .into_owned();
    if after_assign == input {
        std::borrow::Cow::Borrowed(input)
    } else {
        std::borrow::Cow::Owned(after_assign)
    }
}

fn emit_native_specialist_event(
    sender: &Option<NativeSpecialistEventSender>,
    method: &'static str,
    params: Value,
) {
    if let Some(sender) = sender {
        let _ = sender.send(NativeSpecialistAppUiEvent { method, params });
    }
}

fn native_specialist_agent_config() -> AgentConfig {
    AgentConfig {
        max_iterations: 20,
        suppress_auto_send_files: true,
        ..Default::default()
    }
}

fn native_specialist_artifacts<'a>(
    cwd: &Path,
    output: &str,
    files: impl Iterator<Item = &'a PathBuf>,
) -> Vec<AgentArtifactRecord> {
    let mut artifacts = Vec::new();
    if !output.trim().is_empty() {
        artifacts.push(AgentArtifactRecord {
            id: NATIVE_SPECIALIST_SUMMARY_ARTIFACT_ID.to_owned(),
            title: "Specialist summary".to_owned(),
            kind: "markdown".to_owned(),
            status: "ready".to_owned(),
            path: None,
            content: Some(output.to_owned()),
        });
    }

    let mut seen_paths = BTreeSet::new();
    for path in files {
        let resolved = if path.is_relative() {
            cwd.join(path)
        } else {
            path.clone()
        };
        let display_path = resolved.to_string_lossy().into_owned();
        if !seen_paths.insert(display_path.clone()) {
            continue;
        }
        let file_name = resolved
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("artifact")
            .to_owned();
        let artifact_id = sanitize_artifact_id(&file_name, artifacts.len() + 1);
        let (status, content) = read_small_text_artifact(&resolved);
        artifacts.push(AgentArtifactRecord {
            id: artifact_id,
            title: file_name,
            kind: artifact_kind(&resolved),
            status,
            path: Some(display_path),
            content,
        });
    }
    artifacts
}

fn sanitize_artifact_id(file_name: &str, fallback_index: usize) -> String {
    let id = file_name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() {
                ch.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    if id.is_empty() {
        format!("artifact-{fallback_index}")
    } else {
        id
    }
}

fn artifact_kind(path: &Path) -> String {
    match path.extension().and_then(|extension| extension.to_str()) {
        Some("md" | "markdown") => "markdown",
        Some("json") => "json",
        Some("html" | "htm") => "html",
        Some("png" | "jpg" | "jpeg" | "gif" | "webp") => "image",
        Some("mp3" | "wav" | "m4a" | "ogg") => "audio",
        Some("mp4" | "mov" | "webm") => "video",
        _ => "file",
    }
    .to_owned()
}

fn read_small_text_artifact(path: &Path) -> (String, Option<String>) {
    let Ok(metadata) = std::fs::metadata(path) else {
        return ("missing".to_owned(), None);
    };
    if !metadata.is_file() || metadata.len() > NATIVE_SPECIALIST_ARTIFACT_CONTENT_MAX_BYTES as u64 {
        return ("ready".to_owned(), None);
    }
    match std::fs::read_to_string(path) {
        Ok(content) => ("ready".to_owned(), Some(content)),
        Err(_) => ("ready".to_owned(), None),
    }
}

fn autonomy_goal_json(goal: &AutonomyGoalRecord) -> Value {
    json!({
        "profile_id": goal.profile_id,
        "goal_id": goal.goal_id,
        "objective": goal.objective,
        "status": goal.status,
        "token_budget": goal.token_budget,
        "tokens_used": goal.tokens_used,
        "time_used_seconds": goal.time_used_seconds,
        "created_at_ms": goal.created_at_ms,
        "updated_at_ms": goal.updated_at_ms,
    })
}

fn autonomy_loop_json(loop_record: &AutonomyLoopRecord) -> Value {
    json!({
        "loop_id": loop_record.loop_id,
        "session_id": loop_record.session_id,
        "profile_id": loop_record.profile_id,
        "prompt": loop_record.prompt,
        "mode": loop_record.mode,
        "interval_seconds": loop_record.interval_seconds,
        "status": loop_record.status,
        "next_run_at_ms": loop_record.next_run_at_ms,
        "last_run_at_ms": loop_record.last_run_at_ms,
        "expires_at_ms": loop_record.expires_at_ms,
        "created_at_ms": loop_record.created_at_ms,
        "updated_at_ms": loop_record.updated_at_ms,
    })
}

fn master_continuation_enqueue_json(outcome: MasterContinuationEnqueueOutcome) -> Value {
    match outcome {
        MasterContinuationEnqueueOutcome::Queued(continuation) => json!({
            "queued": true,
            "duplicate": false,
            "continuation_id": continuation.id.as_u64(),
            "dedupe_key": continuation.dedupe_key.as_str(),
            "reason": format!("{:?}", continuation.reason),
            "priority": continuation.priority.rank(),
        }),
        MasterContinuationEnqueueOutcome::Duplicate {
            dedupe_key,
            existing_id,
        } => json!({
            "queued": true,
            "duplicate": true,
            "continuation_id": existing_id.as_u64(),
            "dedupe_key": dedupe_key.as_str(),
        }),
    }
}

fn nonempty(value: Option<String>) -> Option<String> {
    value.and_then(|value| {
        let trimmed = value.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    })
}

fn parse_duration_seconds(token: &str) -> Option<u64> {
    let split_at = token
        .char_indices()
        .find(|(_, ch)| !ch.is_ascii_digit())
        .map(|(index, _)| index)?;
    if split_at == 0 {
        return None;
    }
    let (digits, unit) = token.split_at(split_at);
    if digits.is_empty() || unit.is_empty() || !digits.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    let value = digits.parse::<u64>().ok()?;
    let multiplier = match unit {
        "s" | "sec" | "secs" | "second" | "seconds" => 1,
        "m" | "min" | "mins" | "minute" | "minutes" => 60,
        "h" | "hr" | "hrs" | "hour" | "hours" => 60 * 60,
        "d" | "day" | "days" => 24 * 60 * 60,
        _ => return None,
    };
    value.checked_mul(multiplier)
}

fn parse_loop_command_text(
    text: &str,
    session_id: &SessionKey,
    profile_id: &str,
) -> Result<(Option<String>, Option<u64>), RpcError> {
    let trimmed = text.trim();
    let Some(rest) = trimmed
        .strip_prefix("/loop ")
        .or_else(|| (trimmed == "/loop").then_some(""))
    else {
        return Ok((nonempty(Some(trimmed.to_owned())), None));
    };
    let tokens = rest.split_whitespace().collect::<Vec<_>>();
    if tokens.is_empty() {
        return Ok((None, None));
    }
    let leading_interval = parse_duration_seconds(tokens[0]);
    let trailing_interval = if tokens.len() >= 2 && tokens[tokens.len() - 2] == "every" {
        parse_duration_seconds(tokens[tokens.len() - 1])
    } else {
        None
    };
    if leading_interval.is_some() && trailing_interval.is_some() {
        return Err(autonomy_error(
            kinds::LOOP_INVALID_INTERVAL,
            "loop command may not contain both leading and trailing intervals",
            Some(session_id),
            Some(profile_id),
            None,
            true,
        ));
    }
    let start = usize::from(leading_interval.is_some());
    let end = if trailing_interval.is_some() {
        tokens.len().saturating_sub(2)
    } else {
        tokens.len()
    };
    let prompt = (start < end).then(|| tokens[start..end].join(" "));
    Ok((
        prompt.and_then(|prompt| nonempty(Some(prompt))),
        leading_interval.or(trailing_interval),
    ))
}

fn parse_loop_create(request: &LoopCreateRequest) -> Result<ParsedLoopCreate, RpcError> {
    let command_parse = match nonempty(request.command.clone()) {
        Some(command) => {
            parse_loop_command_text(&command, &request.session_id, &request.profile_id)?
        }
        None => (None, None),
    };
    if request.interval_seconds.is_some()
        && command_parse.1.is_some()
        && request.interval_seconds != command_parse.1
    {
        return Err(autonomy_error(
            kinds::LOOP_INVALID_INTERVAL,
            "loop interval was specified more than once",
            Some(&request.session_id),
            Some(&request.profile_id),
            None,
            true,
        ));
    }
    let interval_seconds = request.interval_seconds.or(command_parse.1);
    if let Some(interval_seconds) = interval_seconds {
        if !(LOOP_MIN_INTERVAL_SECONDS..=LOOP_MAX_INTERVAL_SECONDS).contains(&interval_seconds) {
            return Err(autonomy_error(
                kinds::LOOP_INVALID_INTERVAL,
                "loop interval is outside backend policy bounds",
                Some(&request.session_id),
                Some(&request.profile_id),
                None,
                true,
            ));
        }
    }

    let mut prompt = nonempty(request.prompt.clone())
        .or(command_parse.0)
        .unwrap_or_default();
    let mode = match nonempty(request.mode.clone()).as_deref() {
        Some("fixed_interval") => {
            if interval_seconds.is_none() {
                return Err(autonomy_error(
                    kinds::LOOP_INVALID_INTERVAL,
                    "fixed interval loop requires interval_seconds",
                    Some(&request.session_id),
                    Some(&request.profile_id),
                    None,
                    true,
                ));
            }
            "fixed_interval"
        }
        Some("self_paced") => "self_paced",
        Some("maintenance") => "maintenance",
        Some(_) => {
            return Err(autonomy_error(
                kinds::LOOP_POLICY_DENIED,
                "unsupported loop mode",
                Some(&request.session_id),
                Some(&request.profile_id),
                None,
                true,
            ));
        }
        None if interval_seconds.is_some() => "fixed_interval",
        None if prompt.is_empty() => "maintenance",
        None => "self_paced",
    }
    .to_owned();

    if mode == "fixed_interval" && prompt.is_empty() {
        return Err(autonomy_error(
            kinds::LOOP_PROMPT_EMPTY,
            "fixed interval loop requires a prompt",
            Some(&request.session_id),
            Some(&request.profile_id),
            None,
            true,
        ));
    }
    if mode == "self_paced" && prompt.is_empty() {
        return Err(autonomy_error(
            kinds::LOOP_PROMPT_EMPTY,
            "self-paced loop requires a prompt",
            Some(&request.session_id),
            Some(&request.profile_id),
            None,
            true,
        ));
    }
    if mode == "maintenance" && prompt.is_empty() {
        prompt = "run maintenance checks".to_owned();
    }
    if prompt.len() > MAX_LOOP_PROMPT_BYTES {
        return Err(autonomy_error(
            kinds::AUTONOMY_QUOTA_EXCEEDED,
            "loop prompt exceeds backend policy limit",
            Some(&request.session_id),
            Some(&request.profile_id),
            None,
            true,
        ));
    }

    Ok(ParsedLoopCreate {
        prompt,
        mode,
        interval_seconds,
    })
}

/// The daemon runs from the project root, which anchors the relative
/// maintenance path.
const PROJECT_MAINTENANCE_PROMPT_PATH: &str = ".octos/loop.md";
const USER_MAINTENANCE_PROMPT_PATH: &str = "~/.octos/loop.md";

fn loop_runtime_view(record: &AutonomyLoopRecord) -> LoopRuntime {
    let invocation = if record.mode == "maintenance" {
        LoopInvocation::maintenance_prompt()
    } else if record.prompt.trim_start().starts_with('/') {
        LoopInvocation::slash_command(record.prompt.clone())
    } else {
        LoopInvocation::prompt(record.prompt.clone())
    };
    let policy = match record.mode.as_str() {
        "fixed_interval" => LoopRuntimePolicy::fixed_interval(
            Duration::from_secs(record.interval_seconds.unwrap_or(LOOP_MIN_INTERVAL_SECONDS)),
            LOOP_DEFAULT_MAX_FIRES,
        ),
        "maintenance" => LoopRuntimePolicy::maintenance(LOOP_DEFAULT_MAX_FIRES),
        _ => LoopRuntimePolicy::self_paced(LOOP_DEFAULT_MAX_FIRES),
    };
    // Each decision builds a fresh runtime. Seed lifetime usage from the
    // record so the fire cap spans ticks and restarts.
    let mut runtime = LoopRuntime::new(record.loop_id.clone(), invocation, policy)
        .with_fires_used(record.fires_used);
    match record.status.as_str() {
        "paused" => runtime.pause(),
        "deleted" => runtime.delete(),
        _ => {}
    }
    runtime
}

/// Clients use runtime_reason to distinguish policy denials from
/// request validation errors.
fn loop_runtime_denied_error(record: &AutonomyLoopRecord, reason: &DenyReason) -> RpcError {
    let kind = match reason {
        DenyReason::SlashCommandDenied => kinds::LOOP_SLASH_DENIED,
        DenyReason::Paused | DenyReason::Deleted | DenyReason::ExhaustedBudget => {
            kinds::LOOP_POLICY_DENIED
        }
        DenyReason::RuntimeBusy => kinds::LOOP_BUSY,
        DenyReason::InvalidInterval | DenyReason::MissingPolicy => kinds::LOOP_INVALID_INTERVAL,
        DenyReason::PromptResolutionFailed => kinds::LOOP_PROMPT_EMPTY,
    };
    let mut error = autonomy_error(
        kind,
        format!("loop fire denied by runtime policy: {reason}"),
        Some(&record.session_id),
        Some(&record.profile_id),
        Some(("loop_id", record.loop_id.as_str())),
        true,
    );
    if let Some(Value::Object(data)) = error.data.as_mut() {
        data.insert("runtime_reason".into(), json!(reason.to_string()));
    }
    error
}

fn loop_runtime_wait_error(record: &AutonomyLoopRecord, wait: &WaitUntil) -> RpcError {
    let detail = match wait {
        WaitUntil::At(_) => "loop is not yet due",
        WaitUntil::SelfPacedSignal => "self-paced loop is waiting for its next signal",
        WaitUntil::RuntimeIdle(_) => "runtime is not idle",
    };
    let mut error = autonomy_error(
        kinds::LOOP_BUSY,
        format!("loop fire deferred: {detail}"),
        Some(&record.session_id),
        Some(&record.profile_id),
        Some(("loop_id", record.loop_id.as_str())),
        true,
    );
    if let Some(Value::Object(data)) = error.data.as_mut() {
        data.insert("runtime_reason".into(), json!(detail));
    }
    error
}

/// Read project and user overrides on each fire so running loops pick
/// up maintenance edits.
fn resolve_maintenance_prompt_at_fire_time() -> MaintenancePromptResolution {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    resolve_maintenance_prompt_at_fire_time_in(&cwd)
}

fn resolve_maintenance_prompt_at_fire_time_in(cwd: &Path) -> MaintenancePromptResolution {
    let project = std::fs::read_to_string(cwd.join(PROJECT_MAINTENANCE_PROMPT_PATH)).ok();
    let user = expand_home_path(USER_MAINTENANCE_PROMPT_PATH)
        .and_then(|path| std::fs::read_to_string(path).ok());
    resolve_maintenance_prompt(
        project.as_deref(),
        user.as_deref(),
        BUILT_IN_MAINTENANCE_PROMPT,
    )
    .unwrap_or_else(|_| MaintenancePromptResolution {
        source: MaintenancePromptSource::BuiltIn,
        prompt: BUILT_IN_MAINTENANCE_PROMPT.to_owned(),
    })
}

fn expand_home_path(input: &str) -> Option<PathBuf> {
    let suffix = input.strip_prefix("~/")?;
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join(suffix))
}

fn maintenance_prompt_source_label(source: MaintenancePromptSource) -> &'static str {
    match source {
        MaintenancePromptSource::Project => "project",
        MaintenancePromptSource::User => "user",
        MaintenancePromptSource::BuiltIn => "built_in",
    }
}

/// Interpret the reply's loop-next-in directive as the next delay. A
/// missing or malformed value leaves the default to the caller.
pub(crate) fn parse_self_paced_next_delay(text: &str) -> Option<Duration> {
    let start = text.find("<<loop-next-in:")?;
    let after = &text[start + "<<loop-next-in:".len()..];
    let end = after.find(">>")?;
    let value = after[..end].trim();
    let (num, unit) = match value.chars().last()? {
        's' => (&value[..value.len() - 1], 1),
        'm' => (&value[..value.len() - 1], 60),
        'h' => (&value[..value.len() - 1], 3_600),
        digit if digit.is_ascii_digit() => (value, 1),
        _ => return None,
    };
    let seconds: u64 = num.trim().parse().ok()?;
    if seconds == 0 {
        return None;
    }
    Some(Duration::from_secs(seconds.saturating_mul(unit)))
}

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
use octos_core::{AgentId, MAIN_PROFILE_ID, SessionKey, TaskId};
use octos_fleet::{
    AcceptanceVerdict, CompleteOutcome, DenyEscalationOutcome, Fleet, FleetBudget,
    FleetKernelStore, LaunchOutcome, PlanEdit, PlanMutateOutcome, TaskSpec, WorkerGrant,
};
use octos_fleet_worker::FleetWorkerPool;
use octos_llm::LlmProvider;
use octos_memory::EpisodeStore;
use octos_ui_protocol::ui_protocol::{
    MonitorExpiredEvent, OutputCursor, RpcError, autonomy_error_kinds as kinds, methods,
    rpc_error_codes,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;

fn external_request(
    group_id: &str,
    session_id: impl Into<String>,
    profile_id: impl Into<String>,
    kind: &str,
) -> MasterContinuationRequest {
    MasterContinuationRequest::new(
        group_id,
        session_id.into(),
        profile_id.into(),
        MasterContinuationReason::External(kind.to_owned()),
        SystemTime::now(),
    )
}

fn lock_unpoisoned<T>(mutex: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Insert `key => value` pairs into a metadata map, each value via `json!`.
macro_rules! meta {
    ($map:expr, $($key:expr => $value:expr),+ $(,)?) => {
        $( $map.insert($key.into(), json!($value)); )+
    };
}

mod contract;
// The contract split must not ripple: every historical
// `crate::autonomy::agent_orchestrator::…` path (≈150 fan-in sites) keeps
// resolving via this re-export.
pub(crate) use contract::*;

mod prompts;
mod types;
mod wire;

pub(crate) use prompts::*;
pub(crate) use types::*;
pub(crate) use wire::*;
mod fleet_bridge;
mod goal_engine;
mod loop_engine;
mod monitor_bridge;
mod rpc_adapter;
mod specialist_registry;

use goal_engine::*;
use loop_engine::*;
use monitor_bridge::*;
use specialist_registry::*;

#[allow(unused_imports)]
pub(crate) use goal_engine::{
    GoalDispatchInFlightGuard, VERIFIER_MAX_ATTEMPTS,
    install_goal_task_row_observers_resolving_at_callback, install_peer_restore_observers_composed,
    install_peer_restore_observers_resolving_at_callback, verifier_evidence_digest,
    wire_key_from_goal_key,
};
#[allow(unused_imports)]
pub(crate) use loop_engine::route_terminal_event_to_continuation_queue;
#[allow(unused_imports)]
pub(crate) use monitor_bridge::{OrchestratorMonitorSink, set_monitor_expired_sink};
#[allow(unused_imports)]
pub(crate) use specialist_registry::upsert_background_task_agent;

/// #1865 — `Clone` is shallow (an `Arc` bump over [`OrchestratorShared`]):
/// clones share the SAME goals/fleet state. The eager fleet-convergence
/// monitor (`spawn_fleet_settle_monitor`) needs a `'static` handle to THIS
/// orchestrator instance inside a `tokio::spawn` — the process singleton
/// (`default_agent_orchestrator`) is `&'static`, but tests drive LOCAL
/// instances, so the handle must be an owned clone, not the static.
#[derive(Debug, Default, Clone)]
pub struct InProcessAgentOrchestrator {
    shared: Arc<OrchestratorShared>,
}

/// The shared innards of [`InProcessAgentOrchestrator`] (see its `Clone` note).
#[derive(Debug, Default)]
struct OrchestratorShared {
    state: StdMutex<AutonomyRuntimeState>,
    /// #1666 residue — per-project (cwd) scope for the goal/autonomy store,
    /// mirroring the ledger's `scopes` map (`ui_protocol_ledger.rs`).
    /// Registered on `session/open` alongside `ledger.set_session_scope` so a
    /// goal set in one folder does NOT leak into a fresh session that reuses
    /// the same WIRE session key in another folder (same profile). Keyed by
    /// the plain wire session id; held under a SEPARATE lock from `state` so
    /// [`InProcessAgentOrchestrator::scoped_goal_key`] can be resolved without
    /// re-entering the state mutex the goal handlers already hold. Empty (no
    /// scope) → the goal store keys by the plain wire id, byte-identical to
    /// the legacy behavior and to the gateway/session-actor path (which never
    /// registers a scope).
    goal_scopes: StdMutex<HashMap<String, String>>,
    /// #1973 fix A — where `goal_scopes` persists across restarts:
    /// `<data_dir>/goal-scopes.json`, written atomically (write-tmp-then-
    /// rename) on every scope mutation and loaded by
    /// [`Self::configure_goal_scopes_sidecar`] BEFORE the supervisor store
    /// restores goals. Unset (the default — unit tests, chat/gateway boots)
    /// means the registry stays in-memory-only, byte-identical to the
    /// pre-sidecar behavior. Same last-writer-wins single-scope-per-wire-key
    /// semantics as the in-memory map (and as the ledger's documented
    /// residual): the file records the MOST RECENTLY registered folder per
    /// wire key, so a restart resumes the last-active folder's goals.
    /// GC (#1973 fix-round 4b): mutation-driven saves prune FILE entries with
    /// no goal under their scoped key and no live registration this process —
    /// see [`Self::persist_goal_scopes_locked`] for the policy.
    goal_scopes_sidecar: OnceLock<PathBuf>,
    /// #1973 fix-round 4b — wires registered LIVE this process (by
    /// `set_goal_scope(Some)` / `set_goal_scope_if_absent`), exempt from the
    /// sidecar GC even before a goal exists under them. Only ever accessed
    /// while the caller holds the `goal_scopes` lock (mutators + the persist
    /// helper), which serializes it; it is never locked together with `state`.
    live_goal_scope_wires: StdMutex<std::collections::HashSet<String>>,
    /// #1973 fix D — fleet keeper wakes whose durable persist FAILED (and was
    /// rolled back) during the boot-resume pass, awaiting their ONE bounded
    /// retry. Stashed by `fleet_wake::enqueue_fleet_boot_resume_wakes` and
    /// consumed — never re-queued — by [`Self::retry_stashed_fleet_wakes`] at
    /// the start of the next fleet-outbox drain tick.
    fleet_wake_retry: StdMutex<Vec<MasterContinuationRequest>>,
    /// #2055/#2054 — supervisor task id → the goal-ledger location its row
    /// was created under at registration time. The change-feed settle
    /// resolves the entry to settle the SAME row — resolving afresh at
    /// terminal time would chase whatever goal the session holds by then,
    /// which can differ after a mid-flight clear/recreate. An entry is
    /// removed only after a SUCCESSFUL settle write whose terminal is
    /// final (`complete`, cancellation, owner-reported failure); an
    /// observer-provisional failure keeps its entry so the owner's later
    /// correcting completion (task_supervisor.rs:2527 semantics) can still
    /// reach the ledger. In-memory only: entries are bounded by the
    /// supervisor's fan-out caps (the retained-failure residue matches the
    /// supervisor's own never-pruned task map); a restart drops them, and
    /// the row a restored task left behind stays `running` — delivery
    /// durability across restarts is #2056, out of scope here.
    goal_task_ledger_bindings: StdMutex<HashMap<String, GoalTaskLedgerBinding>>,
}

/// #2055 review round 3 — how long a settled OBSERVER-provisional failure
/// keeps its binding open for the owner's correcting completion. The
/// supervisor's correction (task_supervisor.rs:2527) fires when the owner
/// watches its worker actually finish, which happens promptly after the
/// observer's premature verdict or never — a correction arriving later than
/// this is not a plausible owner signal, and the map is a process-global
/// singleton that nothing else prunes (the supervisor task map never prunes,
/// and detached registrations skip even the fan-out cap), so unbounded
/// retention would grow with every provisionally-failed task for the
/// process lifetime. A purged entry just drops the binding: the ledger row
/// already reads `failed`, the honest final state when no correction came.
const PROVISIONAL_CORRECTION_RETENTION: std::time::Duration =
    std::time::Duration::from_secs(30 * 60);

/// `backend_kind` stamped on a supervised PEER task, as built by
/// [`background_task_backend_kind`] from the `peer_handoff` tool name. Peers
/// are enrolled for observability and cancellation (#1868) but must not count
/// as liveness for their master's in-flight marker — see
/// [`session_has_live_supervised_work`].
pub(crate) const PEER_HANDOFF_BACKEND_KIND: &str = "task_supervisor:peer_handoff";

pub fn default_agent_orchestrator() -> &'static InProcessAgentOrchestrator {
    static ORCHESTRATOR: OnceLock<InProcessAgentOrchestrator> = OnceLock::new();
    ORCHESTRATOR.get_or_init(InProcessAgentOrchestrator::default)
}

#[derive(Debug, Clone)]
struct FleetPoolHostConfig {
    store: Arc<FleetKernelStore>,
    host_semaphore: Arc<tokio::sync::Semaphore>,
    owner_epoch: u64,
}

#[derive(Debug, Default)]
struct AutonomyRuntimeState {
    agents: HashMap<String, AutonomyAgentRecord>,
    /// Refs #2102 (Gap 3) — per-COHORT scatter-join bookkeeping. `join_epoch`
    /// increments when a child is admitted into an already-joined cohort
    /// (spawn-admission path, under the state lock, BEFORE insertion);
    /// `last_joined_key` records the explicit dedupe key of the last
    /// ScatterJoinComplete actually enqueued, so the all-terminal edge can
    /// skip an already-joined epoch even across a restart. Defaults are
    /// additive — legacy persisted state deserializes with epoch 0 / None.
    ///
    /// #19 (round-4 B1) — the map key is the COHORT key
    /// (`{group}#{cwd_hash}`, see [`scatter_cohort_key`]), not the bare group
    /// string: sibling cohorts and join keys are workspace-isolated, and the
    /// join state must follow the same isolation or two workspaces sharing
    /// one group collide on restart (only one cohort's max-epoch key seeded,
    /// the other re-emitting).
    scatter_join_state: HashMap<String, ScatterJoinState>,
    /// Durable "already told the master" marks for child terminal events:
    /// `child/<group>/<session>/<agent>` dedupe key → the terminal status
    /// (+ revision) that was last enqueued as a `ChildCompleted`. Seeded from
    /// the supervisor store's persisted ChildCompleted continuations in
    /// `configure_supervisor_store` and updated on every enqueue.
    ///
    /// Why: `pending_by_key` only collapses duplicates while an item is
    /// PENDING. A terminal mirror that arrives for an agent the in-memory
    /// roster no longer holds (restart replay, a task-status re-forward into
    /// a fresh roster) looks like a first-seen transition and re-enqueued a
    /// ChildCompleted + ScatterJoinComplete per agent — observed as 84 stale
    /// master re-entries (one turn each) after a goal was cleared on a
    /// 40-peer session. Keyed on status so a genuine failed→completed
    /// correction (#2054) still re-enters.
    ///
    /// #1707 round 3 (codex Blockers 3+4): the child and scatter marks are
    /// now SEPARATE maps — a delivered ChildCompleted must not suppress the
    /// ScatterJoinComplete computation (a crash between the two enqueues is
    /// real), and a status CORRECTION bumps `revision` so the correction's
    /// durable persist carries a distinct `attempt` (the event id embeds it)
    /// and replaces any still-pending older-status payload.
    ///
    /// #15 Nit1 — retention is bounded by the number of delivered children
    /// (one mark per delivered child id) and there is deliberately NO TTL /
    /// eviction: a delivered-child mark is what suppresses a replayed
    /// re-forward after a restart (清理后重放不得复活), so evicting a
    /// `Completed` mark would re-admit the gated re-forward and resurrect
    /// the swallowed ChildCompleted. The unbounded growth was the BOOT
    /// SEEDING of every historical record, not live-path growth; scatter
    /// marks are now seeded max-epoch-only per group (see
    /// `seed_delivered_terminal_marks`), and child marks are seeded only for
    /// records whose persisted lifecycle requires the gate.
    delivered_child_marks: HashMap<String, DeliveredChildMark>,
    /// #1707 round 6 (board item #11) — ONE unified monotonic revision per
    /// continuation id (dedupe key → the last attempt durably persisted for
    /// it). This is the SINGLE allocation source for the `attempt` embedded in
    /// every `continuation_queued:{group}:{id}:{attempt}` event id, shared by
    /// the first-delivery, status-correction, and coalesced-carrier re-persist
    /// paths. Before this map the correction arm allocated `mark.revision + 1`
    /// while the fold allocated `coalesce_generation + 1` — two counters over
    /// ONE event-id namespace, so a fold of an attempt-2-corrected child
    /// re-emitted attempt=2 and replay dedup silently swallowed one of the two
    /// writes behind the other (the extras were already tombstoned → loss).
    /// Seeded from every persisted continuation record in
    /// `configure_supervisor_store` (MAX attempt per id) and advanced ONLY
    /// after the persist write returns Ok, so a failed write never burns a
    /// revision and a post-restart re-persist always allocates strictly above
    /// the persisted history.
    continuation_revisions: HashMap<String, u64>,
    // Accepted workspace message occurrences remain deduplicated after completion.
    // Seeded from the same durable continuation records on restart.
    workspace_message_occurrences: HashSet<String>,
    /// Durable "already told the master" marks for scatter joins:
    /// the full join key (`scatter_join/{group}/{session}/{profile}/
    /// {cwd_hash}/{epoch}`) → "joined". Seeded from persisted
    /// `scatter_join_complete` continuation records at boot (and used to
    /// restore `scatter_join_state[group].last_joined_key` / `join_epoch`),
    /// updated on every scatter enqueue. See `delivered_child_marks`.
    ///
    /// #15 Nit1 — the boot seeding inserts ONLY the max-epoch record's key
    /// per group (see `seed_delivered_terminal_marks`), so a group with N
    /// superseded epoch records no longer grows this map by N at every
    /// restart. There is deliberately NO TTL / eviction: a delivered scatter
    /// mark is what suppresses a replayed re-forward of a join that was
    /// already emitted, so evicting it would re-admit the gated re-forward
    /// and resurrect the join (清理后重放不得复活).
    delivered_scatter_marks: HashMap<String, String>,
    /// Failed scatter writes, keyed by the scheduler dedupe key. The saved
    /// item identifies the occurrence and its scope for orphan cleanup; retry
    /// always reads the current scheduler payload and checks the item ID.
    /// Pending items own retries: cancel, claim and fold retire both together.
    /// Failed retries remain visible to wake discovery but cannot be extracted.
    /// This map is transient; restart reconstructs missing joins while honoring
    /// durable Completed records, including bare /stop tombstones.
    pending_unpersisted_scatters: std::collections::HashMap<String, QueuedMasterContinuation>,
    goals: HashMap<SessionKey, AutonomyGoalRecord>,
    loops: HashMap<String, AutonomyLoopRecord>,
    /// #1977 — durable monitor records (specs + wake accounting). The live
    /// watcher PROCESSES live in [`crate::autonomy::monitor_runtime`]'s global
    /// registry; the global drain reconciles that registry against the
    /// `status == "active"` subset of this map every tick.
    monitors: HashMap<String, AutonomyMonitorRecord>,
    continuations: MasterContinuationScheduler,
    supervisor_store: Option<SupervisorStore>,
    /// Agent IDs whose admission/registration snapshot has already been
    /// recorded in `supervisor_store`, so subsequent heartbeats only append a
    /// single `Heartbeat` row instead of rewriting `AgentAdmitted` every tick.
    admitted_agent_ids: HashSet<String>,
    /// #1857 PR 4a — durable fleet-kernel store, opened at serve boot beside
    /// `supervisor_store`. The fleet outbox consumer (`autonomy::fleet_wake`) drains
    /// it against `continuations`. `None` until `set_fleet_store` (never wired
    /// on the chat/gateway boot paths, which have no fleet kernel).
    fleet_store: Option<FleetKernelStore>,
    /// Cron service for the profile, when serve installed one. Used to reap a
    /// deleted loop's cron jobs. `None` in tests and in-process orchestrators
    /// that never stood one up — the reap is then a no-op, never an error.
    ///
    cron_service: Option<std::sync::Arc<octos_bus::CronService>>,
    /// #1857 PR 5a / T-22 — per-profile live fleet worker pools keyed by
    /// `profile_id` so each `ProfileRuntime` dispatches onto its own LLM,
    /// episodic memory, sandbox, and data directory (`register_fleet_pool`).
    fleet_pools: HashMap<String, Arc<FleetWorkerPool>>,
    /// Per-profile goal-ledger data directories paired with `fleet_pools`.
    fleet_ledger_data_dirs: HashMap<String, std::path::PathBuf>,
    /// Shared host-level fleet worker pool factory settings (fleet store,
    /// owner epoch, and ONE shared host-wide concurrency semaphore) installed
    /// at serve boot so lazily bootstrapped and live-reloaded profiles get a
    /// fresh pool without multiplying the host-wide concurrency ceiling.
    fleet_pool_host: Option<FleetPoolHostConfig>,
    /// Default profile id for legacy single-profile `fleet_pool()` accessors.
    default_fleet_profile_id: Option<String>,
    /// Legacy single-profile fallback dir when `set_fleet_ledger_data_dir` is
    /// called without `register_fleet_pool`.
    fleet_ledger_data_dir: Option<std::path::PathBuf>,
    next_goal_seq: u64,
    next_loop_seq: u64,
    /// #1977 — monotonic monitor-id allocator (`monitor_{:02}`), restored
    /// like `next_loop_seq` from the highest persisted suffix.
    next_monitor_seq: u64,
    /// #1959 — monotonic generation bumped every time a goal event
    /// (`SessionGoalUpdated` / `SessionGoalCleared`) is built, under the state
    /// lock. Stamped onto both events so the client can drop a stale update
    /// that races behind a clear: in the race the stale update always bumps
    /// (and stamps) BEFORE the clear (else its goal read would find nothing and
    /// emit no event), so `stale_update.generation < clear.generation` always
    /// holds and the client keeps the newer clear.
    goal_event_generation: u64,
    /// #2065 — generation → the SCOPED goal-store key the event was built
    /// from, registered atomically with the allocation (same state lock).
    /// The transport's #1959 send guard keys its watermark by THIS
    /// identity, not the plain wire session id: two cwd scopes can share a
    /// wire id, and a wire-keyed watermark advanced by one scope's
    /// later-allocated clear falsely dropped the sibling scope's
    /// earlier-built repaint at the guard. Bounded FIFO — see
    /// [`next_goal_event_generation`].
    goal_event_scope_index: HashMap<u64, SessionKey>,
    /// FIFO eviction order for [`Self::goal_event_scope_index`].
    goal_event_scope_fifo: std::collections::VecDeque<u64>,
    /// #991 / M15-B — per-agent cancellation handles registered by
    /// `run_native_specialist` (and future specialist runners) so that
    /// `interrupt_agent` / `close_agent` can signal a *real* abort to
    /// the running task instead of only mutating in-memory status. The
    /// handle is dropped when the agent reaches a terminal state. A
    /// `tokio::sync::Notify` is sufficient here: the worker holds an
    /// `Arc<Notify>` and selects on `notified()` against its workload;
    /// `notify_waiters()` wakes every clone. Compared to a
    /// `CancellationToken` this avoids pulling in `tokio_util` for one
    /// signal type, and the orchestrator does not need to inspect the
    /// "armed" state (the worker already owns the source of truth via
    /// the agent status transition).
    cancellations: HashMap<String, Arc<tokio::sync::Notify>>,
    /// #1140 codex P2 re-review #3 — sessions whose AppUI tick path
    /// has dispatched a goal continuation and not yet finished
    /// post-turn accounting. `due_loop_targets`'s goal sweep skips
    /// these so a long-running goal turn (model + tool work > 30s
    /// `GOAL_MIN_CONTINUATION_INTERVAL_MS`) can't be re-dispatched
    /// in the await gap between turn-terminal emission and
    /// `record_goal_turn`. Entries are added by
    /// `mark_goal_dispatch_in_flight` and cleared by
    /// `clear_goal_dispatch_in_flight`. Independent of (and
    /// complementary to) the `last_continued_at_ms` timestamp, which
    /// remains the authoritative min-delay gate for all other callers.
    /// #2003 — value is the epoch-ms the marker was stamped. A marker older
    /// than [`IN_FLIGHT_STALE_AFTER_MS`] is treated as ABANDONED and no longer
    /// excludes the session, so a leaked [`GoalDispatchInFlightGuard`] can no
    /// longer wedge a session permanently (field report: five continuations of
    /// four different reason kinds stuck `queued` for 35 minutes, including the
    /// `goal_wrap_up` that would have explained the stall to the user).
    in_flight_goal_sessions: std::collections::HashMap<SessionKey, InFlightMarker>,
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
    ))
}

fn scoped_error(
    kind: &'static str,
    message: impl Into<String>,
    session_id: &SessionKey,
    profile_id: &str,
) -> RpcError {
    autonomy_error(kind, message, Some(session_id), Some(profile_id), None)
}

fn current_epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn raise_join_epoch(state: &mut AutonomyRuntimeState, cohort_key: String, epoch: u64) {
    let join_state = state.scatter_join_state.entry(cohort_key).or_default();
    join_state.join_epoch = join_state.join_epoch.max(epoch);
}

/// Restore child delivery and scatter joins independently. A crash
/// between their writes can leave an entire join to reconstruct.
fn seed_delivered_terminal_marks(
    state: &mut AutonomyRuntimeState,
    supervisor_state: &SupervisorState,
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
                let scope_hash = cwd_hash_from_join_key(&record.continuation_id);
                let cohort_key = scatter_cohort_key(record.group_id.as_str(), scope_hash);
                raise_join_epoch(state, cohort_key.clone(), epoch);
                let proof_key = scatter_proof_key(&record.continuation_id, scope_hash);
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
                let cohort_key = scatter_cohort_key(group.group_id.as_str(), cwd_hash);
                raise_join_epoch(state, cohort_key, max_admitted_epoch);
            }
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

fn restore_runtime_from_supervisor_state(
    state: &mut AutonomyRuntimeState,
    supervisor_state: &SupervisorState,
) {
    restore_autonomy_records_from_supervisor_state(state, supervisor_state);
    restore_agents_from_supervisor_state(state, supervisor_state);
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

fn nonempty(value: Option<String>) -> Option<String> {
    value.and_then(|value| {
        let trimmed = value.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    })
}

impl InProcessAgentOrchestrator {
    fn state(&self) -> std::sync::MutexGuard<'_, AutonomyRuntimeState> {
        lock_unpoisoned(&self.shared.state)
    }

    pub fn configure_supervisor_store(&self, root_dir: impl AsRef<Path>) -> std::io::Result<()> {
        let store = SupervisorStore::new(root_dir);
        let supervisor_state = store.load_state()?;
        // Validate requests before installing any restored runtime state.
        for continuation in supervisor_state.continuations.values() {
            persisted_request_scope(continuation)?;
        }
        for child in supervisor_state.children.values() {
            persisted_child_scope(child)?;
        }
        let mut state = self.state();
        state.supervisor_store = Some(store);
        state.admitted_agent_ids.extend(
            supervisor_state
                .children
                .values()
                .map(|child| child.child_id.clone()),
        );
        state.workspace_message_occurrences.extend(
            supervisor_state
                .continuations
                .values()
                .filter(|c| c.group_id == crate::peers::workspace_team::MESSAGE_KIND)
                .map(|c| c.continuation_id.clone()),
        );
        restore_runtime_from_supervisor_state(&mut state, &supervisor_state);
        seed_delivered_terminal_marks(&mut state, &supervisor_state);
        // #15 SF1 — DETERMINISTIC restart re-enqueue order.
        // `supervisor_state.continuations` is a HashMap, so iterating
        // `.values()` enqueues in a nondeterministic order and the restored
        // scheduler sequence numbers (and therefore the post-restart delivery
        // order) reflect iteration order instead of work age/epoch. Collect
        // the candidates first and sort by: (1) the scatter join epoch parsed
        // from the dedupe key's LAST segment (0 for non-scatter records),
        // (2) the durable enqueue time `queued_at_ms`, (3) the continuation
        // id as a final tiebreak. The sort is stable, so two fresh
        // orchestrators over the same store re-enqueue identically.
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
                if let Some(scope) = persisted_request_scope(continuation)? {
                    request = request
                        .with_metadata("workspace_scope", scope.key())
                        .with_metadata("workspace", scope.display_path());
                }
                let dedupe_key = request.stable_dedupe_key();
                state.continuations.enqueue(request);
                // #26 (round-4, #18 B4) — the restored item carries the
                // DURABLE revision its record was persisted at, so its
                // eventual delivery resolves exactly that attempt (and an
                // old turn's lifecycle events cannot tombstone it).
                if continuation.attempt > 0 {
                    state
                        .continuations
                        .stamp_persisted_attempt(&dedupe_key, continuation.attempt);
                }
            }
        }
        // #1707 round 7 (board item #12, codex round-2 B4 residue): after the
        // roster/marks are restored and the still-pending records are
        // re-enqueued, ACTIVELY rebuild any missing scatter join. The crash
        // window this closes: child-B's `ChildCompleted` record persisted, the
        // paired scatter's persist FAILED (or the process exited between the
        // two enqueues), and every later terminal re-forward was suppressed
        // by the seeded-mark gate BEFORE the sibling/scatter reconciliation
        // ran — so the join was never re-emitted. The pass runs once per boot
        // over the restored groups (O(groups)) and only enqueues through the
        // same checked-persist helper the live terminal path uses.
        reconcile_missing_scatters_on_restore(&mut state);
        Ok(())
    }

    /// #1857 PR 4a — install the durable fleet-kernel store (opened async at
    /// serve boot). Mirrors `configure_supervisor_store`; the fleet outbox
    /// consumer (`autonomy::fleet_wake`) drives its drain against this orchestrator.
    /// Install the profile's cron service so `loop/delete` can reap the cron
    /// jobs that loop created. Mirrors [`Self::set_fleet_store`]; called at
    /// serve boot, absent everywhere else.
    pub(crate) fn set_cron_service(&self, service: std::sync::Arc<octos_bus::CronService>) {
        let mut state = self.state();
        state.cron_service = Some(service);
    }

    /// Whether a durable supervisor store is configured. The fleet boot-resume
    /// pass uses this to make a [`Self::commit_fleet_keeper_wake`] result
    /// unambiguous: WITH a store, a `NotDurable` result can ONLY be a
    /// persistence rollback (a `Queued` continuation whose persist errored is
    /// cancelled — see the `Err` arm above), whereas WITHOUT a store
    /// `NotDurable` is the benign in-memory-only wake. So the pass counts a
    /// no-store `NotDurable` as a (this-boot-only) success but must NOT count a
    /// with-store `NotDurable`, which means the wake was rolled back and the
    /// fleet will not auto-resume.
    pub(crate) fn has_supervisor_store(&self) -> bool {
        self.state().supervisor_store.is_some()
    }
}

#[cfg(test)]
mod t10_orchestrator_async_tests {
    use super::*;

    fn sample_upsert(session_id: &SessionKey, agent_id: &str) -> AgentUpsert {
        AgentUpsert {
            agent_id: agent_id.to_owned(),
            parent_agent_id: None,
            session_id: session_id.clone(),
            task_id: None,
            path: "/worker-1".to_owned(),
            role: "worker".to_owned(),
            nickname: "worker-1".to_owned(),
            backend_kind: "native".to_owned(),
            status: "running".to_owned(),
            last_task: Some("initial".to_owned()),
            cwd: None,
            profile_id: "default".to_owned(),
        }
    }

    fn count_events_lines(root: &Path) -> usize {
        std::fs::read_to_string(root.join("supervisor-events.jsonl"))
            .map(|s| s.lines().filter(|l| !l.trim().is_empty()).count())
            .unwrap_or(0)
    }

    #[test]
    fn t10_heartbeat_writes_one_row_not_two_after_agent_admitted() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let orchestrator = InProcessAgentOrchestrator::default();
        orchestrator
            .configure_supervisor_store(tmp.path())
            .expect("configure store");
        let session = SessionKey("t10-hb-session".into());
        orchestrator
            .upsert_agent_scoped(sample_upsert(&session, "agent-1"), None)
            .expect("admit agent");

        let before = count_events_lines(tmp.path());
        orchestrator
            .record_agent_ping(
                "agent-1",
                &session,
                "default",
                Some("ping-1".into()),
                Some("running".into()),
                Some("working".into()),
                Some(50),
            )
            .expect("record ping");
        let after = count_events_lines(tmp.path());

        assert_eq!(
            after - before,
            1,
            "heartbeat persistence for an already-admitted agent must append exactly 1 row (Heartbeat), not rewrite AgentAdmitted"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn t10_contended_lockfile_does_not_block_single_worker_tokio_runtime() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let orchestrator = InProcessAgentOrchestrator::default();
        orchestrator
            .configure_supervisor_store(tmp.path())
            .expect("configure store");
        let session = SessionKey("t10-lock-session".into());
        orchestrator
            .upsert_agent_scoped(sample_upsert(&session, "agent-lock"), None)
            .expect("admit agent");

        // Hold the supervisor append lockfile from a separate OS thread for 400ms.
        let lock_path = tmp.path().join("supervisor-events.lock");
        std::fs::write(&lock_path, "pid=999999\n").expect("create lockfile");
        let lock_path_clone = lock_path.clone();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            let _ = std::fs::remove_file(&lock_path_clone);
        });

        let started = std::time::Instant::now();
        orchestrator
            .record_agent_ping(
                "agent-lock",
                &session,
                "default",
                Some("ping-lock".into()),
                Some("running".into()),
                Some("still working".into()),
                Some(25),
            )
            .expect("record ping");
        // Sibling orchestrator call on the same single-worker runtime must remain instant.
        assert!(orchestrator.has_supervisor_store());
        let elapsed = started.elapsed();

        releaser.join().expect("join releaser");
        // Verify the background heartbeat still landed durably once the lockfile cleared.
        let store = orchestrator
            .state()
            .supervisor_store
            .clone()
            .expect("store");
        store.flush_pending_writes().await;
        assert!(
            count_events_lines(tmp.path()) >= 2,
            "deferred heartbeat should land durably after lockfile release"
        );
        assert!(
            elapsed < Duration::from_millis(150),
            "contended supervisor lockfile must NOT block the single-worker Tokio runtime or AutonomyRuntimeState mutex (elapsed={elapsed:?})"
        );
    }

    #[tokio::test]
    async fn t22_per_profile_fleet_worker_pool_isolates_profiles_and_ledger_dirs() {
        struct StubLlm;

        #[async_trait::async_trait]
        impl octos_llm::LlmProvider for StubLlm {
            async fn chat(
                &self,
                _messages: &[octos_core::Message],
                _tools: &[octos_llm::ToolSpec],
                _config: &octos_llm::ChatConfig,
            ) -> eyre::Result<octos_llm::ChatResponse> {
                Ok(octos_llm::ChatResponse {
                    content: Some("ok".to_string()),
                    tool_calls: vec![],
                    usage: octos_llm::TokenUsage::default(),
                    stop_reason: octos_llm::StopReason::EndTurn,
                    reasoning_content: None,
                    provider_index: None,
                })
            }

            fn model_id(&self) -> &str {
                "stub"
            }

            fn provider_name(&self) -> &str {
                "stub"
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(FleetKernelStore::open(dir.path()).await.unwrap());
        let shared_sem = Arc::new(tokio::sync::Semaphore::new(4));
        let make_pool = |profile_id: &str| {
            let mem = Arc::new(octos_memory::EpisodeStore::in_memory().unwrap());
            let sandbox_factory: octos_fleet_worker::SandboxFactory = Arc::new(|_, _| {
                Arc::<dyn octos_agent::sandbox::Sandbox>::from(
                    octos_agent::sandbox::create_sandbox(
                        &octos_agent::sandbox::SandboxConfig::default(),
                    ),
                )
            });
            let factory = Arc::new(octos_fleet_worker::AgentFactory::new(
                Arc::new(StubLlm),
                mem,
                sandbox_factory,
            ));
            let cfg = octos_fleet_worker::PoolConfig {
                global_concurrency: 4,
                per_fleet_concurrency: 2,
                deadline: Duration::from_secs(60),
                owner_epoch: 1,
                lease_ttl_ms: 60_000,
                projected_tokens: 1_000,
                workspace_root: dir.path().join(profile_id).join("fleet-work"),
                keeper_profile_id: profile_id.to_string(),
                repo_git_write_supported: false,
            };
            Arc::new(FleetWorkerPool::with_shared_global_semaphore(
                Arc::clone(&store),
                factory,
                cfg,
                Arc::new(|| 1_000),
                Arc::clone(&shared_sem),
            ))
        };

        let orchestrator = InProcessAgentOrchestrator::default();
        assert!(!orchestrator.has_any_fleet_pool());

        let dir_a = dir.path().join("profile-a");
        let dir_b = dir.path().join("profile-b");
        orchestrator.register_fleet_pool("profile-a", make_pool("profile-a"), dir_a.clone());
        orchestrator.register_fleet_pool("profile-b", make_pool("profile-b"), dir_b.clone());

        assert!(orchestrator.has_any_fleet_pool());
        let pool_a = orchestrator
            .fleet_pool_for_profile("profile-a")
            .expect("profile-a pool");
        let pool_b = orchestrator
            .fleet_pool_for_profile("profile-b")
            .expect("profile-b pool");
        assert_eq!(pool_a.keeper_profile_id(), "profile-a");
        assert_eq!(pool_b.keeper_profile_id(), "profile-b");
        assert!(
            Arc::ptr_eq(pool_a.global_semaphore(), pool_b.global_semaphore()),
            "per-profile fleet pools must share one host-wide concurrency semaphore"
        );
        assert!(
            orchestrator.fleet_pool_for_profile("profile-c").is_none(),
            "unregistered tenant profile must never inherit another profile's FleetWorkerPool"
        );
        assert_eq!(
            orchestrator.fleet_ledger_data_dir_for_profile("profile-a"),
            Some(dir_a)
        );
        assert_eq!(
            orchestrator.fleet_ledger_data_dir_for_profile("profile-b"),
            Some(dir_b)
        );
        assert!(
            orchestrator
                .fleet_ledger_data_dir_for_profile("profile-c")
                .is_none()
        );

        // Unregistering an invalidated/deleted profile drops its pool and
        // ledger dir while keeping sibling profiles intact.
        orchestrator.unregister_fleet_pool("profile-a");
        assert!(orchestrator.fleet_pool_for_profile("profile-a").is_none());
        assert!(
            orchestrator
                .fleet_ledger_data_dir_for_profile("profile-a")
                .is_none()
        );
        assert!(orchestrator.fleet_pool_for_profile("profile-b").is_some());
    }
}

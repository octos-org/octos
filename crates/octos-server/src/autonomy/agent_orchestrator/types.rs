//! Pure model records for the agent orchestrator (A-03).
//! DTO/state records only; no orchestration, persistence, or lock logic.

use super::*;

/// Goal identity + objective a completion verifier judged, captured under one
/// state lock; re-checked against the live record after the verifier await.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct GoalVerificationSnapshot {
    pub(crate) goal_id: String,
    pub(crate) objective: String,
    /// User-intent mutation counter at snapshot time (guards ABA: same id and
    /// objective restored after an edit).
    pub(crate) revision: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct AgentArtifactRecord {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) kind: String,
    pub(crate) status: String,
    pub(crate) path: Option<String>,
    pub(crate) content: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct AgentUpsert {
    pub(crate) agent_id: String,
    pub(crate) parent_agent_id: Option<String>,
    pub(crate) session_id: SessionKey,
    pub(crate) task_id: Option<TaskId>,
    pub(crate) path: String,
    pub(crate) role: String,
    pub(crate) nickname: String,
    pub(crate) backend_kind: String,
    pub(crate) status: String,
    pub(crate) last_task: Option<String>,
    pub(crate) cwd: Option<String>,
    pub(crate) profile_id: String,
}

pub(crate) type NativeSpecialistEventSender = mpsc::UnboundedSender<NativeSpecialistAppUiEvent>;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct NativeSpecialistAppUiEvent {
    pub(crate) method: &'static str,
    pub(crate) params: Value,
}

pub(crate) struct NativeSpecialistLaunchRequest {
    pub(crate) agent_id: Option<String>,
    pub(crate) parent_agent_id: Option<String>,
    pub(crate) session_id: SessionKey,
    pub(crate) profile_id: String,
    pub(crate) role: String,
    pub(crate) nickname: String,
    pub(crate) task: String,
    pub(crate) cwd: PathBuf,
    pub(crate) llm: Arc<dyn LlmProvider>,
    pub(crate) memory: Arc<EpisodeStore>,
    pub(crate) tools: Arc<ToolRegistry>,
    pub(crate) system_prompt: Option<String>,
    pub(crate) agent_config: Option<AgentConfig>,
    pub(crate) task_ledger_path: Option<PathBuf>,
    pub(crate) event_tx: Option<NativeSpecialistEventSender>,
    pub(crate) dispatch_policy: Option<Arc<octos_agent::DispatchPolicy>>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct NativeSpecialistRunResult {
    pub(crate) agent_id: String,
    pub(crate) task_id: Option<TaskId>,
    pub(crate) status: String,
    pub(crate) output_len: usize,
    pub(crate) artifacts: Vec<AgentArtifactRecord>,
}

/// Durable mark for one delivered `ChildCompleted`: last status told to the
/// master and its revision. A status correction persists with `attempt =
/// revision + 1`, so it can replace an older tombstone but never be downgraded.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct DeliveredChildMark {
    pub(crate) status: String,
    pub(crate) revision: u64,
    /// True only when seeded from the store at boot: proof a previous runtime
    /// delivered this verdict. Marks created in this process must not gate re-upserts.
    pub(crate) seeded_from_store: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct AutonomyAgentRecord {
    pub(crate) agent_id: String,
    pub(crate) parent_agent_id: Option<String>,
    pub(crate) session_id: SessionKey,
    pub(crate) task_id: Option<TaskId>,
    pub(crate) path: String,
    pub(crate) role: String,
    pub(crate) nickname: String,
    pub(crate) backend_kind: String,
    pub(crate) status: String,
    pub(crate) last_task: Option<String>,
    pub(crate) cwd: Option<String>,
    pub(crate) workspace_scope: Option<WorkspaceScope>,
    pub(crate) profile_id: String,
    pub(crate) output: String,
    pub(crate) artifacts: Vec<AgentArtifactRecord>,
    pub(crate) created_at_ms: i64,
    pub(crate) updated_at_ms: i64,
    /// Latest dispatch context contract for this child, surfaced via `agent/updated`.
    pub(crate) context_contract: Option<DispatchContextContract>,
    /// Rebuilt from the supervisor store at boot (a previous lifetime's agent):
    /// queryable individually but excluded from `agent/list`; cleared on live re-upsert.
    pub(crate) restored: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct AutonomyGoalRecord {
    pub(crate) profile_id: String,
    pub(crate) goal_id: String,
    pub(crate) objective: String,
    pub(crate) status: String,
    pub(crate) token_budget: u64,
    pub(crate) tokens_used: u64,
    pub(crate) time_used_seconds: u64,
    /// Deltas owned by the additive goal-ledger writer; ledger snapshots subtract
    /// them. Reset on cold restore, preserved on same-process rehydration.
    pub(crate) ledger_additive_tokens: u64,
    pub(crate) ledger_additive_time_seconds: u64,
    pub(crate) created_at_ms: i64,
    pub(crate) updated_at_ms: i64,
    /// Continuation turns driven since the goal was set or last reactivated.
    pub(crate) continuations_used: u32,
    /// Wall-clock ms of the last continuation fire (0 = none yet).
    pub(crate) last_continued_at_ms: i64,
    pub(crate) rate_window_start_ms: i64,
    pub(crate) rate_window_count: u32,
    /// Set once the budget-exhaustion wrap-up is enqueued, so it is not re-emitted.
    pub(crate) wrap_up_emitted: bool,
    /// Consecutive zero-token (failed) continuation turns; at
    /// [`GOAL_MAX_CONSECUTIVE_FAILED_TURNS`] the goal flips to `blocked`.
    pub(crate) consecutive_failed_turns: u32,
    /// Consecutive turns with no revision bump, no tokens and no new finding; at
    /// [`GOAL_NO_PROGRESS_TURN_LIMIT`] the goal is parked `blocked`.
    pub(crate) no_progress_turns: u32,
    /// Durable fleet created by `goal_plan` (set once).
    pub(crate) fleet_id: Option<String>,
    /// Controller workspace root captured at goal-turn start; required by
    /// `goal_plan` so a `ChildDone` wake can rehydrate a headless keeper.
    pub(crate) controller_workspace_root: Option<String>,
    /// `Some(true)` explicit cwd, `Some(false)` derived root, `None` legacy/unknown.
    pub(crate) controller_workspace_has_runtime_hint: Option<bool>,
    /// Counter of user/model-intent mutations (set_goal, model transitions, verified
    /// completion). Accounting (charges, counters, automatic `budget_limited`) does
    /// not bump it, so a verified completion survives its own budget crossing.
    pub(crate) revision: u64,
    /// Bumped when `wrap_up_emitted` is cleared; part of the wrap-up dedupe key so a
    /// tombstoned old wrap-up never masks the new one on replay.
    pub(crate) wrap_up_generation: u32,
}

impl AutonomyGoalRecord {
    /// A goal record with every counter at zero, created and updated at `now`.
    /// No fleet or controller root until a live goal turn stashes the root and
    /// the keeper's `goal_plan` decomposes onto a fleet; revision and wrap-up
    /// generation start at 0 and every user-path mutation bumps `revision`.
    pub(crate) fn fresh(
        profile_id: &str,
        goal_id: String,
        objective: &str,
        status: &str,
        token_budget: u64,
        now: i64,
    ) -> Self {
        Self {
            profile_id: profile_id.to_owned(),
            goal_id,
            objective: objective.to_owned(),
            status: status.to_owned(),
            token_budget,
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
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct AutonomyLoopRecord {
    pub(crate) loop_id: String,
    pub(crate) session_id: SessionKey,
    pub(crate) profile_id: String,
    pub(crate) prompt: String,
    pub(crate) mode: String,
    pub(crate) interval_seconds: Option<u64>,
    pub(crate) status: String,
    pub(crate) next_run_at_ms: Option<i64>,
    pub(crate) last_run_at_ms: Option<i64>,
    pub(crate) expires_at_ms: i64,
    pub(crate) created_at_ms: i64,
    pub(crate) updated_at_ms: i64,
    /// Fires consumed against `LOOP_DEFAULT_MAX_FIRES`; persisted across restarts.
    pub(crate) fires_used: u32,
}

/// Durable monitor record (spec + wake accounting). The spec re-arms at boot;
/// the child process does not survive a restart.
#[derive(Debug, Clone)]
pub(crate) struct AutonomyMonitorRecord {
    pub(crate) monitor_id: String,
    pub(crate) session_id: SessionKey,
    pub(crate) profile_id: String,
    pub(crate) name: String,
    pub(crate) argv: Vec<String>,
    pub(crate) filter_regex: Option<String>,
    pub(crate) mode: String,
    pub(crate) interval_seconds: Option<u64>,
    pub(crate) batch_ms: u32,
    pub(crate) max_events_per_hour: u32,
    pub(crate) persistent: bool,
    pub(crate) status: String,
    /// `user` | `flooded` | `process_exited`.
    pub(crate) pause_reason: Option<String>,
    pub(crate) goal_id: Option<String>,
    /// Probe cwd: session workspace root when known, else the profile data dir.
    pub(crate) cwd: Option<String>,
    pub(crate) data_dir: Option<String>,
    /// Poll-mode baseline: hash of the last fired observation. Persisted so a restart
    /// emits at most one catch-up wake; `None` baselines silently.
    pub(crate) last_emit_hash: Option<String>,
    pub(crate) rate_window_start_ms: i64,
    pub(crate) rate_window_count: u32,
    pub(crate) last_fired_at_ms: Option<i64>,
    pub(crate) fires_used: u32,
    pub(crate) expires_at_ms: Option<i64>,
    pub(crate) created_at_ms: i64,
    pub(crate) updated_at_ms: i64,
}

pub(crate) struct ParsedLoopCreate {
    pub(crate) prompt: String,
    pub(crate) mode: String,
    pub(crate) interval_seconds: Option<u64>,
}

pub(crate) struct DueLoopFire {
    pub(crate) session_id: SessionKey,
    pub(crate) profile_id: String,
    pub(crate) loop_id: String,
    pub(crate) prompt: String,
    pub(crate) scheduled_for_ms: i64,
    /// Maintenance prompt source resolved at fire time (`None` for other modes).
    pub(crate) prompt_source: Option<MaintenancePromptSource>,
}

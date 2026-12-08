//! Wire contract of the autonomy agent orchestrator: continuation kinds,
//! metadata keys, dedupe keys, request records and the [`AgentOrchestrator`] trait.

use std::path::Path;

use octos_core::SessionKey;
use octos_ui_protocol::ui_protocol::{OutputCursor, RpcError, rpc_error_codes};
use serde_json::{Value, json};
pub(crate) const AUTONOMY_POLICY_ID: &str = "coding-autonomy-v1";
/// Cap on a peer finding stored in the ledger; matches the transport-side
/// `MAX_PEER_FINDING_RECORD_CHARS` so the two caps on one path agree.
pub(crate) const MAX_PEER_FINDING_ASSERTION_CHARS: usize = 4_000;
/// Default per-goal token budget. Peer fleets charge every peer turn to the
/// master goal, and enforcement happens at turn boundaries, so this is a
/// tripwire sized for a legitimate fleet (~$100 at observed rates), not a tight cap.
pub(crate) const GOAL_DEFAULT_TOKEN_BUDGET: u64 = 100_000_000;
/// Sanity ceiling on a caller-supplied budget (typo/overflow guard).
pub(crate) const GOAL_MAX_TOKEN_BUDGET: u64 = 1_000_000_000;
pub(crate) const LOOP_MIN_INTERVAL_SECONDS: u64 = 60;
pub(crate) const LOOP_MAX_INTERVAL_SECONDS: u64 = 86_400;
pub(crate) const LOOP_MAX_AGE_DAYS: i64 = 7;
/// Per-loop fire budget; loops already expire after 7 days and are quota-capped.
pub(crate) const LOOP_DEFAULT_MAX_FIRES: u32 = 10_000;
/// Reschedule delay for a self-paced loop that emits no `<<loop-next-in: …>>` hint.
pub(crate) const SELF_PACED_DEFAULT_DELAY_SECONDS: u64 = 60 * 15;
pub(crate) const MAX_OBJECTIVE_BYTES: usize = 8_192;

/// Minimal XML escaping for user data (e.g. the goal objective) rendered into
/// prompts, so it cannot impersonate `[system-internal]` framing.
pub(crate) fn xml_escape_untrusted(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Consecutive no-progress / failed (zero-token) turns before a goal is parked.
pub(crate) const GOAL_NO_PROGRESS_TURN_LIMIT: u32 = 3;
pub(crate) const GOAL_MAX_CONSECUTIVE_FAILED_TURNS: u32 = 3;
pub(crate) const MAX_LOOP_PROMPT_BYTES: usize = 8_192;
pub(crate) const MAX_LOOPS_PER_SESSION: usize = 16;
pub(crate) const AGENT_OUTPUT_CURSOR_INVALID: &str = "agent_output_cursor_invalid";
pub(crate) const AGENT_ARTIFACT_SELECTOR_INVALID: &str = "agent_artifact_selector_invalid";
pub(crate) const AUTONOMY_RECORD_KIND: &str = "autonomy_record_kind";
pub(crate) const AUTONOMY_RECORD_GOAL: &str = "goal";
pub(crate) const AUTONOMY_RECORD_LOOP: &str = "loop";
pub(crate) const AUTONOMY_RECORD_MONITOR: &str = "monitor";
pub(crate) const AUTONOMY_GOAL_CLEARED: &str = "goal_cleared";
/// Minimum spacing between two continuation turns of the same goal.
pub(crate) const GOAL_MIN_CONTINUATION_INTERVAL_MS: i64 = 30_000;
/// Sliding-window cap on goal continuation fires per hour.
pub(crate) const GOAL_MAX_CONTINUATIONS_PER_HOUR: u32 = 12;
pub(crate) const GOAL_RATE_WINDOW_MS: i64 = 3_600_000;
/// Sentinels the model may emit at the end of a goal turn to mark it complete
/// (case-insensitive, after trimming).
pub(crate) const GOAL_COMPLETE_SENTINELS: &[&str] = &[
    "<goal:complete>",
    "[goal:complete]",
    "goal-complete",
    "goal_complete",
];
pub(crate) const NATIVE_SPECIALIST_BACKEND_KIND: &str = "native";
pub(crate) const NATIVE_SPECIALIST_SUMMARY_ARTIFACT_ID: &str = "summary";
pub(crate) const NATIVE_SPECIALIST_ARTIFACT_CONTENT_MAX_BYTES: usize = 256 * 1024;

/// `External(_)` continuation kind that re-injects a `SpawnOnlyFailureSignal`
/// as a recovery turn; the only failure re-entry path for WS and gateway modes.
pub(crate) const SPAWN_ONLY_FAILURE_EXTERNAL_KIND: &str = "spawn_only_failure";
pub(crate) const SPAWN_ONLY_FAILURE_META_TASK_ID: &str = "task_id";
pub(crate) const SPAWN_ONLY_FAILURE_META_TOOL_NAME: &str = "tool_name";
pub(crate) const SPAWN_ONLY_FAILURE_META_ERROR_MESSAGE: &str = "error_message";
pub(crate) const SPAWN_ONLY_FAILURE_META_TOOL_INPUT: &str = "tool_input";
pub(crate) const SPAWN_ONLY_FAILURE_META_ALTERNATIVES: &str = "suggested_alternatives";
pub(crate) const SPAWN_ONLY_FAILURE_META_ORIGINATING_CMID: &str = "originating_client_message_id";
/// Group id for spawn_only failure continuations.
pub(crate) const SPAWN_ONLY_FAILURE_GROUP: &str = "spawn-only-failure-recovery";

/// `External(_)` kind that delivers a `peer_send_input` injection into a running
/// serve peer session as its next turn.
pub(crate) const PEER_SEND_INPUT_EXTERNAL_KIND: &str = "peer_send_input";
pub(crate) const PEER_SEND_INPUT_META_MESSAGE: &str = "peer_send_input_message";
pub(crate) const PEER_SEND_INPUT_META_SLUG: &str = "peer_send_input_slug";
pub(crate) const PEER_SEND_INPUT_META_OCCURRENCE: &str = "peer_send_input_occurrence";
/// JSON declaration of the files the injected task needs (`octos_core::task_inputs`).
pub(crate) const PEER_SEND_INPUT_META_INPUTS: &str = "peer_send_input_inputs";
pub(crate) const PEER_SEND_INPUT_GROUP: &str = "peer-send-input";
/// Durable worker exit recorded for a receipt-bound workflow activity.
pub(crate) const WORKFLOW_EXIT_META: &str = "workflow_worker_exit_v1";
/// Contract of a receipt-bound workflow activity carried by a peer injection.
pub(crate) const WORKFLOW_ACTIVITY_META: &str = "workflow_activity_v1";
pub(crate) const PPTX_ASSIGNMENT_GROUP: &str = "pptx-page-assignment";

/// A staged peer explicitly published a checkpoint for its supervisor.
pub(crate) const PEER_CHECKPOINT_HANDOFF_KIND: &str = "peer_checkpoint_handoff";

/// Scheduled serve delivery; occurrence dedupe includes job id + fire time.
pub(crate) const CRON_FIRE_EXTERNAL_KIND: &str = "cron_fire";
pub(crate) const CRON_FIRE_GROUP: &str = "cron-fire";
pub(crate) const CRON_FIRE_META_JOB_ID: &str = "cron_job_id";
pub(crate) const CRON_FIRE_META_MESSAGE: &str = "message";
pub(crate) const CRON_FIRE_META_SCHEDULED_MS: &str = "scheduled_fire_at_ms";
pub(crate) const CRON_FIRE_META_TIMEZONE: &str = "cron_timezone";
pub(crate) const CRON_FIRE_META_LATE: &str = "delivery_late";

/// `External(_)` kind that fires an autonomous synthesis turn on the master
/// session once every handed-off peer has completed.
pub(crate) const PEER_FLEET_SYNTHESIS_EXTERNAL_KIND: &str = "peer_fleet_synthesis";
pub(crate) const PEER_FLEET_SYNTHESIS_META_PEER_COUNT: &str = "peer_fleet_peer_count";
/// Comma-joined peer slugs owned by this master; `peer_gather` reads only these
/// (slugs are `[a-z0-9-]`/`%`-escaped, so the join is unambiguous).
pub(crate) const PEER_FLEET_SYNTHESIS_META_SLUGS: &str = "peer_fleet_slugs";
pub(crate) const PEER_FLEET_SYNTHESIS_GROUP: &str = "peer-fleet-synthesis";

/// `External(_)` kind the fleet outbox consumer enqueues on a fleet's controller
/// session on `ChildDone` / `FleetDrained`; deduped on the outbox `event_id`.
pub(crate) const FLEET_KEEPER_EXTERNAL_KIND: &str = "fleet_keeper_wake";
pub(crate) const FLEET_KEEPER_GROUP: &str = "fleet-keeper-wake";
pub(crate) const FLEET_KEEPER_META_FLEET_ID: &str = "fleet_id";
pub(crate) const FLEET_KEEPER_META_OBJECTIVE: &str = "objective";
pub(crate) const FLEET_KEEPER_META_TASK_LINES: &str = "task_lines";
pub(crate) const FLEET_KEEPER_META_READY: &str = "ready";
/// Controller workspace root, used to rehydrate a headless keeper after restart.
pub(crate) const FLEET_KEEPER_META_WORKSPACE_ROOT: &str = "workspace_root";
/// Whether `workspace_root` came from an explicit runtime cwd hint; missing is
/// treated as `false` so a restart never relocates transcripts.
pub(crate) const FLEET_KEEPER_META_WORKSPACE_HAS_RUNTIME_HINT: &str = "workspace_has_runtime_hint";

/// Per-drain-tick cap on valid keeper rehydration candidates (invalid ones are
/// dropped before the cap so they never consume a slot).
pub(crate) const FLEET_KEEPER_SEED_CAP: usize = 256;

/// A validated fleet-keeper rehydration candidate. Root and cwd scope come from
/// the SAME pending continuation so the drain never admits one folder and runs
/// in another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FleetKeeperSeed {
    /// Plain wire session id (cwd scope stripped).
    pub(crate) wire: SessionKey,
    /// Cwd scope hash from a scoped controller key; `None` for a plain key.
    pub(crate) scope: Option<String>,
    /// Persisted controller workspace root (verified to be a directory).
    pub(crate) root: String,
    /// `None` for legacy records; only `Some(true)` may reconstruct a runtime cwd hint.
    pub(crate) workspace_has_runtime_hint: Option<bool>,
}

/// `External(_)` kind that wakes an idle master when one of its peers parks on
/// an approval/question, directing it to `peer_list` → `peer_respond`.
pub(crate) const PEER_AWAITING_INPUT_EXTERNAL_KIND: &str = "peer_awaiting_input";

/// `External(_)` kind that wakes the master when a goal-scoped peer finishes a turn.
pub(crate) const GOAL_PROGRESS_EXTERNAL_KIND: &str = "goal_progress";

/// `External(_)` kind enqueued by `octos steer` to wake the steered session.
pub(crate) const STEER_EXTERNAL_KIND: &str = "steer";

/// Steer text; delivered as a standalone user message, never a prompt appendix.
pub(crate) const STEER_META_TEXT: &str = "steer_text";

pub(crate) const STEER_META_ENQUEUED_TS: &str = "steer_enqueued_ts";

/// Hash of (session, ts, text): the steer line's exactly-once identity.
pub(crate) const STEER_META_LINE_HASH: &str = "steer_line_hash";

/// `External(_)` kind a monitor watcher enqueues when its filtered output changes.
/// Matched lines are staged in the monitor-notes sidecar and also carried as a
/// capped preview so the wake turn is self-contained.
pub(crate) const MONITOR_FIRED_EXTERNAL_KIND: &str = "monitor_fired";
pub(crate) const MONITOR_FIRED_GROUP: &str = "monitor-watch";
pub(crate) const MONITOR_META_ID: &str = "monitor_id";
pub(crate) const MONITOR_META_NAME: &str = "monitor_name";
pub(crate) const MONITOR_META_LINE_COUNT: &str = "line_count";
/// Capped preview of the matched lines (full batch is in the sidecar).
pub(crate) const MONITOR_META_LINES_PREVIEW: &str = "lines_preview";
/// Bound goal id for goal-scoped monitors (informational only).
pub(crate) const MONITOR_META_GOAL_ID: &str = "goal_id";
pub(crate) const MONITOR_LINES_PREVIEW_CAP: usize = 2 * 1024;
pub(crate) const MAX_MONITORS_PER_SESSION: usize = 16;

/// `external/monitor_fired/…` key on monitor id + batch hash: a retry of the same
/// observation collapses, distinct observations each wake the master.
pub(crate) fn monitor_fired_dedupe_key(
    session: &SessionKey,
    monitor_id: &str,
    batch_hash: &str,
) -> String {
    format!("external/{MONITOR_FIRED_EXTERNAL_KIND}/{session}/{monitor_id}/{batch_hash}")
}
pub(crate) const PEER_AWAITING_INPUT_META_SLUG: &str = "peer_awaiting_input_slug";
pub(crate) const PEER_AWAITING_INPUT_META_KIND: &str = "peer_awaiting_input_kind";
pub(crate) const PEER_AWAITING_INPUT_META_PROMPT: &str = "peer_awaiting_input_prompt";
pub(crate) const PEER_AWAITING_INPUT_GROUP: &str = "peer-awaiting-input";

/// Delivery status of a `peer_send_input` injection, so the tool never acks
/// success after a durable-persist failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PeerSendInputEnqueueOutcome {
    Queued,
    /// Collapsed onto an already-queued injection with the same occurrence id.
    Duplicate,
    /// Durable write failed and the enqueue was rolled back; caller must error.
    PersistFailed,
}

/// Identity and instruction admitted together for a native workflow peer.
pub(crate) struct PeerAssignment<'a> {
    pub group: &'a str,
    pub target: &'a SessionKey,
    pub profile: &'a str,
    pub slug: &'a str,
    pub occurrence: &'a str,
    pub message: &'a str,
}

impl PeerSendInputEnqueueOutcome {
    pub(crate) fn into_callback_result(
        self,
        slug: &str,
    ) -> Result<octos_ext_peers::PeerSendInputDelivery, String> {
        match self {
            Self::Queued => Ok(octos_ext_peers::PeerSendInputDelivery::Queued),
            Self::Duplicate => Ok(octos_ext_peers::PeerSendInputDelivery::AlreadyQueued),
            Self::PersistFailed => Err(format!(
                "failed to durably queue input for peer '{slug}' (storage write \
                 error) — the injection was not delivered; try again"
            )),
        }
    }
}

/// Keyed on the peer's wire session and the per-call occurrence id: distinct
/// calls never collapse, a same-call retry or re-home does.
pub(crate) fn peer_send_input_dedupe_key(session: &SessionKey, occurrence_id: &str) -> String {
    format!("external/{PEER_SEND_INPUT_EXTERNAL_KIND}/{session}/{occurrence_id}")
}

/// Per-master key: a fleet synthesizes exactly once (gated by `.synthesized`).
pub(crate) fn peer_fleet_synthesis_dedupe_key(master_session: &SessionKey) -> String {
    format!("external/{PEER_FLEET_SYNTHESIS_EXTERNAL_KIND}/{master_session}")
}

/// Keyed on master session + the park's pending id (fresh UUID per park): each
/// park wakes the master at least once, a retry of the same park collapses.
pub(crate) fn peer_awaiting_input_dedupe_key(
    master_session: &SessionKey,
    pending_id: &str,
) -> String {
    format!("external/{PEER_AWAITING_INPUT_EXTERNAL_KIND}/{master_session}/{pending_id}")
}

#[derive(Debug, Clone)]
pub(crate) struct AgentListRequest {
    pub(crate) session_id: Option<SessionKey>,
    pub(crate) profile_id: String,
    pub(crate) connection_profile_id: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct AgentRequest {
    pub(crate) agent_id: String,
    pub(crate) session_id: Option<SessionKey>,
    pub(crate) profile_id: String,
}

#[derive(Debug, Clone)]
pub(crate) struct AgentOutputRequest {
    pub(crate) agent_id: String,
    pub(crate) session_id: Option<SessionKey>,
    pub(crate) profile_id: String,
    pub(crate) cursor: Option<OutputCursor>,
    pub(crate) limit: Option<usize>,
}

#[derive(Debug, Clone)]
pub(crate) struct AgentArtifactReadRequest {
    pub(crate) agent_id: String,
    pub(crate) artifact_id: Option<String>,
    pub(crate) path: Option<String>,
    pub(crate) session_id: Option<SessionKey>,
    pub(crate) profile_id: String,
}

#[derive(Debug, Clone)]
pub(crate) struct GoalSessionRequest {
    pub(crate) session_id: SessionKey,
    pub(crate) profile_id: String,
}

#[derive(Debug, Clone)]
pub(crate) struct GoalSetRequest {
    pub(crate) session_id: SessionKey,
    pub(crate) profile_id: String,
    pub(crate) objective: String,
    pub(crate) status: Option<String>,
    pub(crate) token_budget: Option<u64>,
    pub(crate) transition_actor: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct LoopCreateRequest {
    pub(crate) session_id: SessionKey,
    pub(crate) profile_id: String,
    pub(crate) prompt: Option<String>,
    pub(crate) command: Option<String>,
    pub(crate) interval_seconds: Option<u64>,
    pub(crate) mode: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct LoopListRequest {
    pub(crate) session_id: Option<SessionKey>,
    pub(crate) profile_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LoopControlKind {
    Delete,
    Pause,
    Resume,
    FireNow,
}

#[derive(Debug, Clone)]
pub(crate) struct LoopControlRequest {
    pub(crate) loop_id: String,
    pub(crate) session_id: Option<SessionKey>,
    pub(crate) profile_id: String,
    pub(crate) kind: LoopControlKind,
}

/// Create one monitor; `data_dir` roots the monitor-notes sidecar.
#[derive(Debug, Clone)]
pub(crate) struct MonitorCreateRequest {
    pub(crate) session_id: SessionKey,
    pub(crate) profile_id: String,
    pub(crate) spec: crate::autonomy::monitor_runtime::MonitorSpec,
    pub(crate) data_dir: Option<std::path::PathBuf>,
}

#[derive(Debug, Clone)]
pub(crate) struct MonitorListRequest {
    pub(crate) session_id: Option<SessionKey>,
    pub(crate) profile_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MonitorControlKind {
    Pause,
    Resume,
    Delete,
}

#[derive(Debug, Clone)]
pub(crate) struct MonitorControlRequest {
    pub(crate) monitor_id: String,
    pub(crate) session_id: Option<SessionKey>,
    pub(crate) profile_id: String,
    pub(crate) kind: MonitorControlKind,
}

pub(crate) trait AgentOrchestrator: Send + Sync {
    fn list_agents(&self, request: AgentListRequest) -> Result<Value, RpcError>;
    fn read_agent_status(&self, request: AgentRequest) -> Result<Value, RpcError>;
    fn read_agent_output(&self, request: AgentOutputRequest) -> Result<Value, RpcError>;
    fn list_agent_artifacts(
        &self,
        request: AgentRequest,
        task_id: Option<&str>,
    ) -> Result<Value, RpcError>;
    fn read_agent_artifact(&self, request: AgentArtifactReadRequest) -> Result<Value, RpcError>;
    fn interrupt_agent(&self, request: AgentRequest) -> Result<Value, RpcError>;
    fn close_agent(&self, request: AgentRequest) -> Result<Value, RpcError>;
    fn get_goal(&self, request: GoalSessionRequest) -> Result<Value, RpcError>;
    fn set_goal(&self, request: GoalSetRequest) -> Result<Value, RpcError>;
    fn clear_goal(&self, request: GoalSessionRequest) -> Result<Value, RpcError>;

    fn operator_transition_goal_with_ledger_sync(
        &self,
        request: GoalSessionRequest,
        goal_id: &str,
        action: &str,
        reason: &str,
        ledger_data_dir: Option<&Path>,
    ) -> Result<Value, RpcError> {
        let _ = (goal_id, action, reason, ledger_data_dir);
        Err(method_not_supported_error(
            "session/goal/operator_transition",
            "goal_operator_transition",
            Some(&request.session_id),
            Some(&request.profile_id),
        ))
    }

    /// [`Self::clear_goal`] plus a best-effort sync of the cleared status into the
    /// per-goal SQLite ledger under `ledger_data_dir`; `None` is a plain clear.
    fn clear_goal_with_ledger_sync(
        &self,
        request: GoalSessionRequest,
        ledger_data_dir: Option<&Path>,
    ) -> Result<Value, RpcError> {
        let _ = ledger_data_dir;
        self.clear_goal(request)
    }

    fn create_loop(&self, request: LoopCreateRequest) -> Result<Value, RpcError>;
    fn list_loops(&self, request: LoopListRequest) -> Result<Value, RpcError>;
    fn control_loop(&self, request: LoopControlRequest) -> Result<Value, RpcError>;
    fn create_monitor(&self, request: MonitorCreateRequest) -> Result<Value, RpcError>;
    fn list_monitors(&self, request: MonitorListRequest) -> Result<Value, RpcError>;
    fn control_monitor(&self, request: MonitorControlRequest) -> Result<Value, RpcError>;
}

/// Error for trait methods not implemented by this orchestrator
/// (`UNSUPPORTED_CAPABILITY`, distinct from JSON-RPC `METHOD_NOT_FOUND`).
pub(crate) fn method_not_supported_error(
    method: &str,
    capability: &str,
    session_id: Option<&SessionKey>,
    profile_id: Option<&str>,
) -> RpcError {
    let mut data = serde_json::Map::new();
    data.insert("kind".into(), json!("agent_method_not_supported"));
    data.insert("method".into(), json!(method));
    data.insert("capability".into(), json!(capability));
    data.insert("recoverable".into(), json!(false));
    if let Some(session_id) = session_id {
        data.insert("session_id".into(), json!(session_id));
    }
    if let Some(profile_id) = profile_id {
        data.insert("profile_id".into(), json!(profile_id));
    }
    RpcError::new(
        rpc_error_codes::UNSUPPORTED_CAPABILITY,
        format!("{method} is not implemented on this orchestrator"),
    )
    .with_data(Value::Object(data))
}

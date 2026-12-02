//! Session actor: per-session tokio task that owns tools and processes messages.
//!
//! Replaces the spawn-per-message model in the gateway, eliminating the
//! `set_context()` race condition where shared tools could route messages
//! to the wrong chat.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex as StdMutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use crate::runtime::session_permissions::{gateway_session_permissions, gateway_session_sandbox};
use metrics::counter;
use octos_agent::compaction::CompactionRunner;
use octos_agent::tools::spawn::{
    ChildPromptContextRequest, ChildSessionFailureAction, ChildSessionLifecycleKind,
    ChildSessionLifecyclePayload,
};
use octos_agent::tools::{
    BackgroundResultKind, BackgroundResultPayload, CheckBackgroundTasksTool, MessageTool,
    ReadTaskOutputTool, SendFileTool, SpawnTool, ToolPolicy, ToolRegistry,
};
use octos_agent::{
    Agent, AgentConfig, AgentVerifierConfig, ApprovalDecision, ApprovalRequestEnvelope,
    ApprovalResponsePayload, ApprovalTimeoutBehavior, CompactionSummarizerKind,
    ConversationResponse, EffectivePermissions, HookContext, HookExecutor, HookPayload, HookResult,
    HumanPendingApprovalStore, LoopRetryState, PendingApproval, PendingApprovalDraft,
    PromptContextManager, PromptContextPhase, PromptContextReport, PromptContextRequest,
    TaskSupervisor, TokenTracker, TurnAttachmentContext, WorkspacePolicy, read_workspace_policy,
    workspace_policy_path, write_workspace_policy,
};
use octos_bus::{
    ActiveSessionStore, SessionHandle, SessionManager,
    construction_fence::ConstructionTicket,
    session::{
        ChildSessionContract, ChildSessionFailureAction as PersistedChildSessionFailureAction,
        ChildSessionJoinState, ChildSessionTerminalState,
    },
};
use octos_core::AgentId;
use octos_core::{
    InboundMessage, MAIN_PROFILE_ID, METADATA_SENDER_USER_ID, Message, MessageRole,
    OutboundMessage, SessionKey, SessionScope,
};
use octos_llm::{
    AdaptiveMode, AdaptiveRouter, EmbeddingProvider, FailoverEvent, LlmProvider, ProviderRouter,
    ResponsivenessObserver, pricing::model_pricing,
};
use octos_memory::{EpisodeStore, MemoryStore};
use tokio::sync::{Mutex, Notify, RwLock, Semaphore, mpsc, oneshot};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use crate::autonomy::agent_orchestrator::{InProcessAgentOrchestrator, default_agent_orchestrator};
use crate::autonomy::master_continuation_scheduler::{
    MasterContinuationReason, MasterContinuationRuntimeState, QueuedMasterContinuation,
};
use crate::config::QueueMode;
use crate::context_manager::{
    CompactContextPolicy, ContextManager, ForkPolicy, PromptBuildPolicy, context_ledger_path,
    covered_prompt_message_indices, load_or_rebuild_context_manager,
    persist_context_manager_snapshot, prompt_message_matches,
};
use crate::conversation_outcome::{
    ConversationOutcome, display_incomplete, mark_incomplete, mark_incomplete_usage,
};
use crate::cron_tool::CronTool;
use crate::status_layers::{StatusComposer, UserStatusConfig};

/// #2131: adapts the per-session `ContextManager` to the `RecallTool`'s
/// ledger read-back trait, so an evicted tool output can be re-materialized by
/// its `tool_call_id` without re-execution.
struct SessionToolOutputLedger(Arc<StdMutex<ContextManager>>);

impl octos_agent::tools::ToolOutputLedger for SessionToolOutputLedger {
    fn fetch(&self, tool_call_id: &str) -> Option<String> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .tool_output_by_call_id(tool_call_id)
    }
}
use crate::usage_ledger::{PersistentUsageLedger, UsageCostSource, UsageEvent};
use crate::workflow_runtime::{WorkflowInstance, WorkflowKind};

/// Parameters for dispatching an inbound message to a session actor.
pub struct DispatchParams<'a> {
    pub message: InboundMessage,
    pub image_media: Vec<String>,
    pub attachment_media: Vec<String>,
    pub attachment_prompt: Option<String>,
    pub session_key: SessionKey,
    pub reply_channel: &'a str,
    pub reply_chat_id: &'a str,
    pub status_indicator: Option<Arc<StatusComposer>>,
    pub profile_id: Option<&'a str>,
    /// Owning tenant for upload isolation (#1377 P1.2). Decoupled from
    /// `profile_id` (routing): on a profiled gateway this falls back to the
    /// gateway's own profile, so it is never `None` even when `profile_id`
    /// is (unknown `target_profile_id`), preventing an unscoped bypass.
    pub tenant_id: Option<&'a str>,
    pub system_prompt_override: Option<String>,
    pub sender_user_id: Option<String>,
}

/// Parameters for spawning a new session actor.
pub(crate) struct SpawnParams<'a> {
    session_key: SessionKey,
    channel: &'a str,
    chat_id: &'a str,
    semaphore: Arc<Semaphore>,
    construction_semaphore: Arc<Semaphore>,
    status_indicator: Option<Arc<StatusComposer>>,
    system_prompt_override: Option<String>,
    sender_user_id: Option<String>,
    ticket: Arc<ConstructionTicket>,
    /// Resolved DISPATCH profile = the authoritative owning tenant for this
    /// actor (#1377 codex P1.2). NOT the top-level factory's `profile_id`,
    /// which is `None` for the current-profile gateway — `resolve_dispatch_
    /// profile_id` falls back to the current gateway profile, so this is
    /// `Some(profile)` on a single-profile deploy (e.g. the dspfac fleet).
    tenant_id: Option<String>,
}

/// Parameters for the outbound message forwarder task.
struct ForwarderParams {
    proxy_rx: mpsc::Receiver<OutboundMessage>,
    out_tx: mpsc::Sender<OutboundMessage>,
    session_key: SessionKey,
    channel: String,
    chat_id: String,
    active_sessions: Arc<RwLock<ActiveSessionStore>>,
    pending_messages: PendingMessages,
    sender_user_id: Option<String>,
}

type ActorPublish = Box<dyn FnOnce() + Send + Sync + 'static>;

pub(crate) struct ActorParts {
    tx: mpsc::Sender<ActorMessage>,
    rejection: Option<&'static str>,
    actor: Option<SessionActor>,
    forwarder: Option<ForwarderParams>,
    start: Option<oneshot::Sender<()>>,
    #[cfg(test)]
    test_events: Option<Arc<StdMutex<Vec<String>>>>,
}

impl ActorParts {
    fn cancelled() -> Self {
        Self::rejected("session construction was cancelled; retry")
    }

    fn rejected(reason: &'static str) -> Self {
        let (tx, _rx) = mpsc::channel(1);
        Self {
            tx,
            rejection: Some(reason),
            actor: None,
            forwarder: None,
            start: None,
            #[cfg(test)]
            test_events: None,
        }
    }
}

pub(crate) trait ActorSpawnFactory: Send + Sync + 'static {
    fn spawn(&self, params: SpawnParams<'_>) -> ActorParts;
}

/// Default actor inbox capacity.
const ACTOR_INBOX_SIZE: usize = 32;
const MAX_STARTING_ACTORS: usize = 64;
const MAX_CONCURRENT_FACTORIES: usize = 8;
/// Global pre-inbox admission and fallback terminal-delivery budget. At the
/// limit the gateway stops receiving new work; accepted work stays bounded.
const MAX_OUTSTANDING_DISPATCH_TERMINALS: usize = MAX_STARTING_ACTORS * ACTOR_INBOX_SIZE;

/// Default idle timeout before an actor shuts down (30 minutes).
pub const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 1800;

/// Maximum concurrent overflow tasks per session.
const MAX_OVERFLOW_TASKS: u32 = 5;

/// #2003 — how often a running turn re-stamps its in-flight marker, gated on
/// the turn actually producing tokens. Comfortably under
/// `IN_FLIGHT_STALE_AFTER_MS` (30 min) so a producing turn is never a single
/// missed beat away from being judged abandoned, while being far too coarse to
/// matter for contention.
const IN_FLIGHT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(60);

/// Abort a spawned task when this guard drops, so a helper task cannot outlive
/// the turn that owns it on ANY exit path (return, error, cancellation).
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Bound actor inbox send/ack waits for background terminal delivery.
const BACKGROUND_RESULT_ACK_TIMEOUT: Duration = Duration::from_secs(5);

/// Bound live outbound fanout so persistence never waits indefinitely on a slow channel.
const BACKGROUND_RESULT_FANOUT_TIMEOUT: Duration = Duration::from_secs(5);

/// Wave-4 B3.4 — debounce window for adaptive-router failover push messages.
/// At most one failover line lands on the channel per window so a thrashing
/// router does not spam the bus. Short enough that fallback-to-tertiary or
/// recovery-to-primary inside an incident still surface within a few
/// seconds; long enough to absorb back-to-back retries on the same lane.
const FAILOVER_PUSH_DEBOUNCE: Duration = Duration::from_secs(5);

// ── Peer inbox registry (#436) ─────────────────────────────────────────────

/// Inbox sender map keyed by `"{profile_id}:peer:{slug}"`, shared behind
/// an `Arc<StdMutex<_>>` so [`peer_inbox_registry`] callers can clone the
/// `Arc` and lock independently.
type PeerInboxMap = Arc<StdMutex<HashMap<String, mpsc::Sender<ActorMessage>>>>;

/// Global registry mapping `"{profile_id}:peer:{slug}"` → inbox sender for
/// running peer sessions. Populated by [`ActorRegistry::dispatch`] when a
/// peer session actor spawns; removed on session death / deletion. The
/// [`PeerSendInputTool`] callback reads this to deliver cross-session
/// messages without a TUI round-trip.
static PEER_INBOX_REGISTRY: OnceLock<PeerInboxMap> = OnceLock::new();

/// Get (or init) the global peer inbox registry.
pub fn peer_inbox_registry() -> &'static PeerInboxMap {
    PEER_INBOX_REGISTRY.get_or_init(|| Arc::new(StdMutex::new(HashMap::new())))
}

/// Build the lookup key for a peer session: `"{profile_id}:peer:{slug}"`.
fn peer_inbox_key(profile_id: &str, slug: &str) -> String {
    format!("{profile_id}:peer:{slug}")
}

// ────────────────────────────────────────────────────────────────────────────

const DEFAULT_CONTEXT_COMPACT_RATIO_NUMERATOR: usize = 7;
const DEFAULT_CONTEXT_COMPACT_RATIO_DENOMINATOR: usize = 10;
const DEFAULT_CONTEXT_COMPACT_KEEP_ITEMS: usize = 16;

/// Maximum number of CONSECUTIVE auto-recovery turns the session actor will
/// dispatch in response to spawn_only post-spawn failures before bailing
/// out. The dedup-on-task-id (`recovered_tasks` HashSet) caps repeated
/// signals from the SAME task at 1; this is a separate cap on the chain of
/// distinct task failures (LLM retries the same broken approach with new
/// tool_call_ids and they all fail). Reset to 0 on a user-initiated turn.
///
/// #2020: both caps are applied by
/// [`SessionActor::admit_spawn_only_failure_recovery`] on the continuation
/// queue drain — the single re-entry path — rather than by the retired
/// `ActorMessage::RecoveryHint` handler.
///
/// Default 2 = the LLM gets up to two corrective rounds before the actor
/// gives up and emits a final UI banner ("Background failure could not be
/// recovered after N attempts"). Higher values risk runaway loops on
/// pathological inputs; lower values short-circuit legitimate two-step
/// recoveries (e.g. "pick a valid voice → MiniMax rate-limit on retry").
///
/// Configurable at runtime via `OCTOS_MAX_CONSECUTIVE_RECOVERY_TURNS`. Clamped
/// to `[1, 10]` so a misconfigured env var cannot disable the cap or
/// runaway the loop.
const MAX_CONSECUTIVE_RECOVERY_TURNS: u32 = 2;

#[derive(Debug, Clone, serde::Serialize)]
struct PersistedSessionMessage {
    /// Always `Some` on success: seq is resolved pre-append (#2987), so a
    /// committed row always knows its sequence.
    seq: Option<usize>,
    timestamp: chrono::DateTime<chrono::Utc>,
}

// Since #2987 the canonical writer resolves the committed seq BEFORE the
// append and fails closed, so bus persist Err always means NOT committed;
// the old committed-but-seq-unknown case no longer exists.

/// Review A F-015: resolve the JSON sidecar path for a session's persistent
/// retry-bucket state. Lives under `{data_dir}/sessions/retry_state_{id}.json`
/// where `id` is a filesystem-safe hash of the session key. A collision-free
/// URL-safe encoding would be more correct, but SHA-256 over the raw key is
/// stable, short, and avoids any weird characters so we prefer it.
fn retry_state_sidecar_path(
    data_dir: &std::path::Path,
    session_key: &SessionKey,
) -> std::path::PathBuf {
    hashed_session_sidecar_path(data_dir, session_key, "retry_state", "json")
}

fn turn_ledger_sidecar_path(
    data_dir: &std::path::Path,
    session_key: &SessionKey,
) -> std::path::PathBuf {
    hashed_session_sidecar_path(data_dir, session_key, "turn_ledger", "jsonl")
}

fn hashed_session_sidecar_path(
    data_dir: &std::path::Path,
    session_key: &SessionKey,
    prefix: &str,
    extension: &str,
) -> std::path::PathBuf {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(session_key.0.as_bytes());
    let digest = hasher.finalize();
    let hex = digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    // 16 hex chars = 64 bits: plenty for per-user collision resistance and
    // keeps the filename short. Full digest is available via debug logs.
    let short = &hex[..16];
    data_dir
        .join("sessions")
        .join(format!("{prefix}_{short}.{extension}"))
}

fn verifier_flag_enabled() -> bool {
    verifier_flag_value_enabled(std::env::var("OCTOS_AGENT_VERIFIER").ok().as_deref())
}

fn verifier_flag_value_enabled(value: Option<&str>) -> bool {
    value.is_some_and(|value| matches!(value, "1" | "true" | "TRUE" | "on" | "ON"))
}

/// Review A F-015: read a session's persistent `LoopRetryState` from disk.
/// Returns `LoopRetryState::default()` when the file is missing, empty,
/// unreadable, or malformed — the schema is advisory (the state is safe to
/// reset; the only downside is losing cross-turn accumulation for that
/// session).
fn load_retry_state(path: &std::path::Path) -> LoopRetryState {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return LoopRetryState::default();
    };
    match serde_json::from_str::<LoopRetryState>(&raw) {
        Ok(state) => state,
        Err(error) => {
            warn!(
                path = %path.display(),
                error = %error,
                "retry_state sidecar is malformed; starting fresh"
            );
            LoopRetryState::default()
        }
    }
}

/// Review A F-015: write the session's persistent retry state to disk via
/// the atomic write-then-rename dance already used by session JSONL files.
/// Silently logs failures — the sidecar is best-effort durability and must
/// never block the agent loop.
fn save_retry_state(path: &std::path::Path, state: &LoopRetryState) {
    if let Some(parent) = path.parent() {
        if let Err(error) = std::fs::create_dir_all(parent) {
            warn!(
                path = %parent.display(),
                error = %error,
                "failed to create retry_state sidecar directory"
            );
            return;
        }
    }
    let serialized = match serde_json::to_string_pretty(state) {
        Ok(value) => value,
        Err(error) => {
            warn!(
                path = %path.display(),
                error = %error,
                "failed to serialize retry_state sidecar"
            );
            return;
        }
    };
    let tmp_path = path.with_extension("json.tmp");
    if let Err(error) = std::fs::write(&tmp_path, serialized) {
        warn!(
            path = %tmp_path.display(),
            error = %error,
            "failed to write retry_state sidecar (tmp)"
        );
        return;
    }
    if let Err(error) = std::fs::rename(&tmp_path, path) {
        warn!(
            tmp = %tmp_path.display(),
            path = %path.display(),
            error = %error,
            "failed to rename retry_state sidecar into place"
        );
    }
}

fn context_manager_from_history(session_key: &SessionKey, messages: &[Message]) -> ContextManager {
    ContextManager::from_session_history(session_key.to_string(), None, messages)
}

#[cfg(feature = "api")]
fn context_manager_status_value(manager: &ContextManager) -> serde_json::Value {
    let state = manager.state();
    let last_compaction = manager.compactions().last().map(|record| {
        serde_json::json!({
            "compaction_id": record.compaction_id.as_str(),
            "checkpoint_id": record.checkpoint_id.as_str(),
            "status": record.status,
            "policy_id": record.policy_id,
            "trigger": record.trigger,
            "input_generation": record.input_generation,
            "output_generation": record.output_generation,
            "input_transcript_hash": record.input_transcript_hash,
            "replacement_transcript_hash": record.replacement_transcript_hash,
            "installed_transcript_hash": record.installed_transcript_hash,
            "input_item_count": record.input_item_count,
            "retained_count": record.retained_item_ids.len(),
            "dropped_count": record.dropped_item_ids.len(),
            "summary_item_id": record.summary_item_id.as_ref().map(|id| id.as_str()),
            "token_estimate_before": record.token_estimate_before,
            "token_estimate_after": record.token_estimate_after,
            "error": record.error,
        })
    });
    serde_json::json!({
        "schema": "octos.context.lifecycle.v1",
        "state": state,
        "compaction": {
            "count": manager.compactions().len(),
            "last": last_compaction,
        }
    })
}

fn publish_context_manager_status(session_key: &SessionKey, manager: &ContextManager) {
    #[cfg(feature = "api")]
    crate::api::ui_protocol_transport::update_session_context_status(
        session_key,
        context_manager_status_value(manager),
    );
    #[cfg(not(feature = "api"))]
    let _ = (session_key, manager);
}

fn try_persist_context_manager_snapshot_for_session(
    data_dir: &Path,
    session_key: &SessionKey,
    manager: &ContextManager,
) -> Result<PathBuf, String> {
    persist_context_manager_snapshot(data_dir, &session_key.to_string(), manager)
}

fn persist_context_manager_snapshot_for_session(
    data_dir: &Path,
    session_key: &SessionKey,
    manager: &ContextManager,
) {
    if let Err(error) =
        try_persist_context_manager_snapshot_for_session(data_dir, session_key, manager)
    {
        warn!(
            session = %session_key,
            error = %error,
            "failed to persist context manager snapshot"
        );
    }
}

/// Keep an automatic compaction usable in memory without claiming that its
/// unpersisted generation is installed. The shared status store preserves
/// this marker across later ordinary context publications for the same record.
fn mark_context_manager_compaction_persistence_failed(
    data_dir: &Path,
    session_key: &SessionKey,
    manager: &mut ContextManager,
    operation: &str,
    error: &str,
) {
    let path = context_ledger_path(data_dir, &session_key.to_string());
    let detail = format!(
        "persistence_failed operation={operation} session={} path={} error={error}",
        session_key.0,
        path.display()
    );
    manager.mark_last_compaction_failed(detail);
    #[cfg(feature = "api")]
    {
        let mut status = context_manager_status_value(manager);
        status["degraded"] = serde_json::Value::Bool(true);
        status["persistence_failed"] = serde_json::json!({
            "operation": operation,
            "session": session_key.to_string(),
            "path": path,
            "error": error,
        });
        crate::api::ui_protocol_transport::update_session_context_status(session_key, status);
    }
}

/// Build a per-child [`ContextManager`] by forking the parent session's
/// context (mirroring the AppUI path in
/// `crates/octos-cli/src/api/ui_protocol.rs`). Centralises the wiring so
/// `SessionActor`-spawned children and AppUI-spawned children both
/// inherit a sanitised slice of the parent transcript instead of starting
/// from an ad-hoc empty context. The returned manager is also persisted
/// so resume-from-disk sees the forked state.
fn build_forked_child_context_for_session_actor(
    parent_manager: &Arc<StdMutex<ContextManager>>,
    parent_data_dir: &Path,
    parent_session_key: &SessionKey,
    request: &ChildPromptContextRequest,
) -> (SessionKey, ContextManager) {
    let child_key_string = request.child_session_key.clone().unwrap_or_else(|| {
        let worker_suffix: String = request
            .worker_id
            .chars()
            .map(|ch| {
                if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                    ch
                } else {
                    '_'
                }
            })
            .collect();
        format!("{}#spawn-{}", parent_session_key.base_key(), worker_suffix)
    });
    let child_session_key = SessionKey(child_key_string);
    let child_manager = {
        let parent = parent_manager
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let fork = parent.fork_child_history(&ForkPolicy::default());
        ContextManager::from_forked_child_context(
            child_session_key.to_string(),
            request.task_id.clone(),
            fork,
        )
    };
    publish_context_manager_status(&child_session_key, &child_manager);
    persist_context_manager_snapshot_for_session(
        parent_data_dir,
        &child_session_key,
        &child_manager,
    );
    (child_session_key, child_manager)
}

/// #1020 / M17-B — Build a [`ChildPromptContextManagerFactory`] suitable
/// for [`octos_agent::DelegateTool`] that snapshots the parent's
/// `ContextManager` per child via [`build_forked_child_context_for_session_actor`].
///
/// Mirrors the SpawnTool factory wiring at
/// `session_actor.rs:2704` so delegated children inherit the same
/// sanitised parent transcript fork — without this, `delegate_task`
/// children silently start from an ad-hoc empty context and the
/// audit-trail diverges from the AppUI / SpawnTool paths.
///
/// Returning `None` from the factory keeps legacy callers (no managed
/// `ContextManager` for the parent) on the un-managed code path; the
/// child surfaces this absence via the existing `external_context_*`
/// markers downstream rather than panicking.
pub(crate) fn build_session_actor_delegate_tool_factory(
    parent_manager: Arc<StdMutex<ContextManager>>,
    parent_data_dir: PathBuf,
    parent_session_key: SessionKey,
) -> octos_agent::tools::spawn::ChildPromptContextManagerFactory {
    Arc::new(
        move |request: octos_agent::tools::spawn::ChildPromptContextRequest| {
            let (child_session_key, child_manager) = build_forked_child_context_for_session_actor(
                &parent_manager,
                &parent_data_dir,
                &parent_session_key,
                &request,
            );
            Some(Arc::new(SessionActorPromptContextBridge::new(
                child_session_key,
                parent_data_dir.clone(),
                Arc::new(StdMutex::new(child_manager)),
                // Child/spawn bridges do not hand off Conversation episodes.
                None,
            )) as Arc<dyn PromptContextManager>)
        },
    )
}

fn record_context_manager_message(
    context_manager: &Arc<StdMutex<ContextManager>>,
    session_key: &SessionKey,
    data_dir: &Path,
    message: &Message,
    seq: usize,
) {
    let mut manager = context_manager.lock().unwrap_or_else(|e| e.into_inner());
    let ids = manager.record_persisted_message_merging_prompt_equivalent(message, seq);
    let state = manager.state();
    debug!(
        session = %session_key,
        seq,
        role = message.role.as_str(),
        generated_items = ids.len(),
        generation = state.generation,
        transcript_hash = %state.transcript_hash,
        "context manager shadow transcript recorded persisted session message"
    );
    publish_context_manager_status(session_key, &manager);
    persist_context_manager_snapshot_for_session(data_dir, session_key, &manager);
}

fn committed_message_or_fallback(
    handle: &SessionHandle,
    seq: usize,
    fallback: &Message,
) -> Message {
    handle
        .session()
        .messages
        .get(seq)
        .cloned()
        .unwrap_or_else(|| fallback.clone())
}

fn reset_context_manager_from_history(
    context_manager: &Arc<StdMutex<ContextManager>>,
    session_key: &SessionKey,
    data_dir: &Path,
    messages: &[Message],
) {
    let mut rebuilt = context_manager_from_history(session_key, messages);
    // The canonical rollback/reset already committed; this deliberately
    // starts a new context lineage rather than overwriting from a stale clone.
    rebuilt.mark_ledger_rebuilt();
    let state = rebuilt.state();
    let mut manager = context_manager.lock().unwrap_or_else(|e| e.into_inner());
    *manager = rebuilt;
    publish_context_manager_status(session_key, &manager);
    persist_context_manager_snapshot_for_session(data_dir, session_key, &manager);
    info!(
        session = %session_key,
        generation = state.generation,
        transcript_hash = %state.transcript_hash,
        item_count = state.item_count,
        "context manager shadow transcript rebuilt from session history"
    );
}

fn record_prompt_messages_not_covered_by_context(
    manager: &mut ContextManager,
    policy: &PromptBuildPolicy,
    messages: &[Message],
) {
    let known_messages = manager.for_prompt(policy).messages;
    let covered = covered_prompt_message_indices(messages, &known_messages);
    for (index, message) in messages.iter().enumerate() {
        if covered[index] {
            continue;
        }
        // Mirror of the same exemption in
        // `api::ui_protocol_transport::record_prompt_messages_not_covered_by_context`:
        // skip System messages. The agent's runtime System prompt is
        // re-composed on every turn and prepended fresh to
        // `messages[0]`; recording it here makes the manager stack one
        // `SystemInstruction` item per turn, which `for_prompt` then
        // re-emits and `normalize_system_messages` concatenates into a
        // multi-copy blob. The runtime System is re-applied at the end
        // of `prepare_prompt`, so dropping it here does not lose it.
        if message.role == MessageRole::System {
            continue;
        }
        manager.record_message(message);
    }
}

#[derive(Clone)]
struct LoopPromptContextScratch {
    manager: ContextManager,
    observed_messages: usize,
    /// Cached runtime System captured at TurnStart, reused across
    /// iterations to avoid re-capturing an already-merged `messages[0]`
    /// (see analogue in `AppUiLoopPromptScratch`).
    runtime_system: Option<Message>,
}

struct SessionActorPromptContextBridge {
    session_key: SessionKey,
    data_dir: PathBuf,
    context_manager: Arc<StdMutex<ContextManager>>,
    scratch: StdMutex<Option<LoopPromptContextScratch>>,
    /// #1620: session memory wiring for the once-per-session Conversation
    /// episode handoff after an installed compaction.
    episode_handoff: Option<crate::conversation_episode::BridgeMemoryContext>,
}

impl SessionActorPromptContextBridge {
    fn new(
        session_key: SessionKey,
        data_dir: PathBuf,
        context_manager: Arc<StdMutex<ContextManager>>,
        episode_handoff: Option<crate::conversation_episode::BridgeMemoryContext>,
    ) -> Self {
        Self {
            session_key,
            data_dir,
            context_manager,
            scratch: StdMutex::new(None),
            episode_handoff,
        }
    }

    fn threshold_tokens(request: &PromptContextRequest) -> usize {
        std::env::var("OCTOS_CONTEXT_COMPACT_THRESHOLD_TOKENS")
            .ok()
            .and_then(|raw| raw.parse::<usize>().ok())
            .unwrap_or_else(|| {
                (request.context_window as usize * DEFAULT_CONTEXT_COMPACT_RATIO_NUMERATOR
                    / DEFAULT_CONTEXT_COMPACT_RATIO_DENOMINATOR)
                    .max(1)
            })
    }

    fn keep_items() -> usize {
        std::env::var("OCTOS_CONTEXT_COMPACT_KEEP_ITEMS")
            .ok()
            .and_then(|raw| raw.parse::<usize>().ok())
            .unwrap_or(DEFAULT_CONTEXT_COMPACT_KEEP_ITEMS)
    }

    fn prompt_policy(request: &PromptContextRequest) -> PromptBuildPolicy {
        PromptBuildPolicy {
            include_reasoning: PromptBuildPolicy::reasoning_for_model(&request.model_id),
            supports_media: true,
            max_prompt_token_estimate: None,
            context_pressure_budget: None,
            model_capability_id: format!("{}/{}", request.provider_name, request.model_id),
            redact_memory_events: false,
        }
    }
}

impl PromptContextManager for SessionActorPromptContextBridge {
    fn prepare_prompt(
        &self,
        request: PromptContextRequest,
        messages: &mut Vec<Message>,
    ) -> Result<PromptContextReport, String> {
        let messages_before = messages.len();
        let policy = Self::prompt_policy(&request);
        let mut scratch_guard = self
            .scratch
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if request.phase == PromptContextPhase::TurnStart || scratch_guard.is_none() {
            let mut manager = self
                .context_manager
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            record_prompt_messages_not_covered_by_context(&mut manager, &policy, messages);
            *scratch_guard = Some(LoopPromptContextScratch {
                manager,
                observed_messages: messages.len(),
                runtime_system: None,
            });
        }
        let scratch = scratch_guard
            .as_mut()
            .ok_or_else(|| "prompt context scratch was not initialized".to_string())?;
        if request.phase != PromptContextPhase::TurnStart
            && scratch.observed_messages < messages.len()
        {
            for message in messages.iter().skip(scratch.observed_messages) {
                scratch.manager.record_message(message);
            }
        } else if scratch.observed_messages > messages.len() {
            scratch.observed_messages = messages.len();
        }

        let threshold = Self::threshold_tokens(&request);
        let mut compaction_performed = false;
        if scratch
            .manager
            .should_auto_compact(threshold, policy.include_reasoning)
        {
            let before = scratch.manager.for_prompt(&policy);
            let summary_budget = threshold.clamp(256, 4096) as u32;
            let summary = before.compact_summary(summary_budget);
            let record = scratch.manager.compact_context(
                summary,
                CompactContextPolicy {
                    trigger: format!("agent_loop:{}", request.phase.as_str()),
                    keep_recent_items: Self::keep_items(),
                    include_reasoning_in_budget: policy.include_reasoning,
                    ..CompactContextPolicy::default()
                },
            );
            compaction_performed = true;
            info!(
                session = %self.session_key,
                phase = request.phase.as_str(),
                iteration = request.iteration,
                compaction_id = %record.compaction_id.as_str(),
                checkpoint_id = %record.checkpoint_id.as_str(),
                token_estimate_before = record.token_estimate_before,
                token_estimate_after = ?record.token_estimate_after,
                "context manager compact_context installed for in-loop model prompt"
            );
            publish_context_manager_status(&self.session_key, &scratch.manager);
        }

        // Capture runtime System once per turn at TurnStart, reuse on
        // every Iteration. See the AppUI analogue in
        // `api::ui_protocol_transport::AppUiPromptContextBridge::prepare_prompt`
        // for the duplication concern that motivates the cache.
        if request.phase == PromptContextPhase::TurnStart {
            scratch.runtime_system = messages
                .first()
                .filter(|m| m.role == MessageRole::System)
                .cloned();
        }
        let runtime_system = scratch.runtime_system.clone();
        let frame = scratch.manager.for_prompt(&policy);
        let prompt_replaced = messages.len() != frame.messages.len()
            || messages
                .iter()
                .zip(frame.messages.iter())
                .any(|(left, right)| !prompt_message_matches(left, right));
        *messages = frame.messages;
        if let Some(system) = runtime_system {
            // Merge in place when the frame leads with a System (legacy
            // guard — compaction summaries now render as protected User
            // rows). `normalize_system_messages` runs BEFORE this bridge
            // in the agent loop (`loop_compaction.rs:35`), so
            // multi-System payloads produced here would reach the
            // provider unmerged. Anthropic in particular rejects them
            // outright. See the AppUI analogue in
            // `api::ui_protocol_transport::AppUiPromptContextBridge::prepare_prompt`
            // for the rationale.
            match messages.first_mut() {
                Some(first) if first.role == MessageRole::System => {
                    let existing = std::mem::take(&mut first.content);
                    first.content = if existing.is_empty() {
                        system.content
                    } else {
                        format!("{}\n\n{}", system.content, existing)
                    };
                }
                _ => messages.insert(0, system),
            }
        }
        scratch.observed_messages = messages.len();
        {
            let mut canonical = self
                .context_manager
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            *canonical = scratch.manager.clone();
            publish_context_manager_status(&self.session_key, &canonical);
            if let Err(error) = try_persist_context_manager_snapshot_for_session(
                &self.data_dir,
                &self.session_key,
                &canonical,
            ) {
                warn!(
                    session = %self.session_key,
                    error = %error,
                    "failed to persist automatic in-loop compaction snapshot"
                );
                if compaction_performed {
                    mark_context_manager_compaction_persistence_failed(
                        &self.data_dir,
                        &self.session_key,
                        &mut canonical,
                        "session_actor_in_loop_snapshot",
                        &error,
                    );
                    scratch.manager = canonical.clone();
                }
            }
        }
        // #1620: hand the installed compaction summary off as the session's
        // single Conversation episode. Best-effort (never fails the turn);
        // the durable-id check makes reconnects/restarts idempotent.
        if let Some(handoff) = self.episode_handoff.as_ref() {
            crate::conversation_episode::handoff_conversation_episode(
                &self.context_manager,
                &self.session_key,
                &handoff.profile_id,
                &handoff.workspace_root,
                &handoff.memory,
                handoff.memory_enabled,
                &handoff.embedder,
                &handoff.recall,
                compaction_performed,
            );
        }
        Ok(PromptContextReport {
            prompt_replaced,
            compaction_performed,
            messages_before,
            messages_after: messages.len(),
            token_estimate: Some(frame.report.token_estimate),
            generation: Some(frame.context_state.generation),
        })
    }
}

#[cfg(test)]
mod conversation_episode_bridge_tests {
    use super::*;
    use crate::conversation_episode::test_support::{
        CountingEmbedder, assert_bridge_handed_off, bridge_memory, compacting_turn_start,
        conversation_messages,
    };

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gateway_bridge_hands_installed_compaction_to_conversation_memory() {
        let temp = tempfile::tempdir().unwrap();
        let session_key = SessionKey("gateway-episode-bridge".to_owned());
        let store = Arc::new(EpisodeStore::in_memory().unwrap());
        let embedder = Arc::new(CountingEmbedder::new());
        let manager = ContextManager::new(session_key.0.clone(), None);
        let (workspace, manager) = (temp.path().to_path_buf(), Arc::new(StdMutex::new(manager)));
        let memory = Some(bridge_memory(&store, &embedder, temp.path()));
        let bridge =
            SessionActorPromptContextBridge::new(session_key.clone(), workspace, manager, memory);
        let mut messages = conversation_messages();
        let report = bridge.prepare_prompt(compacting_turn_start(), &mut messages);
        assert!(report.unwrap().compaction_performed);
        assert_bridge_handed_off(&store, &embedder, &session_key, temp.path()).await;
    }
}

/// PR F (M8.10): pick a `thread_id` for an Assistant row when the caller
/// didn't supply one and we want to honor the new-write fail-closed split.
/// Walks `history` backwards for the most-recent User; falls back to a
/// freshly-synthesized UUIDv7 (mirrors the legacy synthesizer's
/// `synth_{seq}` shape but with temporal ordering).
///
/// Use ONLY for foreground turns on linear single-channel transcripts
/// (CLI / telegram / discord) — these never have the concurrent-sibling
/// problem #649 documented (one user at a time on the wire).
fn fallback_thread_id_for_assistant(history: &[Message]) -> String {
    history
        .iter()
        .rev()
        .find(|m| matches!(m.role, MessageRole::User))
        .and_then(|user| {
            user.thread_id
                .clone()
                .or_else(|| user.client_message_id.clone())
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| uuid::Uuid::now_v7().to_string())
}

async fn persist_assistant_message(
    session_handle: &Arc<Mutex<SessionHandle>>,
    context_manager: Option<&Arc<StdMutex<ContextManager>>>,
    session_key: &SessionKey,
    data_dir: &Path,
    content: String,
    media: Vec<String>,
    thread_id: Option<String>,
) -> Option<PersistedSessionMessage> {
    // PR A: prefer the typed constructor when the originating thread is
    // known so the type system rejects a future regression that drops the
    // pre-stamp. `assistant_with_thread` is the structural fix Codex's
    // critique called out for the M8.10 thread-binding bug class
    // (#649 → #664 → #673 → #680 → #738 → #740).
    //
    // M8.10 follow-up (#649): pre-stamp `thread_id` BEFORE handing the
    // message to the canonical persist helper. `add_message_with_seq`'s
    // derivation falls back to "most recent user in history" — for a
    // late-arriving background result that's the WRONG user (a later turn
    // that happened after the originating one). When the caller knows the
    // originating turn (background results carry `originating_thread_id`
    // through `BackgroundResultPayload`), passing it here pins the
    // persisted JSONL row to the correct thread so reload pairs the
    // assistant under the originating user bubble.
    //
    // PR F (M8.10): the fail-closed split in
    // `derive_thread_id_for_new_write` means callers MUST supply
    // `thread_id` for Assistant rows. Foreground turns on linear
    // single-channel transcripts (CLI / telegram / discord) where the
    // session_actor has no `client_message_id` to forward fall back to
    // the load-style derivation here — those channels never have the
    // concurrent-sibling problem #649 documented (one user at a time on
    // the wire), so deriving from the most-recent user is safe.
    let resolved_thread_id = match thread_id {
        Some(tid) if !tid.is_empty() => Some(tid),
        _ => {
            // Linear-channel fallback: derive from history. Holding the
            // lock briefly to read messages is fine — we're about to
            // re-acquire below for the persist itself.
            let handle = session_handle.lock().await;
            handle
                .session()
                .messages
                .iter()
                .rev()
                .find(|m| matches!(m.role, MessageRole::User))
                .and_then(|user| {
                    user.thread_id
                        .clone()
                        .or_else(|| user.client_message_id.clone())
                })
        }
    };
    let mut assistant_msg = match resolved_thread_id {
        Some(tid) if !tid.is_empty() => {
            Message::assistant_with_thread(content, octos_core::ThreadId::new(tid))
        }
        _ => {
            // Orphan assistant (no user in history). Synthesize a stable
            // UUIDv7 thread_id so the persist still succeeds — this
            // mirrors the legacy synthesizer's `synth_{seq}` shape but
            // uses UUIDv7 for temporal ordering. Rare: only fires for
            // System-primer transcripts.
            let synth = uuid::Uuid::now_v7().to_string();
            Message::assistant_with_thread(content, octos_core::ThreadId::new(synth))
        }
    };
    assistant_msg.media = media;
    let timestamp = assistant_msg.timestamp;

    // The owned handle keeps this actor's deletion generation. Its append
    // already takes the canonical persist lock and derives seq from disk.
    let mut handle = session_handle.lock().await;
    match handle.add_message_with_seq(assistant_msg.clone()).await {
        Ok(seq) => {
            drop(handle);
            if let Some(context_manager) = context_manager {
                record_context_manager_message(
                    context_manager,
                    session_key,
                    data_dir,
                    &assistant_msg,
                    seq,
                );
            }
            Some(PersistedSessionMessage {
                seq: Some(seq),
                timestamp,
            })
        }
        Err(error) => {
            warn!(
                session = %session_key,
                error = %error,
                "failed to persist assistant message"
            );
            None
        }
    }
}

fn mark_history_persistence_failure(metadata: &mut serde_json::Value, error: &str) {
    if let Some(map) = metadata.as_object_mut() {
        map.insert(
            "_history_persisted".to_string(),
            serde_json::Value::Bool(false),
        );
        map.insert("partial".to_string(), serde_json::Value::Bool(true));
        map.insert(
            "persistence_error".to_string(),
            serde_json::Value::String(error.to_owned()),
        );
    }
}

fn append_history_persistence_warning(content: String, error: Option<&str>) -> String {
    if error.is_some() {
        format!(
            "{content}\n\n⚠️ Session history was not persisted; this response is partial. See persistence_error metadata."
        )
    } else {
        content
    }
}

/// Poll the session log briefly for the primary turn's assistant reply, then
/// return the freshest history snapshot.
///
/// This exists to fix a stale-history bug on the speculative-overflow path:
/// when a user sends a follow-up while the primary turn is still running, the
/// overflow agent used to read a snapshot taken BEFORE the primary turn
/// started, missing the answer the primary just produced. Polling for a new
/// assistant message lets the overflow re-use that fresh context.
///
/// `pre_primary_assistant_count` is the number of assistant messages observed
/// before the primary turn began. The loop exits once the live snapshot has
/// strictly more, or once the deadline elapses (so a slow primary never blocks
/// the overflow indefinitely — it just runs with whatever context it has).
async fn wait_for_primary_assistant_reply(
    session_handle: &Arc<Mutex<SessionHandle>>,
    max_history: usize,
    pre_primary_assistant_count: usize,
    max_wait: Duration,
    poll_interval: Duration,
) -> Vec<Message> {
    let deadline = Instant::now() + max_wait;
    loop {
        let snapshot: Vec<Message> = {
            let handle = session_handle.lock().await;
            handle.get_history(max_history).to_vec()
        };
        let cur_assistant_count = snapshot
            .iter()
            .filter(|m| matches!(m.role, MessageRole::Assistant))
            .count();
        if cur_assistant_count > pre_primary_assistant_count || Instant::now() >= deadline {
            return snapshot;
        }
        tokio::time::sleep(poll_interval).await;
    }
}

/// Read the optional `client_message_id` field from an InboundMessage's
/// metadata. Empty strings count as absent so the wire schema stays simple
/// for clients that always populate the field.
fn inbound_client_message_id(inbound: &InboundMessage) -> Option<String> {
    inbound
        .metadata
        .get("client_message_id")
        .and_then(|value| value.as_str())
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn inbound_is_master_continuation(inbound: &InboundMessage) -> bool {
    inbound_bool_metadata(inbound, "_master_continuation")
}

fn inbound_is_approval_continuation(inbound: &InboundMessage) -> bool {
    inbound_bool_metadata(inbound, "_approval_continuation")
}

fn inbound_bool_metadata(inbound: &InboundMessage, key: &str) -> bool {
    inbound
        .metadata
        .get(key)
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

/// #2020 — a drained `External("spawn_only_failure")` continuation is
/// stamped `_recovery_turn` by
/// [`SessionActor::synthetic_master_continuation_inbound`].
fn inbound_is_recovery_turn(inbound: &InboundMessage) -> bool {
    inbound_bool_metadata(inbound, "_recovery_turn")
}

/// Inbounds the runtime synthesised for itself, whose prompt is a directive
/// rather than a turn the user took — so no durable user row and no session
/// summary derived from it.
///
/// #2020 — a spawn_only-failure RECOVERY continuation is deliberately
/// excluded. Unlike a goal/loop/child continuation it is not a bare
/// directive: the recovery prompt is the only record of WHY the assistant
/// suddenly re-engaged, and the M8.9 "Design A" constraint requires the model
/// to see it on its next turn. The retired `ActorMessage::RecoveryHint`
/// inbound carried no `_master_continuation` marker and so persisted by
/// default; without this exclusion, moving recovery onto the continuation
/// queue would have silently stopped persisting it — the turn would still
/// run, but the transcript would show an assistant reply with no visible
/// cause and the next turn would lose the failure context entirely.
fn runtime_internal_inbound(inbound: &InboundMessage) -> bool {
    if inbound_is_recovery_turn(inbound) {
        return false;
    }
    inbound_is_master_continuation(inbound) || inbound_is_approval_continuation(inbound)
}

fn approval_path_summary(path: Option<&Path>) -> String {
    path.map(|path| path.to_string_lossy().into_owned())
        .filter(|path| !path.trim().is_empty())
        .unwrap_or_else(|| "(none)".to_string())
}

fn approval_paths_summary(paths: &[PathBuf]) -> String {
    if paths.is_empty() {
        return "(none)".to_string();
    }
    paths
        .iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("\n- ")
}

fn build_approval_continuation_prompt(
    pending: &PendingApproval,
    approved_by: &str,
    result: &octos_agent::tools::ToolResult,
) -> String {
    let status = if result.success { "success" } else { "failure" };
    let output = if result.output.trim().is_empty() {
        "(empty output)"
    } else {
        result.output.trim()
    };
    let files_to_send = approval_paths_summary(&result.files_to_send);
    format!(
        "Internal approval continuation metadata.\n\
         A suspended tool call was resolved by human approval.\n\n\
         Approval title: {title}\n\
         Tool name: {tool_name}\n\
         Tool call id: {tool_id}\n\
         Approved by: {approved_by}\n\
         Execution status: {status}\n\
         Plain output:\n{output}\n\n\
         file_modified: {file_modified}\n\
         files_to_send: {files_to_send}\n\
         This metadata is runtime generated and is not a user-authored request.",
        title = pending.request.title,
        tool_name = pending.request.tool_name,
        tool_id = pending.tool_id,
        file_modified = approval_path_summary(result.file_modified.as_deref()),
    )
}

fn build_approval_continuation_inbound(
    channel: &str,
    chat_id: &str,
    pending: &PendingApproval,
    approved_by: &str,
    result: &octos_agent::tools::ToolResult,
) -> InboundMessage {
    let mut metadata = serde_json::Map::new();
    metadata.insert(
        "_approval_continuation".to_string(),
        serde_json::json!(true),
    );
    metadata.insert(
        "approval_request_id".to_string(),
        serde_json::json!(pending.request.request_id),
    );
    metadata.insert(
        "approval_tool_name".to_string(),
        serde_json::json!(pending.request.tool_name),
    );
    metadata.insert(
        "approval_execution_success".to_string(),
        serde_json::json!(result.success),
    );
    if let Some(path) = &result.file_modified {
        metadata.insert(
            "file_modified".to_string(),
            serde_json::json!(path.to_string_lossy()),
        );
    }
    if !result.files_to_send.is_empty() {
        metadata.insert(
            "files_to_send".to_string(),
            serde_json::json!(
                result
                    .files_to_send
                    .iter()
                    .map(|path| path.to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
            ),
        );
    }

    InboundMessage {
        channel: channel.to_string(),
        sender_id: "octos-runtime".to_string(),
        chat_id: chat_id.to_string(),
        content: build_approval_continuation_prompt(pending, approved_by, result),
        timestamp: chrono::Utc::now(),
        media: vec![],
        metadata: serde_json::Value::Object(metadata),
        message_id: None,
        origin: octos_core::MessageOrigin::Synthetic,
    }
}

/// Decide whether forced-workflow keyword detection may run on this turn.
///
/// #1455: detection must only see EXTERNAL user traffic. Synthetic
/// self-messages (child-completion notices, master continuations, recovery
/// turns) embed workflow labels in their text — a deep-research completion
/// notice always contains "Deep research" — so running detection on them
/// respawns the workflow they report on: an unbounded feedback loop that is
/// independent of child success/failure.
///
/// The `_completion_review` metadata check predates `MessageOrigin` and
/// stays as defense in depth; `origin` is the load-bearing gate because it
/// covers every synthetic producer by construction instead of requiring
/// each one to opt out by flag.
fn forced_workflow_detection_allowed(
    inbound: &InboundMessage,
    actor_channel: &str,
    image_media: &[String],
    attachment_media: &[String],
) -> bool {
    if !image_media.is_empty() || !attachment_media.is_empty() {
        return false;
    }
    if actor_channel == "system" {
        return false;
    }
    if !inbound.is_external_user() {
        return false;
    }
    if inbound
        .metadata
        .get("_completion_review")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        return false;
    }
    true
}

fn site_preview_url_for_session(session_key: &SessionKey, user_workspace: &Path) -> Option<String> {
    let topic = session_key.topic()?;
    let profile_id = session_key.profile_id().unwrap_or(MAIN_PROFILE_ID);
    let expected = crate::project_templates::build_site_project_metadata(
        profile_id,
        crate::project_templates::preview_session_id(session_key),
        topic,
        user_workspace,
    )?;
    let project_dir = user_workspace.join(&expected.project_dir);
    crate::project_templates::read_site_project_metadata(&project_dir)
        .map(|metadata| metadata.preview_url)
        .or(Some(expected.preview_url))
        .filter(|value| !value.trim().is_empty())
}

fn finalize_assistant_content(
    session_key: &SessionKey,
    user_workspace: &Path,
    content: &str,
) -> String {
    let content = strip_invoke_tags(content).trim().to_string();
    let is_site = session_key
        .topic()
        .is_some_and(|topic| topic == "site" || topic.starts_with("site "));
    if !is_site || content.trim().is_empty() || content.contains("/api/preview/") {
        return content;
    }

    let Some(preview_url) = site_preview_url_for_session(session_key, user_workspace) else {
        return content;
    };

    format!("{content}\n\nPreview URL: {preview_url}")
}

async fn send_outbound_with_timeout(
    session_key: &SessionKey,
    out_tx: &mpsc::Sender<OutboundMessage>,
    message: OutboundMessage,
    fanout_kind: &'static str,
) -> bool {
    match tokio::time::timeout(BACKGROUND_RESULT_FANOUT_TIMEOUT, out_tx.send(message)).await {
        Ok(Ok(())) => {
            record_result_delivery(fanout_kind, "sent", "assistant");
            true
        }
        Ok(Err(error)) => {
            record_result_delivery(fanout_kind, "channel_closed", "assistant");
            warn!(
                session = %session_key,
                error = %error,
                fanout_kind,
                "failed to fan out outbound message"
            );
            false
        }
        Err(_) => {
            record_result_delivery(fanout_kind, "timeout", "assistant");
            warn!(
                session = %session_key,
                timeout_ms = BACKGROUND_RESULT_FANOUT_TIMEOUT.as_millis(),
                fanout_kind,
                "timed out while fanning out outbound message"
            );
            false
        }
    }
}

/// M8.10 PR #2: optional `thread_id` is the user message's
/// client_message_id. When present, the outbound the helper emits is
/// tagged with `thread_id` metadata so the API channel can stamp SSE
/// payloads with the correct per-cmid routing key.
#[allow(clippy::too_many_arguments)]
async fn persist_terminal_reply_and_fanout(
    session_handle: &Arc<Mutex<SessionHandle>>,
    context_manager: Option<&Arc<StdMutex<ContextManager>>>,
    session_key: &SessionKey,
    data_dir: &Path,
    out_tx: &mpsc::Sender<OutboundMessage>,
    channel: &str,
    chat_id: &str,
    reply_to: Option<String>,
    content: String,
    media: Vec<String>,
    thread_id: Option<&str>,
) -> bool {
    let Some(_persisted) = persist_assistant_message(
        session_handle,
        context_manager,
        session_key,
        data_dir,
        content.clone(),
        media.clone(),
        thread_id.map(str::to_string),
    )
    .await
    else {
        record_result_delivery("terminal_reply", "history_not_persisted", "assistant");
        warn!(
            session = %session_key,
            "skipping live fanout because terminal reply was not persisted"
        );
        return false;
    };

    let mut metadata = serde_json::json!({});
    if let Some(tid) = thread_id {
        if !tid.is_empty() {
            if let Some(map) = metadata.as_object_mut() {
                map.insert(
                    "thread_id".to_string(),
                    serde_json::Value::String(tid.to_string()),
                );
            }
        }
    }

    send_outbound_with_timeout(
        session_key,
        out_tx,
        OutboundMessage {
            channel: channel.to_string(),
            chat_id: chat_id.to_string(),
            content,
            reply_to,
            media,
            metadata,
        },
        "terminal_reply",
    )
    .await
}

const CHILD_SESSION_HISTORY_COPY: usize = 6;

fn child_session_lifecycle_kind_label(kind: ChildSessionLifecycleKind) -> &'static str {
    match kind {
        ChildSessionLifecycleKind::Spawned => "spawned",
        ChildSessionLifecycleKind::Completed => "completed",
        ChildSessionLifecycleKind::RetryableFailed => "retryable_failed",
        ChildSessionLifecycleKind::TerminalFailed => "terminal_failed",
    }
}

fn record_child_session_lifecycle(kind: ChildSessionLifecycleKind, outcome: &'static str) {
    counter!(
        "octos_child_session_lifecycle_total",
        "kind" => child_session_lifecycle_kind_label(kind).to_string(),
        "outcome" => outcome.to_string()
    )
    .increment(1);
}

fn record_timeout(reason: &'static str) {
    counter!("octos_timeout_total", "reason" => reason.to_string()).increment(1);
}

fn record_retry(reason: &'static str) {
    counter!("octos_retry_total", "reason" => reason.to_string()).increment(1);
}

/// Collect per-node cost rows from a turn's tool-result side-channel
/// metadata into a flat array suitable for the SSE `done` event.
///
/// Bug 3 / W1.G4 — tools (today: `run_pipeline`) surface per-node cost
/// rows via `ToolResult.structured_metadata` keyed under `"node_costs"`.
/// The session actor walks every tool result and concatenates the rows so
/// the dashboard CostBreakdown panel sees one cost row per pipeline node
/// regardless of how many `run_pipeline` calls fired during the turn.
///
/// Returns an empty vector when no tool surfaced cost rows — the caller
/// only writes the `node_costs` key on the SSE event when this is
/// non-empty so legacy clients keep their byte-for-byte payload shape.
fn collect_node_costs(tool_results: &[(String, serde_json::Value)]) -> Vec<serde_json::Value> {
    let mut all_node_costs: Vec<serde_json::Value> = Vec::new();
    for (_tool_call_id, meta) in tool_results {
        if let Some(arr) = meta.get("node_costs").and_then(|v| v.as_array()) {
            all_node_costs.extend(arr.iter().cloned());
        }
    }
    all_node_costs
}

fn record_result_delivery(path: &'static str, outcome: &'static str, kind: &'static str) {
    counter!(
        "octos_result_delivery_total",
        "path" => path.to_string(),
        "outcome" => outcome.to_string(),
        "kind" => kind.to_string()
    )
    .increment(1);
}

fn child_session_spawn_note(payload: &ChildSessionLifecyclePayload) -> String {
    let mut lines = vec![
        format!(
            "[Background child session created for \"{}\"]",
            payload.task_label
        ),
        format!("Parent session: {}", payload.parent_session_key),
        format!("Child session: {}", payload.child_session_key),
    ];
    if let Some(ref workflow_kind) = payload.workflow_kind {
        lines.push(format!("Workflow: {workflow_kind}"));
    }
    if let Some(ref phase) = payload.current_phase {
        lines.push(format!("Phase: {phase}"));
    }
    lines.push(format!("Instruction: {}", payload.instruction));
    lines.join("\n")
}

fn child_session_terminal_state(
    kind: ChildSessionLifecycleKind,
) -> Option<ChildSessionTerminalState> {
    match kind {
        ChildSessionLifecycleKind::Completed => Some(ChildSessionTerminalState::Completed),
        ChildSessionLifecycleKind::RetryableFailed => {
            Some(ChildSessionTerminalState::RetryableFailure)
        }
        ChildSessionLifecycleKind::TerminalFailed => {
            Some(ChildSessionTerminalState::TerminalFailure)
        }
        ChildSessionLifecycleKind::Spawned => None,
    }
}

fn child_session_failure_action_label(action: ChildSessionFailureAction) -> &'static str {
    match action {
        ChildSessionFailureAction::Retry => "retry",
        ChildSessionFailureAction::Escalate => "escalate",
    }
}

fn persisted_child_session_failure_action(
    action: ChildSessionFailureAction,
) -> PersistedChildSessionFailureAction {
    match action {
        ChildSessionFailureAction::Retry => PersistedChildSessionFailureAction::Retry,
        ChildSessionFailureAction::Escalate => PersistedChildSessionFailureAction::Escalate,
    }
}

fn child_session_terminal_note(
    payload: &ChildSessionLifecyclePayload,
    join_state: ChildSessionJoinState,
) -> String {
    let mut lines = vec![match payload.kind {
        ChildSessionLifecycleKind::Completed => {
            format!("Background task \"{}\" completed.", payload.task_label)
        }
        ChildSessionLifecycleKind::RetryableFailed => {
            format!(
                "Background task \"{}\" failed and may be retried.",
                payload.task_label
            )
        }
        ChildSessionLifecycleKind::TerminalFailed => {
            format!("Background task \"{}\" failed.", payload.task_label)
        }
        ChildSessionLifecycleKind::Spawned => {
            format!("Background task \"{}\" spawned.", payload.task_label)
        }
    }];
    if let Some(ref workflow_kind) = payload.workflow_kind {
        lines.push(format!("Workflow: {workflow_kind}"));
    }
    if let Some(ref phase) = payload.current_phase {
        lines.push(format!("Phase: {phase}"));
    }
    lines.push(format!(
        "Join state: {}",
        match join_state {
            ChildSessionJoinState::Joined => "joined",
            ChildSessionJoinState::Orphaned => "orphaned",
        }
    ));
    if let Some(action) = payload.failure_action {
        lines.push(format!(
            "Failure action: {}",
            child_session_failure_action_label(action)
        ));
        lines.push(
            match action {
                ChildSessionFailureAction::Retry => {
                    "Next step: retry from the parent session when prerequisites recover."
                }
                ChildSessionFailureAction::Escalate => {
                    "Next step: escalate to the parent session or user; do not blindly retry."
                }
            }
            .to_string(),
        );
    }
    if !payload.output_files.is_empty() {
        lines.push("Output files:".to_string());
        lines.extend(payload.output_files.iter().map(|path| format!("- {path}")));
    }
    if let Some(ref error) = payload.error {
        lines.push(format!("Error: {error}"));
    }
    lines.join("\n")
}

async fn persist_child_session_lifecycle(
    data_dir: &Path,
    payload: &ChildSessionLifecyclePayload,
) -> eyre::Result<bool> {
    let parent_key = SessionKey(payload.parent_session_key.clone());
    let child_key = SessionKey(payload.child_session_key.clone());
    let parent_exists = SessionHandle::try_session_exists(data_dir, &parent_key)?;

    match payload.kind {
        ChildSessionLifecycleKind::Spawned => {
            SessionHandle::fork_from_parent_if_missing(
                data_dir,
                &parent_key,
                &child_key,
                CHILD_SESSION_HISTORY_COPY,
            )
            .await?;

            let note = child_session_spawn_note(payload);
            let mut child = SessionHandle::try_open(data_dir, &child_key)?;
            let exists = child
                .session()
                .messages
                .iter()
                .any(|message| message.role == MessageRole::System && message.content == note);
            if !exists {
                child.add_message(Message::system(note)).await?;
            }

            let contract = ChildSessionContract {
                task_id: payload.task_id.clone(),
                task_label: payload.task_label.clone(),
                parent_session_key: payload.parent_session_key.clone(),
                child_session_key: payload.child_session_key.clone(),
                workflow_kind: payload.workflow_kind.clone(),
                current_phase: payload.current_phase.clone(),
                terminal_state: None,
                join_state: None,
                joined_at: None,
                failure_action: None,
                error: None,
                output_files: Vec::new(),
            };
            // Canonical locked path: a contract write is a whole-file
            // read-modify-write, and every fanout child stamps the SHARED
            // parent session — two children terminating together with their
            // own stale handles silently erase each other's contract (the
            // stuck-un-Joined race). The helper holds the per-key persist
            // lock across open→mutate→rewrite.
            let _ = octos_bus::session::upsert_child_contract_through_canonical_path(
                data_dir,
                &child_key,
                contract.clone(),
            )
            .await?;
            if parent_exists {
                let _ = octos_bus::session::upsert_child_contract_through_canonical_path(
                    data_dir,
                    &parent_key,
                    contract,
                )
                .await?;
            }
            record_child_session_lifecycle(ChildSessionLifecycleKind::Spawned, "persisted");
            Ok(parent_exists)
        }
        ChildSessionLifecycleKind::Completed
        | ChildSessionLifecycleKind::RetryableFailed
        | ChildSessionLifecycleKind::TerminalFailed => {
            if parent_exists {
                SessionHandle::fork_from_parent_if_missing(
                    data_dir,
                    &parent_key,
                    &child_key,
                    CHILD_SESSION_HISTORY_COPY,
                )
                .await?;
            }
            let terminal_state = child_session_terminal_state(payload.kind)
                .expect("terminal child lifecycle should have a state");
            let join_state = if parent_exists {
                ChildSessionJoinState::Joined
            } else {
                ChildSessionJoinState::Orphaned
            };
            let note = child_session_terminal_note(payload, join_state.clone());
            let mut child = SessionHandle::try_open(data_dir, &child_key)?;
            let exists =
                child.session().messages.iter().any(|message| {
                    message.role == MessageRole::Assistant && message.content == note
                });
            if !exists {
                // PR F (M8.10): the child session terminal note is a
                // synthetic Assistant row injected by the lifecycle
                // helper. Use the linear-channel fallback to derive a
                // thread_id from the child's history (or synthesize
                // a UUIDv7 if the child is brand new).
                let tid = fallback_thread_id_for_assistant(&child.session().messages);
                let note_msg = Message::assistant_with_thread(note, octos_core::ThreadId::new(tid));
                child.add_message(note_msg).await?;
            }
            let contract = ChildSessionContract {
                task_id: payload.task_id.clone(),
                task_label: payload.task_label.clone(),
                parent_session_key: payload.parent_session_key.clone(),
                child_session_key: payload.child_session_key.clone(),
                workflow_kind: payload.workflow_kind.clone(),
                current_phase: payload.current_phase.clone(),
                terminal_state: Some(terminal_state),
                join_state: Some(join_state.clone()),
                joined_at: if matches!(join_state, ChildSessionJoinState::Joined) {
                    Some(chrono::Utc::now())
                } else {
                    None
                },
                failure_action: payload
                    .failure_action
                    .map(persisted_child_session_failure_action),
                error: payload.error.clone(),
                output_files: payload.output_files.clone(),
            };
            // Canonical locked path — see the Spawned arm. This terminal arm
            // is the production-documented race: two children completing
            // together each rewrote the parent from a stale snapshot, and the
            // loser's terminal contract reverted to pre-terminal.
            let _ = octos_bus::session::upsert_child_contract_through_canonical_path(
                data_dir,
                &child_key,
                contract.clone(),
            )
            .await?;
            if parent_exists {
                let _ = octos_bus::session::upsert_child_contract_through_canonical_path(
                    data_dir,
                    &parent_key,
                    contract,
                )
                .await?;
            }
            record_child_session_lifecycle(
                payload.kind,
                if matches!(join_state, ChildSessionJoinState::Joined) {
                    "joined"
                } else {
                    "orphaned"
                },
            );
            Ok(matches!(join_state, ChildSessionJoinState::Joined))
        }
    }
}

fn resolve_builtin_slides_styles_dir(data_dir: &std::path::Path) -> Option<std::path::PathBuf> {
    let current_profile_id = data_dir
        .parent()
        .and_then(|parent| parent.file_name())
        .and_then(|name| name.to_str())
        .filter(|value| !value.is_empty())
        .map(|value| value.to_string());

    let family_root_profile = current_profile_id
        .as_deref()
        .and_then(|value| value.split("--").next())
        .filter(|value| !value.is_empty())
        .map(|value| value.to_string());

    let octos_home = data_dir
        .ancestors()
        .nth(3)
        .map(std::path::Path::to_path_buf);

    let mut candidates = Vec::new();
    candidates.push(data_dir.join("skills").join("mofa-slides").join("styles"));

    if let Some(ref home) = octos_home {
        candidates.push(home.join("skills").join("mofa-slides").join("styles"));

        if let Some(ref root_profile) = family_root_profile {
            candidates.push(
                home.join("profiles")
                    .join(root_profile)
                    .join("data")
                    .join("skills")
                    .join("mofa-slides")
                    .join("styles"),
            );
        }
    }

    candidates.into_iter().find(|candidate| candidate.is_dir())
}

pub(crate) use crate::pending_messages::{PendingBufferResult, PendingMessages};

/// Shared lookup table for session-scoped background task supervisors.
#[derive(Default, Clone)]
pub struct SessionTaskQueryStore {
    /// Per-session list of registered supervisors, oldest-first. A session
    /// accumulates more than one when a long-running `spawn_only` task spawned
    /// in an earlier turn is still live (its worker holds that turn's
    /// supervisor alive via `Arc<ToolRegistry>`) while a later turn registers a
    /// fresh supervisor — `ToolRegistry::snapshot_excluding` builds a NEW
    /// `TaskSupervisor` per turn. Keeping all live ones (rather than
    /// overwriting) lets `cancel_task` reach the supervisor whose cancel token
    /// the live worker actually polls; cancelling through a later turn's
    /// supervisor would only fire a useless fresh token.
    supervisors: Arc<StdMutex<HashMap<String, Vec<SessionTaskQueryEntry>>>>,
}

struct SessionTaskQueryEntry {
    supervisor: Weak<TaskSupervisor>,
    data_dir: PathBuf,
}

fn task_response_path(data_dir: &Path, path: &str) -> String {
    octos_bus::file_handle::encode_profile_file_handle(data_dir, Path::new(path))
        .unwrap_or_else(|| path.to_string())
}

fn task_runtime_detail_for_response(
    detail: Option<&str>,
) -> (serde_json::Value, Option<String>, Option<String>) {
    let runtime_detail = match detail {
        Some(detail) => serde_json::from_str(detail)
            .unwrap_or_else(|_| serde_json::Value::String(detail.to_string())),
        None => serde_json::Value::Null,
    };
    let workflow_kind = runtime_detail
        .get("workflow_kind")
        .and_then(|value| value.as_str())
        .map(ToOwned::to_owned);
    let current_phase = runtime_detail
        .get("current_phase")
        .and_then(|value| value.as_str())
        .map(ToOwned::to_owned);
    (runtime_detail, workflow_kind, current_phase)
}

fn sanitize_task_for_response(
    data_dir: &Path,
    task: &octos_agent::BackgroundTask,
) -> serde_json::Value {
    let (runtime_detail, workflow_kind, current_phase) =
        task_runtime_detail_for_response(task.runtime_detail.as_deref());
    serde_json::json!({
        "id": task.id,
        "tool_name": task.tool_name,
        "tool_call_id": task.tool_call_id,
        "parent_session_key": task.parent_session_key,
        "child_session_key": task.child_session_key,
        "status": task.status,
        "lifecycle_state": task.lifecycle_state(),
        "started_at": task.started_at,
        "updated_at": task.updated_at,
        "completed_at": task.completed_at,
        "runtime_state": task.runtime_state,
        "runtime_detail": runtime_detail,
        "workflow_kind": workflow_kind,
        "current_phase": current_phase,
        "child_terminal_state": task.child_terminal_state,
        "child_join_state": task.child_join_state,
        "child_joined_at": task.child_joined_at,
        "child_failure_action": task.child_failure_action,
        // #966 / M13-B — surface the new BackgroundTask projection
        // fields. Each is Option-typed; absent values serialize as
        // null, which the AppUI TaskListProjection treats as None
        // (its fields use `#[serde(default)]`). Existing snapshots
        // without these fields surface as null/None, so the wire
        // shape stays backwards-compatible.
        "source": task.source,
        "role": task.role,
        "summary": task.summary,
        "artifact_count": task.artifact_count,
        "runtime_policy_stamp": task.runtime_policy_stamp,
        "output_files": task.output_files.iter().map(|path| task_response_path(data_dir, path)).collect::<Vec<_>>(),
        "error": task.error,
        "session_key": task.session_key,
    })
}

// Install the actual gateway change/terminal sinks before persistence restore.
fn install_gateway_task_status_sinks(
    supervisor: &TaskSupervisor,
    tx: mpsc::Sender<ActorMessage>,
    data_dir: PathBuf,
    orchestrator: InProcessAgentOrchestrator,
) {
    let change_runtime = orchestrator.clone();
    supervisor.set_on_change(move |task| {
        forward_task_status_to_actor_inbox(&change_runtime, &tx, &data_dir, task);
    });
    supervisor.set_on_terminal(move |event| {
        orchestrator.route_terminal_event_to_continuation_queue(event, None);
    });
}

/// Forward a `BackgroundTask` snapshot from the supervisor's
/// `set_on_change` callback into the session actor's bounded inbox.
///
/// **Terminal updates** (`completed` / `failed` / `cancelled`) MUST NOT
/// be dropped under inbox backpressure — dropping one leaves any SSE /
/// UI consumer stuck on `running` (M9 review finding #6). On try_send
/// failure the helper upgrades to a spawned `tx.send().await` bounded
/// by [`BACKGROUND_RESULT_ACK_TIMEOUT`] so the update is durable
/// through transient backpressure but does not pile up zombies if the
/// actor is permanently gone.
///
/// **Non-terminal updates** are coalesce-friendly (the next update
/// overwrites) and stay on the non-blocking `try_send` fast-path.
fn forward_task_status_to_actor_inbox(
    orchestrator: &InProcessAgentOrchestrator,
    tx: &tokio::sync::mpsc::Sender<ActorMessage>,
    data_dir: &Path,
    task: &octos_agent::BackgroundTask,
) {
    // Channel/gateway SessionActor keys carry the profile
    // (`profile:channel:chat`), so the key-derived fallback inside
    // `upsert_background_task_agent` resolves the right profile here; the
    // AppUI/serve bare-key path threads its runtime profile explicitly
    // (see `forward_task_progress_to_channel`).
    if let Err(error) = orchestrator.upsert_background_task_agent(task, None) {
        // This observer mirrors an existing source task. Report failure while
        // still forwarding that task's truthful status to its owning actor.
        tracing::warn!(task_id = %task.id, error = %error.message,
            "background task mirror admission failed");
    }

    let task_json = sanitize_task_for_response(data_dir, task);
    let Ok(json) = serde_json::to_string(&task_json) else {
        return;
    };
    let msg = ActorMessage::TaskStatusChanged { task_json: json };
    let Err(tokio::sync::mpsc::error::TrySendError::Full(msg)) = tx.try_send(msg) else {
        // Either Ok (delivered) or Closed (actor gone — nothing to deliver to).
        return;
    };
    counter!(
        "session_actor.task_status.try_send.full",
        "terminal" => task.status.is_terminal().to_string()
    )
    .increment(1);
    if !task.status.is_terminal() {
        return;
    }
    let durable_tx = tx.clone();
    let task_id = task.id.clone();
    let lifecycle = task.lifecycle_state();
    tokio::spawn(async move {
        match tokio::time::timeout(BACKGROUND_RESULT_ACK_TIMEOUT, durable_tx.send(msg)).await {
            Ok(Ok(())) => {}
            Ok(Err(_send_err)) => {
                tracing::debug!(
                    target: "octos::session_actor",
                    %task_id,
                    ?lifecycle,
                    "terminal task_status_changed dropped: actor inbox closed"
                );
            }
            Err(_elapsed) => {
                counter!("session_actor.task_status.timeout.terminal").increment(1);
                tracing::warn!(
                    target: "octos::session_actor",
                    %task_id,
                    ?lifecycle,
                    timeout_ms = BACKGROUND_RESULT_ACK_TIMEOUT.as_millis() as u64,
                    "terminal task_status_changed timed out under sustained backpressure"
                );
            }
        }
    });
}

impl SessionTaskQueryStore {
    pub fn register(
        &self,
        session_key: &SessionKey,
        supervisor: &Arc<TaskSupervisor>,
        data_dir: &Path,
    ) {
        let mut guard = self.supervisors.lock().unwrap_or_else(|e| e.into_inner());
        let entries = guard.entry(session_key.to_string()).or_default();
        // Drop entries whose supervisor has been dropped (its turn ended with
        // no live task holding it), then dedup: if this exact supervisor is
        // already registered, just refresh its data_dir. Otherwise append at
        // the end so the per-session order stays oldest-first — `cancel_task`
        // scans oldest-first to prefer the supervisor the live worker polls.
        entries.retain(|entry| entry.supervisor.strong_count() > 0);
        for entry in entries.iter_mut() {
            if let Some(existing) = entry.supervisor.upgrade() {
                if Arc::ptr_eq(&existing, supervisor) {
                    entry.data_dir = data_dir.to_path_buf();
                    return;
                }
            }
        }
        entries.push(SessionTaskQueryEntry {
            supervisor: Arc::downgrade(supervisor),
            data_dir: data_dir.to_path_buf(),
        });
    }

    /// Return every live supervisor + data dir registered for `session_key`,
    /// oldest-first, pruning entries whose `Arc<TaskSupervisor>` has dropped
    /// (and the session key entirely when none remain). A session has more
    /// than one when an earlier turn's supervisor is still alive — a live
    /// `spawn_only` worker holds it — alongside a later turn's fresh one.
    fn live_entries_for_session(&self, session_key: &str) -> Vec<(Arc<TaskSupervisor>, PathBuf)> {
        let mut guard = self.supervisors.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entries) = guard.get_mut(session_key) else {
            return Vec::new();
        };
        let mut live = Vec::new();
        entries.retain(|entry| match entry.supervisor.upgrade() {
            Some(supervisor) => {
                live.push((supervisor, entry.data_dir.clone()));
                true
            }
            None => false,
        });
        if entries.is_empty() {
            guard.remove(session_key);
        }
        live
    }

    /// Return the JSON task list for `session_key` and every reachable
    /// descendant session. The walk follows each task's
    /// [`octos_agent::BackgroundTask::child_session_key`] to the next
    /// supervisor (when one is registered and still alive) so that, e.g., a
    /// `run_pipeline` task running inside a child session shows up in its
    /// parent's `/api/sessions/:id/tasks` view. Without this, UIs cannot
    /// correlate the parent's rendered tool_call_id bubble with the actual
    /// child-session task.
    ///
    /// Traversal is breadth-first with a `visited` guard so cycles or
    /// duplicate child keys do not trigger redundant work. Auth/ownership
    /// checks happen at the API layer for the parent — descendants inherit
    /// access by virtue of being spawned from the authorized parent.
    pub fn query_json(&self, session_key: &str) -> serde_json::Value {
        let mut tasks: Vec<serde_json::Value> = Vec::new();
        let mut visited: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut queue: std::collections::VecDeque<String> = std::collections::VecDeque::new();
        queue.push_back(session_key.to_string());
        visited.insert(session_key.to_string());

        let mut seen_task_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
        while let Some(current) = queue.pop_front() {
            // A session may have several live supervisors (an earlier-turn task
            // still running while a later turn registered a fresh supervisor);
            // walk them oldest-first and dedup by task id, since a restored
            // copy of the same task can surface in more than one supervisor.
            for (supervisor, data_dir) in self.live_entries_for_session(&current) {
                // Freshen stale cross-turn copies from the ledger first (codex
                // P2): a later supervisor's restored copy is frozen at restore
                // time, so a finished task could otherwise surface as running
                // once its owning supervisor drops.
                let _ = supervisor.refresh_from_persistence();
                for task in supervisor.get_tasks_for_session(&current) {
                    if !seen_task_ids.insert(task.id.clone()) {
                        continue;
                    }
                    if let Some(child_key) = task.child_session_key.as_deref() {
                        if visited.insert(child_key.to_string()) {
                            queue.push_back(child_key.to_string());
                        }
                    }
                    tasks.push(sanitize_task_for_response(&data_dir, &task));
                }
            }
        }

        serde_json::Value::Array(tasks)
    }

    /// C8 / GAP A: return the raw [`octos_agent::BackgroundTask`] snapshots for
    /// `session_key` (and every reachable descendant session), each paired with
    /// the owning supervisor's `data_dir` for path encoding. Mirrors
    /// [`Self::query_json`]'s breadth-first traversal but yields the raw task
    /// structs so the WS `session/open` handler can replay each one as a
    /// `task/updated` event through the SAME emission path live updates use
    /// (`background_task_to_progress_json`). A reconnecting / freshly-opening
    /// TUI starts with an empty `session.tasks` and only applies incremental
    /// updates, so without this replay the existing task list is invisible
    /// until the next live transition.
    pub fn raw_tasks_for_session(
        &self,
        session_key: &str,
    ) -> Vec<(octos_agent::BackgroundTask, PathBuf)> {
        let mut tasks: Vec<(octos_agent::BackgroundTask, PathBuf)> = Vec::new();
        let mut visited: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut queue: std::collections::VecDeque<String> = std::collections::VecDeque::new();
        queue.push_back(session_key.to_string());
        visited.insert(session_key.to_string());

        let mut seen_task_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
        while let Some(current) = queue.pop_front() {
            // See `query_json`: walk every live supervisor for the session
            // oldest-first, dedup by task id across supervisors.
            for (supervisor, data_dir) in self.live_entries_for_session(&current) {
                // Freshen stale cross-turn copies from the ledger (codex P2),
                // same as `query_json` — this feeds reconnect replay.
                let _ = supervisor.refresh_from_persistence();
                for task in supervisor.get_tasks_for_session(&current) {
                    if !seen_task_ids.insert(task.id.clone()) {
                        continue;
                    }
                    if let Some(child_key) = task.child_session_key.as_deref() {
                        if visited.insert(child_key.to_string()) {
                            queue.push_back(child_key.to_string());
                        }
                    }
                    tasks.push((task, data_dir.clone()));
                }
            }
        }

        tasks
    }

    /// M7.9 / W2: locate the supervisor owning `task_id` and forward
    /// `cancel(task_id)` to it. Returns `Ok(())` on success, mapping
    /// supervisor errors back to the typed [`TaskCancelError`] enum so
    /// the API layer can map them to HTTP status codes.
    ///
    /// Walks every live supervisor (pruning dropped ones) until it finds
    /// the task. When no supervisor knows about `task_id`, returns
    /// `Err(TaskCancelError::NotFound)`.
    pub fn cancel_task(&self, task_id: &str) -> Result<(), octos_agent::TaskCancelError> {
        for supervisor in self.live_supervisors() {
            // Freshen this task from the ledger first (codex P2): a stale
            // restored `Running` copy in a later supervisor must not accept a
            // cancel after the owning supervisor already drove it terminal —
            // `cancel` then correctly returns `AlreadyTerminal`.
            let _ = supervisor.refresh_task_from_persistence(task_id);
            if supervisor.get_task(task_id).is_some() {
                return supervisor.cancel(task_id);
            }
        }
        Err(octos_agent::TaskCancelError::NotFound)
    }

    /// M7.9 / W2: locate the supervisor owning `task_id` and forward
    /// `relaunch(task_id, opts)` to it. Returns `Ok(new_task_id)` on
    /// success.
    pub fn relaunch_task(
        &self,
        task_id: &str,
        opts: octos_agent::RelaunchOpts,
    ) -> Result<String, octos_agent::TaskRelaunchError> {
        for supervisor in self.live_supervisors() {
            // Freshen from the ledger first (codex P2) so a stale cross-turn
            // copy doesn't drive a relaunch off outdated state.
            let _ = supervisor.refresh_task_from_persistence(task_id);
            if supervisor.get_task(task_id).is_some() {
                return supervisor.relaunch(task_id, opts);
            }
        }
        Err(octos_agent::TaskRelaunchError::NotFound)
    }

    /// Snapshot live supervisors, pruning dropped weak refs. Shared
    /// helper for `cancel_task` / `relaunch_task` /
    /// `mark_child_session_failed`.
    fn live_supervisors(&self) -> Vec<Arc<TaskSupervisor>> {
        let mut guard = self.supervisors.lock().unwrap_or_else(|e| e.into_inner());
        let mut alive = Vec::new();
        // Flatten every session's supervisor list, oldest-first within each
        // session, pruning dropped entries (and now-empty sessions).
        // Oldest-first matters for `cancel_task`: when a task spawned in an
        // earlier turn has a restored copy in a later turn's supervisor, the
        // earlier (live) supervisor must be tried first so cancel fires the
        // token the worker is actually polling.
        guard.retain(|_, entries| {
            entries.retain(|entry| match entry.supervisor.upgrade() {
                Some(supervisor) => {
                    alive.push(supervisor);
                    true
                }
                None => false,
            });
            !entries.is_empty()
        });
        alive
    }

    /// M8 fix-first item 8 (gap 3): mark the parent task that owns a
    /// child session as failed.
    ///
    /// When a child session refuses to resume because its worktree has
    /// disappeared, the in-memory transcript is cleared as a safety floor
    /// (M8.6 fix-first item 3) but the parent task that spawned this
    /// child is left in `Running`. Dashboards then show a stuck task that
    /// will never make progress. This method walks every registered
    /// supervisor, looking for a `BackgroundTask` whose
    /// `child_session_key` matches `child_session_key`, and calls
    /// [`TaskSupervisor::mark_failed`] on it. Returns `true` when a
    /// matching task was found and updated; `false` otherwise.
    pub fn mark_child_session_failed(&self, child_session_key: &str, error: &str) -> bool {
        for supervisor in self.live_supervisors() {
            for task in supervisor.get_all_tasks() {
                if task.child_session_key.as_deref() == Some(child_session_key) {
                    supervisor.mark_failed(&task.id, error.to_string());
                    return true;
                }
            }
        }
        false
    }
}

fn system_notice_metadata(sender_user_id: Option<&str>) -> serde_json::Value {
    sender_user_id
        .map(|uid| serde_json::json!({ METADATA_SENDER_USER_ID: uid }))
        .unwrap_or_else(|| serde_json::json!({}))
}

// Phase 4 (docs/ROBRIX-PHASE4-APPROVAL-FLOW-ADR.md): metadata keys for the
// suspend-and-resume approval flow. The matrix channel projects the request
// key (plus action buttons) into outgoing event content and copies the
// response key from incoming events into `InboundMessage.metadata`.
const METADATA_APPROVAL_REQUEST: &str = "org.octos.approval_request";
const METADATA_APPROVAL_RESPONSE: &str = "org.octos.approval_response";
const METADATA_APPROVAL_ACTIONS: &str = "org.octos.actions";

async fn dispatch_background_result_to_actor(
    tx: mpsc::Sender<ActorMessage>,
    payload: BackgroundResultPayload,
) -> bool {
    let task_label = payload.task_label.clone();
    let (ack_tx, ack_rx) = oneshot::channel();
    let send_result = tokio::time::timeout(
        BACKGROUND_RESULT_ACK_TIMEOUT,
        tx.send(ActorMessage::BackgroundResult {
            task_label: payload.task_label,
            content: payload.content,
            kind: payload.kind,
            media: payload.media,
            originating_thread_id: payload.originating_thread_id,
            // C1 step 3: thread the task_id / tool_call_id / terminal_status
            // from the payload onto the actor message so consumers can read
            // an explicit terminal status instead of the content heuristic.
            task_id: payload.task_id,
            tool_call_id: payload.tool_call_id,
            terminal_status: payload.terminal_status,
            ack: Some(ack_tx),
        }),
    )
    .await;

    match send_result {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            record_retry("background_result_actor_closed");
            warn!(
                task_label,
                error = %error,
                "failed to enqueue background result into session actor"
            );
            return false;
        }
        Err(_) => {
            record_retry("background_result_enqueue_timeout");
            warn!(
                task_label,
                timeout_ms = BACKGROUND_RESULT_ACK_TIMEOUT.as_millis(),
                "timed out enqueuing background result into session actor"
            );
            return false;
        }
    }

    match tokio::time::timeout(BACKGROUND_RESULT_ACK_TIMEOUT, ack_rx).await {
        Ok(Ok(persisted)) => persisted,
        Ok(Err(_)) => {
            record_retry("background_result_ack_channel_closed");
            warn!(
                task_label,
                "background result actor acknowledgment channel closed"
            );
            false
        }
        Err(_) => {
            // The actor accepted the queued BackgroundResult. A slow ack only
            // means persistence is still pending behind current actor work; it
            // does not prove the verified artifact failed to persist.
            record_retry("background_result_ack_timeout");
            debug!(
                task_label,
                timeout_ms = BACKGROUND_RESULT_ACK_TIMEOUT.as_millis(),
                "timed out waiting for background result actor acknowledgment; \
                 treating accepted actor enqueue as pending persistence"
            );
            true
        }
    }
}

/// Build the synthetic `[system-internal]` recovery prompt body for a
/// `spawn_only` task that transitioned to `Failed` (M8.9). The prompt
/// frames the failure for the LLM and asks it to offer a path forward —
/// alternatives parsed from the error, or a safer fallback the model can
/// attempt itself.
///
/// #2020: the SINGLE formatter for this body. There used to be two — this
/// one, fed a live `SpawnOnlyFailureSignal` on the `ActorMessage::
/// RecoveryHint` inbox, and a hand-synchronised copy of the same format
/// string in `agent_orchestrator::render_spawn_only_failure_recovery_prompt`
/// fed a queued continuation's metadata. The duplicate existed only because
/// the two re-entry paths rendered independently. With the inbox retired
/// there is one delivery path, so the signal is flattened into metadata by
/// `enqueue_spawn_only_failure_continuation` and rendered here, once.
pub(crate) fn build_recovery_prompt_body(
    tool_name: &str,
    error_message: &str,
    tool_input_json: Option<&str>,
    suggested_alternatives: &[&str],
) -> String {
    let alternatives_block = if suggested_alternatives.is_empty() {
        String::new()
    } else {
        let list = suggested_alternatives
            .iter()
            .map(|alt| format!("- {alt}"))
            .collect::<Vec<_>>()
            .join("\n");
        format!("\nDetected alternatives:\n{list}\n")
    };
    let input_block = tool_input_json
        .map(|input| format!("\nOriginal input: {input}"))
        .unwrap_or_default();
    format!(
        "[system-internal] Your previous `{tool_name}` call failed.\n\
         Error: {error_message}{input_block}{alternatives_block}\n\
         Respond to the user with a path forward — offer the alternatives, or try the safest one yourself if appropriate. Do not just report failure.",
    )
}

/// Prototype gate (env `OCTOS_AUTO_REVIEW_BACKGROUND`): when truthy, a
/// delivered background-task result triggers ONE agent turn so the model
/// reviews/summarizes it instead of waiting for the user to type "check".
/// Off by default — this is the event-driven completion-acknowledgment
/// prototype; graduate it to a profile config field before GA.
fn auto_review_background_completions_enabled() -> bool {
    std::env::var("OCTOS_AUTO_REVIEW_BACKGROUND")
        .map(|v| matches!(v.trim(), "1" | "true" | "yes" | "on"))
        .unwrap_or(false)
}

/// Build the synthetic `[system-internal]` prompt enqueued when a background
/// task's result is delivered, so the LLM reviews it and summarizes for the
/// user. Success-path sibling of [`build_recovery_prompt`]. A bounded preview
/// of the result is inlined so the model has the gist without the actor
/// re-reading the (possibly large) output.
pub(crate) fn build_completion_review_prompt(
    task_label: &str,
    content: &str,
    files: &[String],
) -> String {
    const PREVIEW_CHARS: usize = 500;
    let preview: String = content.chars().take(PREVIEW_CHARS).collect();
    let elided = if content.chars().count() > PREVIEW_CHARS {
        " …(truncated)"
    } else {
        ""
    };
    // Reference the delivered paths; the review turn must inspect the actual
    // outputs. They are not copied here (copying a path onto itself is unsafe).
    let files_block = if files.is_empty() {
        String::new()
    } else {
        let list = files
            .iter()
            .map(|f| format!("- {f}"))
            .collect::<Vec<_>>()
            .join("\n");
        format!("\n\nFiles produced (inspect these paths):\n{list}")
    };
    format!(
        "[system-internal] A background task `{task_label}` just finished and its \
         result was delivered to this conversation:\n\n{preview}{elided}{files_block}\n\n\
         {review}",
        review = crate::autonomy::agent_orchestrator::child_completion_review_instruction(),
    )
}

/// Run one observe-only lifecycle hook payload (`on_resume` / `on_turn_end`)
/// and log — never honor — blocking outcomes: these events fire after the
/// fact, so a deny/modify cannot stop anything and is a warning, and an
/// infrastructure failure surfaces as a warning rather than aborting the
/// turn. Shared by the `SessionActor` chat path and the ui_protocol OUP turn
/// path (#2244).
pub(crate) async fn emit_lifecycle_hook_payload(
    hooks: Option<&Arc<HookExecutor>>,
    session_key: &SessionKey,
    payload: HookPayload,
) {
    let Some(hooks) = hooks else {
        return;
    };
    let event = payload.event;
    match hooks.run(event, &payload).await {
        HookResult::Allow => {}
        HookResult::Modified(_) => {
            warn!(
                session = %session_key,
                event = ?event,
                "lifecycle hook attempted to modify payload; ignoring"
            );
        }
        // Context injection is a `user_prompt_submit`-only outcome; these
        // emitted lifecycle events never produce it. Exhaustive-match arm.
        HookResult::Context(_) => {}
        // Feedback is an AfterToolCall-only outcome (checker diagnostics
        // appended by the agent's own dispatch sites); these lifecycle
        // events have no tool result to carry it — log and continue.
        HookResult::Feedback(entries) => {
            warn!(
                session = %session_key,
                event = ?event,
                count = entries.len(),
                "lifecycle hook produced feedback; ignored"
            );
        }
        HookResult::Deny(reason) => {
            warn!(
                session = %session_key,
                event = ?event,
                reason,
                "lifecycle hook attempted to deny a non-blocking event"
            );
        }
        HookResult::Error(error) => {
            warn!(
                session = %session_key,
                event = ?event,
                error,
                "lifecycle hook failed"
            );
        }
        // #2329: on_resume / on_turn_end are observe-only (not guard-class),
        // so a breaker trip never produces GuardUnavailable here; the arm
        // exists for exhaustiveness and mirrors the infra-error handling.
        HookResult::GuardUnavailable(reason) => {
            warn!(
                session = %session_key,
                event = ?event,
                reason,
                "lifecycle guard hook is breaker-disabled; continuing"
            );
        }
    }
}

pub(crate) fn git_turn_summary(content: &str) -> String {
    let compact = content.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.is_empty() {
        "agent turn update".to_string()
    } else {
        compact
    }
}

fn merge_attachment_prompt_summaries(
    existing: Option<String>,
    incoming: Option<String>,
) -> Option<String> {
    match (existing, incoming) {
        (Some(mut existing), Some(incoming)) => {
            if !incoming.is_empty() {
                if !existing.is_empty() {
                    existing.push_str("\n\n");
                }
                existing.push_str(&incoming);
            }
            Some(existing)
        }
        (Some(existing), None) => Some(existing),
        (None, Some(incoming)) => Some(incoming),
        (None, None) => None,
    }
}

fn merge_optional_text(existing: Option<String>, incoming: Option<String>) -> Option<String> {
    match (existing, incoming) {
        (Some(mut existing), Some(incoming)) => {
            if !incoming.is_empty() {
                if !existing.is_empty() {
                    existing.push_str("\n\n");
                }
                existing.push_str(&incoming);
            }
            Some(existing)
        }
        (Some(existing), None) => Some(existing),
        (None, Some(incoming)) => Some(incoming),
        (None, None) => None,
    }
}

fn topic_requires_serial_delivery(topic: Option<&str>) -> bool {
    topic.is_some_and(|value| value.starts_with("slides"))
        || topic.is_some_and(|value| value == "site" || value.starts_with("site "))
}

async fn snapshot_workspace_turn_for_path(
    session_key: &SessionKey,
    workspace_root: std::path::PathBuf,
    turn_summary: &str,
) -> Option<String> {
    let turn_summary = git_turn_summary(turn_summary);

    match tokio::task::spawn_blocking(move || {
        octos_agent::snapshot_workspace_turn(&workspace_root, &turn_summary)
    })
    .await
    {
        Ok(Ok(report)) => {
            if !report.committed.is_empty() {
                info!(
                    session = %session_key,
                    repos = ?report.committed,
                    "workspace turn snapshot committed"
                );
            }
            if report.enforced_failures.is_empty() && report.validation_failures.is_empty() {
                return None;
            }

            if !report.validation_failures.is_empty() {
                warn!(
                    session = %session_key,
                    failures = ?report.validation_failures,
                    "workspace contract validation failed"
                );
            }

            let enforcement_notice = if report.enforced_failures.is_empty() {
                None
            } else {
                let repo_labels = report
                    .enforced_failures
                    .iter()
                    .map(|failure| failure.repo_label.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                let first_error = report
                    .enforced_failures
                    .first()
                    .map(|failure| failure.error.as_str())
                    .unwrap_or("unknown error");
                warn!(
                    session = %session_key,
                    failures = ?report.enforced_failures,
                    "workspace turn snapshot enforcement failed"
                );
                Some(format!(
                    "Workspace versioning failed for {repo_labels}. Turn snapshot was not recorded.\nError: {first_error}"
                ))
            };

            let validation_notice = if report.validation_failures.is_empty() {
                None
            } else {
                let failures = report
                    .validation_failures
                    .iter()
                    .map(|failure| {
                        format!(
                            "{} [{}] {}: {}",
                            failure.repo_label,
                            match failure.phase {
                                octos_agent::WorkspaceValidationPhase::TurnEnd => "turn_end",
                                octos_agent::WorkspaceValidationPhase::Completion => "completion",
                            },
                            failure.check,
                            failure.reason
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                Some(format!("Workspace contract validation failed:\n{failures}"))
            };

            merge_optional_text(enforcement_notice, validation_notice)
        }
        Ok(Err(error)) => {
            warn!(
                session = %session_key,
                error = %error,
                "workspace turn snapshot failed"
            );
            Some(format!(
                "Workspace versioning failed. Turn snapshot was not recorded.\nError: {error}"
            ))
        }
        Err(error) => {
            warn!(
                session = %session_key,
                error = %error,
                "workspace turn snapshot task failed"
            );
            Some(format!(
                "Workspace versioning task failed. Turn snapshot was not recorded.\nError: {error}"
            ))
        }
    }
}

async fn emit_workspace_snapshot_notice(
    out_tx: &mpsc::Sender<OutboundMessage>,
    channel: &str,
    chat_id: &str,
    reply_to: Option<String>,
    sender_user_id: Option<&str>,
    content: String,
) {
    let _ = out_tx
        .send(OutboundMessage {
            channel: channel.to_string(),
            chat_id: chat_id.to_string(),
            content,
            reply_to,
            media: vec![],
            metadata: system_notice_metadata(sender_user_id),
        })
        .await;
}

// ── Messages ────────────────────────────────────────────────────────────────

/// Messages dispatched to a session actor.
pub enum ActorMessage {
    /// A user message to process.
    Inbound {
        message: InboundMessage,
        image_media: Vec<String>,
        attachment_media: Vec<String>,
        attachment_prompt: Option<String>,
    },
    /// Result from a background subagent task — injected as a system message
    /// into the conversation without triggering an extra LLM call.
    BackgroundResult {
        /// Task identifier for attribution.
        task_label: String,
        /// The subagent's final output.
        content: String,
        /// Delivery semantics for this result.
        kind: BackgroundResultKind,
        /// Media files attached to this terminal background result.
        media: Vec<String>,
        /// M8.10 follow-up (#649): the user message's `client_message_id`
        /// from the turn that originated this background task. Stamped onto
        /// the outbound's `metadata.thread_id` so wire-side SSE events land
        /// under the originating bubble even after subsequent unrelated user
        /// turns have rotated the per-chat sticky thread_id. `None` for
        /// legacy callers and tests that pre-date #649.
        originating_thread_id: Option<String>,
        /// C1 step 3: the spawn_only task id that produced this completion,
        /// carried through from `BackgroundResultPayload::task_id`. Lets the
        /// actor attribute the terminal result to a specific background task.
        /// `None` for legacy callers and tests that do not track it.
        task_id: Option<String>,
        /// C1 step 3: the originating tool_call_id, carried through from
        /// `BackgroundResultPayload::tool_call_id`. `None` for legacy callers.
        tool_call_id: Option<String>,
        /// C1 step 3: the explicit terminal supervisor status
        /// (`Completed`/`Failed`/`Cancelled`) for the producing task, carried
        /// through from `BackgroundResultPayload::terminal_status`. The
        /// completion-review success gate can read this instead of inferring
        /// success from the rendered `"✗"` content heuristic. `None` for
        /// legacy callers and tests that do not track it.
        terminal_status: Option<octos_agent::TaskStatus>,
        /// Completion acknowledgment for durable persistence.
        ack: Option<oneshot::Sender<bool>>,
    },
    /// Background task status changed — push to SSE.
    TaskStatusChanged {
        /// Serialized JSON of the BackgroundTask.
        task_json: String,
    },
    /// A pending human-approval request reached its expiry deadline
    /// (Phase 4, docs/ROBRIX-PHASE4-APPROVAL-FLOW-ADR.md).
    ApprovalExpired { request_id: String },
    /// Cancel the current operation.
    Cancel,
}

// ── ActorHandle ─────────────────────────────────────────────────────────────

/// Handle to a running session actor.
pub struct ActorHandle {
    pub tx: mpsc::Sender<ActorMessage>,
    startup_complete: Arc<AtomicBool>,
    pub created_at: Instant,
    join_handle: JoinHandle<()>,
    /// Outbound proxy consumer; aborted and joined before delete clears pending.
    forwarder_join_handle: JoinHandle<()>,
    /// Older proxy generations whose producers can still hold proxy senders.
    retired_forwarders: Vec<JoinHandle<()>>,
    /// Profile system prompt override — preserved for respawn on actor death.
    system_prompt_override: Option<String>,
    /// Sender user ID for outbound identity assertion — preserved for respawn.
    sender_user_id: Option<String>,
    /// Profile-specific factory cache key for respawn after actor death.
    factory_profile_id: Option<String>,
}

impl ActorHandle {
    /// Whether the actor task has completed (idle-timeout, panic, etc.).
    pub fn is_finished(&self) -> bool {
        self.join_handle.is_finished()
    }

    fn is_fully_finished(&self) -> bool {
        self.is_finished()
            && self.forwarder_join_handle.is_finished()
            && self.retired_forwarders.iter().all(JoinHandle::is_finished)
    }

    fn prune_finished_forwarders(&mut self) {
        self.retired_forwarders
            .retain(|forwarder| !forwarder.is_finished());
    }

    fn into_forwarders(mut self) -> Vec<JoinHandle<()>> {
        self.prune_finished_forwarders();
        let mut forwarders = self.retired_forwarders;
        if !self.forwarder_join_handle.is_finished() {
            forwarders.push(self.forwarder_join_handle);
        }
        forwarders
    }
}

async fn abort_and_join_forwarders(forwarders: Vec<JoinHandle<()>>) {
    for forwarder in &forwarders {
        forwarder.abort();
    }
    for forwarder in forwarders {
        let _ = forwarder.await;
    }
}

// ── ActorRegistry ───────────────────────────────────────────────────────────

/// One admitted inbound's right to reach an actor inbox or a terminal reply.
/// Dropping it after fast delivery returns capacity and wakes the gateway's
/// inbound gate; a full outbound fallback carries it into its single task.
pub(crate) struct ActorDeliveryPermit {
    permit: Option<tokio::sync::OwnedSemaphorePermit>,
    wake: Arc<Notify>,
}

impl Drop for ActorDeliveryPermit {
    fn drop(&mut self) {
        // Drop impls run before their fields: release the semaphore FIRST, then
        // publish capacity so the gateway cannot consume a stale zero-capacity wake.
        drop(self.permit.take());
        self.wake.notify_one();
    }
}

struct QueuedActorMessage {
    message: ActorMessage,
    reply_channel: String,
    reply_chat_id: String,
    sender_user_id: Option<String>,
    delivery_permit: ActorDeliveryPermit,
}

struct StartingActor {
    generation: u64,
    ticket: Arc<ConstructionTicket>,
    queued: VecDeque<QueuedActorMessage>,
    started_at: Instant,
    retired_forwarders: Vec<JoinHandle<()>>,
    system_prompt_override: Option<String>,
    sender_user_id: Option<String>,
    factory_profile_id: Option<String>,
    session_key: SessionKey,
    profile_id: Option<String>,
}

enum ActorSlot {
    Running(ActorHandle),
    Starting(StartingActor),
}

pub(crate) struct ConstructionDone {
    key: String,
    generation: u64,
    result: Result<ActorParts, tokio::task::JoinError>,
}

struct ConstructionRequest {
    factory: Arc<dyn ActorSpawnFactory>,
    session_key: SessionKey,
    admission: Option<octos_bus::channel::InboundDispatchGuard>,
    reply_channel: String,
    reply_chat_id: String,
    status_indicator: Option<Arc<StatusComposer>>,
    system_prompt_override: Option<String>,
    sender_user_id: Option<String>,
    tenant_id: Option<String>,
    profile_id: Option<String>,
    factory_profile_id: Option<String>,
    retired_forwarders: Vec<JoinHandle<()>>,
    first: QueuedActorMessage,
}

/// Manages the lifecycle of session actors. All slot transitions are owned by
/// the dispatcher loop; background factories only produce `ActorParts`.
pub struct ActorRegistry {
    actors: HashMap<String, ActorSlot>,
    factory: Arc<dyn ActorSpawnFactory>,
    profile_factories: HashMap<String, Arc<dyn ActorSpawnFactory>>,
    semaphore: Arc<Semaphore>,
    factory_semaphore: Arc<Semaphore>,
    out_tx: mpsc::Sender<OutboundMessage>,
    pending_messages: PendingMessages,
    delivery_slots: Arc<Semaphore>,
    delivery_wake: Arc<Notify>,
    next_gen: u64,
    construction_inflight: usize,
    construction_tx: mpsc::Sender<ConstructionDone>,
    construction_rx: mpsc::Receiver<ConstructionDone>,
}

impl ActorRegistry {
    pub fn new(
        factory: ActorFactory,
        semaphore: Arc<Semaphore>,
        out_tx: mpsc::Sender<OutboundMessage>,
        pending_messages: PendingMessages,
    ) -> Self {
        Self::new_with_factory(factory, semaphore, out_tx, pending_messages)
    }

    pub(crate) fn new_with_factory<F>(
        factory: F,
        semaphore: Arc<Semaphore>,
        out_tx: mpsc::Sender<OutboundMessage>,
        pending_messages: PendingMessages,
    ) -> Self
    where
        F: ActorSpawnFactory,
    {
        let (construction_tx, construction_rx) = mpsc::channel(128);
        Self {
            actors: HashMap::new(),
            factory: Arc::new(factory),
            profile_factories: HashMap::new(),
            semaphore,
            factory_semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_FACTORIES)),
            out_tx,
            pending_messages,
            delivery_slots: Arc::new(Semaphore::new(MAX_OUTSTANDING_DISPATCH_TERMINALS)),
            delivery_wake: Arc::new(Notify::new()),
            next_gen: 0,
            construction_inflight: 0,
            construction_tx,
            construction_rx,
        }
    }

    pub fn register_profile_factory(
        &mut self,
        profile_id: impl Into<String>,
        factory: ActorFactory,
    ) {
        self.register_profile_factory_with(profile_id, factory);
    }

    pub(crate) fn register_profile_factory_with<F>(
        &mut self,
        profile_id: impl Into<String>,
        factory: F,
    ) where
        F: ActorSpawnFactory,
    {
        self.profile_factories
            .insert(profile_id.into(), Arc::new(factory));
    }

    pub fn has_profile_factory(&self, profile_id: &str) -> bool {
        self.profile_factories.contains_key(profile_id)
    }

    fn actor_key(session_key: &SessionKey, profile_id: Option<&str>) -> String {
        if session_key.profile_id().is_some() {
            session_key.to_string()
        } else {
            format!("{}:{}", profile_id.unwrap_or(MAIN_PROFILE_ID), session_key)
        }
    }

    fn resolve_factory(
        &self,
        profile_id: Option<&str>,
    ) -> (Arc<dyn ActorSpawnFactory>, Option<String>) {
        if let Some(profile_id) = profile_id {
            if let Some(factory) = self.profile_factories.get(profile_id) {
                return (factory.clone(), Some(profile_id.to_string()));
            }
        }
        (self.factory.clone(), None)
    }

    pub(crate) fn delivery_available(&self) -> bool {
        self.delivery_slots.available_permits() > 0
    }

    pub(crate) fn try_acquire_delivery_permit(&self) -> Option<ActorDeliveryPermit> {
        let permit = self.delivery_slots.clone().try_acquire_owned().ok()?;
        Some(ActorDeliveryPermit {
            permit: Some(permit),
            wake: self.delivery_wake.clone(),
        })
    }

    async fn acquire_delivery_permit(&self) -> ActorDeliveryPermit {
        let permit = self
            .delivery_slots
            .clone()
            .acquire_owned()
            .await
            .expect("delivery semaphore is never closed");
        ActorDeliveryPermit {
            permit: Some(permit),
            wake: self.delivery_wake.clone(),
        }
    }

    pub(crate) fn delivery_capacity_changed(
        &self,
    ) -> impl std::future::Future<Output = ()> + 'static {
        let wake = self.delivery_wake.clone();
        async move { wake.notified().await }
    }

    /// Route an inbound message to the correct actor, creating one if needed.
    /// Direct callers use the same bounded admission semantics as the gateway;
    /// production avoids this wait by disabling its inbound select arm at cap.
    pub async fn dispatch(&mut self, params: DispatchParams<'_>) {
        self.dispatch_admitted(params, None).await;
    }

    /// The channel lease covers actor incarnation capture, not inbox pressure.
    pub async fn dispatch_admitted(
        &mut self,
        params: DispatchParams<'_>,
        admission: Option<octos_bus::channel::InboundDispatchGuard>,
    ) {
        let delivery_permit = self.acquire_delivery_permit().await;
        self.dispatch_admitted_with_permit(params, admission, delivery_permit)
            .await;
    }

    pub(crate) async fn dispatch_admitted_with_permit(
        &mut self,
        params: DispatchParams<'_>,
        admission: Option<octos_bus::channel::InboundDispatchGuard>,
        delivery_permit: ActorDeliveryPermit,
    ) {
        let DispatchParams {
            message,
            image_media,
            attachment_media,
            attachment_prompt,
            session_key,
            reply_channel,
            reply_chat_id,
            status_indicator,
            profile_id,
            tenant_id,
            system_prompt_override,
            sender_user_id,
        } = params;
        let key_str = Self::actor_key(&session_key, profile_id);
        let actor_msg = ActorMessage::Inbound {
            message,
            image_media,
            attachment_media,
            attachment_prompt,
        };

        if matches!(self.actors.get(&key_str), Some(ActorSlot::Starting(_))) {
            let queued = QueuedActorMessage {
                message: actor_msg,
                reply_channel: reply_channel.to_owned(),
                reply_chat_id: reply_chat_id.to_owned(),
                sender_user_id,
                delivery_permit,
            };
            let full = match self.actors.get(&key_str) {
                Some(ActorSlot::Starting(starting)) => starting.queued.len() >= ACTOR_INBOX_SIZE,
                _ => unreachable!("slot changed while dispatching"),
            };
            if full {
                drop(admission);
                self.reject_queued(queued, "session actor is starting; retry")
                    .await;
            } else if let Some(ActorSlot::Starting(starting)) = self.actors.get_mut(&key_str) {
                starting.queued.push_back(queued);
                // Admission protects slot capture, not the factory's storage I/O.
                // Once queued, key+generation and delete own invalidation.
                drop(admission);
            }
            return;
        }

        // Retire a finished actor, preserving every proxy generation. A later
        // Done event is handled only by this same dispatcher loop.
        let mut retired_forwarders = Vec::new();
        if matches!(
            self.actors.get(&key_str),
            Some(ActorSlot::Running(handle)) if handle.is_finished()
        ) {
            if let Some(ActorSlot::Running(handle)) = self.actors.remove(&key_str) {
                retired_forwarders = handle.into_forwarders();
            }
        }

        if !self.actors.contains_key(&key_str) {
            let (factory, factory_profile_id) = self.resolve_factory(profile_id);
            self.begin_construction(
                key_str,
                ConstructionRequest {
                    factory,
                    session_key,
                    admission,
                    reply_channel: reply_channel.to_owned(),
                    reply_chat_id: reply_chat_id.to_owned(),
                    status_indicator,
                    system_prompt_override,
                    sender_user_id: sender_user_id.clone(),
                    tenant_id: tenant_id.map(ToOwned::to_owned),
                    profile_id: profile_id.map(ToOwned::to_owned),
                    factory_profile_id,
                    retired_forwarders,
                    first: QueuedActorMessage {
                        message: actor_msg,
                        reply_channel: reply_channel.to_owned(),
                        reply_chat_id: reply_chat_id.to_owned(),
                        sender_user_id,
                        delivery_permit,
                    },
                },
            )
            .await;
            return;
        }

        let result = match self.actors.get(&key_str) {
            Some(ActorSlot::Running(handle)) => handle.tx.try_send(actor_msg),
            _ => unreachable!("starting slots return above"),
        };
        match result {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(actor_msg)) => {
                let startup_pending = match self.actors.get(&key_str) {
                    Some(ActorSlot::Running(handle)) => {
                        !handle.startup_complete.load(Ordering::Acquire)
                    }
                    _ => unreachable!("running slot changed while dispatching"),
                };
                if startup_pending {
                    drop(admission);
                    self.reject_queued(
                        QueuedActorMessage {
                            message: actor_msg,
                            reply_channel: reply_channel.to_owned(),
                            reply_chat_id: reply_chat_id.to_owned(),
                            sender_user_id,
                            delivery_permit,
                        },
                        "session actor is starting; retry",
                    )
                    .await;
                    return;
                }
                drop(admission);
                let _ = self
                    .out_tx
                    .send(OutboundMessage {
                        channel: reply_channel.to_string(),
                        chat_id: reply_chat_id.to_string(),
                        content: "⏳ Still processing, your message is queued...".to_string(),
                        reply_to: None,
                        media: vec![],
                        metadata: system_notice_metadata(sender_user_id.as_deref()),
                    })
                    .await;
                let handle = match self.actors.get(&key_str) {
                    Some(ActorSlot::Running(handle)) => handle,
                    _ => unreachable!("running slot changed while dispatching"),
                };
                let _ = handle.tx.send(actor_msg).await;
            }
            Err(mpsc::error::TrySendError::Closed(actor_msg)) => {
                let dead = self.actors.remove(&key_str);
                let (prompt_override, uid_override, factory_profile_id, retired_forwarders) =
                    match dead {
                        Some(ActorSlot::Running(handle)) => {
                            let prompt = handle.system_prompt_override.clone();
                            let uid = handle.sender_user_id.clone();
                            let factory = handle.factory_profile_id.clone();
                            (prompt, uid, factory, handle.into_forwarders())
                        }
                        _ => (None, None, None, Vec::new()),
                    };
                let factory = factory_profile_id
                    .as_deref()
                    .and_then(|pid| self.profile_factories.get(pid))
                    .cloned()
                    .unwrap_or_else(|| self.factory.clone());
                self.begin_construction(
                    key_str,
                    ConstructionRequest {
                        factory,
                        session_key,
                        admission,
                        reply_channel: reply_channel.to_owned(),
                        reply_chat_id: reply_chat_id.to_owned(),
                        status_indicator,
                        system_prompt_override: prompt_override,
                        sender_user_id: uid_override.clone(),
                        tenant_id: tenant_id.map(ToOwned::to_owned),
                        profile_id: profile_id.map(ToOwned::to_owned),
                        factory_profile_id,
                        retired_forwarders,
                        first: QueuedActorMessage {
                            message: actor_msg,
                            reply_channel: reply_channel.to_owned(),
                            reply_chat_id: reply_chat_id.to_owned(),
                            sender_user_id: uid_override,
                            delivery_permit,
                        },
                    },
                )
                .await;
            }
        }
    }

    async fn begin_construction(&mut self, key: String, request: ConstructionRequest) {
        if self.construction_inflight >= MAX_STARTING_ACTORS {
            self.reject_construction_request(
                request,
                "too many session actors are starting; retry",
            )
            .await;
            return;
        }
        let Some(ticket) = ConstructionTicket::register(&request.session_key).await else {
            self.reject_construction_request(request, "session is being deleted; retry")
                .await;
            return;
        };
        self.next_gen = self.next_gen.wrapping_add(1);
        let generation = self.next_gen;
        let ConstructionRequest {
            factory,
            session_key,
            admission,
            reply_channel,
            reply_chat_id,
            status_indicator,
            system_prompt_override,
            sender_user_id,
            tenant_id,
            profile_id,
            factory_profile_id,
            retired_forwarders,
            first,
        } = request;
        self.actors.insert(
            key.clone(),
            ActorSlot::Starting(StartingActor {
                generation,
                ticket: ticket.clone(),
                queued: VecDeque::from([first]),
                started_at: Instant::now(),
                retired_forwarders,
                system_prompt_override: system_prompt_override.clone(),
                sender_user_id: sender_user_id.clone(),
                factory_profile_id,
                session_key: session_key.clone(),
                profile_id,
            }),
        );
        // The ticket is registered and the Starting slot is visible before
        // API deletion may acquire its admission write lock.
        drop(admission);
        self.construction_inflight += 1;
        let semaphore = self.factory_semaphore.clone();
        let turn_semaphore = self.semaphore.clone();
        let done_tx = self.construction_tx.clone();
        tokio::spawn(async move {
            let permit = semaphore
                .clone()
                .acquire_owned()
                .await
                .expect("factory semaphore remains open");
            let result = tokio::task::spawn_blocking(move || {
                factory.spawn(SpawnParams {
                    session_key,
                    channel: &reply_channel,
                    chat_id: &reply_chat_id,
                    semaphore: turn_semaphore,
                    construction_semaphore: semaphore,
                    status_indicator,
                    system_prompt_override,
                    sender_user_id,
                    ticket,
                    tenant_id,
                })
            })
            .await;
            drop(permit);
            let _ = done_tx
                .send(ConstructionDone {
                    key,
                    generation,
                    result,
                })
                .await;
        });
    }

    async fn reject_construction_request(&self, request: ConstructionRequest, reason: &str) {
        let ConstructionRequest {
            admission,
            first,
            retired_forwarders,
            ..
        } = request;
        drop(admission);
        self.reject_queued(first, reason).await;
        abort_and_join_forwarders(retired_forwarders).await;
    }

    async fn reject_queued(&self, queued: QueuedActorMessage, reason: &str) {
        self.reject_queued_with_retry(queued, reason, true).await;
    }

    async fn reject_queued_with_retry(
        &self,
        queued: QueuedActorMessage,
        reason: &str,
        retryable: bool,
    ) {
        let QueuedActorMessage {
            message,
            reply_channel,
            reply_chat_id,
            sender_user_id,
            delivery_permit,
        } = queued;
        let inbound = match &message {
            ActorMessage::Inbound { message, .. } => Some(message),
            _ => None,
        };
        let is_api = reply_channel == "api";
        let mut metadata = system_notice_metadata(sender_user_id.as_deref());
        metadata["retryable"] = retryable.into();
        if is_api {
            metadata["_completion"] = true.into();
            metadata["thread_id"] = inbound.and_then(inbound_client_message_id).into();
            metadata["outcome"] = "incomplete".into();
            metadata["truncated"] = true.into();
            metadata["error_code"] = "session_actor_starting".into();
            metadata["error"] = reason.into();
            metadata["_history_persisted"] = false.into();
        } else {
            metadata["error"] = "session_actor_starting".into();
        }
        let outbound = OutboundMessage {
            channel: reply_channel,
            chat_id: reply_chat_id,
            content: if is_api {
                String::new()
            } else {
                format!("⏳ {reason}")
            },
            reply_to: if is_api {
                inbound.and_then(|message| message.message_id.clone())
            } else {
                None
            },
            media: vec![],
            metadata,
        };
        match self.out_tx.try_send(outbound) {
            Ok(()) => drop(delivery_permit),
            Err(mpsc::error::TrySendError::Full(outbound)) => {
                // Rejection is terminal API delivery, so it cannot be dropped.
                // The reserved permit bounds every fallback message/sender/task.
                let out_tx = self.out_tx.clone();
                tokio::spawn(async move {
                    let _delivery_permit = delivery_permit;
                    let _ = out_tx.send(outbound).await;
                });
            }
            Err(mpsc::error::TrySendError::Closed(_)) => drop(delivery_permit),
        }
    }

    pub(crate) async fn next_construction_done(&mut self) -> Option<ConstructionDone> {
        self.construction_rx.recv().await
    }

    pub(crate) async fn finish_construction(&mut self, done: ConstructionDone) {
        self.construction_inflight = self.construction_inflight.saturating_sub(1);
        let ConstructionDone {
            key,
            generation,
            result,
        } = done;
        if !matches!(
            self.actors.get(&key),
            Some(ActorSlot::Starting(starting)) if starting.generation == generation
        ) {
            // Delete/rebuild/shutdown invalidated this generation. Its ticket
            // fences later write stages; unstarted parts are now discarded.
            drop(result);
            return;
        }
        let Some(ActorSlot::Starting(starting)) = self.actors.remove(&key) else {
            unreachable!("generation was checked before removing the slot");
        };
        if starting.ticket.is_cancelled() {
            drop(result);
            for queued in starting.queued {
                self.reject_queued_with_retry(queued, "session was deleted", false)
                    .await;
            }
            abort_and_join_forwarders(starting.retired_forwarders).await;
            return;
        }
        let parts = match result {
            Ok(parts) => parts,
            Err(error) => {
                warn!(%key, generation, %error, "session actor factory failed");
                for queued in starting.queued {
                    self.reject_queued(queued, "session actor failed to start; retry")
                        .await;
                }
                abort_and_join_forwarders(starting.retired_forwarders).await;
                return;
            }
        };
        if let Some(reason) = parts.rejection {
            for queued in starting.queued {
                self.reject_queued(queued, reason).await;
            }
            abort_and_join_forwarders(starting.retired_forwarders).await;
            return;
        }
        debug!(%key, generation, elapsed = ?starting.started_at.elapsed(), "session actor construction finished");
        #[cfg(test)]
        let test_events = parts.test_events.clone();
        let ActorParts {
            tx,
            rejection: _,
            actor,
            forwarder,
            start,
            #[cfg(test)]
                test_events: _,
        } = parts;
        #[cfg(test)]
        if let Some(events) = &test_events {
            events.lock().unwrap().push("actor_start".into());
        }
        let startup_complete = actor
            .as_ref()
            .map(|actor| actor.startup_complete.clone())
            .unwrap_or_else(|| Arc::new(AtomicBool::new(true)));
        let join_handle = actor
            .map(|actor| tokio::spawn(actor.run()))
            .unwrap_or_else(|| tokio::spawn(std::future::pending()));
        let forwarder_join_handle = forwarder
            .map(|params| tokio::spawn(outbound_forwarder(params)))
            .unwrap_or_else(|| tokio::spawn(std::future::pending()));
        let mut start = start;
        let mut queued = starting.queued;
        while let Some(next) = queued.pop_front() {
            let QueuedActorMessage {
                message,
                reply_channel,
                reply_chat_id,
                sender_user_id,
                delivery_permit,
            } = next;
            let mut message = message;
            loop {
                match tx.try_send(message) {
                    Ok(()) => {
                        #[cfg(test)]
                        if let Some(events) = &test_events {
                            events.lock().unwrap().push("queued".into());
                        }
                        break;
                    }
                    Err(mpsc::error::TrySendError::Full(returned)) => {
                        if let Some(gate) = start.take() {
                            let _ = gate.send(());
                        }
                        message = returned;
                        match tx.send(message).await {
                            Ok(()) => {
                                break;
                            }
                            Err(error) => {
                                message = error.0;
                            }
                        }
                    }
                    Err(mpsc::error::TrySendError::Closed(returned)) => {
                        message = returned;
                    }
                }
                if tx.is_closed() {
                    self.reject_queued(
                        QueuedActorMessage {
                            message,
                            reply_channel,
                            reply_chat_id,
                            sender_user_id,
                            delivery_permit,
                        },
                        "session actor stopped during startup; retry",
                    )
                    .await;
                    for remaining in queued {
                        self.reject_queued(
                            remaining,
                            "session actor stopped during startup; retry",
                        )
                        .await;
                    }
                    join_handle.abort();
                    forwarder_join_handle.abort();
                    let _ = join_handle.await;
                    let _ = forwarder_join_handle.await;
                    abort_and_join_forwarders(starting.retired_forwarders).await;
                    return;
                }
            }
        }
        if let Some(gate) = start.take() {
            #[cfg(test)]
            if let Some(events) = &test_events {
                events.lock().unwrap().push("gate_open".into());
            }
            let _ = gate.send(());
        }
        if let Some(topic) = starting.session_key.topic() {
            if let Some(slug) = topic.strip_prefix("peer-") {
                let registry = peer_inbox_registry();
                let peer_key = peer_inbox_key(
                    starting.profile_id.as_deref().unwrap_or(MAIN_PROFILE_ID),
                    slug,
                );
                registry.lock().unwrap().insert(peer_key, tx.clone());
                #[cfg(test)]
                if let Some(events) = &test_events {
                    events.lock().unwrap().push("peer_registered".into());
                }
            }
        }
        self.actors.insert(
            key,
            ActorSlot::Running(ActorHandle {
                tx,
                startup_complete,
                created_at: Instant::now(),
                join_handle,
                forwarder_join_handle,
                retired_forwarders: starting.retired_forwarders,
                system_prompt_override: starting.system_prompt_override,
                sender_user_id: starting.sender_user_id,
                factory_profile_id: starting.factory_profile_id,
            }),
        );
    }

    /// Returns the dispatch keys of all active actors (for testing).
    #[cfg(test)]
    pub fn actor_keys(&self) -> Vec<String> {
        self.actors.keys().cloned().collect()
    }

    /// Remove actors whose tasks have completed.
    pub fn reap_dead_actors(&mut self) {
        self.actors.retain(|key, slot| match slot {
            ActorSlot::Running(handle) => {
                handle.prune_finished_forwarders();
                if handle.is_fully_finished() {
                    debug!(session = %key, "reaping completed actor and all proxy generations");
                    false
                } else {
                    true
                }
            }
            ActorSlot::Starting(_) => true,
        });
        // Idle/dead-actor reaping also expires old inactive-session buffers.
        // Live, unexpired entries remain replayable; a closed sender alone is
        // not a reason to discard a message the user can still flush.
        self.pending_messages.prune_expired();
        // #436 — purge closed senders from the peer inbox registry
        peer_inbox_registry()
            .lock()
            .unwrap()
            .retain(|_, tx| !tx.is_closed());
    }

    /// Remove a deleted session's actor from routing while its current request
    /// can acknowledge its caller; persistence rejects the old incarnation.
    /// Join outbound forwarders before clearing pending output so late output
    /// cannot reinsert the deleted key.
    pub async fn remove_session(&mut self, session_key: &str) {
        let mut forwarders = Vec::new();
        let keys_to_remove: Vec<String> = self
            .actors
            .keys()
            .filter(|key| crate::pending_messages::matches_deleted_session_key(key, session_key))
            .cloned()
            .collect();
        for key in keys_to_remove {
            if let Some(slot) = self.actors.remove(&key) {
                debug!(session = %key, "removing session actor on delete");
                match slot {
                    ActorSlot::Starting(starting) => {
                        starting.ticket.cancel().await;
                        for queued in starting.queued {
                            self.reject_queued_with_retry(queued, "session was deleted", false)
                                .await;
                        }
                        for forwarder in &starting.retired_forwarders {
                            forwarder.abort();
                        }
                        forwarders.extend(starting.retired_forwarders);
                    }
                    ActorSlot::Running(handle) => {
                        // #436/#437 — purge this actor's peer sender before the
                        // registry sender is dropped, so the actor can exit.
                        peer_inbox_registry()
                            .lock()
                            .unwrap()
                            .retain(|_, reg_tx| !reg_tx.same_channel(&handle.tx));
                        handle.forwarder_join_handle.abort();
                        for forwarder in &handle.retired_forwarders {
                            forwarder.abort();
                        }
                        forwarders.push(handle.forwarder_join_handle);
                        forwarders.extend(handle.retired_forwarders);
                        drop(handle.tx);
                    }
                }
            }
        }
        // Defensive sweep: evict any registry entry whose receiver has already
        // been dropped (an actor that exited on its own before this delete).
        peer_inbox_registry()
            .lock()
            .unwrap()
            .retain(|_, tx| !tx.is_closed());
        for forwarder in forwarders {
            let _ = forwarder.await;
        }
        self.pending_messages.remove_session(session_key);
    }

    /// Cancel a specific session actor.
    pub async fn cancel(&self, session_key: &str) {
        let scoped_suffix = format!(":{session_key}");
        let handles: Vec<_> = self
            .actors
            .iter()
            .filter(|(key, _)| key.as_str() == session_key || key.ends_with(&scoped_suffix))
            .filter_map(|(_, slot)| match slot {
                ActorSlot::Running(handle) => Some(handle.tx.clone()),
                ActorSlot::Starting(_) => None,
            })
            .collect();
        for tx in handles {
            let _ = tx.send(ActorMessage::Cancel).await;
        }
    }

    /// Shut down all actors gracefully.
    pub async fn shutdown_all(mut self) {
        let mut handles = Vec::new();
        let mut retired_starting = Vec::new();
        let mut closing = Vec::new();
        let mut closing_tickets = Vec::new();
        for (_, slot) in self.actors.drain() {
            match slot {
                ActorSlot::Starting(starting) => {
                    closing_tickets.push(starting.ticket.clone());
                    closing.extend(starting.queued);
                    for forwarder in &starting.retired_forwarders {
                        forwarder.abort();
                    }
                    retired_starting.extend(starting.retired_forwarders);
                }
                ActorSlot::Running(handle) => {
                    drop(handle.tx);
                    handles.push((
                        handle.join_handle,
                        handle.forwarder_join_handle,
                        handle.retired_forwarders,
                    ));
                }
            }
        }
        for ticket in closing_tickets {
            ticket.cancel().await;
        }
        for queued in closing {
            self.reject_queued_with_retry(queued, "gateway is shutting down", false)
                .await;
        }
        // Running actors continue their normal shutdown while construction
        // results are drained independently. Late parts are never published.
        let running = tokio::spawn(async move {
            for (actor, forwarder, retired) in handles {
                let _ = actor.await;
                let _ = forwarder.await;
                for forwarder in retired {
                    let _ = forwarder.await;
                }
            }
            for forwarder in retired_starting {
                let _ = forwarder.await;
            }
        });
        let drain = async {
            while self.construction_inflight > 0 {
                let Some(done) = self.construction_rx.recv().await else {
                    break;
                };
                self.construction_inflight = self.construction_inflight.saturating_sub(1);
                drop(done.result);
            }
        };
        let _ = tokio::time::timeout(Duration::from_secs(10), drain).await;
        let _ = running.await;
    }

    /// Flush buffered messages for a session key (called on `/s` switch).
    /// Returns the number of messages flushed.
    pub async fn flush_pending(&self, session_key: &str) -> usize {
        let messages = self.pending_messages.take(session_key);
        let count = messages.len();
        for msg in messages {
            let _ = self.out_tx.send(msg).await;
        }
        count
    }

    /// Number of active actors.
    pub fn len(&self) -> usize {
        self.actors
            .values()
            .filter(|slot| matches!(slot, ActorSlot::Running(_)))
            .count()
    }

    /// Whether there are no active actors.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

// ── ActorFactory ────────────────────────────────────────────────────────────

/// Shared resources needed to create per-session actors.
pub struct ActorFactory {
    pub agent_config: AgentConfig,
    pub llm: Arc<dyn LlmProvider>,
    pub llm_for_compaction: Arc<dyn LlmProvider>,
    /// Strong-only provider chain for slides sessions (kimi + deepseek + minimax).
    pub llm_strong: Arc<dyn LlmProvider>,
    /// #1935 — the INDEPENDENT goal-completion verifier lane (profile
    /// `sub_providers` key `goal_verifier`, resolved at factory build via
    /// `crate::runtime::profile::build_goal_verifier_provider`). `None` ⇒
    /// genuinely unconfigured, so the pre-#1935 self-grading default remains;
    /// configured construction failures are persistent fail-closed providers.
    pub goal_verifier_llm: Option<Arc<dyn LlmProvider>>,
    pub memory: Arc<EpisodeStore>,
    pub system_prompt: Arc<std::sync::RwLock<crate::commands::gateway::prompt::GatewayPromptParts>>,
    pub hooks: Option<Arc<HookExecutor>>,
    pub hook_context_template: Option<HookContext>,
    /// Data directory for creating per-actor SessionHandle instances.
    pub data_dir: std::path::PathBuf,
    /// Durable per-profile usage ledger for completed LLM runs.
    pub usage_ledger: Option<Arc<PersistentUsageLedger>>,
    /// Shared SessionManager for admin operations (/sessions, /new, /delete).
    /// NOT used by actors — only by the gateway main loop.
    pub session_mgr: Arc<Mutex<SessionManager>>,
    pub out_tx: mpsc::Sender<OutboundMessage>,
    pub spawn_inbound_tx: mpsc::Sender<InboundMessage>,
    pub cron_service: Option<Arc<octos_bus::CronService>>,
    pub tool_registry_factory: Arc<dyn ToolRegistryFactory + Send + Sync>,
    pub pipeline_factory: Option<Arc<dyn PipelineToolFactory + Send + Sync>>,
    pub max_history: Arc<std::sync::atomic::AtomicUsize>,
    pub idle_timeout: Duration,
    pub session_timeout: Duration,
    pub shutdown: Arc<AtomicBool>,
    /// Working directory for SpawnTool (shared profile-level cwd).
    pub cwd: std::path::PathBuf,
    /// Sandbox config — used to create per-user sandbox instances.
    pub sandbox_config: octos_agent::SandboxConfig,
    /// Provider policy for SpawnTool and PipelineTool.
    pub provider_policy: Option<ToolPolicy>,
    /// Global `tool_policy` from config. The base registry has this applied
    /// at construction time, but per-session tools (notably `run_pipeline`)
    /// are registered later by [`ActorFactory::spawn`]. Re-applying after
    /// per-session registration ensures globally denied tools cannot slip
    /// in through the per-session registration path. See PR #688 follow-up
    /// (MEDIUM #4): `gateway_runtime.rs` calls `apply_policy` BEFORE the
    /// `ActorFactory` adds `run_pipeline`, so without this re-application
    /// the global deny is bypassed for spawn_only-marked tools.
    pub tool_policy: Option<ToolPolicy>,
    /// Worker system prompt for SpawnTool subagents.
    pub worker_prompt: Option<String>,
    /// Provider router for SpawnTool and PipelineTool.
    pub provider_router: Option<Arc<ProviderRouter>>,
    /// Optional embedder for episodic memory recall.
    pub embedder: Option<Arc<dyn EmbeddingProvider>>,
    /// Active session store — used to check if a session is currently active.
    pub active_sessions: Arc<RwLock<ActiveSessionStore>>,
    /// Pending message buffer — replies from inactive sessions are held here.
    pub pending_messages: PendingMessages,
    /// Queue mode for handling messages arriving during active agent runs.
    pub queue_mode: QueueMode,
    /// Side-channel to the AdaptiveRouter for responsiveness feedback.
    /// None when adaptive routing is disabled or using a static provider chain.
    pub adaptive_router: Option<Arc<AdaptiveRouter>>,
    /// RFC-3 (#1292): per-profile topic→lane override block, mirrored
    /// onto every actor at spawn time. `None` keeps the built-in
    /// defaults from [`octos_llm::lane`] active without further wiring.
    pub lane_routing: Option<octos_llm::LaneRoutingConfig>,
    /// Memory store for saving long-form outputs (research reports) to the
    /// memory bank so only a summary is injected into session context.
    pub memory_store: Option<Arc<MemoryStore>>,
    /// Recall/Knowledge index for `memory_search`/`memory_load` and the
    /// relevance-ranked memory segment (docs/adr/personal-memory-tiers.md).
    pub recall: Option<Arc<octos_memory::RecallStore>>,
    /// Resolved `memory.max_inject_tokens` for per-session memory segments.
    /// Paired with `memory_store`; `memory_refresh_enabled` gates the
    /// capture-policy text and the per-turn refresh provider.
    pub memory_inject_tokens: usize,
    pub memory_refresh_enabled: bool,
    /// Profile id (= tenant id in [`SessionScope::multi_tenant`]). Used
    /// to construct a per-session [`SessionScope`] when spawning gateway
    /// session actors. `None` for the top-level admin factory (the
    /// admin path constructs its own scope) and for test fixtures that
    /// don't exercise the scope wiring.
    ///
    /// Codex round-2 MAJOR 3 (PR #1327 review): without this the
    /// gateway-spawned session actors had `ctx.session_scope = None`,
    /// so `read_file` fell back to the workspace-only legacy resolver
    /// and couldn't reach the per-profile skill_dirs the SKILL.md
    /// auto-inject teaches the agent about.
    pub profile_id: Option<String>,
    /// Plugin directories for SpawnTool subagents to load plugin tools.
    pub plugin_dirs: Vec<std::path::PathBuf>,
    /// Extra environment variables for plugin processes in subagents.
    pub plugin_extra_env: Vec<(String, String)>,
    /// Section B (codex review P1.1): inherit the host's
    /// `plugins.require_signed` policy so SpawnTool subagents enforce the
    /// same strict-signing gate as their parent.
    pub plugin_require_signed: bool,
    /// Session-scoped background task lookup for API inspection.
    pub task_query_store: SessionTaskQueryStore,
    /// M8 fix-first item 8 (gap 2): shared SubAgentOutputRouter — one
    /// router instance backs every actor so dashboards see a consistent
    /// disk layout across sessions. Built once at factory construction
    /// time and cloned (cheap Arc bump) per actor.
    pub subagent_output_router: Arc<octos_agent::SubAgentOutputRouter>,
}

/// Trait for creating per-session ToolRegistry instances.
///
/// This abstracts the complex tool registration logic (builtins, plugins, MCP,
/// policies, etc.) so the actor module doesn't depend on all those details.
pub trait ToolRegistryFactory: Send + Sync {
    /// Create a base ToolRegistry with all non-session-specific tools registered.
    /// The caller will add session-specific tools (MessageTool, SendFileTool, etc.)
    fn create_base_registry(&self) -> ToolRegistry;

    /// Create a base ToolRegistry with cwd-bound tools re-bound to a per-user
    /// workspace directory. Non-cwd tools (web, MCP, plugins) are preserved.
    /// The sandbox is created fresh for the per-user workspace path.
    fn create_registry_for_workspace(
        &self,
        workspace: &std::path::Path,
        sandbox: Box<dyn octos_agent::Sandbox>,
    ) -> ToolRegistry;

    /// Keep custom workspace tool envelopes when applying a saved session policy.
    fn create_session_registry(
        &self,
        workspace: &std::path::Path,
        sandbox: &octos_agent::SandboxConfig,
        permissions: EffectivePermissions,
    ) -> ToolRegistry {
        let base =
            self.create_registry_for_workspace(workspace, octos_agent::create_sandbox(sandbox));
        let mut tools = base.rebind_cwd_with_permissions(
            workspace,
            octos_agent::create_sandbox(sandbox),
            permissions,
        );
        tools.retain(|name| base.get(name).is_some());
        tools
    }
}

/// Trait for creating per-session pipeline tool instances.
///
/// #1607 (codex round 4): `create` takes the SESSION-effective sandbox so the
/// produced `run_pipeline` tool (and every spawn-child instance) confines its
/// pipeline command validators to the sandbox that is actually in force for
/// this session — NOT a profile-time default captured when the factory was
/// built. In the AppUI path the effective sandbox is only known after
/// `SessionRuntime::bootstrap_with_permissions_and_sandbox` resolves the
/// permission/override, so passing it in at `create` time is the only correct
/// binding: a read-only session's pipeline validators must not regain writes
/// or network the profile default allowed.
pub trait PipelineToolFactory: Send + Sync {
    fn create(&self, sandbox: &octos_agent::SandboxConfig) -> Arc<dyn octos_agent::tools::Tool>;

    /// Rebind canonical project discovery without rebuilding shared provider
    /// and memory resources. Custom factories may retain their own discovery.
    fn with_plugin_dirs(
        &self,
        _plugin_dirs: Vec<std::path::PathBuf>,
    ) -> Option<Arc<dyn PipelineToolFactory + Send + Sync>> {
        None
    }
}

/// ToolRegistryFactory backed by snapshot_excluding() — clones shared tools cheaply.
pub struct SnapshotToolRegistryFactory {
    base: ToolRegistry,
}

impl SnapshotToolRegistryFactory {
    pub fn new(base: ToolRegistry) -> Self {
        Self { base }
    }
}

impl ToolRegistryFactory for SnapshotToolRegistryFactory {
    fn create_base_registry(&self) -> ToolRegistry {
        // Clone all tools (Arc refcount bumps, cheap)
        self.base.snapshot_excluding(&[])
    }

    fn create_registry_for_workspace(
        &self,
        workspace: &std::path::Path,
        sandbox: Box<dyn octos_agent::Sandbox>,
    ) -> ToolRegistry {
        self.base.rebind_cwd(workspace, sandbox)
    }

    fn create_session_registry(
        &self,
        workspace: &std::path::Path,
        sandbox: &octos_agent::SandboxConfig,
        permissions: EffectivePermissions,
    ) -> ToolRegistry {
        self.base.rebind_cwd_with_permissions(
            workspace,
            octos_agent::create_sandbox(sandbox),
            permissions,
        )
    }
}

/// Codex round-2 MAJOR 3 (PR #1327 review): construct the per-session
/// [`SessionScope`] for gateway-routed actors. Factored out of
/// `ActorFactory::spawn` so the wiring can be unit-tested without
/// having to drive an entire actor through a tokio mpsc channel.
///
/// Returns `Some(scope)` when `profile_id` is `Some` (per-profile actors
/// created by `ProfileFactory::build` always supply it; the admin / test
/// ActorFactory leaves it `None`). The scope is rooted at the session's
/// REAL on-disk workspace (`<data>/users/<encoded base_key>/workspace`),
/// so BOTH SPA `web-/slides-/site-` shapes AND channel-prefixed `api:...`
/// shapes get a tenant-bound scope (#1377 Phase-3-B — the gateway/actor
/// sibling of the serve `SessionRuntime` fix). Channel-prefixed ids used
/// to skip scope construction and fall onto the unscoped legacy resolver
/// (which decodes process-global `up/` upload handles with no tenant
/// check); rooting at the encoded workspace closes that gap.
///
/// Returns `None` (= legacy resolver) only for the admin path (no
/// `profile_id`) or when the scope builder rejects the inputs entirely.
///
/// Fail-closed canonicalisation per round-2 BLOCKER 2: any
/// `plugin_dir` that fails canonicalize is dropped (logged at `warn`).
/// Mirrors `runtime/session.rs` and `commands/chat.rs`.
pub(crate) fn build_gateway_session_scope(
    profile_id: Option<&str>,
    data_dir: &std::path::Path,
    session_key: &SessionKey,
    plugin_dirs: &[std::path::PathBuf],
) -> Option<Arc<SessionScope>> {
    let session_id_raw = session_key.base_key().to_string();
    let Some(profile_id) = profile_id else {
        tracing::debug!(
            session = %session_key,
            "ActorFactory::spawn skipping SessionScope: factory has no profile_id (admin / test path)",
        );
        return None;
    };

    // #1377 Phase-3-B (gateway/actor sibling of the serve `SessionRuntime`
    // fix): bind the scope to the session's REAL on-disk workspace —
    // `<data>/users/<encoded base_key>/workspace`, the SAME path the actor
    // computes for `user_workspace` — rather than re-deriving it from the
    // raw id. This closes the channel-prefixed (`:`) gap: those ids fail
    // `is_safe_session_id`, so the old `multi_tenant_with_default_zones`
    // (which uses the raw id and percent-encoding-mismatched path) skipped
    // them, leaving actor file tools on the unscoped legacy resolver that
    // decodes process-global `up/` handles with no tenant check. The
    // workspace path is the encoded form, so it matches the actor and the
    // tenant-ownership gate in `resolve_for_scope` now applies. Safe-id
    // sessions get a byte-identical scope (encode == raw, sanitize == raw).
    let encoded_base = octos_bus::session::encode_path_component(&session_id_raw);
    let workspace = data_dir.join("users").join(&encoded_base).join("workspace");
    let scope_session_id = crate::runtime::session::sanitize_scope_session_id(&session_id_raw);
    let shared_zones: Vec<std::path::PathBuf> = octos_core::DEFAULT_MULTI_TENANT_SHARED_ZONE_NAMES
        .iter()
        .map(|name| data_dir.join(name))
        .collect();
    let build = || {
        SessionScope::multi_tenant_at_workspace(
            data_dir.to_path_buf(),
            workspace.clone(),
            profile_id.to_string(),
            scope_session_id.clone(),
            shared_zones.clone(),
        )
    };
    match build() {
        Ok(scope) => {
            // Round-2 BLOCKER 2: fail-closed canonicalisation. Drop
            // any plugin dir that can't be canonicalised so a later
            // symlink replacement can't be legitimised as `InSkillDir`.
            let skill_dirs = crate::skills_scope::account_skill_read_zones(data_dir, plugin_dirs);
            match scope.with_skill_read_zones(skill_dirs) {
                Ok(scope) => Some(Arc::new(scope)),
                Err(err) => {
                    tracing::warn!(
                        profile_id = %profile_id,
                        session = %session_key,
                        error = %err,
                        "ActorFactory::spawn with_skill_read_zones rejected one or more plugin_dirs; \
                         attaching scope without skill_read_zones",
                    );
                    build().map(Arc::new).ok()
                }
            }
        }
        Err(err) => {
            tracing::warn!(
                profile_id = %profile_id,
                session = %session_key,
                error = %err,
                "ActorFactory::spawn SessionScope construction failed; \
                 continuing without scope",
            );
            None
        }
    }
}

impl ActorFactory {
    /// Construct a new session actor without starting its run loop or
    /// forwarder. The dispatcher alone publishes and starts these parts.
    fn spawn(&self, params: SpawnParams<'_>) -> ActorParts {
        let SpawnParams {
            session_key,
            channel,
            chat_id,
            semaphore,
            construction_semaphore,
            status_indicator,
            system_prompt_override,
            sender_user_id,
            ticket,
            tenant_id,
        } = params;
        macro_rules! fenced {
            ($write:expr) => {{
                let Some(stage) = ticket.read_stage() else {
                    return ActorParts::cancelled();
                };
                let result = $write;
                drop(stage);
                result
            }};
        }
        let selection = match gateway_session_permissions(
            &self.data_dir,
            tenant_id.as_deref(),
            &session_key,
        ) {
            Ok(selection) => selection,
            Err(error) => {
                warn!(session = %session_key, kind = error.kind, "cannot bind gateway session permissions");
                return ActorParts::rejected("session permissions unavailable for gateway");
            }
        };
        let (tx, rx) = mpsc::channel(ACTOR_INBOX_SIZE);

        // Create a per-session proxy channel. ALL outbound messages from this
        // session (tools, final reply, errors) flow through proxy_tx. A
        // forwarding task checks whether this session is active and either
        // delivers immediately or buffers for later.
        let (proxy_tx, proxy_rx) = mpsc::channel::<OutboundMessage>(64);

        // Per-session tools — they write to proxy_tx, not the real out_tx
        let message_tool = MessageTool::with_context(proxy_tx.clone(), channel, chat_id);

        // Build per-user workspace directory for file isolation.
        // Each user's tools are restricted to their own workspace via
        // resolve_path() (application-level) and sandbox-exec SBPL (kernel-level on macOS).
        let encoded_base = octos_bus::session::encode_path_component(session_key.base_key());
        let user_workspace = self
            .data_dir
            .join("users")
            .join(&encoded_base)
            .join("workspace");
        // Create the per-actor session handle early so we can derive the
        // background task ledger path before any worker can mutate state.
        let mut session_handle = fenced!(SessionHandle::open(&self.data_dir, &session_key));
        // M8 fix-first item 8 (gap 1): construct the per-actor
        // FileStateCache BEFORE sanitize so the resume hand-off can seed
        // it directly. The same Arc is later wired into Agent::new so the
        // recovered file-identity claims actually reach the file tools.
        let file_state_cache = Arc::new(octos_agent::FileStateCache::new());
        // M8.6: sanitize the loaded transcript. Dropping unresolved tool
        // calls, orphan thinking, and whitespace-only messages here
        // prevents the provider from 400-ing on the first request after a
        // resume. Pass the user_workspace so the sanitizer can detect a
        // missing-on-disk workspace and hard-refuse — must run BEFORE
        // create_dir_all below, otherwise the recreate would mask the
        // missing-workspace condition we want to catch.
        //
        // Skip the worktree check entirely when there is no loaded
        // transcript: every brand-new session (including pipeline workers
        // and spawn_only children) hits this path before its workspace
        // dir is materialised, and firing WorktreeMissing on a fresh
        // session causes the is_child branch below to falsely
        // mark_child_session_failed on the parent task — breaking
        // run_pipeline. The check is only meaningful when there are
        // messages whose tool-result references could be invalidated by a
        // missing worktree.
        let has_loaded_messages = !session_handle.get_history(1).is_empty();
        let workspace_root_for_sanitize: Option<&Path> = if has_loaded_messages {
            Some(&user_workspace)
        } else {
            None
        };
        match fenced!(session_handle.sanitize_loaded_messages(None, workspace_root_for_sanitize)) {
            Ok((report, refs)) => {
                if report.input_len != report.output_len
                    || report.content_replacements_restored > 0
                    || !report.warnings.is_empty()
                {
                    info!(
                        session = %session_key,
                        report = %report,
                        "resume sanitize applied"
                    );
                }
                // M8.4/M8.6 fix-first item 7 + M8 fix-first item 8 (gap 1):
                // hand-off complete and now WIRED. Seed the per-actor
                // FileStateCache with the recovered replacement refs
                // before any LLM call so post-resume reads consult the
                // recovered hashes instead of returning false
                // FILE_UNCHANGED stubs.
                let seeded = file_state_cache.seed_from_replacement_refs(&refs);
                if seeded > 0 {
                    info!(
                        session = %session_key,
                        seeded,
                        "seeded FileStateCache from resume refs"
                    );
                }
            }
            Err(error) => {
                // M8.6 fix-first item 3: a refused sanitize means the
                // worktree is gone and the loaded transcript references
                // state we cannot trust. The legacy "warn and continue"
                // path silently fed the unsafe transcript into the first
                // LLM call. We now hard-refuse:
                //
                // - top-level sessions: drop the in-memory transcript so
                //   the actor restarts with an empty session. The disk
                //   JSONL is left untouched so an operator can recover
                //   it; only the in-memory copy is cleared.
                // - child / background sessions: M8 fix-first item 8
                //   (gap 3) — mark the owning parent task as failed via
                //   the supervisor lookup so dashboards see the cascade
                //   instead of a stuck Running entry. The transcript
                //   clear stays as the safety floor underneath.
                let is_child = session_handle.is_child_session();
                session_handle.clear_messages_for_unsafe_resume();
                let octos_bus::SanitizeError::WorktreeMissing { path, .. } = &error;
                let mut parent_marked_failed = false;
                if is_child {
                    let failure_reason = format!(
                        "resume sanitize refused: worktree missing at {}",
                        path.display()
                    );
                    parent_marked_failed = fenced!(
                        self.task_query_store
                            .mark_child_session_failed(&session_key.to_string(), &failure_reason)
                    );
                }
                warn!(
                    session = %session_key,
                    path = %path.display(),
                    is_child,
                    parent_marked_failed,
                    "resume sanitize HARD-REFUSED: worktree missing — \
                     in-memory transcript dropped to prevent unsafe LLM call"
                );
            }
        }
        // Recreate the per-user workspace AFTER sanitize so the resume
        // refusal above had a chance to detect the missing-on-disk state.
        if let Err(e) = fenced!(std::fs::create_dir_all(&user_workspace)) {
            warn!(
                session = %session_key,
                path = %user_workspace.display(),
                "failed to create per-user workspace: {e}, falling back to shared cwd"
            );
        }
        let (initial_context_manager, context_ledger_status) =
            fenced!(load_or_rebuild_context_manager(
                &self.data_dir,
                session_key.to_string(),
                None,
                &session_handle.session().messages,
            ));
        let context_manager = Arc::new(StdMutex::new(initial_context_manager));
        {
            let guard = context_manager.lock().unwrap_or_else(|e| e.into_inner());
            let state = guard.state();
            fenced!(persist_context_manager_snapshot_for_session(
                &self.data_dir,
                &session_key,
                &guard
            ));
            info!(
                session = %session_key,
                generation = state.generation,
                transcript_hash = %state.transcript_hash,
                item_count = state.item_count,
                recovery_state = ?state.recovery_state,
                ledger_status = ?context_ledger_status,
                "context manager shadow transcript initialized"
            );
        }
        let task_state_path = session_handle.task_state_path();
        let session_handle = Arc::new(Mutex::new(session_handle));
        let session_policy_path = workspace_policy_path(&user_workspace);
        let desired_session_policy = WorkspacePolicy::for_session();
        let active_workspace_policy: Option<WorkspacePolicy> =
            fenced!(match read_workspace_policy(&user_workspace) {
                Ok(Some(mut existing_policy)) => {
                    let mut updated = false;
                    for (name, pattern) in &desired_session_policy.artifacts.entries {
                        if !existing_policy.artifacts.entries.contains_key(name) {
                            existing_policy
                                .artifacts
                                .entries
                                .insert(name.clone(), pattern.clone());
                            updated = true;
                        }
                    }
                    for (name, task) in &desired_session_policy.spawn_tasks {
                        if !existing_policy.spawn_tasks.contains_key(name) {
                            existing_policy
                                .spawn_tasks
                                .insert(name.clone(), task.clone());
                            updated = true;
                        }
                    }
                    if updated {
                        if let Err(error) =
                            write_workspace_policy(&user_workspace, &existing_policy)
                        {
                            warn!(
                                session = %session_key,
                                path = %session_policy_path.display(),
                                "failed to upgrade session workspace policy: {error}"
                            );
                        }
                    }
                    Some(existing_policy)
                }
                Ok(None) => {
                    if let Err(error) =
                        write_workspace_policy(&user_workspace, &desired_session_policy)
                    {
                        warn!(
                            session = %session_key,
                            path = %session_policy_path.display(),
                            "failed to write session workspace policy: {error}"
                        );
                    }
                    Some(desired_session_policy.clone())
                }
                Err(error) => {
                    warn!(
                        session = %session_key,
                        path = %session_policy_path.display(),
                        "failed to read session workspace policy: {error}"
                    );
                    None
                }
            });

        // send_file resolves relative paths against user_workspace (same as
        // write_file/read_file) so the LLM can write+send in one flow.
        // data_dir is an extra allowed directory for pipeline-generated files.
        let send_file_tool = SendFileTool::with_context(proxy_tx.clone(), channel, chat_id)
            .with_required_turn_scope()
            .with_topic(session_key.topic().map(str::to_string))
            .with_base_dir(&user_workspace)
            .with_extra_allowed_dir(&self.data_dir);
        let session_hook_context = self.hook_context_template.as_ref().map(|ctx| HookContext {
            session_id: Some(session_key.to_string()),
            profile_id: ctx.profile_id.clone(),
        });

        // Create tool registry with cwd-bound tools pointing to the per-user workspace.
        // A fresh sandbox is created per user so the SBPL profile restricts writes
        // to this user's workspace directory (kernel-enforced on macOS).
        let mut permissions = selection.unwrap_or_default();
        if let Some(policy) = &self.tool_policy {
            permissions.bash_file_writes = policy.bash_file_writes;
        }
        let sandbox = gateway_session_sandbox(&self.sandbox_config, selection);
        let mut tools = if selection.is_some() {
            self.tool_registry_factory.create_session_registry(
                &user_workspace,
                &sandbox,
                permissions,
            )
        } else {
            self.tool_registry_factory.create_registry_for_workspace(
                &user_workspace,
                octos_agent::create_sandbox(&sandbox),
            )
        };
        let supervisor = tools.supervisor();
        // Wire BOTH supervisor callbacks (on_failure_signal AND on_change)
        // BEFORE `enable_persistence`. The orphan-task sweep at
        // `task_supervisor.rs` (the `mark_failed("orphaned across restart")`
        // sweep) can `mark_failed` resurrected tasks during
        // `enable_persistence`, which fires BOTH callbacks synchronously
        // via `notify_failure` AND `notify_change`. Wiring either callback
        // AFTER `enable_persistence` (pre-#1324-followup ordering for
        // `on_failure`; the dominant C1 bug for `on_change`) made the
        // orphan-sweep transitions silently dropped — the callback slot was
        // still `None` and the notify no-op'd. For `on_change` that left the
        // TUI task count stuck at "N running" forever (chip stuck
        // "Orchestrating") because the `task_updated` WS event the sweep
        // should have produced never fired. The PR #1324 follow-up + C1 fix
        // reorder both this gateway path and the WS `run_standalone_turn`
        // path to wire the callbacks first so every terminal path —
        // orphan-sweep, live `mark_failed`/`mark_completed`, cascade-fail —
        // reaches the recovery queue and the SSE/WS task-status consumers.
        //
        // #2020 — this used to push `ActorMessage::RecoveryHint` onto the
        // actor inbox: a SECOND re-entry channel running in parallel with the
        // continuation queue. It now enqueues onto the queue, exactly like the
        // WS path, so failure and success re-enter through one transport.
        //
        // The callback is still wired (rather than deleted in favour of the
        // unified `on_terminal` sink alone) because `on_failure` is the ONLY
        // delivery for a fail-BEFORE-ack failure: `notify_terminal` samples
        // `synth_ack_emitted = false` at `mark_failed` time and the consumer
        // prompt-suppresses it, while the supervisor's two-phase stash
        // re-emits the deferred signal here once `mark_synth_ack_emitted`
        // lands. Both producers share the `external/<kind>/<session>/<task>`
        // dedupe key, so an acked failure (where both fire) still yields
        // exactly one continuation.
        let publish_supervisor = supervisor.clone();
        let publish_session_key = session_key.clone();
        let publish_data_dir = self.data_dir.clone();
        let publish_task_state_path = task_state_path.clone();
        let publish_task_query_store = self.task_query_store.clone();
        let publish_context_manager = context_manager.clone();
        let publish_tx = tx.clone();
        let publish: ActorPublish = Box::new(move || {
            let supervisor = publish_supervisor;
            let session_key = publish_session_key;
            let data_dir = publish_data_dir;
            let task_state_path = publish_task_state_path;
            let task_query_store = publish_task_query_store;
            let tx = publish_tx;
            let context = publish_context_manager
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            publish_context_manager_status(&session_key, &context);
            drop(context);
            let failure_session_key = session_key.clone();
            let failure_profile_id = session_key
                .profile_id()
                .unwrap_or(MAIN_PROFILE_ID)
                .to_owned();
            supervisor.set_on_failure_signal(move |signal| {
                let outcome = crate::autonomy::agent_orchestrator::default_agent_orchestrator()
                    .enqueue_spawn_only_failure_continuation(
                        &failure_session_key,
                        &failure_profile_id,
                        signal,
                    );
                if outcome.is_duplicate() {
                    debug!(
                        session = %failure_session_key,
                        task_id = %signal.task_id,
                        tool = %signal.tool_name,
                        "spawn_only failure recovery continuation suppressed (duplicate dedupe key)"
                    );
                } else {
                    info!(
                        session = %failure_session_key,
                        task_id = %signal.task_id,
                        tool = %signal.tool_name,
                        "spawn_only failure recovery continuation queued (gateway path)"
                    );
                }
            });
            // Wire supervisor on_change callback to push task status via SSE,
            // ALSO before `enable_persistence` (see the combined ordering note
            // above). M9-06: terminal lifecycle states (Completed/Failed/
            // Cancelled) MUST NOT be silently dropped under inbox backpressure
            // (32 slots), or the UI / SSE consumers stay stuck on `running`.
            // See [`forward_task_status_to_actor_inbox`].
            install_gateway_task_status_sinks(
                &supervisor,
                tx.clone(),
                data_dir.clone(),
                default_agent_orchestrator().clone(),
            );
            // #2055 — create the goal-ledger task row at registration time,
            // wired next to the unified terminal sink above (whose settle half,
            // #2054, flips the row at terminal). The gateway actor wires its
            // callbacks ONCE at init while goals come and go over the session's
            // life, so the goal binding resolves at CALLBACK time via
            // `active_goal_id` — the same resolver the #1935 interactive
            // binding snapshot uses on the WS path. No active goal ⇒ no row;
            // that is correct behavior, not an error. The recorder swallows
            // every ledger error (registration must never fail, block, or panic
            // on ledger I/O). `self.data_dir` is the profile data dir this path
            // already hands to the goal-ledger sync (see
            // `maybe_advance_goal_runtime_after_turn`).
            // Round 3 — the SHARED installer wires both halves (recorder +
            // change-feed settle listener), so this site cannot drift from the
            // WS / cached-supervisor wiring or from the effect tests. The settle
            // rides the change feed as a NAMED listener (not the `on_terminal`
            // sink below): `cancel` emits only `notify_change`, and the sink's
            // once-per-task dedupe would swallow the owner's failed→complete
            // correction. Inherited by nested child supervisors.
            // #8 — the COMPOSED restore observer: the gateway supervisor is the
            // one peer tasks register against (`bind_peer_supervised_task`), so
            // its restore must also adopt parked `peer_handoff` orphans whose
            // `result.md` already sits on the blackboard. Same goal resolvers,
            // one shared `on_restore` callback.
            // #15 RA-1 — this path INTENTIONALLY stays on the UNSTAMPED
            // `bind_peer_supervised_task` (no `_with_workspace`): the actor's
            // `ActorFactory` carries `self.data_dir` (the profile data dir), NOT
            // the session's workspace root — that value only exists per-turn on
            // the WS `emit_staged` registration site (`ui_protocol_transport`),
            // which DOES stamp it. Gateway-registered peer tasks therefore keep
            // the pre-#13r2 `output_files`-derived cwd, and the /stop purge
            // matches them only under a `workspace: None` scope — see the
            // unstamped-registration comment in
            // `clear_pending_terminal_continuations_for_session`.
            crate::autonomy::agent_orchestrator::install_peer_restore_observers_resolving_at_callback(
            &supervisor,
            &session_key,
            session_key.profile_id().unwrap_or(MAIN_PROFILE_ID),
            &data_dir,
        );
            // Both task-status sinks are installed above, before the composed
            // restore observer: installing that observer may synchronously adopt
            // a task from a restore that already happened.
            if let Err(error) = crate::peers::enable_peer_task_persistence(
                &supervisor,
                &task_state_path,
                &data_dir.join("peers"),
                session_key.profile_id().unwrap_or(MAIN_PROFILE_ID),
                &session_key.0,
            ) {
                warn!(
                    session = %session_key,
                    error = %error,
                    "failed to enable task supervisor persistence"
                );
            }
            // Issue #1920: start the heartbeat-based in-flight orphan reaper.
            // The startup sweep above only reaps orphans left by a process
            // restart; this periodic reaper covers the long-running-supervisor
            // case where a worker future is alive but permanently stuck (never
            // bumps `updated_at`, never reaches a terminal state). Idempotent,
            // so a re-initialized session on a shared supervisor is safe.
            supervisor.start_reaper();
            task_query_store.register(&session_key, &supervisor, &data_dir);
        });
        tools.rebind_plugin_work_dirs(&user_workspace);
        tools.set_session_key(session_key.to_string());
        tools.register(CheckBackgroundTasksTool::new(
            supervisor.clone(),
            session_key.to_string(),
        ));
        // M10 Phase 4 — agent context isolation. The LLM gets a small
        // `task_handle` envelope when it invokes a spawn_only tool; this
        // tool is how it grep/head/tails the actual output without
        // re-polluting context. Reads from the M8.7 router file plus
        // (for `file` mode) the per-user workspace.
        tools.register(ReadTaskOutputTool::new(
            supervisor.clone(),
            session_key.to_string(),
            Some(self.subagent_output_router.clone()),
            user_workspace.clone(),
        ));
        // RFC-0 (#1289): LRU tool deferral was removed — `read_task_output`
        // (like every enabled tool) is emitted every turn, so no base-tool
        // pin is needed.
        // #2131: recall an evicted tool output by its tool_call_id from THIS
        // session's content-addressed ledger. Registered per-session (like the
        // task tools above) because the ContextManager is session-scoped.
        tools.register(octos_agent::tools::RecallTool::new(Arc::new(
            SessionToolOutputLedger(context_manager.clone()),
        )));
        tools.register(message_tool);
        tools.register(send_file_tool);
        tools.register(octos_agent::SendAppCardTool::with_context(
            proxy_tx.clone(),
            channel,
            chat_id,
        ));

        // M8 Runtime Parity W2.B1: build the same M8.7 summary generator
        // that goes onto the parent Agent so the child workers we spawn
        // observe an identical contract. (The Agent::new wiring further
        // down also consumes this Arc — keep them in sync.)
        let subagent_summary_generator_for_spawn =
            Arc::new(octos_agent::AgentSummaryGenerator::new(
                self.llm_for_compaction.clone(),
                self.subagent_output_router.clone(),
                (*supervisor).clone(),
            ));

        // Spawn tool (per-session context, fully configured)
        let mut spawn_tool = SpawnTool::with_context(
            self.llm.clone(),
            self.memory.clone(),
            self.cwd.clone(),
            self.spawn_inbound_tx.clone(),
            channel,
            chat_id,
        )
        .with_provider_policy(self.provider_policy.clone())
        // #1607 (codex-review follow-up): thread the same sandbox config the
        // parent `ToolRegistry` was built with (`create_sandbox(&sandbox)`
        // above) so the spawn/agent_mcp child completion path confines
        // workspace-declared `Command` validators instead of running them on
        // the host.
        .with_sandbox(sandbox.clone())
        .with_agent_config(self.agent_config.clone())
        .with_task_supervisor(
            supervisor.clone(),
            session_key.to_string(),
            task_state_path.clone(),
        )
        // Embed-on-save + recall parity: without the profile's embedder
        // spawn workers store their episodes vectorless and their
        // episodic recall silently skips (same contract as the
        // `agent.with_embedder` wiring below).
        .with_optional_embedder(self.embedder.clone())
        // M8 Runtime Parity W2.B1: parent → child cache inheritance.
        // Without these the spawned child Agent observes
        // `file_state_cache: None` and `subagent_output_router: None`
        // and the post-M8.4 / M8.7 contracts are silently bypassed.
        .with_parent_file_state_cache(file_state_cache.clone())
        .with_parent_subagent_output_router(self.subagent_output_router.clone())
        .with_parent_subagent_summary_generator(subagent_summary_generator_for_spawn);
        if let Some(ref prompt) = self.worker_prompt {
            spawn_tool = spawn_tool.with_worker_prompt(prompt.clone());
        }
        if let Some(ref router) = self.provider_router {
            spawn_tool = spawn_tool.with_provider_router(router.clone());
        }
        if !self.plugin_dirs.is_empty() {
            spawn_tool = spawn_tool
                .with_plugin_dirs(self.plugin_dirs.clone(), self.plugin_extra_env.clone())
                .with_plugin_require_signed(self.plugin_require_signed);
        }
        if let Some(ref hooks) = self.hooks {
            spawn_tool = spawn_tool.with_hooks(hooks.clone());
        }
        if let Some(ref ctx) = session_hook_context {
            spawn_tool = spawn_tool.with_hook_context(ctx.clone());
        }
        if let Some(ref pipeline_factory) = self.pipeline_factory {
            let pipeline_factory = pipeline_factory.clone();
            // #1607 (codex round 4): hand each spawn-child `run_pipeline`
            // instance the SESSION-effective sandbox (the same one the actor's
            // tool registry uses), not a profile-time default.
            let child_sandbox = sandbox.clone();
            spawn_tool = spawn_tool
                .with_child_tool_factory(Arc::new(move || pipeline_factory.create(&child_sandbox)));
        }
        // Child SendFileTool factory (gateway parity with AppUI). Every
        // spawned subagent's registry gets a fresh `SendFileTool` wired
        // to the SAME `proxy_tx` channel as the parent, so spawn_only
        // `files_to_send` deliveries land via the canonical session
        // persist path. Pre-fix the gateway child registry was missing
        // `send_file` (only `with_builtins + plugins + pipeline_factory`),
        // and any workspace-contract subagent declaring `send_file` in
        // `allowed_tools` (slides post-completion delivery, etc.) hit
        // spawn preflight "required tool(s) not available on this host:
        // send_file" at `spawn.rs:1344` — same regression as on the
        // AppUI path, surfaced by codex review of PR #1079.
        {
            // `channel` / `chat_id` are `&'a str` from `SpawnParams`;
            // the child factory closure outlives this stack frame, so
            // own them as `String` before capture.
            let factory_proxy_tx = proxy_tx.clone();
            let factory_channel: String = channel.to_string();
            let factory_chat_id: String = chat_id.to_string();
            let factory_topic = session_key.topic().map(str::to_string);
            let factory_base = user_workspace.clone();
            let factory_extra = self.data_dir.clone();
            spawn_tool = spawn_tool.with_child_tool_factory(Arc::new(move || {
                let tool = SendFileTool::with_context(
                    factory_proxy_tx.clone(),
                    factory_channel.clone(),
                    factory_chat_id.clone(),
                )
                .with_required_turn_scope()
                .with_topic(factory_topic.clone())
                .with_base_dir(factory_base.clone())
                .with_extra_allowed_dir(factory_extra.clone());
                Arc::new(tool) as Arc<dyn octos_agent::tools::Tool>
            }));
        }

        // Wire direct background result injection (bypasses InboundMessage relay)
        let bg_tx = tx.clone();
        spawn_tool = spawn_tool.with_background_result_sender(Arc::new(
            move |payload: BackgroundResultPayload| {
                let tx = bg_tx.clone();
                Box::pin(async move { dispatch_background_result_to_actor(tx, payload).await })
            },
        ));

        let child_data_dir = self.data_dir.clone();
        spawn_tool = spawn_tool.with_child_session_sender(Arc::new(
            move |payload: ChildSessionLifecyclePayload| {
                let child_data_dir = child_data_dir.clone();
                Box::pin(async move {
                    match persist_child_session_lifecycle(&child_data_dir, &payload).await {
                        Ok(joined) => joined,
                        Err(error) => {
                            record_child_session_lifecycle(payload.kind, "persist_failed");
                            warn!(
                                parent_session = %payload.parent_session_key,
                                child_session = %payload.child_session_key,
                                error = %error,
                                "failed to persist child-session lifecycle event"
                            );
                            false
                        }
                    }
                })
            },
        ));

        // Issue #1019: wire the same per-child `ContextManager` fork that
        // AppUI already installs at `api/ui_protocol.rs:13741`. Without
        // this factory, gateway/session-actor-spawned children start from
        // an ad-hoc empty context — diverging from the AppUI path and
        // silently bypassing the fork sanitiser that drops parent
        // reasoning, tool calls, tool outputs and context injections.
        let child_context_parent = context_manager.clone();
        let child_context_parent_session = session_key.clone();
        let child_context_data_dir = self.data_dir.clone();
        spawn_tool = spawn_tool.with_child_prompt_context_manager_factory(Arc::new(
            move |request: ChildPromptContextRequest| {
                let (child_session_key, child_manager) =
                    build_forked_child_context_for_session_actor(
                        &child_context_parent,
                        &child_context_data_dir,
                        &child_context_parent_session,
                        &request,
                    );
                Some(Arc::new(SessionActorPromptContextBridge::new(
                    child_session_key,
                    child_context_data_dir.clone(),
                    Arc::new(StdMutex::new(child_manager)),
                    // Child/spawn bridges do not hand off Conversation episodes.
                    None,
                )) as Arc<dyn PromptContextManager>)
            },
        ));

        tools.register(spawn_tool);

        // #1020 / M17-B — register DelegateTool with the per-child
        // `ContextManager` fork factory wired in. Mirrors the SpawnTool
        // wiring above so synchronous `delegate_task` children inherit a
        // sanitised slice of the parent transcript instead of starting
        // from an ad-hoc empty context. Without this, `delegate_task`
        // silently diverges from the SpawnTool / AppUI paths and the
        // M17-B acceptance bullet fails for delegated children.
        let delegate_factory = build_session_actor_delegate_tool_factory(
            context_manager.clone(),
            self.data_dir.clone(),
            session_key.clone(),
        );
        let mut delegate_tool =
            octos_agent::DelegateTool::new(self.llm.clone(), self.memory.clone(), self.cwd.clone())
                .with_provider_policy(self.provider_policy.clone())
                .with_agent_config(self.agent_config.clone())
                .with_optional_embedder(self.embedder.clone())
                .with_task_supervisor(supervisor.clone(), session_key.to_string())
                // #1607: thread the session sandbox onto delegated children so
                // their completion-phase command validators run confined —
                // mirrors the SpawnTool `.with_sandbox(sandbox...)`
                // wiring above.
                .with_sandbox(sandbox.clone())
                .with_child_prompt_context_manager_factory(delegate_factory);
        if let Some(ref prompt) = self.worker_prompt {
            delegate_tool = delegate_tool.with_worker_prompt(prompt.clone());
        }
        tools.register(delegate_tool);

        // Wire background result sender for spawn_only tool lifecycle notifications
        let bg_tx2 = tx.clone();
        tools.set_background_result_sender(Arc::new(move |payload: BackgroundResultPayload| {
            let tx = bg_tx2.clone();
            Box::pin(async move { dispatch_background_result_to_actor(tx, payload).await })
        }));

        // (PR #1324 follow-up + C1 fix moved BOTH the `set_on_failure_signal`
        // AND `set_on_change` wiring to immediately after
        // `let supervisor = tools.supervisor();` above so the orphan-task
        // sweep that runs during `enable_persistence` reaches the recovery
        // inbox AND the SSE task-status consumers, instead of hitting
        // `on_failure: None` / `on_change: None` callback slots.)

        let cron_tool_ref = if let Some(ref cron_service) = self.cron_service {
            let cron_tool = Arc::new(CronTool::with_context(
                cron_service.clone(),
                channel,
                chat_id,
            ));
            tools.register_arc(cron_tool.clone());
            Some(cron_tool)
        } else {
            None
        };

        if let Some(ref pf) = self.pipeline_factory {
            // #1607 (codex round 4): the parent `run_pipeline` also uses the
            // session-effective sandbox this actor's registry was built with.
            let pt = pf.create(&sandbox);
            tools.register_arc(pt);
            tools.mark_spawn_only(
                "run_pipeline",
                Some(
                    "Pipeline started in background. The final result and any artifacts will be sent here when complete. You can keep chatting in the meantime."
                        .to_string(),
                ),
            );
        }

        // PR #688 follow-up — MEDIUM #4: re-apply the global tool_policy
        // AFTER the per-session pipeline tool was registered. The base
        // registry already had `apply_policy` invoked during construction
        // (in `gateway_runtime.rs`), but `run_pipeline` is only registered
        // here at session-spawn time. Without this second pass, a config
        // `tool_policy.deny: ["run_pipeline"]` is silently ignored on
        // gateway-spawned actors. Mirrors the chat.rs pattern that already
        // applies policy AFTER registering the pipeline tool.
        if let Some(ref policy) = self.tool_policy {
            tools.apply_policy(policy);
        }

        // RFC-0 (#1289): LRU tool deferral was removed — every enabled tool
        // is emitted every turn (full schema).

        // For slides sessions use the primary model (bypasses adaptive
        // router which may pick a weak model).
        let is_slides = session_key.topic().is_some_and(|t| t.starts_with("slides"));
        let is_site = session_key
            .topic()
            .is_some_and(|t| t == "site" || t.starts_with("site "));
        if is_slides {
            // Structural guardrail (fix/slides-session-tool-allowlist):
            // hide every `mofa_*` plugin tool except `mofa_slides` so a
            // weaker fallback model (e.g. kimi-k2.6 on mini1 dspfac,
            // 2026-05-24) cannot misroute the slides workflow to
            // `mofa_site` / `mofa_youtube` / etc. when the
            // "ALWAYS use mofa_slides" rule buried in
            // `prompts/slides_default.txt` is not strong enough on its
            // own. The non-`mofa_*` tool surface (web_search, file
            // tools, shell, send_file, contract / task checks)
            // is unaffected — see
            // `tools::policy::keep_tool_in_slides_session`.
            tools.retain(octos_agent::keep_tool_in_slides_session);

            // Scaffold slides project INTO the workspace so file tools
            // (read_file, write_file, mofa_slides) all resolve the same paths.
            // The earlier scaffold in gateway_dispatcher writes to data_dir
            // which is unreachable from the sandboxed workspace.
            let topic = session_key.topic().unwrap_or("slides");
            let project_name = topic.strip_prefix("slides").unwrap_or("").trim();
            let project_name = if project_name.is_empty() {
                "untitled"
            } else {
                project_name
            };
            if let Err(error) = fenced!(crate::project_templates::scaffold_slides_project(
                &user_workspace,
                project_name
            )) {
                warn!(session = %session_key, "slides scaffold failed in workspace: {error}");
            }

            // Copy built-in style templates into workspace/styles/ so the
            // agent's glob("styles/*.toml") can discover them.
            let builtin_styles = resolve_builtin_slides_styles_dir(&self.data_dir);
            let ws_styles = user_workspace.join("styles");
            if let Some(builtin_styles) = builtin_styles {
                fenced!(std::fs::create_dir_all(&ws_styles)).ok();
                if let Ok(entries) = std::fs::read_dir(&builtin_styles) {
                    for entry in entries.flatten() {
                        let src = entry.path();
                        if src.extension().is_some_and(|e| e == "toml") {
                            let dst = ws_styles.join(entry.file_name());
                            // Don't overwrite custom styles the user created
                            if !dst.exists() {
                                fenced!(std::fs::copy(&src, &dst)).ok();
                            }
                        }
                    }
                }
                let cyberpunk_alias = ws_styles.join("cyberpunk-neon.toml");
                let blade_runner = ws_styles.join("nb-br.toml");
                if !cyberpunk_alias.exists() && blade_runner.is_file() {
                    fenced!(std::fs::copy(&blade_runner, &cyberpunk_alias)).ok();
                }
            } else {
                warn!(
                    session = %session_key,
                    data_dir = %self.data_dir.display(),
                    "builtin mofa-slides styles directory not found"
                );
            }
        }
        let slides_generation_available = !is_slides || tools.get("mofa_slides").is_some();

        if is_site {
            let topic = session_key.topic().unwrap_or("site");
            let profile_id = session_key.profile_id().unwrap_or(MAIN_PROFILE_ID);
            if let Err(error) = fenced!(crate::project_templates::scaffold_site_project(
                &user_workspace,
                profile_id,
                crate::project_templates::preview_session_id(&session_key),
                topic,
                &self.data_dir,
            )) {
                warn!(session = %session_key, "site scaffold failed in workspace: {error}");
            }
        }

        // Slides sessions use the strong-only provider chain — failover
        // between kimi/deepseek/minimax only, excluding weak providers that
        // hang on 30+ tools. Normal sessions use the full adaptive router.
        let session_llm = if is_slides {
            self.llm_strong.clone()
        } else {
            self.llm.clone()
        };
        let agent_id = AgentId::new(format!("session-{session_key}"));
        // Pre/post-memory split: the memory segment must keep its
        // pre-refactor slot (after bootstrap/soul, BEFORE skills/tool
        // guidance) — see GatewayPromptParts. Per-session tails (slides
        // availability) belong to the post half.
        let (mut system_prompt, mut post_memory_tail) = match system_prompt_override {
            // An override replaces the whole base prompt; memory still
            // takes the slot right after it.
            Some(override_prompt) => (override_prompt, String::new()),
            None => {
                let parts = self
                    .system_prompt
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                (parts.pre_memory_for_registry(&tools), parts.post_memory)
            }
        };
        // Per-chat soul override (set via /soul in this chat) — appended to
        // the pre-memory half so it lands in the base prompt's soul slot,
        // after any profile-wide soul and before the memory segment.
        if let Some(user_soul) =
            crate::soul_service::read_soul_for_session(&self.data_dir, &session_key)
        {
            system_prompt.push_str("\n\n## Soul\n\n");
            system_prompt.push_str(&user_soul);
        }
        if is_slides && !slides_generation_available {
            post_memory_tail.push_str(
                "\n\n## Slides Generation Availability\n\n\
                 `mofa_slides` is not available on this host. You may still design and edit slide projects, \
                 but you must tell the user that PPTX/image generation is unavailable here. \
                 Do NOT retry generation via shell, run_pipeline, or alternative binaries.",
            );
        }
        // RFC-0 (#1289): tool deferral + the `activate_tools` meta-tool were
        // removed, so there is no deferred-tools teaching block to append.
        let _ = &mut system_prompt;

        // M8 fix-first item 8 (gap 2): build a per-actor
        // AgentSummaryGenerator now that the supervisor handle and the
        // shared SubAgentOutputRouter are both in scope. The generator
        // binds the per-registry supervisor (so it can mark_terminal /
        // start a watcher / etc. for THIS actor's tasks); the router
        // is shared across actors via the factory.
        //
        // M8 Runtime Parity W2.B1: the same Arc is also threaded onto
        // the SpawnTool via `with_parent_subagent_summary_generator`
        // (above) so child agents observe the same generator the
        // parent does.
        let subagent_summary_generator = Arc::new(octos_agent::AgentSummaryGenerator::new(
            self.llm_for_compaction.clone(),
            self.subagent_output_router.clone(),
            (*supervisor).clone(),
        ));

        // Per-session cancellation flag: shared with the agent so that
        // interrupt mode can stop a running agent loop mid-iteration.
        let cancelled = Arc::new(AtomicBool::new(false));
        let episode_handoff = crate::conversation_episode::BridgeMemoryContext {
            profile_id: self.profile_id.clone().unwrap_or_else(|| {
                session_key
                    .profile_id()
                    .unwrap_or(MAIN_PROFILE_ID)
                    .to_owned()
            }),
            workspace_root: user_workspace.clone(),
            memory: self.memory.clone(),
            memory_enabled: self.agent_config.save_episodes,
            embedder: self.embedder.clone(),
            recall: self.recall.clone(),
        };
        let prompt_context_bridge: Arc<dyn PromptContextManager> =
            Arc::new(SessionActorPromptContextBridge::new(
                session_key.clone(),
                self.data_dir.clone(),
                context_manager.clone(),
                // #1620: gateway bridge hands the installed compaction
                // summary off as this session's Conversation episode.
                Some(episode_handoff.clone()),
            ));

        // Codex round-2 MAJOR 3 (PR #1327 review): construct a
        // per-session SessionScope so gateway-spawned actors get the
        // same skill_read_zones wiring that `runtime/session.rs` gives
        // SPA web sessions. Without this the agent's `ctx.session_scope`
        // stayed `None` for every gateway-routed session, so
        // `read_file` fell back to the workspace-only legacy resolver
        // and could not reach the per-profile skill_dirs the
        // SKILL.md auto-inject teaches the agent to use.
        let session_scope_arc = build_gateway_session_scope(
            // #1377 P1.2: use the DISPATCH tenant (the top-level factory's
            // `profile_id` is None for the current-profile gateway).
            tenant_id.as_deref(),
            &self.data_dir,
            &session_key,
            &self.plugin_dirs,
        );

        let mut agent = Agent::new(agent_id, session_llm, tools, self.memory.clone())
            .with_config(self.agent_config.clone())
            .with_reporter(Arc::new(octos_agent::SilentReporter))
            .with_shutdown(cancelled.clone())
            .with_prompt_context_manager(prompt_context_bridge)
            .with_system_prompt(system_prompt)
            // M8 fix-first item 8 (gap 1): wire the seeded per-actor
            // FileStateCache so file tools see resumed-state claims.
            .with_file_state_cache(file_state_cache.clone())
            // M8 fix-first item 8 (gap 2): wire the M8.7 disk router and
            // periodic summary generator so spawn_only background tasks
            // surface output and status to dashboards.
            .with_subagent_output_router(self.subagent_output_router.clone())
            .with_subagent_summary_generator(subagent_summary_generator);
        if let Some(scope) = session_scope_arc.clone() {
            agent = agent.with_session_scope(scope);
        }

        // Memory as a NAMED per-agent prompt segment (chat.rs pattern):
        // the factory's base prompt String no longer inlines it, so both
        // gateway channel actors and serve WS/stdio actors read a fresh
        // block each turn instead of whatever was on disk at
        // build_system_prompt time (gateway persona tick = 6h; serve
        // profile bootstrap = forever). This builder is synchronous, so
        // the segment is not pre-seeded: the provider composes it during
        // the turn-start refresh, which runs BEFORE the first model call.
        // The provider is ALWAYS registered — this synchronous builder
        // cannot pre-seed the segment, so the provider's first turn-start
        // refresh is what injects memory at all. The refresh-disabled
        // contract ("no per-turn memory re-read") is honored via snapshot
        // mode: one render, then silence — parity with the old
        // inlined-at-build behavior, minus the staleness.
        if let Some(ref memory_store) = self.memory_store {
            // RESERVE the named slot before the post tail lands: set_named
            // on a missing segment APPENDS, so without this the provider's
            // first refresh would place memory AFTER the tail
            // (pre → post → memory). Empty segments render as nothing.
            agent.set_prompt_segment(octos_agent::MEMORY_SEGMENT_NAME, String::new());
            let mut provider = octos_agent::MemorySegmentProvider::new(
                memory_store.clone(),
                self.memory_inject_tokens,
                self.memory_refresh_enabled,
            );
            if let Some(recall) = &self.recall {
                provider = provider.with_recall(recall.clone(), self.embedder.clone());
            }
            let provider = if self.memory_refresh_enabled {
                provider
            } else {
                provider.static_snapshot()
            };
            agent.add_prompt_segment_provider(Arc::new(provider));
        }
        // Post-memory half (skills, tool prefs, per-session tails) lands
        // AFTER the named memory segment — the pre-refactor order.
        if !post_memory_tail.is_empty() {
            agent.append_system_prompt(&post_memory_tail);
        }

        if let Some(ref embedder) = self.embedder {
            agent = agent.with_embedder(embedder.clone());
        }
        if let Some(recall) = &self.recall {
            agent = agent.with_recall(recall.clone());
        }
        if let Some(ref hooks) = self.hooks {
            agent = agent.with_hooks(hooks.clone());
        }
        if let Some(ref ctx) = session_hook_context {
            agent = agent.with_hook_context(ctx.clone());
        }

        // Harness M6.3/M6.4: wire the declarative compaction runner when the
        // active workspace policy declares a compaction block. Selects the
        // LLM-iterative summarizer when the policy asks for it (hands in the
        // agent's LlmProvider); falls back to extractive otherwise.
        if let Some(ref workspace_policy) = active_workspace_policy {
            if let Some(compaction_policy) = workspace_policy.compaction.clone() {
                let runner = match compaction_policy.summarizer {
                    CompactionSummarizerKind::LlmIterative => {
                        CompactionRunner::with_provider(compaction_policy, agent.llm_provider())
                    }
                    CompactionSummarizerKind::Extractive => {
                        CompactionRunner::new(compaction_policy)
                    }
                }
                .with_workspace_policy(workspace_policy);
                agent = agent
                    .with_compaction_runner(Arc::new(runner))
                    .with_compaction_workspace(workspace_policy.clone());
            }
        }

        // Review A F-015: attach a cross-turn persistent retry state handle
        // so LoopRetryState buckets accumulate across consecutive
        // `process_message` / `run_task` calls for this session. The sidecar
        // is JSON so operators can inspect or purge it without opening redb;
        // the handle is read-through / write-back owned by the agent loop.
        let retry_state_path = retry_state_sidecar_path(&self.data_dir, &session_key);
        let retry_state_initial = load_retry_state(&retry_state_path);
        let persistent_retry_state = Arc::new(StdMutex::new(retry_state_initial));
        agent = agent.with_persistent_retry_state(persistent_retry_state.clone());

        if verifier_flag_enabled() {
            let model_label = std::env::var("OCTOS_AGENT_VERIFIER_MODEL")
                .unwrap_or_else(|_| "session-cheap-verifier".to_string());
            agent = agent.with_verifier_config(
                AgentVerifierConfig::with_provider(self.llm_for_compaction.clone(), model_label)
                    .with_ledger_path(turn_ledger_sidecar_path(&self.data_dir, &session_key)),
            );
        }

        // RFC-1 (issue #1290): wire the mofa_make dispatcher's
        // back-reference now that tools are in Arc.
        agent.wire_mofa_make_dispatcher();

        // Session-cumulative usage base: the agent READS it when emitting
        // `cost_update` progress (base + live turn); this actor seeds it
        // from the usage ledger at run() start and folds every completed
        // run back in. Without it the wire's `session_*` figures reset to
        // zero each turn and past turns were re-priced at the latest model.
        let session_usage = octos_agent::SharedSessionUsage::default();
        let agent = agent.with_session_usage_base(session_usage.clone());

        // Load per-user status configuration
        let user_status_config = UserStatusConfig::load(&self.data_dir, session_key.base_key());

        let (start_tx, start_rx) = oneshot::channel();
        let actor = SessionActor {
            start: Some(start_rx),
            publish: Some(publish),
            startup_complete: Arc::new(AtomicBool::new(false)),
            ticket: Some(ticket.clone()),
            construction_semaphore: Some(construction_semaphore),
            session_key: session_key.clone(),
            channel: channel.to_string(),
            chat_id: chat_id.to_string(),
            tenant_id,
            gateway_permissions: selection,
            permission_binding_stale: false,
            inbox: rx,
            agent: Arc::new(agent),
            hooks: self.hooks.clone(),
            hook_context: session_hook_context,
            session_handle,
            out_tx: proxy_tx, // actor sends through proxy, not directly
            status_indicator,
            sender_user_id: sender_user_id.clone(),
            user_status_config,
            data_dir: self.data_dir.clone(),
            usage_ledger: self.usage_ledger.clone(),
            session_usage,
            max_history: self.max_history.clone(),
            idle_timeout: self.idle_timeout,
            session_timeout: self.session_timeout,
            semaphore,
            global_shutdown: self.shutdown.clone(),
            cancelled,
            queue_mode: self.queue_mode,
            responsiveness: ResponsivenessObserver::new(),
            adaptive_router: self.adaptive_router.clone(),
            lane_routing: self.lane_routing.clone(),
            memory_store: self.memory_store.clone(),
            usage_profile_id: self
                .profile_id
                .clone()
                .or_else(|| session_key.profile_id().map(ToOwned::to_owned))
                .unwrap_or_else(|| MAIN_PROFILE_ID.to_string()),
            active_overflow_tasks: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            overflow_cancelled: Arc::new(AtomicBool::new(false)),
            active_sessions: self.active_sessions.clone(),
            user_workspace: user_workspace.clone(),
            cron_tool: cron_tool_ref,
            self_tx: tx.clone(),
            pending_approvals: HumanPendingApprovalStore::default(),
            approvals_audit: Arc::new(crate::approvals_audit::ApprovalsAuditLog::new(
                &self.data_dir,
                crate::approvals_audit::ApprovalsAuditConfig::from_env(),
            )),
            persistent_retry_state,
            context_manager,
            episode_handoff: Some(episode_handoff),
            retry_state_path: Some(retry_state_path),
            recovered_tasks: Arc::new(StdMutex::new(std::collections::HashSet::new())),
            consecutive_recovery_turns: Arc::new(StdMutex::new(0)),
            current_command_cmid: None,
            last_turn_total_tokens: 0,
            goal_verifier_llm: self.goal_verifier_llm.clone(),
        };

        // Spawn the outbound forwarding task — buffers messages from inactive sessions
        let fwd_session_key = session_key.clone();
        let fwd_out_tx = self.out_tx.clone();
        let fwd_active = self.active_sessions.clone();
        let fwd_pending = self.pending_messages.clone();
        let fwd_channel = channel.to_string();
        let fwd_chat_id = chat_id.to_string();
        let forwarder = ForwarderParams {
            proxy_rx,
            out_tx: fwd_out_tx,
            session_key: fwd_session_key,
            channel: fwd_channel,
            chat_id: fwd_chat_id,
            active_sessions: fwd_active,
            pending_messages: fwd_pending,
            sender_user_id,
        };

        info!(session = %session_key, channel, chat_id, "constructed session actor");
        ActorParts {
            tx,
            rejection: None,
            actor: Some(actor),
            forwarder: Some(forwarder),
            start: Some(start_tx),
            #[cfg(test)]
            test_events: None,
        }
    }
}

impl ActorSpawnFactory for ActorFactory {
    fn spawn(&self, params: SpawnParams<'_>) -> ActorParts {
        ActorFactory::spawn(self, params)
    }
}

/// Forwarding task: reads from the session's proxy channel and either delivers
/// messages directly (if this session is active) or buffers them.
async fn outbound_forwarder(params: ForwarderParams) {
    let ForwarderParams {
        mut proxy_rx,
        out_tx,
        session_key,
        channel,
        chat_id,
        active_sessions,
        pending_messages,
        sender_user_id,
    } = params;
    let my_topic = session_key.topic().unwrap_or("").to_string();
    let base_key = session_key.base_key().to_string();
    let key_str = session_key.to_string();

    while let Some(mut msg) = proxy_rx.recv().await {
        // Inject sender_user_id into outbound metadata so the channel
        // sends as the correct virtual user (appservice identity assertion).
        if let Some(ref uid) = sender_user_id {
            if let Some(obj) = msg.metadata.as_object_mut() {
                obj.insert(
                    METADATA_SENDER_USER_ID.to_string(),
                    serde_json::Value::String(uid.clone()),
                );
            }
        }
        let active_topic = active_sessions
            .read()
            .await
            .get_active_topic(&base_key)
            .to_string();

        // API requests have their own topic/thread-bound SSE stream. The
        // single visible-topic switch is for shared chat transports; buffering
        // API completions here leaves their HTTP requests open indefinitely.
        if channel == "api" || my_topic == active_topic {
            if channel == "api" {
                if let (Some(topic), Some(metadata)) =
                    (session_key.topic(), msg.metadata.as_object_mut())
                {
                    metadata.insert(
                        "topic".to_string(),
                        serde_json::Value::String(topic.to_owned()),
                    );
                }
            }
            // Deliver with the actor's exact topic and original thread owner.
            let _ = out_tx.send(msg).await;
        } else {
            // Session is inactive — buffer within global key/byte/TTL bounds.
            let result = pending_messages.push(key_str.clone(), msg);
            let is_first = matches!(result, PendingBufferResult::Buffered { is_first: true });
            match result {
                PendingBufferResult::SessionFull => {
                    warn!(session = %session_key, "pending buffer full, dropping message");
                }
                PendingBufferResult::GlobalFull => {
                    warn!(session = %session_key, "global pending budget full, dropping message");
                }
                PendingBufferResult::Buffered { .. } => {}
            }

            if is_first {
                let topic_label = if my_topic.is_empty() {
                    "(default)"
                } else {
                    &my_topic
                };
                let _ = out_tx
                    .send(OutboundMessage {
                        channel: channel.clone(),
                        chat_id: chat_id.clone(),
                        content: format!("📌 {topic_label} finished. /s {topic_label} to view."),
                        reply_to: None,
                        media: vec![],
                        metadata: system_notice_metadata(sender_user_id.as_deref()),
                    })
                    .await;
            }
        }
    }
}

/// Wave-4 B3.4 — params for the per-actor failover forwarder task.
pub(crate) struct FailoverForwarderParams {
    rx: tokio::sync::broadcast::Receiver<FailoverEvent>,
    out_tx: mpsc::Sender<OutboundMessage>,
    /// `SessionKey::to_string()` — used to filter the broadcast stream
    /// to events whose `originating_session_id` matches this session.
    session_id: String,
    /// The actor's full session key — passed for log spans only.
    session_key: SessionKey,
    channel: String,
    chat_id: String,
    /// #48a — profile data dir for the OLP observability event sink
    /// (`events.jsonl`). Passed from the actor's own `data_dir` at spawn.
    profile_data_dir: std::path::PathBuf,
}

async fn forward_router_failovers(params: FailoverForwarderParams) {
    use tokio::sync::broadcast::error::RecvError;
    let FailoverForwarderParams {
        mut rx,
        out_tx,
        session_id,
        session_key,
        channel,
        chat_id,
        profile_data_dir,
    } = params;
    let mut last_push: Option<std::time::Instant> = None;
    loop {
        let event = match rx.recv().await {
            Ok(event) => event,
            Err(RecvError::Lagged(skipped)) => {
                // Slow consumer fell behind — broadcast::Receiver
                // re-syncs on the next recv(). The router keeps publishing
                // either way; we just lose visibility on the older events.
                warn!(
                    session = %session_key,
                    skipped,
                    "failover forwarder lagged; broadcast channel skipped events"
                );
                continue;
            }
            Err(RecvError::Closed) => {
                debug!(
                    session = %session_key,
                    "failover broadcast closed; forwarder exiting"
                );
                break;
            }
        };

        // Strict per-session filter: drop None-originator events too.
        // None-originator means the publisher did not call
        // `with_router_context`, so we cannot prove the event belongs
        // to this session. Leaking it to every session on a shared
        // profile-scoped router was a real bug (codex review).
        let Some(ref originator) = event.originating_session_id else {
            debug!(
                session = %session_key,
                from = %event.from_provider,
                to = %event.to_provider,
                "skipping failover with no originator stamp"
            );
            continue;
        };
        if originator != &session_id {
            continue;
        }

        // #48a — OLP observability: every REAL lane switch of THIS session
        // appends a `fallback_switch` event row, best-effort, BEFORE the
        // client-notice debounce below (a suppressed notice must not
        // suppress the event row; other sessions' events were dropped above
        // and never reach this write).
        {
            let detail = format!(
                "router failover: {} -> {} ({}, {}ms)",
                event.from_provider, event.to_provider, event.reason, event.elapsed_ms
            );
            crate::obs_events::append_obs_event(
                &profile_data_dir,
                &crate::obs_events::ObsEvent::new("fallback_switch", &detail)
                    .session(Some(&session_id))
                    .model_lane(Some(&event.to_provider)),
            );
        }

        // Debounce: at most one push per FAILOVER_PUSH_DEBOUNCE window.
        let now = std::time::Instant::now();
        if let Some(last) = last_push {
            if now.duration_since(last) < FAILOVER_PUSH_DEBOUNCE {
                debug!(
                    session = %session_key,
                    from = %event.from_provider,
                    to = %event.to_provider,
                    "skipping failover push under debounce"
                );
                continue;
            }
        }
        last_push = Some(now);

        let outbound = OutboundMessage {
            channel: channel.clone(),
            chat_id: chat_id.clone(),
            content: format_failover_push(&event),
            reply_to: None,
            media: vec![],
            metadata: serde_json::json!({}),
        };
        if out_tx.send(outbound).await.is_err() {
            // Actor's outbound proxy was dropped — actor is shutting
            // down. Stop forwarding.
            debug!(
                session = %session_key,
                "outbound channel closed; failover forwarder exiting"
            );
            break;
        }
    }
}

// ── Router chat-command formatters ──────────────────────────────────────────
//
// Free functions so unit tests can verify the exact bus-message shape without
// having to spin up a full SessionActor + channel plumbing. Both formatters
// must stay chat-line readable: status fits in one or two lines, metrics
// renders as a compact code-block suitable for Slack / Telegram MarkdownV2.

/// One-or-two-line summary suitable for any bus channel:
///   "Adaptive routing: <mode> · provider <p> · qos=<bool> · lanes <k> · breakers <closed/open>"
pub(crate) fn format_router_status(router: &AdaptiveRouter) -> String {
    let status = router.adaptive_status();
    let provider = router.current_lane_key();
    let lane_scores = router.lane_scores();
    let breakers = router.breaker_states();

    let mut closed = 0usize;
    let mut open = 0usize;
    for state in breakers.values() {
        match state.as_str() {
            "open" => open += 1,
            // half_open and any future tri-states roll into the non-closed
            // tally so the operator sees something is up.
            "closed" => closed += 1,
            _ => open += 1,
        }
    }

    let lane_summary = if lane_scores.is_empty() {
        "(none)".to_string()
    } else {
        lane_scores
            .iter()
            .map(|(k, v)| format!("{k}={v:.2}"))
            .collect::<Vec<_>>()
            .join(", ")
    };

    format!(
        "Adaptive routing: `{mode}` mode · current provider `{provider}` · qos_ranking={qos} · lanes: {lane_summary} · breakers: {closed} closed / {open} open",
        mode = status.mode,
        qos = status.qos_ranking,
    )
}

/// Verbose multi-line dump for `/router metrics`. Renders as a fenced code
/// block so rich channels (Lark, Slack, Discord) show fixed-width columns
/// and plain channels still get readable text.
pub(crate) fn format_router_metrics(router: &AdaptiveRouter) -> String {
    let status = router.adaptive_status();
    let lane_scores = router.lane_scores();
    let breakers = router.breaker_states();
    let snapshots = router.metrics_snapshots();
    let current = router.current_lane_key();

    let mut out = String::new();
    out.push_str("**Router metrics**\n");
    out.push_str("```\n");
    out.push_str(&format!(
        "mode={mode}  qos_ranking={qos}  providers={count}  current={current}\n",
        mode = status.mode,
        qos = status.qos_ranking,
        count = status.provider_count,
    ));
    out.push_str("--\n");
    out.push_str("lane                                  score    breaker  latency_ms  ok    err\n");
    for (name, model, snap) in &snapshots {
        let lane = format!("{name}/{model}");
        let score = lane_scores.get(&lane).copied().unwrap_or(f64::NAN);
        let breaker = breakers.get(&lane).cloned().unwrap_or_else(|| "?".into());
        out.push_str(&format!(
            "{lane:<37} {score:>7.2}  {breaker:<7}  {latency:>10.0}  {ok:<4}  {err}\n",
            score = score,
            latency = snap.latency_ema_ms,
            ok = snap.success_count,
            err = snap.failure_count,
        ));
    }
    out.push_str("```");
    out
}

/// Build the bus push payload for a router failover. Kept as a free
/// function so the failover branch in `SessionActor::run` and the unit
/// test below share one format definition. Format mirrors the
/// [`RouterFailoverEvent`] protocol notice but compresses to one line for
/// chat channels:
///   "↺ Router failover: from `<from>` to `<to>` (`<reason>`, <ms>ms)"
pub(crate) fn format_failover_push(event: &FailoverEvent) -> String {
    format!(
        "↺ Router failover: from `{from}` to `{to}` (`{reason}`, {ms}ms)",
        from = event.from_provider,
        to = event.to_provider,
        reason = event.reason,
        ms = event.elapsed_ms,
    )
}

fn master_continuation_reason_name(reason: &MasterContinuationReason) -> &str {
    match reason {
        MasterContinuationReason::ChildCompleted => "child_completed",
        MasterContinuationReason::ScatterJoinComplete => "scatter_join_complete",
        MasterContinuationReason::LoopFire => "loop_fire",
        MasterContinuationReason::GoalContinue => "goal_continue",
        MasterContinuationReason::GoalWrapUp => "goal_wrap_up",
        MasterContinuationReason::External(_) => "external",
    }
}

/// Canonicalized (codex HIGH): delegate to the single renderer in
/// [`crate::autonomy::agent_orchestrator::master_continuation_prompt`] so both
/// continuation-render paths — the AppUI / WS path and this SessionActor
/// gateway path — emit byte-identical prompts.
///
/// This SessionActor copy had drifted from the canonical renderer: its
/// `GoalContinue` arm lacked the richer goal steering (Fidelity / Completion
/// audit / tangent-pollution guard) AND rendered the raw, unescaped objective
/// through the generic metadata list — an objective-injection gap the
/// canonical renderer closes by escaping and fencing the objective and
/// dropping it from the raw metadata. Forwarding eliminates the drift and
/// prevents it from recurring (the two renderers can no longer diverge).
fn master_continuation_prompt(continuation: &QueuedMasterContinuation) -> String {
    crate::autonomy::agent_orchestrator::master_continuation_prompt(continuation)
}

// ── SessionActor ────────────────────────────────────────────────────────────

/// Long-lived task that processes all messages for one session.
struct SessionActor {
    /// Closed by the dispatcher only after construction is accepted. Dropping
    /// the sender without a signal cancels a stale/deleted actor before replay.
    start: Option<oneshot::Receiver<()>>,
    publish: Option<ActorPublish>,
    startup_complete: Arc<AtomicBool>,
    ticket: Option<Arc<ConstructionTicket>>,
    construction_semaphore: Option<Arc<Semaphore>>,
    session_key: SessionKey,
    channel: String,
    chat_id: String,

    /// Owning tenant (the spawning factory's `profile_id`), or `None` for the
    /// admin/test/single-tenant path. #1377: used to drop cross-tenant uploads
    /// in `copy_media_to_workspace` — the authoritative tenant, matching the id
    /// `build_gateway_session_scope` binds onto the agent's `SessionScope`.
    tenant_id: Option<String>,
    gateway_permissions: Option<EffectivePermissions>,
    permission_binding_stale: bool,

    inbox: mpsc::Receiver<ActorMessage>,

    agent: Arc<Agent>,
    hooks: Option<Arc<HookExecutor>>,
    hook_context: Option<HookContext>,

    /// Per-actor session handle — owns this session's data, no shared mutex.
    session_handle: Arc<Mutex<SessionHandle>>,

    out_tx: mpsc::Sender<OutboundMessage>,

    status_indicator: Option<Arc<StatusComposer>>,
    sender_user_id: Option<String>,
    /// Per-user status configuration (greeting, visibility toggles, custom layers).
    user_status_config: UserStatusConfig,
    /// Data directory for persisting user configs.
    data_dir: std::path::PathBuf,
    /// Durable per-profile usage ledger. `None` only in tests or if startup
    /// deliberately omitted usage accounting.
    usage_ledger: Option<Arc<PersistentUsageLedger>>,
    /// Session-cumulative usage base shared with the agent (see the
    /// `octos_agent::session_usage` module docs). Seeded from
    /// `usage_ledger` at run() start so it survives the runtime-cache
    /// eviction a `profile/llm/select` model switch triggers; folded
    /// after every completed run, each run priced at the model that
    /// ran it.
    session_usage: octos_agent::SharedSessionUsage,
    /// Profile/account id used for usage analytics rollups.
    usage_profile_id: String,
    max_history: Arc<std::sync::atomic::AtomicUsize>,

    idle_timeout: Duration,
    session_timeout: Duration,
    semaphore: Arc<Semaphore>,
    /// Global shutdown flag (Ctrl+C, etc.)
    global_shutdown: Arc<AtomicBool>,
    /// Per-actor cancellation flag (only affects this session)
    cancelled: Arc<AtomicBool>,
    /// Queue mode for handling messages that arrive during active processing.
    queue_mode: QueueMode,
    /// Tracks LLM response latencies and detects sustained degradation.
    responsiveness: ResponsivenessObserver,
    /// Side-channel to AdaptiveRouter for toggling auto-protection.
    adaptive_router: Option<Arc<AdaptiveRouter>>,
    /// RFC-3 (#1292) — per-profile topic→lane overrides. `None`
    /// means "use built-in defaults"; built-ins still apply on
    /// every turn via `LaneContext::for_topic(topic, None)`.
    /// Stashed on the actor (not re-resolved off ProfileRuntime
    /// every turn) so a hot-reload that swaps the profile's
    /// `lane_routing` field doesn't race the lane-context build
    /// inside the agent_task spawn.
    lane_routing: Option<octos_llm::LaneRoutingConfig>,
    /// Memory store for saving long research reports out-of-band.
    memory_store: Option<Arc<MemoryStore>>,
    /// Active overflow task counter for concurrency limiting.
    active_overflow_tasks: Arc<std::sync::atomic::AtomicU32>,
    /// Cancellation flag for in-flight overflow tasks.
    /// Set when a slash command is handled so overflow responses don't
    /// interleave with command replies (GitHub issue #21).
    overflow_cancelled: Arc<AtomicBool>,
    /// Active session store — used to check if this session is currently active.
    /// When inactive, streaming edits are skipped so replies go through the
    /// proxy → pending buffer path and can be flushed on session switch.
    active_sessions: Arc<RwLock<ActiveSessionStore>>,
    /// Per-user workspace directory — the agent's sandboxed working directory.
    /// Media files uploaded by the user are copied here so read_file can access them.
    user_workspace: std::path::PathBuf,
    /// Per-session cron tool reference — updated with channel/chat_id on each message.
    cron_tool: Option<Arc<CronTool>>,
    /// Phase 4 (docs/ROBRIX-PHASE4-APPROVAL-FLOW-ADR.md): sender half of this
    /// actor's own inbox, used by approval-expiry timer tasks to wake the
    /// actor with `ActorMessage::ApprovalExpired`.
    self_tx: mpsc::Sender<ActorMessage>,
    /// Pending human-approval requests awaiting a decision (in-memory; lost
    /// on restart — documented v1 limitation in the ADR).
    pending_approvals: HumanPendingApprovalStore,
    /// Append-only JSONL audit log for approval decisions (shared record
    /// shape with the UI-protocol approval path).
    approvals_audit: Arc<crate::approvals_audit::ApprovalsAuditLog>,
    /// Review A F-015: cross-turn persistent retry-bucket handle. The
    /// agent loop's `PersistentRetryStateGuard` hydrates from this at turn
    /// start and writes back on drop. We hold a clone of the same `Arc` so
    /// we can flush the state to a JSON sidecar after every turn.
    persistent_retry_state: Arc<StdMutex<LoopRetryState>>,
    /// M16 shadow ContextManager: rebuilt from the durable session history at
    /// actor startup and updated after this actor persists session messages.
    /// It is not yet the production prompt source; it gives SessionActor a
    /// canonical model-visible transcript boundary to compare against.
    context_manager: Arc<StdMutex<ContextManager>>,
    /// #1620: shared with this actor's prompt bridge so pre-turn compactions
    /// use the same Conversation-episode handoff as in-loop compactions.
    episode_handoff: Option<crate::conversation_episode::BridgeMemoryContext>,
    /// Path of the retry-state JSON sidecar on disk. `None` when the path
    /// could not be resolved (e.g. unusual test data dirs); in that case
    /// the in-memory state still accumulates within this actor's lifetime
    /// but is not durable across process restarts.
    retry_state_path: Option<std::path::PathBuf>,
    /// Set of `task_id`s that have already triggered an automatic recovery
    /// turn (M8.9). Caps recovery at one attempt per task so a recovery
    /// turn that itself fails cannot ignite a runaway loop.
    recovered_tasks: Arc<StdMutex<std::collections::HashSet<String>>>,
    /// Counter of CONSECUTIVE recovery turns the actor has dispatched in
    /// response to spawn_only post-spawn failures (PR
    /// feat/spawn-only-failure-feedback-loop). Reset to 0 on a
    /// user-initiated turn; incremented every time a drained
    /// `External("spawn_only_failure")` continuation drives an inbound (see
    /// [`Self::admit_spawn_only_failure_recovery`]). When the counter reaches
    /// [`MAX_CONSECUTIVE_RECOVERY_TURNS`] the actor emits a final UI
    /// banner instead of dispatching another recovery so the loop cannot
    /// run away on pathological LLM retries with new tool_call_ids.
    consecutive_recovery_turns: Arc<StdMutex<u32>>,
    /// Codex pre-merge review of #748 P1.2: cmid of the inbound currently
    /// being handled by `try_handle_command`. `send_reply` reads this so
    /// slash-command replies + `_completion` events stamp `thread_id` from
    /// the originating turn instead of falling back to the per-chat sticky
    /// map (which would mis-route replies to a sibling turn under
    /// rapid-fire interleave). Set at the top of `try_handle_command`,
    /// cleared at the end. `None` outside command handling — `send_reply`
    /// then falls back to legacy behavior (stamping no thread_id).
    current_command_cmid: Option<String>,

    /// Total tokens (input + output) attributed to the MOST RECENT turn run
    /// by `process_inbound`. Set on every LLM turn; read by
    /// `maybe_advance_goal_runtime_after_turn` so a goal continuation's token
    /// budget is charged the turn's real usage instead of a hardcoded 0
    /// (which let a goal recur past its token budget). Reset to 0 at the top
    /// of each turn so a failed/no-response turn charges nothing.
    last_turn_total_tokens: u64,

    /// #1935 — the INDEPENDENT goal-completion verifier lane, threaded from
    /// [`ActorFactory::goal_verifier_llm`]. Read by the goal accountant
    /// (`maybe_advance_goal_runtime_after_turn`), which — like the rest of
    /// the goal machinery in [`crate::autonomy`] — compiles unconditionally.
    goal_verifier_llm: Option<Arc<dyn LlmProvider>>,
}

impl SessionActor {
    async fn record_usage_event(
        &self,
        response: &ConversationResponse,
        run_id: Option<&str>,
        attribution: Option<&str>,
    ) {
        let provider_metadata = response.provider_metadata.clone();
        let provider = provider_metadata
            .as_ref()
            .map(|meta| meta.provider.clone())
            .or_else(|| {
                let provider = self.agent.provider_name();
                (!provider.is_empty()).then(|| provider.to_string())
            });
        let model = provider_metadata
            .as_ref()
            .map(|meta| meta.model.clone())
            .or_else(|| {
                let model = self.agent.model_id();
                (!model.is_empty()).then(|| model.to_string())
            });
        // The turn's spend as attributed by the agent loop: each response
        // priced at the model that produced it. Re-pricing token_usage at
        // the FINAL provider_metadata model here (the old form) mispriced
        // any turn that crossed models (failover, verifier) — and then
        // persisted the wrong number in the ledger (codex #1632 P1). The
        // fallback reprice covers legacy paths that predate the field.
        let estimated_cost_usd = response.estimated_spend_usd.or_else(|| {
            model.as_deref().and_then(model_pricing).map(|pricing| {
                pricing.cost_with_cache_for_provider(
                    provider.as_deref().unwrap_or(""),
                    model.as_deref().unwrap_or(""),
                    response.token_usage.input_tokens,
                    response.token_usage.output_tokens,
                    response.token_usage.cache_read_tokens,
                    response.token_usage.cache_write_tokens,
                )
            })
        });
        // Fold this run into the shared session base FIRST — the live
        // display must accumulate across turns even when no ledger is
        // configured. Uses the SAME numbers the ledger event records
        // (turn totals priced at the run's model), so re-seeding from the
        // ledger after a runtime rebuild reproduces exactly the sum of
        // these folds — no drift between the live figure and the seed.
        self.session_usage.fold_run(
            u64::from(response.token_usage.input_tokens),
            u64::from(response.token_usage.output_tokens),
            estimated_cost_usd,
        );
        let Some(usage_ledger) = self.usage_ledger.as_ref() else {
            return;
        };
        let cost_source = if estimated_cost_usd.is_some() {
            UsageCostSource::CatalogEstimate
        } else {
            UsageCostSource::Unavailable
        };
        let run_id = run_id
            .filter(|id| !id.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| uuid::Uuid::now_v7().to_string());
        let event = UsageEvent::completed_run(
            self.usage_profile_id.clone(),
            self.session_key.to_string(),
            run_id.clone(),
            provider,
            model,
            provider_metadata
                .as_ref()
                .and_then(|meta| meta.endpoint.clone()),
            u64::from(response.token_usage.input_tokens),
            u64::from(response.token_usage.output_tokens),
            estimated_cost_usd,
            cost_source,
            self.channel.clone(),
            attribution.map(ToOwned::to_owned),
        )
        .with_cache_read_tokens(u64::from(response.token_usage.cache_read_tokens))
        .with_cache_write_tokens(u64::from(response.token_usage.cache_write_tokens));
        if let Err(error) = usage_ledger.record(event).await {
            warn!(
                session = %self.session_key,
                run = %run_id,
                error = %error,
                "failed to record gateway usage event"
            );
        }
    }

    async fn emit_hook_payload(&self, payload: HookPayload) {
        emit_lifecycle_hook_payload(self.hooks.as_ref(), &self.session_key, payload).await;
    }

    async fn emit_resume_hook(&self) {
        self.emit_hook_payload(HookPayload::on_resume(self.hook_context.as_ref()))
            .await;
    }

    async fn emit_turn_end_hook(&self, turn_summary: &str) {
        self.emit_hook_payload(HookPayload::on_turn_end(
            git_turn_summary(turn_summary),
            self.hook_context.as_ref(),
        ))
        .await;
    }

    async fn snapshot_workspace_turn_if_needed(
        &self,
        turn_summary: &str,
        reply_to: Option<String>,
    ) {
        if let Some(notice) = snapshot_workspace_turn_for_path(
            &self.session_key,
            self.user_workspace.clone(),
            turn_summary,
        )
        .await
        {
            emit_workspace_snapshot_notice(
                &self.out_tx,
                &self.channel,
                &self.chat_id,
                reply_to,
                self.sender_user_id.as_deref(),
                notice,
            )
            .await;
        }
    }

    /// Check if this session is currently the active session for its chat.
    /// When inactive, streaming edits bypass the pending buffer, so we must
    /// skip streaming and let the reply go through the proxy path.
    async fn is_active(&self) -> bool {
        let my_topic = self.session_key.topic().unwrap_or("");
        let base_key = self.session_key.base_key();
        let active_topic = self
            .active_sessions
            .read()
            .await
            .get_active_topic(base_key)
            .to_string();
        my_topic == active_topic
    }

    /// Reserve a recovery slot for a task. Returns `true` if this is the
    /// first recovery for the given task ID and the caller should proceed,
    /// `false` if a recovery has already been triggered (and the second
    /// signal should be dropped). Cap is one recovery attempt per task —
    /// see M8.9.
    fn claim_recovery_slot(&self, task_id: &str) -> bool {
        let mut guard = self
            .recovered_tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.insert(task_id.to_string())
    }

    /// Effective ceiling on consecutive recovery turns, env-overridable via
    /// `OCTOS_MAX_CONSECUTIVE_RECOVERY_TURNS`. Clamped to `[1, 10]` so a
    /// misconfigured value cannot disable the cap entirely.
    fn max_consecutive_recovery_turns(&self) -> u32 {
        if let Ok(raw) = std::env::var("OCTOS_MAX_CONSECUTIVE_RECOVERY_TURNS") {
            if let Ok(value) = raw.parse::<u32>() {
                return value.clamp(1, 10);
            }
        }
        MAX_CONSECUTIVE_RECOVERY_TURNS
    }

    /// Try to begin a recovery turn. Increments the consecutive-recovery
    /// counter and returns `true` if the new count is `<= max`. Returns
    /// `false` once the cap is exceeded so the caller can emit a final
    /// banner instead of dispatching another LLM turn.
    ///
    /// Companion to [`Self::claim_recovery_slot`]: the per-task slot
    /// dedupes repeated signals from the same task, while this counter
    /// caps the chain of *distinct* failed tasks (LLM retries the same
    /// broken approach with new tool_call_ids and they keep failing).
    fn try_begin_recovery_turn(&self) -> bool {
        let mut guard = self
            .consecutive_recovery_turns
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let max = self.max_consecutive_recovery_turns();
        if *guard >= max {
            return false;
        }
        *guard += 1;
        true
    }

    /// #2020 — the runaway-recovery gate, applied to a drained continuation
    /// before it is dispatched as a turn.
    ///
    /// This is the policy the retired `ActorMessage::RecoveryHint` handler
    /// owned, moved onto the queue drain so it guards the SINGLE re-entry
    /// path instead of one of two. Returns `true` when the continuation may
    /// proceed. Non-recovery continuations (goal, loop, child, peer …) are
    /// always admitted — the gate is scoped to
    /// `External("spawn_only_failure")`.
    ///
    /// Three rejections, all preserved verbatim from the inbox handler:
    ///
    /// 1. **Per-task claim** — one recovery per task id, so a recovery turn
    ///    that itself fails cannot ignite a runaway loop. The queue's
    ///    task-scoped dedupe key collapses repeated `mark_failed` calls while
    ///    a continuation is still pending, but says nothing once it has been
    ///    drained; this claim is what survives the drain.
    /// 2. **Consecutive-recovery cap** — bounds the chain of DISTINCT failing
    ///    tasks (the LLM retrying its broken approach under new
    ///    tool_call_ids), which no per-task key can catch. Reset on a
    ///    user-initiated turn by `process_inbound`.
    /// 3. **Exhaustion banner** — when the cap trips the user is TOLD. A
    ///    silent stop is indistinguishable from the task having succeeded.
    async fn admit_spawn_only_failure_recovery(
        &mut self,
        continuation: &QueuedMasterContinuation,
    ) -> bool {
        let Some(fields) =
            crate::autonomy::agent_orchestrator::spawn_only_failure_recovery_fields(continuation)
        else {
            return true;
        };
        let task_id = fields.task_id.to_owned();
        let tool_name = fields.tool_name.to_owned();
        if !self.claim_recovery_slot(&task_id) {
            debug!(
                session = %self.session_key,
                task_id,
                tool_name,
                "skipping duplicate spawn_only failure recovery continuation"
            );
            return false;
        }
        if !self.try_begin_recovery_turn() {
            let max = self.max_consecutive_recovery_turns();
            warn!(
                session = %self.session_key,
                task_id,
                tool_name,
                max,
                "consecutive recovery cap exceeded — emitting final banner instead of dispatching another LLM turn"
            );
            let banner = format!(
                "Background failure could not be recovered after {max} attempts. The last failure was on `{tool_name}`. Please review the error and try a different approach.",
            );
            self.deliver_background_notification(banner, Vec::new(), None)
                .await;
            return false;
        }
        debug!(
            session = %self.session_key,
            task_id,
            tool_name,
            originating_client_message_id =
                fields.originating_client_message_id.unwrap_or("<none>"),
            "dispatching synthetic recovery turn from the continuation queue"
        );
        true
    }

    /// Reset the consecutive-recovery counter to 0. Called when a
    /// user-initiated inbound is about to be processed — once the user
    /// re-engages we no longer count the prior chain as "consecutive".
    fn reset_consecutive_recovery_turns(&self) {
        let mut guard = self
            .consecutive_recovery_turns
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *guard = 0;
    }

    fn context_compact_threshold_tokens(&self) -> usize {
        if let Ok(raw) = std::env::var("OCTOS_CONTEXT_COMPACT_THRESHOLD_TOKENS") {
            if let Ok(value) = raw.parse::<usize>() {
                return value;
            }
        }
        let window = self.agent.llm_provider().context_window() as usize;
        (window * DEFAULT_CONTEXT_COMPACT_RATIO_NUMERATOR
            / DEFAULT_CONTEXT_COMPACT_RATIO_DENOMINATOR)
            .max(1)
    }

    fn context_compact_keep_items(&self) -> usize {
        std::env::var("OCTOS_CONTEXT_COMPACT_KEEP_ITEMS")
            .ok()
            .and_then(|raw| raw.parse::<usize>().ok())
            .unwrap_or(DEFAULT_CONTEXT_COMPACT_KEEP_ITEMS)
    }

    fn context_prompt_policy(&self) -> PromptBuildPolicy {
        PromptBuildPolicy {
            include_reasoning: PromptBuildPolicy::reasoning_for_model(self.agent.model_id()),
            supports_media: true,
            max_prompt_token_estimate: None,
            context_pressure_budget: None,
            model_capability_id: format!(
                "{}/{}",
                self.agent.provider_name(),
                self.agent.model_id()
            ),
            redact_memory_events: false,
        }
    }

    fn context_history_for_agent(&self, trigger: &str) -> Vec<Message> {
        let threshold = self.context_compact_threshold_tokens();
        let keep_recent_items = self.context_compact_keep_items();
        let policy = self.context_prompt_policy();
        let mut manager = self
            .context_manager
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if manager.should_auto_compact(threshold, policy.include_reasoning) {
            let before = manager.for_prompt(&policy);
            let summary_budget = threshold.clamp(256, 4096) as u32;
            let summary = before.compact_summary(summary_budget);
            let record = manager.compact_context(
                summary,
                CompactContextPolicy {
                    trigger: trigger.to_owned(),
                    keep_recent_items,
                    include_reasoning_in_budget: policy.include_reasoning,
                    ..CompactContextPolicy::default()
                },
            );
            info!(
                session = %self.session_key,
                compaction_id = %record.compaction_id.as_str(),
                checkpoint_id = %record.checkpoint_id.as_str(),
                input_generation = record.input_generation,
                output_generation = ?record.output_generation,
                input_items = record.input_item_count,
                retained = record.retained_item_ids.len(),
                dropped = record.dropped_item_ids.len(),
                token_estimate_before = record.token_estimate_before,
                token_estimate_after = ?record.token_estimate_after,
                trigger,
                "context manager compact_context installed before model prompt"
            );
            publish_context_manager_status(&self.session_key, &manager);
            if let Err(error) = try_persist_context_manager_snapshot_for_session(
                &self.data_dir,
                &self.session_key,
                &manager,
            ) {
                warn!(
                    session = %self.session_key,
                    error = %error,
                    "failed to persist automatic pre-turn compaction snapshot"
                );
                mark_context_manager_compaction_persistence_failed(
                    &self.data_dir,
                    &self.session_key,
                    &mut manager,
                    "session_actor_pre_turn_snapshot",
                    &error,
                );
            }
        }
        // #1620: pre-turn compaction happens before the in-loop bridge and
        // must use the same handoff. Only an Installed durable record is
        // accepted; failed snapshot writes cannot become the episode.
        if let Some(handoff) = self.episode_handoff.as_ref() {
            crate::conversation_episode::handoff_conversation_episode_from_manager(
                &manager,
                &self.session_key,
                &handoff.profile_id,
                &handoff.workspace_root,
                &handoff.memory,
                handoff.memory_enabled,
                &handoff.embedder,
                &handoff.recall,
                true,
            );
        }
        let frame = manager.for_prompt(&policy);
        debug!(
            session = %self.session_key,
            generation = frame.context_state.generation,
            transcript_hash = %frame.context_state.transcript_hash,
            prompt_hash = %frame.report.output_prompt_hash,
            prompt_messages = frame.messages.len(),
            "context manager prompt frame selected for agent history"
        );
        frame.messages
    }

    /// Synthetic `InboundMessage` for the completion-review turn. Stamped
    /// `_completion_review` so `process_inbound` does NOT reset the
    /// consecutive-auto-turn cap (the review is server-driven, not user
    /// re-engagement); the optional originating id threads the review under
    /// the bubble that started the work.
    fn synthetic_completion_review_inbound(
        &self,
        prompt: String,
        originating_client_message_id: Option<String>,
    ) -> InboundMessage {
        let mut metadata = serde_json::Map::new();
        metadata.insert("_completion_review".to_string(), serde_json::json!(true));
        if let Some(cmid) = originating_client_message_id {
            if !cmid.is_empty() {
                metadata.insert(
                    "client_message_id".to_string(),
                    serde_json::Value::String(cmid),
                );
            }
        }
        InboundMessage {
            channel: self.channel.clone(),
            sender_id: "octos-runtime".to_string(),
            chat_id: self.chat_id.clone(),
            content: prompt,
            timestamp: chrono::Utc::now(),
            media: vec![],
            metadata: serde_json::Value::Object(metadata),
            message_id: None,
            origin: octos_core::MessageOrigin::Synthetic,
        }
    }

    fn synthetic_master_continuation_inbound(
        &self,
        continuation: &QueuedMasterContinuation,
    ) -> InboundMessage {
        let mut metadata = serde_json::Map::new();
        metadata.insert("_master_continuation".to_string(), serde_json::json!(true));
        metadata.insert(
            "continuation_id".to_string(),
            serde_json::json!(continuation.id.as_u64()),
        );
        metadata.insert(
            "continuation_reason".to_string(),
            serde_json::json!(master_continuation_reason_name(&continuation.reason)),
        );
        // #2020 — a spawn_only failure recovery continuation IS the recovery
        // turn that `ActorMessage::RecoveryHint` used to build, so it must
        // carry the same two markers the retired inbox stamped:
        //
        //  * `_recovery_turn` — load-bearing in TWO places. It tells
        //    `process_inbound` not to reset the consecutive-recovery counter
        //    (which `_master_continuation` would also do), and it tells
        //    `runtime_internal_inbound` this prompt IS durable user history —
        //    which `_master_continuation` alone would suppress, silently
        //    dropping the recovery prompt from the transcript.
        //  * `client_message_id` (#738) — the originating user turn's cmid,
        //    threaded through the continuation's metadata by
        //    `enqueue_spawn_only_failure_continuation`. Without it
        //    `process_inbound` mints a fresh server UUIDv7 and the eventual
        //    successful retry's deliverables land under an orphan thread_id
        //    with no DOM bubble in the SPA.
        if let Some(fields) =
            crate::autonomy::agent_orchestrator::spawn_only_failure_recovery_fields(continuation)
        {
            metadata.insert("_recovery_turn".to_string(), serde_json::json!(true));
            if let Some(cmid) = fields.originating_client_message_id {
                metadata.insert(
                    "client_message_id".to_string(),
                    serde_json::Value::String(cmid.to_owned()),
                );
            }
        }

        InboundMessage {
            channel: self.channel.clone(),
            sender_id: "octos-runtime".to_string(),
            chat_id: self.chat_id.clone(),
            content: master_continuation_prompt(continuation),
            timestamp: chrono::Utc::now(),
            media: vec![],
            metadata: serde_json::Value::Object(metadata),
            message_id: None,
            origin: octos_core::MessageOrigin::Synthetic,
        }
    }

    async fn drain_master_continuations(&mut self) -> bool {
        let runtime_state = if self.active_overflow_tasks.load(Ordering::Acquire) > 0 {
            MasterContinuationRuntimeState::busy()
        } else {
            MasterContinuationRuntimeState::idle()
        }
        .with_user_input_pending(!self.inbox.is_empty());
        let profile_id = self
            .session_key
            .profile_id()
            .unwrap_or(MAIN_PROFILE_ID)
            .to_owned();
        // Cross-subsystem occupancy (#1529): drain AND claim the in-flight
        // marker under a SINGLE state lock (see
        // `drain_and_claim_ready_continuation_for_session`). This is the only
        // race-free ordering — setting the marker before the drain
        // self-suppresses the actor's own due-goal enqueue; setting it after
        // the drain opens a window for a concurrent AppUI tick to re-enqueue
        // and spawn a duplicate turn (both caught by codex re-review). A
        // session already in-flight (an AppUI goal turn running) drains
        // nothing and yields no guard, so the actor defers. The guard is held
        // across the whole turn and clears the marker on ANY exit at the end
        // of the loop iteration, suppressing the AppUI due-scan/drain until
        // the turn completes.
        let (continuations, _in_flight_guard) = default_agent_orchestrator()
            .drain_and_claim_ready_continuation_for_session(
                &self.session_key,
                &profile_id,
                runtime_state,
                1,
            );
        let drained = !continuations.is_empty();
        for continuation in continuations {
            info!(
                session = %self.session_key,
                continuation_id = continuation.id.as_u64(),
                reason = master_continuation_reason_name(&continuation.reason),
                "draining queued master continuation into session actor"
            );
            // #2020 — runaway-recovery policy, applied on the ONE re-entry
            // path. A rejected continuation is marked completed (not
            // re-queued) so the queue does not redeliver it forever.
            // Deliberately NO matching `mark_continuation_started`: no turn
            // ran, so the ledger records a resolution with an explicit
            // suppression reason rather than a phantom start.
            if !self.admit_spawn_only_failure_recovery(&continuation).await {
                default_agent_orchestrator().mark_continuation_completed(
                    &continuation,
                    Some("suppressed_by_recovery_policy".to_owned()),
                );
                continue;
            }
            // #1131 — `GoalWrapUp` is the final goal turn under
            // budget exhaustion. Treat it as a goal turn for runtime
            // accounting so per-turn elapsed time is still recorded;
            // `record_goal_turn_internal` is idempotent against the
            // already-set `wrap_up_emitted` flag and will NOT
            // re-enqueue a second wrap-up.
            let is_goal_turn = matches!(
                continuation.reason,
                MasterContinuationReason::GoalContinue | MasterContinuationReason::GoalWrapUp,
            );
            let goal_turn_start = Instant::now();
            default_agent_orchestrator().mark_continuation_started(&continuation);
            // #977 bullet 4 — capture the loop id (if any) BEFORE we
            // consume `continuation` into `synthetic_master_continuation_inbound`,
            // so we can re-schedule the loop's next fire from the
            // model's `<<loop-next-in: …>>` reply hint. We only snapshot
            // assistant-reply count for LoopFire continuations to keep
            // the non-loop fast-path unchanged.
            let loop_id_for_self_paced = match continuation.reason {
                MasterContinuationReason::LoopFire => continuation
                    .loop_id
                    .as_ref()
                    .map(|id| id.as_str().to_owned()),
                _ => None,
            };
            let pre_assistant_count = if loop_id_for_self_paced.is_some() {
                let handle = self.session_handle.lock().await;
                Some(
                    handle
                        .get_history(usize::MAX)
                        .iter()
                        .filter(|message| matches!(message.role, MessageRole::Assistant))
                        .count(),
                )
            } else {
                None
            };
            // Stamp the loop onto anything the cron tool creates during this
            // turn, so deleting the loop can find those jobs again. Set right
            // before the turn and cleared right after: a stale value would tag a
            // user's own job with a loop it has nothing to do with, and the reap
            // would then delete a schedule the user asked for.
            if let Some(ref cron) = self.cron_tool {
                cron.set_origin(octos_bus::CronOrigin {
                    session_id: Some(self.session_key.to_string()),
                    loop_id: loop_id_for_self_paced.clone(),
                    // The actor carries no profile id; `loop_id` is the key the
                    // reap matches on, so this stays None rather than guessing.
                    profile_id: None,
                });
            }
            let synthetic = self.synthetic_master_continuation_inbound(&continuation);
            self.process_inbound(synthetic, Vec::new(), Vec::new(), None)
                .await;
            if let Some(ref cron) = self.cron_tool {
                cron.set_origin(octos_bus::CronOrigin::default());
            }
            // If this fire was a self-paced or maintenance loop, peek at
            // the model's reply and re-schedule via the orchestrator.
            // `apply_self_paced_response` no-ops for fixed_interval mode,
            // so this is safe to call for every LoopFire continuation.
            if let (Some(loop_id), Some(pre)) = (loop_id_for_self_paced, pre_assistant_count) {
                // #1128 codex P2 follow-up: the prior shape used
                // `.nth(pre)` to find the new assistant reply, but
                // `process_inbound` persists assistant tool-call stubs
                // BEFORE the final text reply. For loop turns that
                // used tools, `.nth(pre)` selected the first new
                // assistant tool-call message and missed the
                // `<<loop-next-in: ...>>` hint that lives in the
                // final text reply. Walk from the back instead and
                // pick the LAST assistant message with non-empty
                // content, which is the actual final reply.
                let assistant_reply: Option<String> = {
                    let handle = self.session_handle.lock().await;
                    handle
                        .get_history(usize::MAX)
                        .iter()
                        .filter(|message| matches!(message.role, MessageRole::Assistant))
                        .enumerate()
                        .filter(|(idx, _)| *idx >= pre)
                        .filter(|(_, message)| !message.content.is_empty())
                        .last()
                        .map(|(_, message)| message.content.clone())
                };
                // A reply-less fire (interrupt / agent error / empty content)
                // still reschedules: the empty reply carries no
                // `<<loop-next-in: …>>` sentinel, so the orchestrator applies
                // the DEFAULT self-paced delay. Skipping here parked the loop
                // at `next_run_at_ms: None`, which the due-scan never visits
                // again — one failed turn silently killed the loop.
                //
                // Deliberate divergence from the AppUI path (codex round-1):
                // AppUI captures the EndTurn payload and can distinguish a
                // DELIBERATE blank reply (skip, #1134 contract) from a true
                // no-reply (reschedule). This path has no capture —
                // `process_inbound` doesn't persist empty assistant content
                // and the history scan filters empties — so blank and error
                // are indistinguishable here, and liveness wins: a blank
                // loop turn retries at the default delay instead of dying.
                // An explicit model stop should be a sentinel (follow-up),
                // not an unpersistable blank.
                let reply = assistant_reply.unwrap_or_default();
                if let Err(err) = default_agent_orchestrator().apply_self_paced_response(
                    &loop_id,
                    &profile_id,
                    &reply,
                ) {
                    info!(
                        session = %self.session_key,
                        loop_id = %loop_id,
                        error = %err.message,
                        "apply_self_paced_response skipped"
                    );
                }
            }
            default_agent_orchestrator().mark_continuation_completed(
                &continuation,
                Some("processed_by_session_actor".to_owned()),
            );
            if is_goal_turn {
                // #2066 round 2 (codex R1c) — thread the continuation's bound
                // goal identity into the accountant so a post-clear charge is
                // goal-id-bound (settles the cleared goal's tombstone, never a
                // replacement goal).
                self.maybe_advance_goal_runtime_after_turn(
                    &profile_id,
                    continuation
                        .goal_id
                        .as_ref()
                        .map(|goal_id| goal_id.as_str()),
                    goal_turn_start,
                )
                .await;
            }
        }
        drained
    }

    /// #979 / M15-C2 — after a goal-driven continuation turn finishes,
    /// (1) record the turn against the goal's `continuations_used` and
    /// `time_used_seconds` counters so future fires see the updated
    /// rate-limit + budget state, (2) detect the model's completion
    /// sentinel and stop re-queueing if matched, (3) re-queue another
    /// continuation only when the runtime stays idle AND the per-goal
    /// policy still allows another fire.
    ///
    /// The goal record's `tokens_used` is charged this turn's real token
    /// usage (`last_turn_total_tokens`, set by `process_inbound` from the LLM
    /// response's input+output tokens — the same per-turn total the AppUI
    /// dispatch path attributes). Passing 0 here previously let the token
    /// budget gate never trip, so a goal recurred past its token budget.
    async fn maybe_advance_goal_runtime_after_turn(
        &mut self,
        profile_id: &str,
        bound_goal_id: Option<&str>,
        goal_turn_start: Instant,
    ) {
        let elapsed_seconds = goal_turn_start.elapsed().as_secs();
        let tokens_consumed = self.last_turn_total_tokens;
        let orchestrator = default_agent_orchestrator();
        if let Some(snapshot) = orchestrator.record_goal_turn(
            &self.session_key,
            profile_id,
            bound_goal_id,
            tokens_consumed,
            elapsed_seconds,
            // #2083 — the turn's charge settles additively into the durable
            // goal ledger (the same dir the terminal reconcile below uses).
            Some(&self.data_dir),
        ) {
            // #1982 — reconcile the durable ledger after a mid-turn completion so
            // its `tokens_used` reflects the goal's true final cost.
            orchestrator.reconcile_terminal_goal_ledger(
                &self.session_key,
                &snapshot,
                &self.data_dir,
            );
        }
        // Capture the most recent assistant turn's text content to feed
        // the completion-sentinel detector. Reading from the durable
        // session handle keeps the wiring narrow — `process_inbound`
        // already persisted the assistant rows before returning.
        let assistant_tail = {
            let handle = self.session_handle.lock().await;
            handle
                .session()
                .messages
                .iter()
                .rev()
                .find(|msg| msg.role == octos_core::MessageRole::Assistant)
                .map(|msg| msg.content.clone())
                .unwrap_or_default()
        };
        // Loop-engineering completion gate: only spend the INDEPENDENT
        // verifier LLM call when the agent actually CLAIMS completion — and
        // only when a goal snapshot exists to verify against.
        //
        // #1935 codex round 3 (TOCTOU): the goal_id and the objective are
        // captured together under ONE state lock
        // (`goal_verification_snapshot`), so a clear/recreate between two
        // separate reads can no longer pair the OLD objective with the NEW
        // goal_id (or a same-objective recreate slip both checks).
        // `maybe_complete_goal_from_model` re-checks BOTH snapshot fields
        // after the verifier await. No goal / wrong profile ⇒ no snapshot ⇒
        // no verifier spend and nothing to complete.
        let verification = if orchestrator.goal_completion_claimed(&assistant_tail) {
            orchestrator.goal_verification_snapshot(&self.session_key, profile_id)
        } else {
            None
        };
        if let Some(snapshot) = verification {
            // #1935 — grade on the INDEPENDENT verifier lane when the profile
            // configures one (`sub_providers` key `goal_verifier`); otherwise
            // the session's own provider, unchanged. A configured construction
            // failure is a fail-closed provider, not an unconfigured `None`.
            let verifier_provider = crate::runtime::profile::select_goal_verifier_provider(
                &self.goal_verifier_llm,
                self.agent.llm_provider(),
            );
            // #1958 (codex #3) — restore originating-session attribution around
            // the sentinel verifier (it runs outside the turn's routing scopes),
            // so a failover attributes to this session instead of publishing
            // unattributed. Autonomous turns are Normal policy → router only.
            // evo-goal-verifier: the wrapper owns gate/charge/retry/ledger;
            // per-attempt usage is charged inside it, so nothing is charged
            // here anymore.
            let outcome = octos_llm::with_router_context(
                octos_llm::RouterContext {
                    session_id: Some(self.session_key.to_string()),
                    ..Default::default()
                },
                orchestrator.verify_goal_completion_bounded(
                    &self.session_key,
                    profile_id,
                    &snapshot,
                    verifier_provider,
                    &assistant_tail,
                    Some(self.data_dir.as_path()),
                ),
            )
            .await;
            if orchestrator.maybe_complete_goal_from_model(
                &self.session_key,
                profile_id,
                &assistant_tail,
                &outcome.verdict,
                &snapshot,
                // #1957 (codex #1) — this interactive-chat goal path carries the
                // profile data dir, so a sentinel completion syncs to the ledger.
                Some(self.data_dir.as_path()),
            ) {
                return;
            }
            // evo-goal-verifier M1 (cross A1): a claimed-but-UNVERIFIED
            // completion must surface the structured failure kind on the
            // sentinel path too — session_actor previously dropped
            // `outcome.kind` entirely. The canonical Display line keeps the
            // format identical to goal_update's ToolResult output.
            if !outcome.is_done() {
                tracing::warn!(
                    session_id = %self.session_key,
                    goal_id = %snapshot.goal_id,
                    "sentinel goal completion not verified: {outcome}"
                );
                // evening 2026-09-10 (PR #2283 follow-up): the note is
                // persisted IDEMPOTENTLY under a stable per-verdict identity
                // — goal id + the same evidence digest the wrapper gates on
                // (objective ‖ evidence ‖ revision). The `!replayed` gate is
                // GONE: a replay whose note never landed (crash window or a
                // previous persist failure) now recovers it, while an
                // already-persisted note is returned as-is (original
                // timestamp/content) and never duplicated. RAM mirrors ONLY
                // the durable row the helper returns — a failed append
                // leaves no phantom. Goal status, charging and TTL live in
                // the wrapper and are untouched.
                let digest = crate::autonomy::agent_orchestrator::verifier_evidence_digest(
                    &snapshot.objective,
                    &assistant_tail,
                    snapshot.revision,
                );
                let note_id = format!("goal-verifier-note:v1:{}:{digest}", snapshot.goal_id);
                let note_result = {
                    let handle = self.session_handle.lock().await;
                    handle
                        .persist_system_note_once(
                            octos_core::Message::system(format!(
                                "goal completion not verified — {outcome}"
                            )),
                            &note_id,
                        )
                        .await
                };
                match note_result {
                    Ok(durable_row) => {
                        // Mirror the durable row into RAM only when this
                        // actor's mirror lacks a System row with the same
                        // note id (covers: fresh append, disk-had-it-but-
                        // RAM-didn't repair, and the no-duplicate case).
                        let mut handle = self.session_handle.lock().await;
                        let mirrored = handle.session().messages.iter().any(|m| {
                            m.role == octos_core::MessageRole::System
                                && m.client_message_id.as_deref() == Some(note_id.as_str())
                        });
                        if !mirrored {
                            handle.push_message_in_memory(durable_row);
                        }
                    }
                    Err(error) => {
                        // Fail-closed: record and leave RAM untouched. The
                        // next same-evidence verification (replay) retries
                        // the same note id naturally — no background loop,
                        // no charging/TTL changes.
                        tracing::error!(
                            session_id = %self.session_key,
                            goal_id = %snapshot.goal_id,
                            note_id = %note_id,
                            error = %error,
                            "goal verifier failure note persist failed; will retry on next verification"
                        );
                    }
                }
            }
        }
        // Re-queue another continuation only if we are still idle AND
        // policy allows. The idle gate matches `drain_master_continuations`'s
        // entry idle gate so a goal turn that filled the inbox does not
        // immediately enqueue another goal turn ahead of pending user
        // input.
        let idle_state = crate::autonomy::goal_loop_runtime::RuntimeIdleState::idle()
            .with_user_input_pending(!self.inbox.is_empty());
        let _ =
            orchestrator.maybe_enqueue_goal_after_turn(&self.session_key, profile_id, idle_state);
    }

    // ── Phase 4: human-approval bridge (docs/ROBRIX-PHASE4-APPROVAL-FLOW-ADR.md)

    fn approval_request_message_content(request: &ApprovalRequestEnvelope) -> String {
        format!(
            "Approval required: {}\n\n{}",
            request.title, request.summary
        )
    }

    fn approval_actions_metadata() -> serde_json::Value {
        serde_json::json!([
            { "id": "approve", "label": "Approve", "style": "primary" },
            { "id": "deny", "label": "Deny", "style": "danger" }
        ])
    }

    /// Project the approval request to the channel. Capable clients (Robrix)
    /// render the `org.octos.approval_request` envelope plus action buttons
    /// natively; other clients show the plain text fallback.
    async fn emit_approval_request(&self, pending: &PendingApproval) {
        let metadata = serde_json::json!({
            METADATA_APPROVAL_REQUEST: pending.request,
            METADATA_APPROVAL_ACTIONS: Self::approval_actions_metadata(),
        });
        let _ = self
            .out_tx
            .send(OutboundMessage {
                channel: self.channel.clone(),
                chat_id: self.chat_id.clone(),
                content: Self::approval_request_message_content(&pending.request),
                reply_to: None,
                media: vec![],
                metadata,
            })
            .await;
    }

    fn parse_approval_response(message: &InboundMessage) -> Option<ApprovalResponsePayload> {
        message
            .metadata
            .get(METADATA_APPROVAL_RESPONSE)
            .cloned()
            .and_then(|value| serde_json::from_value(value).ok())
    }

    /// Wake this actor with `ApprovalExpired` once the request's deadline
    /// passes. The timer task holds only the inbox sender, so an actor that
    /// shuts down first simply drops the wake-up.
    fn schedule_approval_expiry(&self, request: &ApprovalRequestEnvelope) {
        let request_id = request.request_id.clone();
        let expires_at = request.expires_at;
        let inbox_tx = self.self_tx.clone();
        tokio::spawn(async move {
            let now = chrono::Utc::now();
            if expires_at > now {
                let sleep_for = (expires_at - now)
                    .to_std()
                    .unwrap_or_else(|_| Duration::from_secs(0));
                tokio::time::sleep(sleep_for).await;
            }
            let _ = inbox_tx
                .send(ActorMessage::ApprovalExpired { request_id })
                .await;
        });
    }

    async fn emit_approval_notice(&self, content: String) {
        let _ = self
            .out_tx
            .send(OutboundMessage {
                channel: self.channel.clone(),
                chat_id: self.chat_id.clone(),
                content,
                reply_to: None,
                media: vec![],
                metadata: system_notice_metadata(self.sender_user_id.as_deref()),
            })
            .await;
    }

    /// Persist the outcome of a resolved approval into session history as a
    /// system message so the NEXT LLM turn sees that the gated tool ran and
    /// what it produced. Without this, history keeps only the
    /// "[APPROVAL REQUESTED]" placeholder tool-result and the model never
    /// learns the real result (review finding #5).
    async fn persist_approval_outcome(&self, content: String) {
        let mut handle = self.session_handle.lock().await;
        match handle.add_message_with_seq(Message::system(content)).await {
            Ok(_) => {}
            Err(error) => {
                warn!(session = %self.session_key, error = %error, "failed to persist approval outcome to history");
            }
        }
    }

    /// Append the decision to the shared approvals JSONL audit log (same
    /// record shape as the UI-protocol approval path). The human-readable
    /// `request_id` rides in `client_note` for correlation; the UUID ids are
    /// minted per record because the gateway flow has no protocol-level
    /// approval/turn UUIDs.
    fn audit_approval_decision(
        &self,
        pending: &PendingApproval,
        decision: ApprovalDecision,
        decided_by: &str,
    ) {
        use octos_core::ui_protocol as uip;
        let mut event = uip::ApprovalDecidedEvent::manual(
            self.session_key.clone(),
            uip::ApprovalId::new(),
            uip::TurnId(uuid::Uuid::now_v7()),
            match decision {
                ApprovalDecision::Approve => uip::ApprovalDecision::Approve,
                ApprovalDecision::Deny => uip::ApprovalDecision::Deny,
            },
            decided_by,
        );
        event.policy_id = Some("human_approval_rules".to_string());
        event.client_note = Some(format!("request_id={}", pending.request.request_id));
        crate::approvals_audit::log_decision_tracing(&event, Some(&pending.request.tool_name));
        if let Err(err) = self
            .approvals_audit
            .record(&event, Some(&pending.request.tool_name))
        {
            tracing::warn!(error = %err, "failed to append approval audit record");
        }
    }

    /// The agent suspended a turn on a rule-matched tool call: project the
    /// request, start the expiry timer, and remember the pending approval.
    async fn handle_pending_approval(
        &mut self,
        inbound: &InboundMessage,
        draft: PendingApprovalDraft,
    ) {
        let pending = draft.into_pending(self.chat_id.clone(), inbound.sender_id.clone());
        tracing::info!(
            request_id = %pending.request.request_id,
            tool_name = %pending.request.tool_name,
            requester = %pending.requester,
            room_id = %pending.room_id,
            expires_at = %pending.request.expires_at,
            "approval request created"
        );
        self.emit_approval_request(&pending).await;
        self.schedule_approval_expiry(&pending.request);
        self.pending_approvals.insert(pending);
    }

    async fn handle_approval_expired(&mut self, request_id: &str) {
        let Some(pending) = self.pending_approvals.get(request_id) else {
            return;
        };
        if !pending.is_expired(chrono::Utc::now()) {
            return;
        }
        if let Some(expired) = self.pending_approvals.remove(request_id) {
            tracing::info!(
                request_id = %request_id,
                tool_name = %expired.request.tool_name,
                room_id = %expired.room_id,
                "approval request expired"
            );
            // Persist a durable timeout outcome (like the approve/deny paths),
            // so the next LLM turn sees that the tool did not run instead of a
            // dangling `[APPROVAL REQUESTED]` placeholder in session history.
            self.persist_approval_outcome(format!(
                "[approval] {} ({}) EXPIRED without a decision; the tool did not run.",
                expired.request.title, expired.request.tool_name
            ))
            .await;
            if matches!(expired.request.on_timeout, ApprovalTimeoutBehavior::Notify) {
                self.emit_approval_notice(format!(
                    "Approval request expired: {}",
                    expired.request.title
                ))
                .await;
            }
        }
    }

    /// Intercept an inbound message that carries an approval response.
    /// Returns `true` when the message was consumed (valid or not) and must
    /// not flow into the normal LLM turn.
    async fn handle_approval_response_message(&mut self, inbound: &InboundMessage) -> bool {
        let Some(response) = Self::parse_approval_response(inbound) else {
            return false;
        };

        let now = chrono::Utc::now();
        let consumed =
            self.pending_approvals
                .consume(&self.chat_id, &inbound.sender_id, &response, now);
        let pending = match consumed {
            Ok(pending) => pending,
            Err(err) => {
                tracing::warn!(
                    request_id = %response.request_id,
                    sender = %inbound.sender_id,
                    room_id = %self.chat_id,
                    error = ?err,
                    "approval response rejected"
                );
                self.emit_approval_notice(format!("Approval rejected: {err:?}"))
                    .await;
                return true;
            }
        };

        // Policy may have changed while the approval waited — re-run the
        // before-tool hooks and the approver check against current state.
        if let Err(err) = self
            .agent
            .revalidate_pending_approval(&pending, &inbound.sender_id)
            .await
        {
            tracing::warn!(
                request_id = %response.request_id,
                sender = %inbound.sender_id,
                error = %err,
                "approval response failed policy revalidation"
            );
            self.emit_approval_notice(format!("Approval rejected: {err}"))
                .await;
            return true;
        }

        self.audit_approval_decision(&pending, response.decision, &inbound.sender_id);

        match response.decision {
            ApprovalDecision::Deny => {
                tracing::info!(
                    request_id = %response.request_id,
                    approver = %inbound.sender_id,
                    "approval request denied"
                );
                self.emit_approval_notice(format!("Denied: {}", pending.request.title))
                    .await;
                self.persist_approval_outcome(format!(
                    "[approval] {} ({}) was DENIED by {}; the tool did not run.",
                    pending.request.title, pending.request.tool_name, inbound.sender_id
                ))
                .await;
            }
            ApprovalDecision::Approve => {
                tracing::info!(
                    request_id = %response.request_id,
                    approver = %inbound.sender_id,
                    "approval request approved"
                );
                let tool_name = pending.request.tool_name.clone();
                match self.agent.execute_approved_tool(&pending).await {
                    Ok(result) if result.success => {
                        let output = if result.output.trim().is_empty() {
                            format!("Approved and executed: {}", pending.request.title)
                        } else {
                            result.output.clone()
                        };
                        self.emit_approval_notice(output.clone()).await;
                        self.persist_approval_outcome(format!(
                            "[approval] {} ({tool_name}) was APPROVED by {} and executed. \
                             Result:\n{output}",
                            pending.request.title, inbound.sender_id
                        ))
                        .await;
                        let synthetic = build_approval_continuation_inbound(
                            &self.channel,
                            &self.chat_id,
                            &pending,
                            &inbound.sender_id,
                            &result,
                        );
                        self.process_inbound(synthetic, Vec::new(), Vec::new(), None)
                            .await;
                    }
                    Ok(result) => {
                        self.emit_approval_notice(format!(
                            "Approved but execution failed: {}",
                            result.output
                        ))
                        .await;
                        self.persist_approval_outcome(format!(
                            "[approval] {} ({tool_name}) was approved but execution FAILED: {}",
                            pending.request.title, result.output
                        ))
                        .await;
                        let synthetic = build_approval_continuation_inbound(
                            &self.channel,
                            &self.chat_id,
                            &pending,
                            &inbound.sender_id,
                            &result,
                        );
                        self.process_inbound(synthetic, Vec::new(), Vec::new(), None)
                            .await;
                    }
                    Err(err) => {
                        self.emit_approval_notice(format!("Approved but execution errored: {err}"))
                            .await;
                        self.persist_approval_outcome(format!(
                            "[approval] {} ({tool_name}) was approved but execution ERRORED: {err}",
                            pending.request.title
                        ))
                        .await;
                        let result = octos_agent::tools::ToolResult {
                            output: format!("Execution errored: {err}"),
                            success: false,
                            ..Default::default()
                        };
                        let synthetic = build_approval_continuation_inbound(
                            &self.channel,
                            &self.chat_id,
                            &pending,
                            &inbound.sender_id,
                            &result,
                        );
                        self.process_inbound(synthetic, Vec::new(), Vec::new(), None)
                            .await;
                    }
                }
            }
        }

        true
    }

    /// Hydrate the session-cumulative usage base from the durable ledger.
    /// Runs BEFORE the first turn so cost emissions include prior runs:
    /// the runtime cache evicts and rebuilds this actor on a
    /// `profile/llm/select` model switch — without the re-seed every
    /// switch would zero the displayed session spend.
    async fn hydrate_session_usage_from_ledger(&self) {
        let Some(ledger) = self.usage_ledger.as_ref() else {
            return;
        };
        match ledger.session_totals(&self.session_key.to_string()).await {
            Ok(totals) if totals.run_count > 0 => {
                self.session_usage.seed(octos_agent::SessionUsageSnapshot {
                    input_tokens: totals.input_tokens,
                    output_tokens: totals.output_tokens,
                    spend_usd: totals.estimated_cost_usd,
                    // The ledger doesn't track per-run priced-ness; this
                    // only drives the Some/None gate on the cost line,
                    // never the amount.
                    priced_runs: if totals.estimated_cost_usd > 0.0 {
                        totals.run_count
                    } else {
                        0
                    },
                });
            }
            Ok(_) => {}
            Err(error) => {
                warn!(
                    session = %self.session_key,
                    error = %error,
                    "failed to hydrate session usage base from ledger"
                );
            }
        }
    }

    async fn fail_queued_start(&mut self, reason: &str) {
        self.inbox.close();
        while let Ok(actor_message) = self.inbox.try_recv() {
            let ActorMessage::Inbound { message, .. } = actor_message else {
                continue;
            };
            let metadata = serde_json::json!({
                "_completion": self.channel == "api",
                "thread_id": inbound_client_message_id(&message),
                "outcome": "incomplete",
                "truncated": true,
                "retryable": true,
                "error_code": "session_actor_starting",
                "error": reason,
                "_history_persisted": false,
            });
            let _ = self
                .out_tx
                .send(OutboundMessage {
                    channel: self.channel.clone(),
                    chat_id: self.chat_id.clone(),
                    content: if self.channel == "api" {
                        String::new()
                    } else {
                        reason.to_owned()
                    },
                    reply_to: message.message_id.clone(),
                    media: vec![],
                    metadata,
                })
                .await;
        }
    }

    async fn run(mut self) {
        if let Some(start) = self.start.take() {
            if start.await.is_err() {
                debug!(session = %self.session_key, "discarding stale session actor before replay");
                return;
            }
        }
        // Accepted-generation publication runs before replay but only after the
        // dispatcher opens the gate. Stale parts drop this closure unexecuted.
        if let Some(publish) = self.publish.take() {
            let _permit = self
                .construction_semaphore
                .clone()
                .expect("a publishable actor retains its construction semaphore")
                .acquire_owned()
                .await
                .expect("construction semaphore remains open");
            let ticket = self
                .ticket
                .clone()
                .expect("a publishable actor retains its construction ticket");
            let stage_ticket = ticket.clone();
            let published = tokio::task::spawn_blocking(move || {
                let Some(_stage) = stage_ticket.read_stage() else {
                    return false;
                };
                publish();
                true
            })
            .await;
            // Blocking publication is done; outbound backpressure must not
            // retain a construction permit while errors are delivered.
            drop(_permit);
            match published {
                Ok(true) if !ticket.is_cancelled() => {}
                Ok(_) => {
                    self.fail_queued_start("session was deleted during startup; retry")
                        .await;
                    return;
                }
                Err(error) => {
                    warn!(session = %self.session_key, %error, "actor publication failed");
                    self.fail_queued_start("session actor failed to start; retry")
                        .await;
                    return;
                }
            }
        }
        self.ticket = None;
        // Startup hydration/resume replay always precedes the first inbox read.
        self.hydrate_session_usage_from_ledger().await;
        self.emit_resume_hook().await;
        // Wave-4 B3.4 — surface adaptive-router failovers on the bus so
        // operators on a chat channel SEE when the router escalated
        // *mid-conversation*. Spawn a dedicated forwarder task so the
        // push lands while `process_inbound().await` is still running —
        // if the loop checked failover_rx inline, the outer select!
        // would not poll the branch until the turn completed, which
        // defeats the "mid-conversation" requirement (codex review).
        //
        // The forwarder owns its own broadcast receiver, debounce state,
        // and a clone of `out_tx`; the actor itself drops out at shutdown
        // and the forwarder follows when its receiver closes.
        let failover_forwarder = self.adaptive_router.as_ref().map(|router| {
            let rx = router.subscribe_failover();
            let out_tx = self.out_tx.clone();
            let session_id = self.session_key.to_string();
            let channel = self.channel.clone();
            let chat_id = self.chat_id.clone();
            let session_key = self.session_key.clone();
            // #48a — the actor's data_dir rides along for the obs sink.
            let profile_data_dir = self.data_dir.clone();
            tokio::spawn(forward_router_failovers(FailoverForwarderParams {
                rx,
                out_tx,
                session_id,
                session_key,
                channel,
                chat_id,
                profile_data_dir,
            }))
        });
        self.startup_complete.store(true, Ordering::Release);
        let idle_sleep = tokio::time::sleep(self.idle_timeout);
        tokio::pin!(idle_sleep);
        let mut continuation_tick = tokio::time::interval(Duration::from_secs(2));
        continuation_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                msg = self.inbox.recv() => {
                    match msg {
                        Some(ActorMessage::Inbound {
                            message,
                            image_media,
                            attachment_media,
                            attachment_prompt,
                        }) => {
                            idle_sleep.as_mut().reset(tokio::time::Instant::now() + self.idle_timeout);
                            // Phase 4: approval responses resolve a pending
                            // approval instead of starting an LLM turn.
                            if self.handle_approval_response_message(&message).await {
                                continue;
                            }
                            // Update cron tool context with current channel/chat_id
                            // so new cron jobs inherit the correct delivery target.
                            if let Some(ref cron) = self.cron_tool {
                                if !self.channel.is_empty() && !self.chat_id.is_empty() {
                                    cron.set_context(&self.channel, &self.chat_id);
                                }
                                // A real inbound message is not a loop fire, so
                                // clear any loop attribution left by one.
                                cron.set_origin(octos_bus::CronOrigin {
                                    session_id: Some(self.session_key.to_string()),
                                    loop_id: None,
                                    profile_id: None,
                                });
                            }

                            // Check for abort trigger before processing
                            if octos_core::is_abort_trigger(&message.content) {
                                debug!(session = %self.session_key, "abort trigger detected");
                                self.cancelled.store(true, Ordering::Release);
                                let _ = self.out_tx.send(OutboundMessage {
                                    channel: self.channel.clone(),
                                    chat_id: self.chat_id.clone(),
                                    content: octos_core::abort_response(&message.content).to_string(),
                                    reply_to: None,
                                    media: vec![],
                                    metadata: serde_json::json!({}),
                                }).await;
                                // Reset for next message
                                self.cancelled.store(false, Ordering::Release);
                                continue;
                            }

                            // Handle slash commands (no LLM round-trip)
                            if self.try_handle_command(&message).await {
                                // Cancel any in-flight overflow tasks so their
                                // responses don't preempt the command reply (#21).
                                self.overflow_cancelled.store(true, Ordering::Release);
                                // Send completion signal so the web client's SSE stream closes
                                if self.channel == "api" {
                                    let _ = self.out_tx.send(OutboundMessage {
                                        channel: self.channel.clone(),
                                        chat_id: self.chat_id.clone(),
                                        content: String::new(),
                                        reply_to: None,
                                        media: vec![],
                                        metadata: serde_json::json!({"_completion": true}),
                                    }).await;
                                }
                                continue;
                            }

                            // Drain any queued messages according to queue mode
                            let (
                                final_message,
                                final_media,
                                final_attachment_media,
                                final_attachment_prompt,
                            ) = self
                                .drain_queue(
                                    message,
                                    image_media,
                                    attachment_media,
                                    attachment_prompt,
                                )
                                .await;

                            // #1377 codex P1.1: drop cross-tenant uploads from the
                            // fully-merged media set (this turn + any drained queued
                            // turns) BEFORE vision encoding / ASR / workspace copy —
                            // `drain_queue` only concatenates media strings, so this
                            // is the single point where ALL inbound media is present
                            // yet still unread. A foreign image handle would otherwise
                            // reach the vision encoder, and foreign audio the ASR, via
                            // `process_inbound*` below.
                            let final_media = self.drop_foreign_uploads(final_media);
                            let final_attachment_media =
                                self.drop_foreign_uploads(final_attachment_media);

                            // Copy non-image attachments into the agent workspace so
                            // tools can resolve them by filename without path hints.
                            let final_attachment_media =
                                self.copy_media_to_workspace(final_attachment_media);

                            // Most API sessions use speculative overflow so the web
                            // client stays responsive during long tool calls. Contract-
                            // owned slides/site sessions are the exception: allowing
                            // overflow there can replay artifact-producing turns and
                            // duplicate final deliveries, so keep those serialized.
                            if !topic_requires_serial_delivery(self.session_key.topic())
                                && (self.queue_mode == QueueMode::Speculative
                                    || self.channel == "api")
                            {
                                self.process_inbound_speculative(
                                    final_message,
                                    final_media,
                                    final_attachment_media,
                                    final_attachment_prompt,
                                )
                                .await;
                            } else {
                                self.process_inbound(
                                    final_message,
                                    final_media,
                                    final_attachment_media,
                                    final_attachment_prompt,
                                )
                                .await;
                            }
                            let _ = self.drain_master_continuations().await;
                        }
                        Some(ActorMessage::BackgroundResult {
                            task_label,
                            content,
                            kind,
                            media,
                            originating_thread_id,
                            // C1 step 3: the explicit terminal supervisor
                            // status now drives the completion-review success
                            // gate below (replacing the "✗" content heuristic).
                            // `task_id` / `tool_call_id` are not consumed here.
                            task_id: _,
                            tool_call_id: _,
                            terminal_status,
                            ack,
                        }) => {
                            idle_sleep
                                .as_mut()
                                .reset(tokio::time::Instant::now() + self.idle_timeout);
                            let review_origin = originating_thread_id.clone();
                            // Keep the artifact paths so a (success) review turn can
                            // actually inspect what was produced (codex P2).
                            let review_media = media.clone();
                            let persisted = self
                                .handle_background_result(
                                    &task_label,
                                    &content,
                                    kind,
                                    media,
                                    originating_thread_id,
                                )
                                .await;
                            if let Some(ack) = ack {
                                let _ = ack.send(persisted);
                            }
                            // Event-driven completion review (prototype, gated by
                            // OCTOS_AUTO_REVIEW_BACKGROUND): the actor is idle and a
                            // background task's result just landed — exactly the case
                            // where the user otherwise has to type "check". Dispatch
                            // ONE agent turn so the model reviews/summarizes the
                            // result. Bounded by the shared consecutive-auto-turn cap
                            // (MAX_CONSECUTIVE_RECOVERY_TURNS), which resets on the
                            // next user turn, so a review that spawns more work cannot
                            // run away; silently skipped (no banner) when the cap is
                            // hit, since a missed review is harmless.
                            //
                            // SUCCESS ONLY (codex P2): a FAILED spawn_only task already
                            // drives the queued recovery continuation AND emits a failure
                            // BackgroundResult — reviewing that would (a) summarize a
                            // failure the recovery turn is already handling and (b) burn
                            // a shared recovery-cap slot a real recovery needs.
                            //
                            // This gate now reads the AUTHORITATIVE terminal status that
                            // C1 (subagent-terminal-propagation) threads onto the
                            // BackgroundResult message from the SAME mark_completed /
                            // mark_failed match the producer used (spawn.rs /
                            // execution.rs). A completion is a success iff the supervisor
                            // marked the task `Completed`; `Failed` / `Cancelled` / a
                            // legacy `None` (callers/tests that don't track status) all
                            // suppress the review. This replaces the previous "✗ content
                            // prefix" heuristic — the rendered body is not load-bearing
                            // anymore, the explicit terminal status is.
                            let is_success_completion =
                                matches!(terminal_status, Some(octos_agent::TaskStatus::Completed));
                            if persisted
                                && is_success_completion
                                && auto_review_background_completions_enabled()
                                && self.try_begin_recovery_turn()
                            {
                                debug!(
                                    session = %self.session_key,
                                    task_label,
                                    "dispatching synthetic completion-review turn"
                                );
                                // Reference the delivered artifacts by path (they
                                // already exist where the task produced them). Do NOT
                                // re-copy into the workspace: copy_media_to_workspace
                                // targets user_workspace/<basename>, so an artifact
                                // already there would be truncated by std::fs::copy
                                // onto itself (codex P1).
                                let prompt = build_completion_review_prompt(
                                    &task_label,
                                    &content,
                                    &review_media,
                                );
                                let synthetic = self
                                    .synthetic_completion_review_inbound(prompt, review_origin);
                                self.process_inbound(synthetic, Vec::new(), Vec::new(), None)
                                    .await;
                            }
                            let _ = self.drain_master_continuations().await;
                        }
                        Some(ActorMessage::ApprovalExpired { request_id }) => {
                            idle_sleep.as_mut().reset(tokio::time::Instant::now() + self.idle_timeout);
                            self.handle_approval_expired(&request_id).await;
                        }
                        Some(ActorMessage::TaskStatusChanged { task_json }) => {
                            idle_sleep.as_mut().reset(tokio::time::Instant::now() + self.idle_timeout);
                            // Push task status change to the web client via SSE
                            let _ = self.out_tx.send(octos_core::OutboundMessage {
                                channel: self.channel.clone(),
                                chat_id: self.chat_id.clone(),
                                content: String::new(),
                                reply_to: None,
                                media: vec![],
                                metadata: serde_json::json!({
                                    "topic": self.session_key.topic(),
                                    "_task_status": task_json
                                }),
                            }).await;
                        }
                        Some(ActorMessage::Cancel) => {
                            idle_sleep.as_mut().reset(tokio::time::Instant::now() + self.idle_timeout);
                            debug!(session = %self.session_key, "cancel requested");
                            self.cancelled.store(true, Ordering::Release);
                        }
                        None => {
                            // All senders dropped
                            break;
                        }
                    }
                }
                _ = continuation_tick.tick() => {
                    if self.drain_master_continuations().await {
                        idle_sleep.as_mut().reset(tokio::time::Instant::now() + self.idle_timeout);
                    }
                }
                _ = &mut idle_sleep => {
                    record_timeout("idle_actor");
                    debug!(session = %self.session_key, "idle timeout, shutting down actor");
                    break;
                }
            }

            // Let an admitted primary finish even when a speculative follow-up
            // observed new permissions. The dispatcher rebuilds the closed actor.
            if self.permission_binding_stale {
                self.fail_queued_start("session permissions changed or unavailable; retry")
                    .await;
                break;
            }
            if self.global_shutdown.load(Ordering::Acquire)
                || self.cancelled.load(Ordering::Acquire)
            {
                break;
            }
        }

        // Wave-4c: release the per-session entry in the router's auto-
        // escalation state map so long-lived gateway processes do not
        // grow that HashMap unboundedly across short-lived sessions.
        // `forget_session` also restores the router mode if this session
        // was the only one that escalated.
        if let Some(ref router) = self.adaptive_router {
            router.forget_session(&self.session_key.to_string());
        }

        // Wave-4 B3.4 — stop the failover forwarder so it doesn't outlive
        // the actor. The task exits naturally once `out_tx` is dropped
        // (every send returns Err and we break the loop), but we abort
        // proactively to release the broadcast subscription immediately.
        if let Some(handle) = failover_forwarder {
            handle.abort();
        }

        debug!(session = %self.session_key, "actor exiting");
    }

    /// Handle slash commands that don't need an LLM round-trip.
    /// Returns `true` if the message was consumed as a command.
    async fn try_handle_command(&mut self, message: &InboundMessage) -> bool {
        let text = message.content.trim();
        if !text.starts_with('/') {
            return false;
        }

        // Codex pre-merge review of #748 P1.2: stash the originating turn's
        // cmid so `send_reply` can stamp `thread_id` in metadata. Without
        // this, slash-command replies + `_completion` events emit with
        // empty metadata and `ApiChannel::send` falls back to the per-chat
        // sticky map — which has been seeded by every queued/overlapping
        // user message, so reply A can land under bubble B.
        //
        // Set here, cleared at end of this function (and on early returns
        // via the same drop pattern).
        self.current_command_cmid = message
            .metadata
            .get("client_message_id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        // Defensive: clear at the tail-cleanup line just before the
        // function returns (see end of this fn). Single-actor task means
        // no concurrent reader can observe the transient field; all
        // command handlers `await` and return back here.

        let parts: Vec<&str> = text.split_whitespace().collect();
        let cmd = parts[0];

        let consumed = match cmd {
            "/adaptive" => {
                self.handle_adaptive_command(&parts[1..]).await;
                true
            }
            "/router" => {
                self.handle_router_command(&parts[1..]).await;
                true
            }
            "/queue" => {
                self.handle_queue_command(&parts[1..]).await;
                true
            }
            "/status" => {
                self.handle_status_command(&parts[1..]).await;
                true
            }
            "/reset" => {
                self.handle_reset_command().await;
                true
            }
            "/thinking" => {
                self.handle_thinking_command(&parts[1..]).await;
                true
            }
            _ => {
                // Unknown slash command — show help instead of passing to LLM
                self.send_reply(
                    "Unknown command. Available commands:\n\
                     /new [name] — start a new session\n\
                     /s [name] — switch to a session\n\
                     /sessions — list all sessions\n\
                     /back — return to default session\n\
                     /delete — delete current session\n\
                     /soul [text] — view or set persona\n\
                     /status — show agent status\n\
                     /adaptive — view adaptive routing\n\
                     /router — inspect/switch adaptive router (status, set, metrics)\n\
                     /queue — view or change queue mode\n\
                     /reset — reset session state\n\
                     /help — show this help",
                )
                .await;
                true
            }
        };

        // Codex pre-merge review of #748 P1.2: clear cmid stash so any
        // subsequent non-command message handling (sent later via the
        // normal turn flow) doesn't accidentally re-stamp using this
        // command's cmid.
        self.current_command_cmid = None;
        consumed
    }

    /// `/adaptive` — view or toggle adaptive routing features.
    ///
    /// Usage:
    ///   /adaptive                       — show current status
    ///   /adaptive circuit on|off        — toggle auto circuit breaker
    ///   /adaptive lane on|off           — toggle lane changing
    ///   /adaptive qos on|off            — toggle QoS ranking
    async fn handle_adaptive_command(&self, args: &[&str]) {
        let Some(ref router) = self.adaptive_router else {
            self.send_reply("Adaptive routing is not enabled.").await;
            return;
        };

        if args.is_empty() {
            // Show status
            let status = router.adaptive_status();
            let provider = router.current_provider_name();
            let snapshots = router.metrics_snapshots();

            let mut lines = vec![
                "**Adaptive Routing**".to_string(),
                format!("  mode:        {}", status.mode),
                format!(
                    "  qos ranking: {}",
                    if status.qos_ranking { "on" } else { "off" }
                ),
                format!("  current:     {provider}"),
            ];

            if !snapshots.is_empty() {
                lines.push(String::new());
                lines.push("**Providers**".to_string());
                for (name, model, snap) in &snapshots {
                    lines.push(format!(
                        "  {name} ({model}): latency={:.0}ms ok={} err={} {}",
                        snap.latency_ema_ms,
                        snap.success_count,
                        snap.failure_count,
                        if snap.consecutive_failures >= status.failure_threshold {
                            "⛔ OPEN"
                        } else {
                            "✅"
                        },
                    ));
                }
            }

            self.send_reply(&lines.join("\n")).await;
            return;
        }

        match args[0] {
            // Mode switching: /adaptive off|hedge|lane
            "off" => {
                router.set_mode(AdaptiveMode::Off);
                self.send_reply("Adaptive mode: off (static priority, failover only)")
                    .await;
            }
            "hedge" | "race" | "circuit" => {
                router.set_mode(AdaptiveMode::Hedge);
                let status = router.adaptive_status();
                if status.provider_count < 2 {
                    self.send_reply("Adaptive mode: hedge (race 2 providers, take winner)\n⚠️ Only 1 provider configured — hedge needs ≥2 to race. Currently behaves like off mode.").await;
                } else {
                    self.send_reply(&format!(
                        "Adaptive mode: hedge (race 2 of {} providers, take winner)",
                        status.provider_count
                    ))
                    .await;
                }
            }
            "lane" => {
                router.set_mode(AdaptiveMode::Lane);
                let status = router.adaptive_status();
                if status.provider_count < 2 {
                    self.send_reply("Adaptive mode: lane (score-based provider selection)\n⚠️ Only 1 provider configured — lane needs ≥2 to compare. Currently behaves like off mode.").await;
                } else {
                    self.send_reply(&format!(
                        "Adaptive mode: lane (score-based selection across {} providers)",
                        status.provider_count
                    ))
                    .await;
                }
            }
            // QoS toggle: /adaptive qos [on|off]
            "qos" => {
                if let Some(value) = args.get(1) {
                    let enabled = match *value {
                        "on" | "true" | "1" => true,
                        "off" | "false" | "0" => false,
                        other => {
                            self.send_reply(&format!("Invalid value: {other}. Use: on/off"))
                                .await;
                            return;
                        }
                    };
                    router.set_qos_ranking(enabled);
                    self.send_reply(&format!(
                        "QoS ranking: {}",
                        if enabled { "on" } else { "off" }
                    ))
                    .await;
                } else {
                    let on = router.adaptive_status().qos_ranking;
                    self.send_reply(&format!("QoS ranking: {}", if on { "on" } else { "off" }))
                        .await;
                }
            }
            other => {
                self.send_reply(&format!(
                    "Unknown option: {other}\nUsage: /adaptive [off|hedge|lane|qos [on|off]]"
                ))
                .await;
            }
        }
    }

    /// Wave-4 B3 — `/router` chat-command surface for the gateway. Mirrors
    /// the Wave-4-A UI-protocol `RouterStatusEvent` / `RouterFailoverEvent`
    /// pair so bus users (Telegram, Discord, Slack, Feishu, WeChat, …) can
    /// inspect or switch the adaptive router state from any channel.
    ///
    /// Usage:
    ///   /router                  — alias for `/router status`
    ///   /router status           — one-line summary (mode · provider · qos · lanes · breakers)
    ///   /router set off|lane|hedge — switch the router mode
    ///   /router metrics          — verbose lane scores + breaker states (operator view)
    async fn handle_router_command(&self, args: &[&str]) {
        let Some(ref router) = self.adaptive_router else {
            self.send_reply("Adaptive router is not enabled.").await;
            return;
        };

        let subcommand = args.first().copied().unwrap_or("status");
        match subcommand {
            "status" => {
                self.send_reply(&format_router_status(router)).await;
            }
            "set" => {
                let Some(mode_arg) = args.get(1).copied() else {
                    self.send_reply(
                        "Usage: /router set off|lane|hedge\nExample: /router set hedge",
                    )
                    .await;
                    return;
                };
                let mode = match mode_arg {
                    "off" => AdaptiveMode::Off,
                    "lane" => AdaptiveMode::Lane,
                    "hedge" | "race" => AdaptiveMode::Hedge,
                    other => {
                        self.send_reply(&format!("Unknown mode: {other}. Use: off, lane, hedge"))
                            .await;
                        return;
                    }
                };
                router.set_mode(mode);
                self.send_reply(&format!(
                    "Router mode set to `{mode}`. Confirm via /router status."
                ))
                .await;
            }
            "metrics" => {
                self.send_reply(&format_router_metrics(router)).await;
            }
            other => {
                self.send_reply(&format!(
                    "Unknown subcommand: {other}\nUsage: /router [status|set <mode>|metrics]"
                ))
                .await;
            }
        }
    }

    /// `/queue` — view or change the queue mode.
    ///
    /// Usage:
    ///   /queue                          — show current mode
    ///   /queue followup|collect|latest|interrupt
    async fn handle_queue_command(&mut self, args: &[&str]) {
        if args.is_empty() {
            self.send_reply(&format!("Queue mode: {:?}", self.queue_mode))
                .await;
            return;
        }

        let mode = match args[0] {
            "followup" => QueueMode::Followup,
            "collect" => QueueMode::Collect,
            // "steer" stays accepted as the old spelling of `latest` — but the
            // canonical name avoids colliding with `turn/steer`, which INJECTS
            // into the running turn rather than discarding anything.
            "latest" | "steer" => QueueMode::Latest,
            "interrupt" => QueueMode::Interrupt,
            "spec" | "speculative" => QueueMode::Speculative,
            other => {
                self.send_reply(&format!(
                    "Unknown mode: {other}. Use: followup, collect, latest, interrupt, spec"
                ))
                .await;
                return;
            }
        };

        self.queue_mode = mode;
        self.send_reply(&format!("Queue mode set to: {mode:?}"))
            .await;
    }

    /// `/status` — view or configure per-user status layers.
    ///
    /// Usage:
    ///   /status                        — show current config
    ///   /status greeting <text>        — set greeting template
    ///   /status provider on|off        — toggle provider layer
    ///   /status metrics on|off         — toggle metrics layer
    ///   /status words <w1,w2,...>       — set custom status words
    ///   /status add <id> <priority> <text> — add custom layer
    ///   /status remove <id>            — remove custom layer
    ///   /status reset                  — reset to defaults
    async fn handle_status_command(&mut self, args: &[&str]) {
        use crate::status_layers::{CustomLayerDef, LayerPolicy};

        if args.is_empty() {
            let cfg = &self.user_status_config;
            let mut lines = vec![
                "**Status Config**".to_string(),
                format!(
                    "Greeting: {}",
                    cfg.greeting_template.as_deref().unwrap_or("(none)")
                ),
                format!("Provider visible: {}", cfg.provider_visible),
                format!("Metrics visible: {}", cfg.metrics_visible),
                format!("Greeting duration: {}s", cfg.greeting_duration_secs),
            ];
            if let Some(ref words) = cfg.status_words {
                lines.push(format!("Words: {}", words.join(", ")));
            }
            if let Some(ref locale) = cfg.locale {
                lines.push(format!("Locale: {locale}"));
            }
            for custom in &cfg.custom_layers {
                lines.push(format!(
                    "Custom layer `{}` (p={}): {}",
                    custom.id, custom.priority, custom.content
                ));
            }
            self.send_reply(&lines.join("\n")).await;
            return;
        }

        match args[0] {
            "greeting" => {
                if args.len() < 2 {
                    self.send_reply("Usage: /status greeting <text>  (or /status greeting off)")
                        .await;
                    return;
                }
                let text = args[1..].join(" ");
                if text == "off" || text == "none" {
                    self.user_status_config.greeting_template = None;
                    self.send_reply("Greeting disabled.").await;
                } else {
                    self.user_status_config.greeting_template = Some(text.clone());
                    self.send_reply(&format!("Greeting set: {text}")).await;
                }
            }
            "provider" => {
                let on = match args.get(1).copied() {
                    Some("on" | "true" | "1") => true,
                    Some("off" | "false" | "0") => false,
                    _ => {
                        self.send_reply("Usage: /status provider on|off").await;
                        return;
                    }
                };
                self.user_status_config.provider_visible = on;
                self.send_reply(&format!(
                    "Provider layer: {}",
                    if on { "visible" } else { "hidden" }
                ))
                .await;
            }
            "metrics" => {
                let on = match args.get(1).copied() {
                    Some("on" | "true" | "1") => true,
                    Some("off" | "false" | "0") => false,
                    _ => {
                        self.send_reply("Usage: /status metrics on|off").await;
                        return;
                    }
                };
                self.user_status_config.metrics_visible = on;
                self.send_reply(&format!(
                    "Metrics layer: {}",
                    if on { "visible" } else { "hidden" }
                ))
                .await;
            }
            "words" => {
                if args.len() < 2 {
                    self.send_reply("Usage: /status words word1,word2,...")
                        .await;
                    return;
                }
                let words: Vec<String> = args[1..]
                    .join(" ")
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                if words.is_empty() {
                    self.user_status_config.status_words = None;
                    self.send_reply("Status words reset to default.").await;
                } else {
                    let preview = words.join(", ");
                    self.user_status_config.status_words = Some(words);
                    self.send_reply(&format!("Status words: {preview}")).await;
                }
            }
            "add" => {
                // /status add <id> <priority> <text>
                if args.len() < 4 {
                    self.send_reply("Usage: /status add <id> <priority> <text>")
                        .await;
                    return;
                }
                let id = args[1].to_string();
                let priority: u8 = match args[2].parse() {
                    Ok(p) => p,
                    Err(_) => {
                        self.send_reply("Priority must be a number 0-255.").await;
                        return;
                    }
                };
                let content = args[3..].join(" ");
                // Remove existing layer with same ID
                self.user_status_config.custom_layers.retain(|l| l.id != id);
                self.user_status_config.custom_layers.push(CustomLayerDef {
                    id: id.clone(),
                    priority,
                    policy: LayerPolicy::Fixed,
                    content: content.clone(),
                });
                self.send_reply(&format!("Added layer `{id}` (p={priority}): {content}"))
                    .await;
            }
            "remove" => {
                if args.len() < 2 {
                    self.send_reply("Usage: /status remove <id>").await;
                    return;
                }
                let id = args[1];
                let before = self.user_status_config.custom_layers.len();
                self.user_status_config.custom_layers.retain(|l| l.id != id);
                if self.user_status_config.custom_layers.len() < before {
                    self.send_reply(&format!("Removed layer `{id}`.")).await;
                } else {
                    self.send_reply(&format!("No custom layer `{id}` found."))
                        .await;
                }
            }
            "duration" => {
                if let Some(secs) = args.get(1).and_then(|s| s.parse::<u64>().ok()) {
                    self.user_status_config.greeting_duration_secs = secs;
                    self.send_reply(&format!("Greeting duration: {secs}s"))
                        .await;
                } else {
                    self.send_reply("Usage: /status duration <seconds>").await;
                    return;
                }
            }
            "locale" => {
                if let Some(loc) = args.get(1) {
                    if *loc == "auto" || *loc == "off" {
                        self.user_status_config.locale = None;
                        self.send_reply("Locale: auto-detect").await;
                    } else {
                        self.user_status_config.locale = Some(loc.to_string());
                        self.send_reply(&format!("Locale: {loc}")).await;
                    }
                } else {
                    self.send_reply("Usage: /status locale <en|zh|auto>").await;
                    return;
                }
            }
            "reset" => {
                self.user_status_config = UserStatusConfig::default();
                self.send_reply("Status config reset to defaults.").await;
            }
            other => {
                self.send_reply(&format!(
                    "Unknown status subcommand: {other}\n\
                    Usage: /status [greeting|provider|metrics|words|add|remove|duration|locale|reset]"
                )).await;
                return;
            }
        }

        // Persist changes
        let base_key = self.session_key.base_key();
        if let Err(e) = self.user_status_config.save(&self.data_dir, base_key) {
            warn!(error = %e, "failed to save user status config");
        }
    }

    /// `/reset` — reset session state for test isolation.
    ///
    /// Resets queue mode to default (collect) and clears conversation
    /// history for the current session. Does NOT touch the adaptive
    /// router — that's a gateway-level shared resource.
    async fn handle_reset_command(&mut self) {
        // Reset queue mode to default
        self.queue_mode = QueueMode::default();

        // Clear conversation history
        {
            let mut handle = self.session_handle.lock().await;
            if let Err(e) = handle.clear().await {
                warn!(error = %e, "failed to clear session history");
            }
        }

        self.send_reply("Reset: queue=collect, adaptive=off, history cleared.")
            .await;
    }

    /// `/thinking` — toggle display of model reasoning/thinking content.
    ///
    /// Usage:
    ///   /thinking          — show current state
    ///   /thinking on       — show thinking content in responses
    ///   /thinking off      — hide thinking content (default)
    async fn handle_thinking_command(&mut self, args: &[&str]) {
        match args.first().copied() {
            Some("on" | "true" | "1") => {
                self.user_status_config.show_thinking = true;
                self.send_reply("💭 Thinking display: **on** — reasoning content will be shown.")
                    .await;
            }
            Some("off" | "false" | "0") => {
                self.user_status_config.show_thinking = false;
                self.send_reply("💭 Thinking display: **off** — reasoning content will be hidden.")
                    .await;
            }
            None => {
                let state = if self.user_status_config.show_thinking {
                    "on"
                } else {
                    "off"
                };
                self.send_reply(&format!(
                    "💭 Thinking display: **{state}**\n\nUsage: `/thinking on` or `/thinking off`"
                ))
                .await;
            }
            _ => {
                self.send_reply("Usage: `/thinking on|off`").await;
            }
        }
        let base_key = self.session_key.base_key();
        if let Err(e) = self.user_status_config.save(&self.data_dir, base_key) {
            warn!(error = %e, "failed to save user status config");
        }
    }

    /// Send a short reply to the user (for command responses).
    ///
    /// Codex pre-merge review of #748 P1.2: when the reply is to a slash
    /// command (i.e. `try_handle_command` set `current_command_cmid`),
    /// stamp `thread_id` in metadata so `ApiChannel::send` does NOT fall
    /// back to the per-chat sticky map. Without this, queued/overlapping
    /// command A could be emitted with sticky B and land under bubble B.
    async fn send_reply(&self, content: &str) {
        let mut reply_metadata = serde_json::json!({});
        let mut completion_metadata = serde_json::json!({"_completion": true});
        if let Some(cmid) = self.current_command_cmid.as_deref() {
            if !cmid.is_empty() {
                if let serde_json::Value::Object(ref mut m) = reply_metadata {
                    m.insert(
                        "thread_id".to_string(),
                        serde_json::Value::String(cmid.to_string()),
                    );
                }
                if let serde_json::Value::Object(ref mut m) = completion_metadata {
                    m.insert(
                        "thread_id".to_string(),
                        serde_json::Value::String(cmid.to_string()),
                    );
                }
            }
        }

        let _ = self
            .out_tx
            .send(OutboundMessage {
                channel: self.channel.clone(),
                chat_id: self.chat_id.clone(),
                content: content.to_string(),
                reply_to: None,
                media: vec![],
                metadata: reply_metadata,
            })
            .await;

        // Send completion marker so the API channel closes the SSE stream.
        if self.channel == "api" {
            let _ = self
                .out_tx
                .send(OutboundMessage {
                    channel: self.channel.clone(),
                    chat_id: self.chat_id.clone(),
                    content: String::new(),
                    reply_to: None,
                    media: vec![],
                    metadata: completion_metadata,
                })
                .await;
        }
    }

    /// Drain any already-queued messages from the inbox and combine them
    /// with the current message according to the configured queue mode.
    ///
    /// - Followup: return the message as-is (queued messages processed next iteration)
    /// - Collect: batch all queued messages into one combined prompt
    /// - Steer: discard current message, use the newest queued message instead
    /// - Interrupt: same as Steer (cancellation already handled at dispatch level)
    async fn drain_queue(
        &mut self,
        message: InboundMessage,
        image_media: Vec<String>,
        attachment_media: Vec<String>,
        attachment_prompt: Option<String>,
    ) -> (InboundMessage, Vec<String>, Vec<String>, Option<String>) {
        match self.queue_mode {
            QueueMode::Followup | QueueMode::Speculative => {
                (message, image_media, attachment_media, attachment_prompt)
            }
            QueueMode::Collect => {
                let mut combined_content = message.content.clone();
                let mut combined_media = image_media;
                let mut combined_attachment_media = attachment_media;
                let mut combined_attachment_prompt = attachment_prompt;
                let mut count = 0u32;

                // Non-blocking drain of queued inbound messages
                loop {
                    match self.inbox.try_recv() {
                        Ok(ActorMessage::Inbound {
                            message: queued,
                            image_media: queued_media,
                            attachment_media: queued_attachment_media,
                            attachment_prompt: queued_attachment_prompt,
                        }) => {
                            if octos_core::is_abort_trigger(&queued.content) {
                                debug!(session = %self.session_key, "abort in queue, cancelling batch");
                                self.cancelled.store(true, Ordering::Release);
                                break;
                            }
                            count += 1;
                            combined_content
                                .push_str(&format!("\n---\nQueued #{count}: {}", queued.content));
                            combined_media.extend(queued_media);
                            combined_attachment_media.extend(queued_attachment_media);
                            combined_attachment_prompt = merge_attachment_prompt_summaries(
                                combined_attachment_prompt,
                                queued_attachment_prompt,
                            );
                        }
                        Ok(ActorMessage::BackgroundResult {
                            task_label,
                            content,
                            kind,
                            media,
                            originating_thread_id,
                            // C1 step 3: new attribution fields are bound but
                            // not yet consumed here — the explicit terminal
                            // status is available for the completion-review
                            // gate to read instead of the "✗" heuristic.
                            task_id: _,
                            tool_call_id: _,
                            terminal_status: _,
                            ack,
                        }) => {
                            let persisted = self
                                .handle_background_result(
                                    &task_label,
                                    &content,
                                    kind,
                                    media,
                                    originating_thread_id,
                                )
                                .await;
                            if let Some(ack) = ack {
                                let _ = ack.send(persisted);
                            }
                        }
                        Ok(ActorMessage::ApprovalExpired { request_id }) => {
                            self.handle_approval_expired(&request_id).await;
                        }
                        Ok(ActorMessage::TaskStatusChanged { .. }) => {
                            // Ignore in drain — status is pushed via the main loop
                        }
                        Ok(ActorMessage::Cancel) => {
                            self.cancelled.store(true, Ordering::Release);
                            break;
                        }
                        Err(_) => break, // inbox empty
                    }
                }
                let mut msg = message;
                msg.content = combined_content;
                (
                    msg,
                    combined_media,
                    combined_attachment_media,
                    combined_attachment_prompt,
                )
            }
            QueueMode::Latest | QueueMode::Interrupt => {
                // Coalescing delay: give rapid follow-up messages time to arrive
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;

                let mut latest_message = message;
                let mut latest_media = image_media;
                let mut latest_attachment_media = attachment_media;
                let mut latest_attachment_prompt = attachment_prompt;

                // Non-blocking drain: keep only the newest inbound message
                loop {
                    match self.inbox.try_recv() {
                        Ok(ActorMessage::Inbound {
                            message: queued,
                            image_media: queued_media,
                            attachment_media: queued_attachment_media,
                            attachment_prompt: queued_attachment_prompt,
                        }) => {
                            if octos_core::is_abort_trigger(&queued.content) {
                                debug!(session = %self.session_key, "abort in queue, cancelling");
                                self.cancelled.store(true, Ordering::Release);
                                break;
                            }
                            debug!(session = %self.session_key, "steer: replacing with newer message");
                            latest_message = queued;
                            latest_media = queued_media;
                            latest_attachment_media = queued_attachment_media;
                            latest_attachment_prompt = queued_attachment_prompt;
                        }
                        Ok(ActorMessage::BackgroundResult {
                            task_label,
                            content,
                            kind,
                            media,
                            originating_thread_id,
                            // C1 step 3: new attribution fields are bound but
                            // not yet consumed here — the explicit terminal
                            // status is available for the completion-review
                            // gate to read instead of the "✗" heuristic.
                            task_id: _,
                            tool_call_id: _,
                            terminal_status: _,
                            ack,
                        }) => {
                            let persisted = self
                                .handle_background_result(
                                    &task_label,
                                    &content,
                                    kind,
                                    media,
                                    originating_thread_id,
                                )
                                .await;
                            if let Some(ack) = ack {
                                let _ = ack.send(persisted);
                            }
                        }
                        Ok(ActorMessage::ApprovalExpired { request_id }) => {
                            self.handle_approval_expired(&request_id).await;
                        }
                        Ok(ActorMessage::TaskStatusChanged { .. }) => {
                            // Ignore in drain — status is pushed via the main loop
                        }
                        Ok(ActorMessage::Cancel) => {
                            self.cancelled.store(true, Ordering::Release);
                            break;
                        }
                        Err(_) => break,
                    }
                }
                (
                    latest_message,
                    latest_media,
                    latest_attachment_media,
                    latest_attachment_prompt,
                )
            }
        }
    }

    /// Persist an assistant-visible background result and emit the matching
    /// committed session-result event metadata for the web/runtime surfaces.
    ///
    /// M8.10 follow-up (#649): `originating_thread_id` is the
    /// `client_message_id` of the user message that started the background
    /// task. When present it is stamped onto the OutboundMessage metadata
    /// so the api_channel routes the wire-side SSE event under the correct
    /// turn — even when subsequent unrelated user turns have rotated the
    /// per-chat sticky thread_id.
    async fn deliver_background_notification(
        &self,
        content: String,
        media: Vec<String>,
        originating_thread_id: Option<String>,
    ) -> bool {
        let content = finalize_assistant_content(&self.session_key, &self.user_workspace, &content);
        let persisted = persist_assistant_message(
            &self.session_handle,
            Some(&self.context_manager),
            &self.session_key,
            &self.data_dir,
            content.clone(),
            media.clone(),
            originating_thread_id.clone(),
        )
        .await;

        let Some(persisted_message) = persisted else {
            record_result_delivery(
                "background_notification",
                "history_not_persisted",
                "notification",
            );
            warn!(
                session = %self.session_key,
                "skipping background notification fanout because history was not persisted"
            );
            return false;
        };

        let mut metadata = serde_json::json!({
            "topic": self.session_key.topic(),
            "_history_persisted": true,
            "_session_result": {
                "seq": persisted_message.seq,
                "seq_unknown": persisted_message.seq.is_none(),
                "role": "assistant",
                "content": content.clone(),
                "timestamp": persisted_message.timestamp.to_rfc3339(),
                "media": media.clone(),
            }
        });

        // M8.10 follow-up (#649): stamp `thread_id` onto the OutboundMessage
        // metadata so the api_channel resolves it via the explicit-metadata
        // path (NOT the per-chat sticky-map fallback). Without this stamp,
        // a deep_research / spawn_only result that completes after later
        // user turns inherits the WRONG turn's thread_id from the sticky
        // map (cf. live mini3 trace, 2026-04-29). The non-empty guard mirrors
        // `persist_assistant_message`'s — wire and disk agree on what counts
        // as a usable origin id, so a degenerate `Some("")` falls through to
        // the api_channel sticky-map fallback rather than poisoning routing.
        if let Some(tid) = originating_thread_id
            .as_deref()
            .filter(|tid| !tid.is_empty())
        {
            if let Some(obj) = metadata.as_object_mut() {
                obj.insert(
                    "thread_id".to_string(),
                    serde_json::Value::String(tid.to_string()),
                );
                if let Some(sr) = obj
                    .get_mut("_session_result")
                    .and_then(|v| v.as_object_mut())
                {
                    sr.insert(
                        "thread_id".to_string(),
                        serde_json::Value::String(tid.to_string()),
                    );
                }
            }
        }

        let _ = send_outbound_with_timeout(
            &self.session_key,
            &self.out_tx,
            OutboundMessage {
                channel: self.channel.clone(),
                chat_id: self.chat_id.clone(),
                content,
                reply_to: None,
                media,
                metadata,
            },
            "background_notification",
        )
        .await;

        true
    }

    async fn handle_background_result(
        &self,
        task_label: &str,
        content: &str,
        kind: BackgroundResultKind,
        media: Vec<String>,
        originating_thread_id: Option<String>,
    ) -> bool {
        if kind == BackgroundResultKind::Notification {
            self.deliver_background_notification(content.to_string(), media, originating_thread_id)
                .await
        } else {
            let report_message = self
                .prepare_background_report_result(task_label, content)
                .await;
            self.deliver_background_notification(report_message, Vec::new(), originating_thread_id)
                .await
        }
    }

    async fn prepare_background_report_result(&self, task_label: &str, content: &str) -> String {
        const SUMMARY_THRESHOLD: usize = 1000;
        if content.len() > SUMMARY_THRESHOLD {
            // Save full report to memory bank
            let slug = task_label
                .chars()
                .map(|c| {
                    if c.is_alphanumeric() || c == '-' {
                        c
                    } else {
                        '-'
                    }
                })
                .collect::<String>()
                .to_lowercase();
            let slug = slug.trim_matches('-').to_string();

            let mut banked = false;
            // A punctuation/emoji-only task label slugs to "" and would
            // persist as bank/entities/.md — unlisted and unrecallable
            // while the reply claims it was saved (codex round-3 P3).
            if !slug.is_empty()
                && let Some(ref ms) = self.memory_store
            {
                let report_md = format!(
                    "# {task_label}\n\n_Generated: {}_\n\n{content}",
                    chrono::Utc::now().format("%Y-%m-%d %H:%M UTC"),
                );
                match ms.write_entity(&slug, &report_md).await {
                    Err(e) => {
                        warn!(session = %self.session_key, error = %e, "failed to save report to memory bank");
                    }
                    Ok(()) => {
                        banked = true;
                        info!(session = %self.session_key, slug = %slug, len = content.len(), "saved report to memory bank");
                    }
                }
            }

            let preview: String = content.chars().take(300).collect();
            if banked {
                format!(
                    "✅ **{task_label}** completed.\n\n{preview}...\n\n_Full report saved. Ask me to recall it for details._",
                )
            } else {
                // Claiming "saved" after a guarded/failed write sends a
                // later recall to nothing (codex round-2 P2).
                format!(
                    "✅ **{task_label}** completed.\n\n{preview}...\n\n_Report could NOT be saved to the memory bank; this preview is all that was kept._",
                )
            }
        } else {
            format!("✅ **{task_label}** completed.\n\n{content}")
        }
    }

    /// Copy media files from their original location (e.g. profile media_dir)
    /// into the agent's sandboxed `user_workspace` so that `read_file` and
    /// other cwd-bound tools can access them.  Returns the updated paths.
    /// Drop any staged upload in `media` NOT owned by this actor's tenant.
    ///
    /// #1377 codex P1.1: this runs on the RAW merged media set (image +
    /// attachment) the moment a turn is assembled — BEFORE vision encoding,
    /// ASR transcription, or the workspace copy — because a foreign image
    /// handle is read directly by the vision encoder and audio is transcribed
    /// before `copy_media_to_workspace`. Non-upload entries (workspace /
    /// external paths, which `resolve_upload_reference` returns `None` for)
    /// are kept unchanged. Solo sessions (`tenant_id == None`) keep everything.
    fn drop_foreign_uploads(&self, media: Vec<String>) -> Vec<String> {
        media
            .into_iter()
            .filter(|entry| {
                match octos_bus::file_handle::resolve_upload_reference(entry) {
                    Some(resolved) => {
                        let owned = octos_bus::file_handle::upload_owned_by_tenant(
                            &resolved,
                            self.tenant_id.as_deref(),
                        );
                        if !owned {
                            warn!(
                                session = %self.session_key,
                                "dropping cross-tenant upload from inbound media \
                                 (staged file not owned by this tenant)",
                            );
                        }
                        owned
                    }
                    None => true, // not a staged upload — keep (workspace / external)
                }
            })
            .collect()
    }

    fn copy_media_to_workspace(&self, media: Vec<String>) -> Vec<String> {
        media
            .into_iter()
            .filter_map(|path| {
                // #1377 tenant isolation (gateway/actor analog of the serve
                // `materialize_turn_uploads` ownership check): a media entry may
                // reference a STAGED upload (`up/` handle or upload-tmpdir path).
                // Resolve it and, in a multi-tenant session, DROP any upload
                // owned by ANOTHER tenant before copying it into this session's
                // workspace — otherwise a pasted foreign handle would copy
                // another tenant's file in. Non-upload entries (workspace /
                // external paths) resolve to `None` and are kept unchanged.
                let resolved = match octos_bus::file_handle::resolve_upload_reference(&path) {
                    Some(candidate) => {
                        if !octos_bus::file_handle::upload_owned_by_tenant(
                            &candidate,
                            self.tenant_id.as_deref(),
                        ) {
                            warn!(
                                session = %self.session_key,
                                "dropping cross-tenant upload from media set \
                                 (staged file not owned by this tenant)",
                            );
                            return None;
                        }
                        candidate.to_string_lossy().into_owned()
                    }
                    None => path.clone(),
                };
                let src = std::path::Path::new(&resolved);
                if !src.exists() {
                    return Some(resolved);
                }
                let Some(filename) = src.file_name() else {
                    return Some(resolved);
                };
                let dest = self.user_workspace.join(filename);
                match std::fs::copy(src, &dest) {
                    Ok(_) => {
                        debug!(
                            session = %self.session_key,
                            src = %src.display(),
                            dest = %dest.display(),
                            "copied media file to workspace"
                        );
                        Some(dest.to_string_lossy().into_owned())
                    }
                    Err(e) => {
                        warn!(
                            session = %self.session_key,
                            src = %src.display(),
                            error = %e,
                            "failed to copy media to workspace, using original path"
                        );
                        Some(resolved)
                    }
                }
            })
            .collect()
    }

    fn build_turn_attachment_context(
        &self,
        attachment_media: Vec<String>,
        attachment_prompt: Option<String>,
        live_video: bool,
    ) -> TurnAttachmentContext {
        let mut audio_attachment_paths = Vec::new();
        let mut file_attachment_paths = Vec::new();
        for path in &attachment_media {
            if octos_bus::media::is_audio(path) {
                audio_attachment_paths.push(path.clone());
            } else {
                file_attachment_paths.push(path.clone());
            }
        }

        TurnAttachmentContext {
            attachment_paths: attachment_media,
            audio_attachment_paths,
            file_attachment_paths,
            prompt_summary: attachment_prompt,
            live_video,
        }
    }

    /// Whether this turn is an explicit live video call — the client signals it
    /// by setting `metadata.live_video = true` on the inbound (e.g. a turn/start
    /// from a video-call surface). Defaults false; never inferred from
    /// attachment types (a voice note + uploaded image is not a camera frame).
    fn inbound_live_video(inbound: &octos_core::InboundMessage) -> bool {
        inbound
            .metadata
            .get("live_video")
            .and_then(|value| value.as_bool())
            .unwrap_or(false)
    }

    fn persisted_user_content(
        inbound: &InboundMessage,
        image_media: &[String],
        attachment_media: &[String],
    ) -> String {
        if inbound.content.is_empty() && !image_media.is_empty() {
            "[User sent an image]".to_string()
        } else if inbound.content.is_empty() && !attachment_media.is_empty() {
            "[User sent attachments]".to_string()
        } else {
            inbound.content.clone()
        }
    }

    fn forced_background_workflow_for_turn(
        &self,
        inbound: &InboundMessage,
        image_media: &[String],
        attachment_media: &[String],
    ) -> Option<WorkflowInstance> {
        if !forced_workflow_detection_allowed(inbound, &self.channel, image_media, attachment_media)
        {
            return None;
        }
        WorkflowKind::detect_forced_background(&inbound.content).map(WorkflowKind::build)
    }

    async fn maybe_start_forced_background_workflow(
        &self,
        inbound: &InboundMessage,
        image_media: &[String],
        attachment_media: &[String],
        attachment_prompt: Option<&str>,
        persisted_user_content: &str,
        reply_to: Option<String>,
    ) -> bool {
        let Some(workflow) =
            self.forced_background_workflow_for_turn(inbound, image_media, attachment_media)
        else {
            return false;
        };

        let mut task = inbound.content.clone();
        if let Some(prompt) = attachment_prompt.filter(|value| !value.trim().is_empty()) {
            task.push_str("\n\nAttachment context:\n");
            task.push_str(prompt);
        }

        let workflow_label = workflow.label.clone();
        let workflow_ack = workflow.ack_message.clone();
        let args = serde_json::json!({
            "task": task,
            "label": workflow_label,
            "mode": "background",
            "allowed_tools": workflow.allowed_tools.clone(),
            "additional_instructions": workflow.additional_instructions.clone(),
            "workflow": workflow.clone(),
        });

        let tool_registry = self.agent.tool_registry();
        let spawn_result = match tool_registry.execute("spawn", &args).await {
            Ok(result) if result.success => result,
            Ok(result) => {
                warn!(
                    session = %self.session_key,
                    workflow = %workflow.label,
                    error = %result.output,
                    "forced background spawn returned failure"
                );
                return false;
            }
            Err(error) => {
                warn!(
                    session = %self.session_key,
                    workflow = %workflow.label,
                    error = %error,
                    "forced background spawn failed"
                );
                return false;
            }
        };

        let client_message_id = inbound_client_message_id(inbound);
        // PR A: when the inbound carries a cmid, build the user message via
        // the typed constructor — `user_with_cmid` requires the
        // `ClientMessageId` argument so the cmid cannot be silently dropped.
        // `thread_id` stays `None` here because `add_message_with_seq` runs
        // its own derivation; PR-F will migrate that derivation onto the
        // typed setters.
        let user_msg = match client_message_id.as_deref() {
            Some(cmid) if !cmid.is_empty() => Message::user_with_cmid(
                persisted_user_content.to_string(),
                octos_core::ClientMessageId::new(cmid),
            ),
            _ => Message::user(persisted_user_content.to_string()),
        };
        let user_msg_timestamp = user_msg.timestamp;
        let user_seq = {
            let mut handle = self.session_handle.lock().await;
            let session = handle.get_or_create();
            if session.summary.is_none() && !persisted_user_content.trim().is_empty() {
                session.summary = Some(persisted_user_content.chars().take(100).collect());
            }
            match handle.add_message_with_seq(user_msg.clone()).await {
                Ok(seq) => {
                    let committed = committed_message_or_fallback(&handle, seq, &user_msg);
                    record_context_manager_message(
                        &self.context_manager,
                        &self.session_key,
                        &self.data_dir,
                        &committed,
                        seq,
                    );
                    Some(seq)
                }
                Err(error) => {
                    warn!(session = %self.session_key, error = %error, "failed to persist user message for forced background workflow");
                    None
                }
            }
        };

        // Restore the forced-background user-message session_result emission
        // dropped by 14ac3f3a. Same reasoning as the overflow path: the web
        // client needs a routing signal so the workflow's spawn_only progress
        // events bind to this user message's bubble, not a stale primary.
        // See #616.
        if let Some(seq) = user_seq {
            let mut session_result = serde_json::json!({
                "seq": seq,
                "role": "user",
                "content": persisted_user_content.to_string(),
                "timestamp": user_msg_timestamp.to_rfc3339(),
                "media": Vec::<String>::new(),
            });
            if let Some(cmid) = client_message_id.as_deref() {
                session_result.as_object_mut().expect("json object").insert(
                    "client_message_id".to_string(),
                    serde_json::Value::String(cmid.to_string()),
                );
            }
            let mut metadata_obj = serde_json::Map::new();
            if let Some(topic) = self.session_key.topic() {
                metadata_obj.insert(
                    "topic".to_string(),
                    serde_json::Value::String(topic.to_string()),
                );
            }
            metadata_obj.insert(
                "_history_persisted".to_string(),
                serde_json::Value::Bool(true),
            );
            metadata_obj.insert("_session_result".to_string(), session_result);
            // M8.10 PR #2: tag the user-message session_result emission with
            // thread_id so the API channel can stamp it on subsequent
            // wire events for this turn.
            if let Some(cmid) = client_message_id.as_deref() {
                metadata_obj.insert(
                    "thread_id".to_string(),
                    serde_json::Value::String(cmid.to_string()),
                );
            }

            let _ = send_outbound_with_timeout(
                &self.session_key,
                &self.out_tx,
                OutboundMessage {
                    channel: self.channel.clone(),
                    chat_id: self.chat_id.clone(),
                    content: String::new(),
                    reply_to: None,
                    media: vec![],
                    metadata: serde_json::Value::Object(metadata_obj),
                },
                "user_message_session_result_forced_background",
            )
            .await;
        }
        let ack_content = workflow_ack;
        let persisted = persist_assistant_message(
            &self.session_handle,
            Some(&self.context_manager),
            &self.session_key,
            &self.data_dir,
            ack_content.clone(),
            vec![],
            client_message_id.clone(),
        )
        .await;

        // M8.10 PR #2: tag the forced-background ack and the trailing
        // _completion with the user's cmid so the SSE events the API
        // channel emits carry thread_id back to the web client. Same
        // events as the speculative path — just a different thread.
        let mut ack_metadata = serde_json::json!({
            "_history_persisted": persisted,
            "spawn_output": spawn_result.output,
        });
        if let Some(ref tid) = client_message_id {
            if let Some(map) = ack_metadata.as_object_mut() {
                map.insert(
                    "thread_id".to_string(),
                    serde_json::Value::String(tid.clone()),
                );
            }
        }
        let _ = self
            .out_tx
            .send(OutboundMessage {
                channel: self.channel.clone(),
                chat_id: self.chat_id.clone(),
                content: ack_content,
                reply_to,
                media: vec![],
                metadata: ack_metadata,
            })
            .await;

        if self.channel == "api" {
            let bg_tasks = tool_registry
                .supervisor()
                .get_tasks_for_session(&self.session_key.to_string())
                .into_iter()
                .filter(|task| task.status.is_active())
                .map(|task| sanitize_task_for_response(&self.data_dir, &task))
                .collect::<Vec<_>>();

            let mut completion_metadata = serde_json::json!({
                "_completion": true,
                "has_bg_tasks": !bg_tasks.is_empty(),
                "bg_tasks": bg_tasks,
            });
            if let Some(ref tid) = client_message_id {
                if let Some(map) = completion_metadata.as_object_mut() {
                    map.insert(
                        "thread_id".to_string(),
                        serde_json::Value::String(tid.clone()),
                    );
                }
            }
            let _ = self
                .out_tx
                .send(OutboundMessage {
                    channel: self.channel.clone(),
                    chat_id: self.chat_id.clone(),
                    content: String::new(),
                    reply_to: None,
                    media: vec![],
                    metadata: completion_metadata,
                })
                .await;
        }

        self.emit_turn_end_hook(persisted_user_content).await;

        true
    }

    /// Speculative processing: runs the LLM call but monitors the inbox.
    /// If the call exceeds 2× responsiveness baseline and a new user message
    /// arrives, the new message gets a quick LLM response via the adaptive
    /// router (no tools, lightweight) while the original call continues.
    /// Both results are delivered to the user.
    /// #2605 (UPCR-2026-035 "Durable host session tool list"): narrow the
    /// actor's shared registry to the host's durable, exact kernel tool list
    /// for this session, re-read at every turn start so a change applies from
    /// the next turn. No list: the roster stays as the profile policy built
    /// it; an unreadable list keeps no tools (fail closed). It never widens.
    fn apply_host_session_tool_list(&self) {
        let allowed = crate::peers::session_tool_list::read_session_tool_list(
            &self.data_dir,
            &self.session_key,
        )
        .allowed();
        self.agent
            .tool_registry()
            .set_host_tool_allowlist(allowed.as_deref());
    }

    async fn admit_turn_incarnation(&mut self, inbound: &InboundMessage) -> bool {
        let data_dir = self.data_dir.clone();
        let key = self.session_key.clone();
        let tenant = self.tenant_id.clone();
        let selection = tokio::task::spawn_blocking(move || {
            gateway_session_permissions(&data_dir, tenant.as_deref(), &key)
        })
        .await;
        let checked = match selection {
            Ok(Ok(current)) if current == self.gateway_permissions => {
                self.session_handle.lock().await.check_incarnation().await
            }
            _ => {
                self.permission_binding_stale = true;
                Err(eyre::eyre!("session permissions changed or unavailable"))
            }
        };
        let Err(error) = checked else {
            return true;
        };
        warn!(session = %self.session_key, %error, "cannot start queued session turn");
        let message = format!("Session could not start: {error:#}. Please retry.");
        // A follow-up rejected during an active turn shares the primary SSE
        // sender. Actor-rebuild completions release only the requesting thread.
        let error_code = if self.permission_binding_stale {
            "session_actor_starting"
        } else {
            "session_unavailable"
        };
        // Use the existing error completion, without persisting a synthetic
        // model reply or keeping a failed admission's SSE sender alive.
        let metadata = serde_json::json!({
            "_completion": self.channel == "api",
            "thread_id": inbound_client_message_id(inbound),
            "outcome": "incomplete", "truncated": true,
            "error_code": error_code, "error": message, "retryable": true,
            "_history_persisted": false,
        });
        if let Err(send_error) = self
            .out_tx
            .send(OutboundMessage {
                channel: self.channel.clone(),
                chat_id: self.chat_id.clone(),
                content: if self.channel == "api" {
                    String::new()
                } else {
                    message
                },
                reply_to: inbound.message_id.clone(),
                media: vec![],
                metadata,
            })
            .await
        {
            warn!(session = %self.session_key, %send_error, "could not deliver session admission error");
        }
        false
    }

    async fn process_inbound_speculative(
        &mut self,
        inbound: InboundMessage,
        image_media: Vec<String>,
        attachment_media: Vec<String>,
        attachment_prompt: Option<String>,
    ) {
        // #2605: every turn follows the host's durable kernel tool list.
        self.apply_host_session_tool_list();
        // Reset overflow cancellation from any prior command handling (#21).
        self.overflow_cancelled.store(false, Ordering::Release);

        // Capture the platform message ID for reply threading
        let inbound_message_id = inbound.message_id.clone();

        let patience = self
            .responsiveness
            .baseline()
            .map(|b| (b * 2).max(Duration::from_secs(10)))
            .unwrap_or(Duration::from_secs(30));
        debug!(
            session = %self.session_key,
            patience_ms = patience.as_millis(),
            baseline_ms = ?self.responsiveness.baseline().map(|b| b.as_millis()),
            samples = self.responsiveness.sample_count(),
            "speculative: entering concurrent processing"
        );

        let persisted_user_content =
            Self::persisted_user_content(&inbound, &image_media, &attachment_media);
        let is_master_continuation = inbound_is_master_continuation(&inbound);
        let status_prompt = if is_master_continuation {
            "supervised agent continuation"
        } else {
            inbound.content.as_str()
        };

        // ── Setup (needs &mut self briefly for permit + reporter) ────────

        let _permit = match self.semaphore.clone().acquire_owned().await {
            Ok(p) => p,
            Err(_) => return,
        };
        if !self.admit_turn_incarnation(&inbound).await {
            return;
        }

        if self
            .maybe_start_forced_background_workflow(
                &inbound,
                &image_media,
                &attachment_media,
                attachment_prompt.as_deref(),
                &persisted_user_content,
                inbound_message_id.clone(),
            )
            .await
        {
            self.cancelled.store(false, Ordering::Release);
            return;
        }

        // M16-D2: capture ContextManager-derived prompt history before
        // persisting this turn's user message, because the agent appends the
        // current user message internally.
        // #2135 round-3 P1: resolve a lazily-probed context window before
        // the ContextManager threshold below reads it — a resumed gateway
        // session must not PERSIST a compaction sized by the stale catalog
        // value. Immediate no-op for non-probing providers, once resolved.
        self.agent.llm_provider().ensure_ready().await;
        let history_for_agent: Vec<Message> =
            self.context_history_for_agent("pre_turn_speculative");

        // Save the primary user message to session history BEFORE spawning
        // so overflow reads see it in context (chronological ordering).
        // Persist BOTH image_media and attachment_media so future turns can
        // re-reference uploaded audio/files. Without this, attachments only
        // survived as TurnAttachmentContext for the current turn.
        let client_message_id = inbound_client_message_id(&inbound);
        let persisted_user_content_for_event = persisted_user_content.clone();
        let user_media_for_event = image_media.clone();
        let mut user_msg_timestamp = None;
        let user_seq = if is_master_continuation {
            debug!(
                session = %self.session_key,
                "skipping durable user-row persist for internal master continuation"
            );
            None
        } else {
            // PR A: typed constructor for the cmid-bearing path; legacy
            // `Message::user` for the rare cmid-less path. See sibling site
            // around line 3961 for the rationale.
            let mut user_msg = match client_message_id.as_deref() {
                Some(cmid) if !cmid.is_empty() => Message::user_with_cmid(
                    persisted_user_content,
                    octos_core::ClientMessageId::new(cmid),
                ),
                _ => Message::user(persisted_user_content),
            };
            user_msg.media = image_media
                .iter()
                .chain(attachment_media.iter())
                .cloned()
                .collect();
            user_msg_timestamp = Some(user_msg.timestamp);
            let mut handle = self.session_handle.lock().await;
            // Auto-generate summary from first user message
            {
                let session = handle.get_or_create();
                if session.summary.is_none() && !inbound.content.trim().is_empty() {
                    let summary: String = inbound.content.chars().take(100).collect();
                    session.summary = Some(summary);
                }
            }
            match handle.add_message_with_seq(user_msg.clone()).await {
                Ok(seq) => {
                    let committed = committed_message_or_fallback(&handle, seq, &user_msg);
                    record_context_manager_message(
                        &self.context_manager,
                        &self.session_key,
                        &self.data_dir,
                        &committed,
                        seq,
                    );
                    Some(seq)
                }
                Err(error) => {
                    warn!(session = %self.session_key, error = %error, "failed to persist speculative user message");
                    None
                }
            }
        };

        // The web client sorts by Message.timestamp (timestamp-primary
        // comparator) so optimistic bubbles slot in chronological order
        // without needing a server seq round-trip. Seq is still captured for
        // ledger integrity.
        let _ = user_seq;
        let _ = user_msg_timestamp;
        let _ = persisted_user_content_for_event;
        let _ = user_media_for_event;

        // Token tracker for status indicator
        let token_tracker = Arc::new(TokenTracker::new());

        // Matrix app-reply hook: tools tagged "app_reply" produce GPU cards
        // that replace the agent's text reply on capable clients. When any
        // such tool is registered AND we're on matrix, suppress the persistent
        // status message and final streamed text after an app-reply succeeds.
        let app_reply_tools: Arc<HashSet<String>> = Arc::new(
            self.agent
                .tool_registry()
                .names_with_tag("app_reply")
                .into_iter()
                .collect(),
        );
        let channel_is_matrix = self
            .status_indicator
            .as_ref()
            .map(|si| si.channel().name() == "matrix")
            .unwrap_or(false);
        let persist_visible_status = !channel_is_matrix || app_reply_tools.is_empty();

        // Start status indicator
        let status_handle = self.status_indicator.as_ref().map(|si| {
            let voice_transcript = inbound
                .metadata
                .get("voice_transcript")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            // PR F (M8.10) — codex review P1 #1: bind the originating
            // turn's `client_message_id` to the status composer so its
            // `edit_message_bound` calls and initial `send_with_id`
            // metadata route to THIS turn's bubble, even when sticky
            // has rotated under rapid-fire concurrent writes.
            si.start_with_thread(
                self.chat_id.clone(),
                status_prompt,
                Arc::clone(&token_tracker),
                voice_transcript,
                &self.user_status_config,
                self.sender_user_id.clone(),
                client_message_id.clone(),
                persist_visible_status,
            )
        });

        // Set up progressive streaming reporter.
        //
        // M8.10 PR #2: bind the user message's `client_message_id` to the
        // reporter so every emitted SSE payload (token, tool_start, ...)
        // carries `thread_id`. Speculative overflow + forced-background paths
        // construct their own reporter with their own cmid below — the same
        // event types flow through, just tagged with a different thread_id.
        let (stream_tx, stream_rx) = crate::stream_reporter::stream_event_channel();
        let reporter = Arc::new(
            crate::stream_reporter::ChannelStreamReporter::new(
                stream_tx
                    .clone()
                    .with_cancel_flag(Arc::clone(&self.cancelled)),
            )
            .with_thread_id(client_message_id.clone()),
        );
        self.agent.set_reporter(reporter);

        // Wire adaptive router status callback to forward through the stream channel.
        // This lets failover events inside chat_stream() surface as LlmStatus messages.
        if let Some(ref router) = self.adaptive_router {
            let status_tx = stream_tx.clone();
            router.set_status_callback(Some(Arc::new(move |message: String| {
                status_tx.send_noncritical(
                    crate::stream_reporter::StreamProgressEvent::LlmStatus { message },
                );
            })));
        }

        // Drop the original stream_tx — the reporter and callback each hold their
        // own clones.  If we keep this alive, the stream forwarder will never see
        // channel-closed and the await at the end of this function deadlocks.
        drop(stream_tx);

        // Set provider layer on the status composer
        if let Some(ref handle) = status_handle {
            handle.set_provider(self.agent.provider_name(), self.agent.model_id());
        }

        // Spawn stream forwarder task (only for channels that support editing)
        let stream_forwarder = if let Some(ref si) = self.status_indicator {
            let channel = Arc::clone(si.channel());
            if channel.supports_edit() {
                let cancel_status = status_handle.as_ref().map(|h| Arc::clone(&h.cancelled));
                let status_msg_id = status_handle.as_ref().map(|h| Arc::clone(&h.status_msg_id));
                let op_updater = status_handle.as_ref().map(|h| h.operation_updater());
                Some(crate::stream_reporter::spawn_stream_forwarder(
                    stream_rx,
                    channel,
                    self.chat_id.clone(),
                    cancel_status,
                    status_msg_id,
                    Arc::clone(&self.active_sessions),
                    self.session_key.clone(),
                    self.sender_user_id.clone(),
                    op_updater,
                    // #649 follow-up (rapid-fire): forward THIS turn's
                    // cmid so the forwarder stamps every `send_with_id` /
                    // `edit_message` outbound with it. Concurrent overflow
                    // turns each get their OWN forwarder + their OWN
                    // cmid — under rapid-fire 5 turns that prevents the
                    // shared sticky map from collapsing them onto one
                    // bubble.
                    client_message_id.clone(),
                    Arc::clone(&app_reply_tools),
                ))
            } else {
                drop(stream_rx);
                None
            }
        } else {
            drop(stream_rx);
            None
        };

        // ── Spawn agent call as a separate task (Arc<Agent>, no &mut self) ──

        let agent = Arc::clone(&self.agent);
        let content = inbound.content.clone();
        let media = image_media;
        let attachments = self.build_turn_attachment_context(
            attachment_media,
            attachment_prompt,
            Self::inbound_live_video(&inbound),
        );
        let tracker = Arc::clone(&token_tracker);
        let session_timeout = self.session_timeout;
        // Wave-4 B3.4 — stamp session_id / turn_id into the task-local
        // `RouterContext` so AdaptiveRouter::publish_failover attributes
        // every emitted FailoverEvent to this session. The forwarder
        // task filters strictly on `originating_session_id`, so without
        // this stamp the gateway's failover surfacing would never fire.
        let router_session_id = self.session_key.to_string();
        let router_turn_id = client_message_id.clone();
        // RFC-3 (#1292): resolve the session's topic to a capability
        // lane (slides/code/research/etc. → InstructionStrong /
        // CodeCapable / etc.) and pass it to the AdaptiveRouter via
        // `with_lane_context`. The WS turn path in `ui_protocol.rs`
        // does the same — both paths must stay in lockstep so
        // model selection is identical whether a session is opened
        // through gateway or web. Pre-RFC-3 behavior persists for
        // profiles without `lane_routing` config (built-in defaults
        // resolve unknown prefixes to General, which is a no-op).
        let lane_ctx =
            octos_llm::LaneContext::for_topic(self.session_key.topic(), self.lane_routing.as_ref());

        // Snapshot for overflow tasks: conversation context BEFORE the
        // primary task, EXCLUDING the primary user message.  Overflow needs
        // identity, preferences, and prior exchanges, but must NOT see the
        // primary question — otherwise the LLM re-answers it alongside the
        // overflow question.  Same base as history_for_agent (primary user
        // message stripped).
        let overflow_history = history_for_agent.clone();

        let mut agent_task = tokio::spawn(async move {
            let start = Instant::now();
            // RFC-3 (#1292): innermost task-local is the lane scope so
            // each agent-loop iteration's chat() call sees both the
            // lane filter and the failover-routing context.
            let result = octos_llm::with_router_context(
                octos_llm::RouterContext {
                    session_id: Some(router_session_id),
                    turn_id: router_turn_id,
                },
                octos_llm::with_lane_context(
                    lane_ctx,
                    tokio::time::timeout(
                        session_timeout,
                        agent.process_message_tracked_with_attachments(
                            &content,
                            &history_for_agent,
                            media,
                            attachments,
                            std::sync::Arc::clone(&tracker),
                        ),
                    ),
                ),
            )
            .await;
            eprintln!(
                "[DEBUG] agent_task finished in {}ms, ok={}",
                start.elapsed().as_millis(),
                result.is_ok()
            );
            (result, start.elapsed())
        });

        // ── Select loop: poll inbox while agent runs ────────────────────

        let started = Instant::now();
        let mut overflow_served = false;
        let mut overflow_commands: Vec<InboundMessage> = Vec::new();
        // Phase 4: expiry wake-ups that arrive while the agent turn is
        // running are buffered and processed once the turn completes.
        let mut expired_approval_requests: Vec<String> = Vec::new();

        let (agent_result, llm_latency) = loop {
            tokio::select! {
                // Agent task completed
                join_result = &mut agent_task => {
                    match join_result {
                        Ok(pair) => break pair,
                        Err(e) => {
                            warn!(session = %self.session_key, error = %e, "agent task panicked");
                            self.send_reply("Internal error during processing.").await;
                            // Do NOT set `cancelled` here: the panicked task
                            // WAS the producer, and any straggler send is
                            // released by the forwarder abort → receiver close.
                            // Setting the flag would also break the actor loop
                            // (this arm returns before the per-turn reset),
                            // silently turning a recoverable panic into actor
                            // teardown — a behavior change main never had.
                            if let Some(ref handle) = stream_forwarder {
                                handle.abort();
                            }
                            // Clean up reporter + status + callback
                            self.agent.set_reporter(Arc::new(octos_agent::SilentReporter));
                            if let Some(ref router) = self.adaptive_router {
                                router.set_status_callback(None);
                            }
                            if let Some(handle) = status_handle {
                                handle.stop().await;
                            }
                            return;
                        }
                    }
                }
                // New message arrived in inbox
                msg = self.inbox.recv() => {
                    match msg {
                        Some(ActorMessage::Inbound {
                            message,
                            image_media: _,
                            attachment_media: _,
                            attachment_prompt: _,
                        }) => {
                            if octos_core::is_abort_trigger(&message.content) {
                                self.cancelled.store(true, Ordering::Release);
                                self.send_reply(octos_core::abort_response(&message.content)).await;
                                continue;
                            }
                            // Check if this is a slash command — handle inline
                            // instead of spawning an overflow agent.
                            if message.content.trim().starts_with('/') {
                                overflow_commands.push(message);
                                continue;
                            }
                            if !self.admit_turn_incarnation(&message).await {
                                continue;
                            }
                            let elapsed = started.elapsed();

                            if self.queue_mode == QueueMode::Interrupt {
                                // Interrupt mode: abort the primary agent task
                                // so the new message can be processed immediately.
                                info!(
                                    session = %self.session_key,
                                    elapsed_ms = elapsed.as_millis(),
                                    "interrupt: aborting primary task for new message"
                                );
                                // Set the flag BEFORE the aborts: abort cannot
                                // reach code parked inside block_in_place, so
                                // the flag stops the agent loop at its next
                                // check; the forwarder abort closes the receiver
                                // and releases any blocked reliable send.
                                self.cancelled.store(true, Ordering::Release);
                                agent_task.abort();
                                if let Some(ref handle) = stream_forwarder {
                                    handle.abort();
                                }

                                // Process the interrupting message as overflow
                                // (same as speculative, but the primary is now dead)
                                self.serve_overflow(&message, &overflow_history);
                                overflow_served = true;
                                continue;
                            }

                            info!(
                                session = %self.session_key,
                                elapsed_ms = elapsed.as_millis(),
                                patience_ms = patience.as_millis(),
                                "speculative: serving overflow message"
                            );
                            // Always spawn — the user sent a new message while
                            // the primary is running, so it needs processing.
                            self.serve_overflow(&message, &overflow_history);
                            overflow_served = true;
                        }
                        Some(ActorMessage::BackgroundResult {
                            task_label,
                            content,
                            kind,
                            media,
                            originating_thread_id,
                            // C1 step 3: new attribution fields are bound but
                            // not yet consumed here — the explicit terminal
                            // status is available for the completion-review
                            // gate to read instead of the "✗" heuristic.
                            task_id: _,
                            tool_call_id: _,
                            terminal_status: _,
                            ack,
                        }) => {
                            let persisted = self
                                .handle_background_result(
                                    &task_label,
                                    &content,
                                    kind,
                                    media,
                                    originating_thread_id,
                                )
                                .await;
                            if let Some(ack) = ack {
                                let _ = ack.send(persisted);
                            }
                        }
                        Some(ActorMessage::ApprovalExpired { request_id }) => {
                            expired_approval_requests.push(request_id);
                        }
                        Some(ActorMessage::TaskStatusChanged { task_json }) => {
                            let _ = self.out_tx.send(octos_core::OutboundMessage {
                                channel: self.channel.clone(),
                                chat_id: self.chat_id.clone(),
                                content: String::new(),
                                reply_to: None,
                                media: vec![],
                                metadata: serde_json::json!({
                                    "topic": self.session_key.topic(),
                                    "_task_status": task_json
                                }),
                            }).await;
                        }
                        Some(ActorMessage::Cancel) => {
                            self.cancelled.store(true, Ordering::Release);
                            if let Some(ref handle) = stream_forwarder {
                                handle.abort();
                            }
                        }
                        None => {
                            // All senders dropped — actor shutting down. Set the
                            // cancel flag FIRST so the agent loop stops at its
                            // next check (abort alone cannot reach code parked
                            // inside block_in_place); the forwarder abort closes
                            // the receiver and releases any blocked reliable send.
                            self.cancelled.store(true, Ordering::Release);
                            agent_task.abort();
                            if let Some(ref handle) = stream_forwarder {
                                handle.abort();
                            }
                            self.agent.set_reporter(Arc::new(octos_agent::SilentReporter));
                            if let Some(ref router) = self.adaptive_router {
                                router.set_status_callback(None);
                            }
                            if let Some(handle) = status_handle {
                                handle.stop().await;
                            }
                            return;
                        }
                    }
                }
            }
        };

        // ── Post-processing (back to &mut self) ────────────────────────
        let agent_result = agent_result.map(ConversationOutcome::from_result);
        let incomplete = agent_result
            .as_ref()
            .is_ok_and(ConversationOutcome::is_incomplete);

        // Drop the semaphore permit before &mut self operations below.
        drop(_permit);

        // Review A F-015: flush the cross-turn persistent retry-bucket state
        // to its JSON sidecar so the next `process_message` call on this
        // session sees the accumulated buckets. The in-memory `Arc<Mutex<..>>`
        // has already been mutated by the agent loop's guard; we just need
        // to persist it before the next turn loads. Best-effort: if the
        // sidecar write fails we log and carry on.
        if let Some(ref retry_path) = self.retry_state_path {
            let snapshot = self
                .persistent_retry_state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            save_retry_state(retry_path, &snapshot);
        }

        // Handle any slash commands that arrived during the select loop.
        // We deferred them to avoid &mut self borrow conflicts in tokio::select!.
        for cmd_msg in &overflow_commands {
            self.try_handle_command(cmd_msg).await;
        }
        // If any deferred commands were processed, cancel in-flight overflow
        // tasks so their responses don't preempt command replies (#21).
        for request_id in expired_approval_requests.drain(..) {
            self.handle_approval_expired(&request_id).await;
        }

        if !overflow_commands.is_empty() {
            self.overflow_cancelled.store(true, Ordering::Release);
        }

        // Feed latency to the gateway-local observer + (when present)
        // the AdaptiveRouter's per-session state machine. The gateway
        // owns the queue_mode flip + "⚡" chat notification (preserves
        // legacy behavior on single-provider profiles where there is no
        // router to flip). The router (when present) owns the global
        // AdaptiveMode flip, decoupled from the gateway-only UX so
        // `octos serve`'s `run_standalone_turn` benefits from the same
        // signal.
        self.responsiveness.record(llm_latency);
        if let Some(ref router) = self.adaptive_router {
            let session_id = self.session_key.to_string();
            router.record_turn_latency(&session_id, llm_latency);
        }
        if self.responsiveness.should_activate() {
            warn!(
                session = %self.session_key,
                baseline_ms = ?self.responsiveness.baseline().map(|b| b.as_millis()),
                latency_ms = llm_latency.as_millis(),
                consecutive_slow = self.responsiveness.consecutive_slow_count(),
                "sustained latency degradation detected, activating auto-protection"
            );
            self.responsiveness.set_active(true);
            self.queue_mode = QueueMode::Speculative;
            if self.adaptive_router.is_some() {
                let _ = self.out_tx.send(OutboundMessage {
                    channel: self.channel.clone(),
                    chat_id: self.chat_id.clone(),
                    content: "⚡ Detected slow responses. Enabling hedge racing + speculative queue — you won't be blocked.".to_string(),
                    reply_to: None,
                    media: vec![],
                    metadata: serde_json::json!({}),
                }).await;
            }
        } else if self.responsiveness.should_deactivate() {
            info!(session = %self.session_key, "provider recovered, reverting to normal mode");
            self.responsiveness.set_active(false);
            self.queue_mode = QueueMode::Followup;
        }

        // Reset reporter to silent (drops stream_tx → forwarder finishes)
        self.agent
            .set_reporter(Arc::new(octos_agent::SilentReporter));

        // Clear adaptive router status callback (stream_tx is being dropped)
        if let Some(ref router) = self.adaptive_router {
            router.set_status_callback(None);
        }

        // Wait for stream forwarder — but NOT for API channel.
        // For API channel, the forwarder blocks on rx.recv() which requires
        // _completion to close the SSE sender. Since _completion is sent after
        // this function's match block, awaiting the forwarder here would deadlock.
        let stream_result = if self.channel == "api" {
            // Drop the forwarder handle — it will finish on its own when _completion
            // arrives and closes the SSE sender.
            drop(stream_forwarder);
            None
        } else if let Some(handle) = stream_forwarder {
            (handle.await).ok()
        } else {
            None
        };

        // Stop status indicator
        if let Some(handle) = status_handle {
            handle.stop().await;
        }

        // Handle agent result — save messages (skipping user msg, already saved)
        // and send reply
        let supervisor = self.agent.tool_registry().supervisor();
        let bg_tasks = supervisor.task_count();
        let all_tasks = supervisor.get_all_tasks();
        let had_bg_tasks = !all_tasks.is_empty(); // any task was spawned, even if completed
        let bg_task_details: Vec<_> = supervisor.get_active_tasks();
        if !all_tasks.is_empty() {
            for t in &all_tasks {
                info!(
                    session = %self.session_key,
                    task_id = %t.id,
                    tool = %t.tool_name,
                    status = ?t.status,
                    files = ?t.output_files,
                    error = ?t.error,
                    "task supervisor report"
                );
            }
        }
        let mut completion_meta = match &agent_result {
            Ok(
                ConversationOutcome::Complete(cr) | ConversationOutcome::Incomplete { partial: cr },
            ) => {
                info!(session = %self.session_key, messages = cr.messages.len(), content_len = cr.content.len(), bg_tasks, "agent completed, saving messages");
                let provider_metadata = cr.provider_metadata.clone();
                let model_label = provider_metadata
                    .as_ref()
                    .map(|meta| meta.display_label())
                    .unwrap_or_else(|| {
                        format!("{}/{}", self.agent.provider_name(), self.agent.model_id())
                    });
                let model_id = provider_metadata
                    .as_ref()
                    .map(|meta| meta.model.clone())
                    .or_else(|| {
                        let model = self.agent.model_id();
                        if model.is_empty() {
                            None
                        } else {
                            Some(model.to_string())
                        }
                    });
                self.record_usage_event(cr, client_message_id.as_deref(), None)
                    .await;
                // Session-cumulative, read AFTER the fold above so it
                // includes the run that just completed. Despite living in
                // per-message metadata this field is named `session_cost`,
                // and clients merge it into session stats — it used to
                // carry only THIS turn priced at the final model, silently
                // shrinking the displayed spend after every model switch.
                let session_cost = {
                    let snapshot = self.session_usage.snapshot();
                    (snapshot.priced_runs > 0).then_some(snapshot.spend_usd)
                };
                // Bug 3 / W1.G4 cost panel — collect per-node cost rows that
                // tools (today: `run_pipeline`) surfaced through their
                // `ToolResult.structured_metadata` side-channel. Without this
                // accumulator the data was being silently dropped between
                // the tool boundary and the SSE `done` event, leaving the
                // dashboard's CostBreakdown panel data-blind in production.
                let all_node_costs = collect_node_costs(&cr.tool_results);
                let mut meta_obj = serde_json::json!({
                    "_completion": true,
                    "model": model_label,
                    "provider": provider_metadata.as_ref().map(|meta| meta.provider.clone()),
                    "model_id": model_id,
                    "endpoint": provider_metadata.as_ref().and_then(|meta| meta.endpoint.clone()),
                    "tokens_in": cr.token_usage.input_tokens,
                    "tokens_out": cr.token_usage.output_tokens,
                    "session_cost": session_cost,
                    "duration_s": llm_latency.as_secs_f64().round() as u64,
                    "has_bg_tasks": had_bg_tasks,
                    "bg_tasks": bg_task_details,
                });
                if !all_node_costs.is_empty() {
                    if let Some(map) = meta_obj.as_object_mut() {
                        map.insert(
                            "node_costs".to_string(),
                            serde_json::Value::Array(all_node_costs),
                        );
                    }
                }
                if incomplete {
                    mark_incomplete_usage(&mut meta_obj, &cr.token_usage);
                }
                meta_obj
            }
            Ok(ConversationOutcome::Failed(e)) => {
                warn!(session = %self.session_key, error = %e, "agent returned error");
                serde_json::json!({"_completion": true, "has_bg_tasks": had_bg_tasks, "bg_tasks": bg_task_details})
            }
            Err(e) => {
                warn!(session = %self.session_key, error = %e, "agent timed out");
                serde_json::json!({"_completion": true, "has_bg_tasks": had_bg_tasks, "bg_tasks": bg_task_details})
            }
        };
        mark_incomplete(&mut completion_meta, incomplete);
        let mut turn_persistence_error: Option<String> = None;
        match agent_result {
            Ok(
                ConversationOutcome::Complete(conv_response)
                | ConversationOutcome::Incomplete {
                    partial: conv_response,
                },
            ) => {
                let final_content = if incomplete {
                    conv_response.content.clone()
                } else {
                    finalize_assistant_content(
                        &self.session_key,
                        &self.user_workspace,
                        &conv_response.content,
                    )
                };
                // Save tool calls, tool results, and assistant reply to history.
                // Skip the first message (user msg) — we already saved it before
                // spawning to maintain chronological ordering.
                let mut assistant_committed_seq: Option<u64> = None;
                {
                    let mut handle = self.session_handle.lock().await;
                    let messages_to_save = if !conv_response.messages.is_empty()
                        && conv_response.messages[0].role == MessageRole::User
                    {
                        &conv_response.messages[1..]
                    } else {
                        &conv_response.messages
                    };
                    // PR F (M8.10): cache the linear-channel fallback once
                    // up front so all intermediate Assistant/Tool rows of
                    // this turn share the same thread_id. Codex's PR-F
                    // review (P1 #2) flagged that the per-message
                    // pre-stamp dropped intermediate rows on linear
                    // channels (CLI/telegram/discord) where
                    // `client_message_id` is None — those rows now
                    // hit the new-write fail-closed split and get
                    // dropped silently. Computing the fallback once
                    // here keeps the whole turn pinned to one thread.
                    let linear_fallback_for_turn: Option<String> = if client_message_id
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .is_none()
                    {
                        Some(fallback_thread_id_for_assistant(&handle.session().messages))
                    } else {
                        None
                    };
                    for msg in messages_to_save {
                        if turn_persistence_error.is_some() {
                            break;
                        }
                        // Issue #740 fix: pre-stamp `thread_id` on Assistant /
                        // Tool messages produced inside the agent loop. The
                        // agent builds these with `thread_id: None` and on
                        // persist `add_message_with_seq` derives thread_id
                        // from the most-recent USER message in history. Under
                        // rapid-fire fast-burst (live-overflow-stress.spec
                        // `rapid-fire-five-fast`), Q2/Q3 user rows have already
                        // been persisted to the same JSONL by the speculative-
                        // overflow tasks before THIS primary turn finalises,
                        // so derivation picks Qn's cmid instead of Q1's —
                        // mis-binding Q1's reply under Q3's bubble on reload.
                        // Pre-stamping the originating turn's cmid here pins
                        // the persisted JSONL row to the correct thread, the
                        // same fix shape PR #739 applied to the M8.9 spawn_only
                        // recovery path.
                        //
                        // PR F (M8.10): when `client_message_id` is absent
                        // (linear channels), use the cached
                        // `linear_fallback_for_turn` so intermediate
                        // Assistant/Tool rows pass the fail-closed split.
                        let mut to_save = msg.clone();
                        if to_save.thread_id.is_none()
                            && matches!(to_save.role, MessageRole::Assistant | MessageRole::Tool)
                        {
                            if let Some(ref tid) = client_message_id {
                                if !tid.is_empty() {
                                    to_save.thread_id = Some(tid.clone());
                                }
                            } else if let Some(ref tid) = linear_fallback_for_turn {
                                to_save.thread_id = Some(tid.clone());
                            }
                        }
                        match handle.add_message_with_seq(to_save.clone()).await {
                            Ok(seq) => {
                                let committed =
                                    committed_message_or_fallback(&handle, seq, &to_save);
                                record_context_manager_message(
                                    &self.context_manager,
                                    &self.session_key,
                                    &self.data_dir,
                                    &committed,
                                    seq,
                                );
                            }
                            Err(e) => {
                                turn_persistence_error = Some(format!(
                                    "operation=intermediate_message session={} turn={} role={}: {e:#}",
                                    self.session_key.0,
                                    client_message_id.as_deref().unwrap_or("<linear>"),
                                    msg.role,
                                ));
                                warn!(session = %self.session_key, role = ?msg.role, error = %e, "failed to persist message");
                            }
                        }
                    }

                    // The agent's ConversationResponse puts the final assistant
                    // text in `content` but may not include it as a Message in
                    // `messages` (EndTurn returns early without appending).
                    // Persist it explicitly so session history is complete.
                    if !conv_response.content.is_empty() && turn_persistence_error.is_none() {
                        // PR A: when the originating turn supplied a cmid,
                        // build via `assistant_with_thread` so the typed
                        // ThreadId argument can't be silently dropped.
                        // Issue #740 fix: pre-stamp `thread_id` from the
                        // originating turn's cmid so the persisted JSONL
                        // row is pinned to the correct thread. Without
                        // this, `add_message_with_seq`'s "most recent
                        // user in history" derivation picks the LATEST
                        // user message — which under rapid-fire is a
                        // sibling overflow user, not THIS turn — and
                        // reload mis-pairs the assistant under the
                        // wrong bubble (live-overflow-stress mini3
                        // `rapid-fire-five-fast` evidence: 1+1=2 rendered
                        // under the 3+3 bubble). Mirrors PR #739's M8.9
                        // recovery-path fix for the foreground SSE path.
                        //
                        // PR F (M8.10): non-API channels (CLI/telegram/etc.)
                        // arrive with `client_message_id == None`. The
                        // session.rs new-write split fail-closes for
                        // unbound Assistant rows; on those linear
                        // single-channel transcripts (one user at a time
                        // on the wire) deriving from the most-recent
                        // user is structurally safe. Use the helper to
                        // keep the fallback in one place.
                        let mut assistant_msg = match client_message_id.as_deref() {
                            Some(tid) if !tid.is_empty() => Message::assistant_with_thread(
                                final_content.clone(),
                                octos_core::ThreadId::new(tid),
                            ),
                            _ => {
                                let tid =
                                    fallback_thread_id_for_assistant(&handle.session().messages);
                                Message::assistant_with_thread(
                                    final_content.clone(),
                                    octos_core::ThreadId::new(tid),
                                )
                            }
                        };
                        assistant_msg.reasoning_content = conv_response.reasoning_content.clone();
                        // M8.10-A: capture the committed seq so the SSE `done`
                        // event can thread it back to the web client. The
                        // assistant timestamp is `Utc::now()` (newer than any
                        // tool message) so the post-sort position matches the
                        // append index returned here.
                        match handle.add_message_with_seq(assistant_msg.clone()).await {
                            Ok(seq) => {
                                let committed =
                                    committed_message_or_fallback(&handle, seq, &assistant_msg);
                                record_context_manager_message(
                                    &self.context_manager,
                                    &self.session_key,
                                    &self.data_dir,
                                    &committed,
                                    seq,
                                );
                                assistant_committed_seq = u64::try_from(seq).ok();
                            }
                            Err(e) => {
                                turn_persistence_error = Some(format!(
                                    "operation=final_assistant session={} turn={}: {e:#}",
                                    self.session_key.0,
                                    client_message_id.as_deref().unwrap_or("<linear>"),
                                ));
                                warn!(session = %self.session_key, error = %e, "failed to persist assistant reply");
                            }
                        }
                    }

                    // Sort messages by timestamp to restore chronological order.
                    // During concurrent speculative overflow, overflow responses
                    // may have been inserted before the primary call's messages.
                    if turn_persistence_error.is_none() {
                        // Sort only this actor's in-memory mirror. A full-file
                        // rewrite can erase concurrent ApiChannel media commits.
                        handle.sort_by_timestamp();
                        // Every row above is already durable. Keep sorting local:
                        // a whole-file rewrite would erase independent delivery
                        // rows and could resurrect a transcript deleted mid-turn.
                    }

                    // M16-D2: ContextManager owns production prompt
                    // compaction. Keep the user-facing session history raw
                    // here; rewriting it through the legacy in-memory
                    // compactor would create a second model-context truth and
                    // force a stale rebuild over the compacted context ledger.
                }

                // M8.10-A: thread the committed assistant seq into the
                // completion_meta so the SSE done event can carry it back to
                // the web client. Live-streamed bubbles use this to populate
                // their `historySeq` and stay in chronological order.
                if let Some(seq) = assistant_committed_seq {
                    if let Some(map) = completion_meta.as_object_mut() {
                        map.insert("committed_seq".to_string(), serde_json::Value::from(seq));
                    }
                }

                if conv_response.files_modified.is_empty() {
                    tracing::debug!(session = %self.session_key, "no files_modified in conv_response");
                } else {
                    tracing::info!(
                        session = %self.session_key,
                        files = ?conv_response.files_modified.iter().map(|f| f.display().to_string()).collect::<Vec<_>>(),
                        "conv_response has files_modified"
                    );
                }

                // Phase 4 (docs/ROBRIX-PHASE4-APPROVAL-FLOW-ADR.md): the agent
                // suspended this turn on a rule-matched tool call. Project
                // the approval request and stop — no assistant reply yet;
                // the resolution arrives as a later inbound message.
                if turn_persistence_error.is_none() {
                    if let Some(draft) = conv_response.pending_approval.clone() {
                        self.handle_pending_approval(&inbound, draft).await;
                        return;
                    }
                }

                // Send reply
                let content = display_incomplete(strip_think_tags(&final_content), incomplete);
                let is_cron = inbound.channel == "system" && inbound.sender_id == "cron";
                let is_silent = content.trim().is_empty()
                    || content.contains("[SILENT]")
                    || content.contains("[NO_CHANGE]");

                if turn_persistence_error.is_some() || incomplete || !(is_cron && is_silent) {
                    let display_content = if content.trim().is_empty() && !is_cron {
                        tracing::warn!(session = %self.session_key, "LLM returned empty content, sending fallback");
                        "(The model returned an empty response. Please try again.)".to_string()
                    } else {
                        content
                            .trim_start()
                            .strip_prefix("[SILENT]")
                            .or_else(|| content.trim_start().strip_prefix("[NO_CHANGE]"))
                            .unwrap_or(&content)
                            .to_string()
                    };

                    // Prepend thinking content when show_thinking is enabled
                    let display_content = if self.user_status_config.show_thinking {
                        let prefix =
                            format_thinking_prefix(conv_response.reasoning_content.as_deref());
                        format!("{prefix}{display_content}")
                    } else {
                        display_content
                    };

                    // The legacy "⬆️ Earlier task completed:" prefix was
                    // dropped because users misread it — the wording sounded
                    // like a stray prior reply when it actually meant "I
                    // also processed your follow-up below in parallel." Tool
                    // chips and the message timeline already convey that
                    // without confusing boilerplate. The `overflow_served`
                    // flag stays in scope so a future UI surface can render
                    // a richer indicator if needed.
                    let _ = overflow_served;

                    // Append annotation as last line for non-API channels
                    let display_content = if self.channel != "api" {
                        if let Some(model) = completion_meta.get("model").and_then(|v| v.as_str()) {
                            let tok_in = completion_meta
                                .get("tokens_in")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0);
                            let tok_out = completion_meta
                                .get("tokens_out")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0);
                            let secs = completion_meta
                                .get("duration_s")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0);
                            format!(
                                "{display_content}\n\n{}",
                                format_annotation(model, tok_in, tok_out, secs)
                            )
                        } else {
                            display_content
                        }
                    } else {
                        display_content
                    };

                    let display_content = append_history_persistence_warning(
                        display_content,
                        turn_persistence_error.as_deref(),
                    );

                    // Skip streaming edit when session is inactive — let the
                    // reply go through proxy → pending buffer for later flush.
                    let session_active = self.is_active().await;
                    // Review finding #6: when an app-card tool already delivered
                    // the reply (suppression fired in the stream forwarder),
                    // treat the turn as already replied so we neither finish a
                    // streamed bubble nor send conv_response.content separately.
                    let app_reply_suppressed = turn_persistence_error.is_none()
                        && !incomplete
                        && stream_result
                            .as_ref()
                            .is_some_and(|sr| sr.suppressed_by_app_reply);
                    let streamed = if app_reply_suppressed {
                        true
                    } else if session_active {
                        if let Some(ref sr) = stream_result {
                            if let Some(ref mid) = sr.message_id {
                                if let Some(ref si) = self.status_indicator {
                                    let _ = si
                                        .channel()
                                        .finish_stream(&self.chat_id, mid, &display_content)
                                        .await;
                                }
                                true
                            } else {
                                false
                            }
                        } else {
                            false
                        }
                    } else {
                        false
                    };

                    if !streamed {
                        // M8.10 PR #2: tag the assistant reply with the
                        // turn's thread_id so the API channel can stamp
                        // it onto the SSE `replace` event it emits.
                        let mut reply_metadata = serde_json::json!({});
                        mark_incomplete(&mut reply_metadata, incomplete);
                        if let Some(error) = turn_persistence_error.as_deref() {
                            mark_history_persistence_failure(&mut reply_metadata, error);
                        }
                        if let Some(ref tid) = client_message_id {
                            if let Some(map) = reply_metadata.as_object_mut() {
                                map.insert(
                                    "thread_id".to_string(),
                                    serde_json::Value::String(tid.clone()),
                                );
                            }
                        }
                        let _ = self
                            .out_tx
                            .send(OutboundMessage {
                                channel: self.channel.clone(),
                                chat_id: self.chat_id.clone(),
                                content: display_content,
                                reply_to: inbound_message_id.clone(),
                                media: vec![],
                                metadata: reply_metadata,
                            })
                            .await;
                    }
                }
            }
            Ok(ConversationOutcome::Failed(e)) => {
                tracing::error!(session = %self.session_key, error = %e, "agent processing failed");
                let content = format!("Error: {e}");
                let _ = persist_terminal_reply_and_fanout(
                    &self.session_handle,
                    Some(&self.context_manager),
                    &self.session_key,
                    &self.data_dir,
                    &self.out_tx,
                    &self.channel,
                    &self.chat_id,
                    inbound_message_id.clone(),
                    content,
                    vec![],
                    client_message_id.as_deref(),
                )
                .await;
            }
            Err(_) => {
                record_timeout("session_turn");
                tracing::error!(session = %self.session_key, "session processing timed out");
                let content = "Processing timed out. Please try again.".to_string();
                let _ = persist_terminal_reply_and_fanout(
                    &self.session_handle,
                    Some(&self.context_manager),
                    &self.session_key,
                    &self.data_dir,
                    &self.out_tx,
                    &self.channel,
                    &self.chat_id,
                    inbound_message_id.clone(),
                    content,
                    vec![],
                    client_message_id.as_deref(),
                )
                .await;
            }
        }

        self.snapshot_workspace_turn_if_needed(status_prompt, inbound_message_id.clone())
            .await;
        self.emit_turn_end_hook(status_prompt).await;

        // Reset per-session cancellation flag so the next message starts fresh.
        // This must happen AFTER the agent finishes, so it has had a chance to
        // observe the shutdown signal during its iteration loop.
        self.cancelled.store(false, Ordering::Release);

        // M8.10 PR #2: tag the completion event with this turn's thread_id
        // (= the user message's client_message_id) so ApiChannel can stamp
        // it onto the SSE `done` payload. Applied uniformly across success,
        // error, and timeout branches above.
        if let Some(ref tid) = client_message_id {
            if let Some(map) = completion_meta.as_object_mut() {
                map.insert(
                    "thread_id".to_string(),
                    serde_json::Value::String(tid.clone()),
                );
            }
        }
        if let Some(error) = turn_persistence_error.as_deref() {
            mark_history_persistence_failure(&mut completion_meta, error);
        }

        // Send completion marker so the API channel can close the SSE stream.
        if self.channel == "api" {
            let _ = self
                .out_tx
                .send(OutboundMessage {
                    channel: self.channel.clone(),
                    chat_id: self.chat_id.clone(),
                    content: String::new(),
                    reply_to: None,
                    media: vec![],
                    metadata: completion_meta,
                })
                .await;
        }
    }

    /// Spawn a full agent task for an overflow message (with tools).
    /// The task runs concurrently with the primary agent call.
    /// Each overflow gets its own chat bubble (stream reporter + status
    /// indicator) so the user sees independent progress per message.
    fn serve_overflow(&self, msg: &InboundMessage, pre_primary_history: &[Message]) {
        // Check per-session overflow concurrency limit
        let current = self.active_overflow_tasks.load(Ordering::Acquire);
        if current >= MAX_OVERFLOW_TASKS {
            warn!(
                session = %self.session_key,
                active = current,
                limit = MAX_OVERFLOW_TASKS,
                "overflow concurrency limit reached, returning busy response"
            );
            let out_tx = self.out_tx.clone();
            let channel = self.channel.clone();
            let chat_id = self.chat_id.clone();
            let reply_to = msg.message_id.clone();
            tokio::spawn(async move {
                let _ = out_tx
                    .send(OutboundMessage {
                        channel,
                        chat_id,
                        content: "I'm currently handling several tasks. Please wait a moment and try again.".to_string(),
                        reply_to,
                        media: vec![],
                        metadata: serde_json::json!({}),
                    })
                    .await;
            });
            return;
        }
        self.active_overflow_tasks.fetch_add(1, Ordering::Release);

        info!(
            session = %self.session_key,
            overflow_content_len = msg.content.len(),
            history_len = pre_primary_history.len(),
            active_overflow = current + 1,
            "speculative: spawning full agent task for overflow with own chat bubble"
        );

        // Clone everything needed for the spawned task
        let agent = Arc::clone(&self.agent);
        let session_handle = Arc::clone(&self.session_handle);
        let context_manager = Arc::clone(&self.context_manager);
        let overflow_counter = Arc::clone(&self.active_overflow_tasks);
        let out_tx = self.out_tx.clone();
        let channel = self.channel.clone();
        let chat_id = self.chat_id.clone();
        let session_key = self.session_key.clone();
        let content = msg.content.clone();
        let overflow_reply_to = msg.message_id.clone();
        let session_timeout = self.session_timeout;
        let status_indicator = self.status_indicator.clone();
        let sender_user_id = self.sender_user_id.clone();
        let user_status_config = self.user_status_config.clone();
        let pre_primary_history_vec = pre_primary_history.to_vec();
        let pre_primary_assistant_count = pre_primary_history_vec
            .iter()
            .filter(|m| matches!(m.role, MessageRole::Assistant))
            .count();
        let max_history = self.max_history.load(Ordering::Acquire);
        let active_sessions = self.active_sessions.clone();
        let overflow_cancelled = Arc::clone(&self.overflow_cancelled);
        let user_workspace = self.user_workspace.clone();
        let data_dir = self.data_dir.clone();
        let overflow_client_message_id = inbound_client_message_id(msg);
        // codex #1632 P2: overflow runs consume real tokens but never
        // reached `record_usage_event` (they run detached from the actor),
        // so both the live session-usage base and the durable ledger
        // omitted them. Clone the plumbing so the completion arm below can
        // fold + record with the same numbers a foreground turn would.
        let overflow_session_usage = self.session_usage.clone();
        let overflow_usage_ledger = self.usage_ledger.clone();
        let overflow_usage_profile_id = self.usage_profile_id.clone();

        tokio::spawn(async move {
            // Save user message to history first so it survives even if the
            // primary turn or this overflow agent fails — preserves the user's
            // query in the session log no matter what.
            let user_msg_timestamp = chrono::Utc::now();
            // PR A: typed user-message construction for the overflow path.
            // The cmid is mandatory for routing the response back to the
            // right SPA bubble — typing it here means a regression that
            // strips it would fail to compile.
            let mut user_msg = match overflow_client_message_id.as_deref() {
                Some(cmid) if !cmid.is_empty() => {
                    Message::user_with_cmid(content.clone(), octos_core::ClientMessageId::new(cmid))
                }
                _ => Message::user(content.clone()),
            };
            user_msg.timestamp = user_msg_timestamp;
            let user_seq_for_overflow = {
                let mut handle = session_handle.lock().await;
                match handle.add_message_with_seq(user_msg.clone()).await {
                    Ok(seq) => {
                        let committed = committed_message_or_fallback(&handle, seq, &user_msg);
                        record_context_manager_message(
                            &context_manager,
                            &session_key,
                            &data_dir,
                            &committed,
                            seq,
                        );
                        Some(seq)
                    }
                    Err(error) => {
                        warn!(
                            session = %session_key,
                            error = %error,
                            "failed to persist overflow user message"
                        );
                        None
                    }
                }
            };

            // Restore the overflow user-message session_result emission that
            // was removed by 14ac3f3a — without it the web client has no signal
            // that user message B has a response slot, so streaming tokens for
            // B's reply bind to A's bubble (or render nowhere). The
            // timestamp-primary comparator handles ORDERING client-side; this
            // session_result handles ROUTING server-side. The two are
            // complementary, not exclusive. See #616. Channel-side fanout
            // (api_channel.rs) only honours `_session_result` for the api
            // channel; non-api adapters (telegram/etc) ignore it harmlessly.
            if let Some(seq) = user_seq_for_overflow {
                let mut session_result = serde_json::json!({
                    "seq": seq,
                    "role": "user",
                    "content": content.clone(),
                    "timestamp": user_msg_timestamp.to_rfc3339(),
                    "media": Vec::<String>::new(),
                });
                if let Some(cmid) = overflow_client_message_id.as_deref() {
                    session_result.as_object_mut().expect("json object").insert(
                        "client_message_id".to_string(),
                        serde_json::Value::String(cmid.to_string()),
                    );
                }
                let mut metadata_obj = serde_json::Map::new();
                if let Some(topic) = session_key.topic() {
                    metadata_obj.insert(
                        "topic".to_string(),
                        serde_json::Value::String(topic.to_string()),
                    );
                }
                metadata_obj.insert(
                    "_history_persisted".to_string(),
                    serde_json::Value::Bool(true),
                );
                metadata_obj.insert("_session_result".to_string(), session_result);
                // M8.10 PR #2: tag the user-message session_result emission
                // with thread_id so any SSE event the API channel emits in
                // response (e.g. when this metadata path also wraps content
                // into a `replace`) carries the right per-cmid routing key.
                if let Some(cmid) = overflow_client_message_id.as_deref() {
                    metadata_obj.insert(
                        "thread_id".to_string(),
                        serde_json::Value::String(cmid.to_string()),
                    );
                }

                let _ = send_outbound_with_timeout(
                    &session_key,
                    &out_tx,
                    OutboundMessage {
                        channel: channel.clone(),
                        chat_id: chat_id.clone(),
                        content: String::new(),
                        reply_to: None,
                        media: vec![],
                        metadata: serde_json::Value::Object(metadata_obj),
                    },
                    "user_message_session_result_overflow",
                )
                .await;
            }

            // Refresh the history snapshot so the overflow LLM sees the
            // primary turn's assistant reply if it has already landed. The
            // pre_primary_history_vec snapshot was captured before the primary
            // agent even started, so it would otherwise miss any answer the
            // primary just produced (e.g. a weather lookup the user asked
            // about right before sending the overflow follow-up).
            //
            // Bounded wait: 2s is enough for typical primary turns to flush
            // their final message; long-running primaries fall through with
            // the original pre_primary_history snapshot to preserve the
            // pre-fix safety property (overflow never sees the primary user
            // message in isolation, which would tempt the LLM to re-answer
            // it alongside the overflow question).
            let fresh_snapshot = wait_for_primary_assistant_reply(
                &session_handle,
                max_history,
                pre_primary_assistant_count,
                Duration::from_millis(2_000),
                Duration::from_millis(100),
            )
            .await;
            let fresh_assistant_count = fresh_snapshot
                .iter()
                .filter(|m| matches!(m.role, MessageRole::Assistant))
                .count();
            let primary_assistant_landed = fresh_assistant_count > pre_primary_assistant_count;
            let history: Vec<Message> = if primary_assistant_landed {
                // Strip our just-saved overflow user message so
                // process_message_tracked doesn't double-add it. Match by
                // exact timestamp (we control both sides).
                fresh_snapshot
                    .into_iter()
                    .filter(|m| {
                        !(matches!(m.role, MessageRole::User) && m.timestamp == user_msg_timestamp)
                    })
                    .collect()
            } else {
                // Primary still mid-turn — fall back to the safe pre-primary
                // snapshot (no primary user msg, no primary assistant reply).
                pre_primary_history_vec
            };
            let tracker = Arc::new(TokenTracker::new());

            // Matrix app-reply hook (see process_inbound for rationale).
            let app_reply_tools: Arc<HashSet<String>> = Arc::new(
                agent
                    .tool_registry()
                    .names_with_tag("app_reply")
                    .into_iter()
                    .collect(),
            );
            let channel_is_matrix = status_indicator
                .as_ref()
                .map(|si| si.channel().name() == "matrix")
                .unwrap_or(false);
            let persist_visible_status = !channel_is_matrix || app_reply_tools.is_empty();

            // ── Per-overflow status indicator (own "✦ Thinking..." message) ──
            //
            // PR F (M8.10): bind the overflow turn's cmid to the status
            // composer so its wire events route to the OVERFLOW
            // bubble, not whatever sticky/primary turn the chat is
            // currently on.
            let status_handle = status_indicator.as_ref().map(|si| {
                si.start_with_thread(
                    chat_id.clone(),
                    &content,
                    Arc::clone(&tracker),
                    None,
                    &user_status_config,
                    sender_user_id.clone(),
                    overflow_client_message_id.clone(),
                    persist_visible_status,
                )
            });

            // ── Per-overflow stream reporter (own chat bubble) ──────────────
            //
            // M8.10 PR #2: tag every SSE payload emitted by this reporter
            // with the overflow user's cmid so the web client can route
            // streaming tokens to the right per-thread bubble. This is the
            // critical bit that makes overflow stop being a special case —
            // same code path, same events, just a different thread_id.
            let (stream_tx, stream_rx) = crate::stream_reporter::stream_event_channel();
            let overflow_reporter: Arc<dyn octos_agent::ProgressReporter> = Arc::new(
                crate::stream_reporter::ChannelStreamReporter::new(
                    stream_tx.with_cancel_flag(Arc::clone(&overflow_cancelled)),
                )
                .with_thread_id(overflow_client_message_id.clone()),
            );

            // Spawn stream forwarder — edits its OWN message, not the primary's
            let stream_forwarder = if let Some(ref si) = status_indicator {
                let fwd_channel = Arc::clone(si.channel());
                let cancel_status = status_handle.as_ref().map(|h| Arc::clone(&h.cancelled));
                let status_msg_id = status_handle.as_ref().map(|h| Arc::clone(&h.status_msg_id));
                let op_updater = status_handle.as_ref().map(|h| h.operation_updater());
                Some(crate::stream_reporter::spawn_stream_forwarder(
                    stream_rx,
                    fwd_channel,
                    chat_id.clone(),
                    cancel_status,
                    status_msg_id,
                    active_sessions.clone(),
                    session_key.clone(),
                    sender_user_id.clone(),
                    op_updater,
                    // #649 follow-up (rapid-fire): each overflow turn
                    // captures its OWN cmid up front so its stream
                    // forwarder stamps every outbound with it. Without
                    // this, 5 concurrent rapid-fire overflow forwarders
                    // fight over the shared sticky map and collapse onto
                    // the bubble of whichever turn arrived last.
                    overflow_client_message_id.clone(),
                    Arc::clone(&app_reply_tools),
                ))
            } else {
                drop(stream_rx);
                None
            };

            // ── Run agent with task-local reporter override ─────────────────
            //
            // Wave-4 B3.4 — stamp `RouterContext` so the overflow agent's
            // failovers are attributed to this session. The forwarder
            // task filters strictly on `originating_session_id`.
            let reporter_for_scope = overflow_reporter.clone();
            let router_ctx_session = session_key.to_string();
            let router_ctx_turn = overflow_client_message_id.clone();
            let result = octos_agent::TASK_REPORTER
                .scope(reporter_for_scope, async {
                    octos_llm::with_router_context(
                        octos_llm::RouterContext {
                            session_id: Some(router_ctx_session),
                            turn_id: router_ctx_turn,
                        },
                        tokio::time::timeout(
                            session_timeout,
                            agent.process_message_tracked(&content, &history, vec![], &tracker),
                        ),
                    )
                    .await
                })
                .await;

            // Drop the reporter so the stream forwarder sees channel close
            let result = result.map(ConversationOutcome::from_result);
            let incomplete = result
                .as_ref()
                .is_ok_and(ConversationOutcome::is_incomplete);
            drop(overflow_reporter);

            // Wait for stream forwarder to finish flushing
            let stream_result = if let Some(handle) = stream_forwarder {
                handle.await.ok()
            } else {
                None
            };

            // Stop status indicator (deletes the "✦ Thinking..." message)
            if let Some(handle) = status_handle {
                handle.stop().await;
            }

            // Codex #1632 r2 P2: account BEFORE any response-suppression
            // exit (slash-command cancellation, pending-approval refusal)
            // — the tokens were consumed regardless of whether the reply
            // is shown. Same numbers, same attribution rules as
            // `record_usage_event` on foreground turns.
            if let Some(conv_response) =
                result.as_ref().ok().and_then(ConversationOutcome::response)
            {
                let overflow_model = conv_response
                    .provider_metadata
                    .as_ref()
                    .map(|meta| meta.model.clone());
                let overflow_cost = conv_response.estimated_spend_usd.or_else(|| {
                    overflow_model
                        .as_deref()
                        .and_then(model_pricing)
                        .map(|pricing| {
                            // Prefer the authoritative per-slot cache lane; fall back
                            // to the label guess only if no metadata was carried.
                            match conv_response.provider_metadata.as_ref() {
                                Some(meta) => pricing.cost_with_cache_for_metadata(
                                    meta,
                                    conv_response.token_usage.input_tokens,
                                    conv_response.token_usage.output_tokens,
                                    conv_response.token_usage.cache_read_tokens,
                                    conv_response.token_usage.cache_write_tokens,
                                ),
                                None => pricing.cost_with_cache_for_provider(
                                    "",
                                    overflow_model.as_deref().unwrap_or(""),
                                    conv_response.token_usage.input_tokens,
                                    conv_response.token_usage.output_tokens,
                                    conv_response.token_usage.cache_read_tokens,
                                    conv_response.token_usage.cache_write_tokens,
                                ),
                            }
                        })
                });
                overflow_session_usage.fold_run(
                    u64::from(conv_response.token_usage.input_tokens),
                    u64::from(conv_response.token_usage.output_tokens),
                    overflow_cost,
                );
                if let Some(ledger) = overflow_usage_ledger.as_ref() {
                    let event = UsageEvent::completed_run(
                        overflow_usage_profile_id.clone(),
                        session_key.to_string(),
                        uuid::Uuid::now_v7().to_string(),
                        conv_response
                            .provider_metadata
                            .as_ref()
                            .map(|meta| meta.provider.clone()),
                        overflow_model,
                        conv_response
                            .provider_metadata
                            .as_ref()
                            .and_then(|meta| meta.endpoint.clone()),
                        u64::from(conv_response.token_usage.input_tokens),
                        u64::from(conv_response.token_usage.output_tokens),
                        overflow_cost,
                        if overflow_cost.is_some() {
                            UsageCostSource::CatalogEstimate
                        } else {
                            UsageCostSource::Unavailable
                        },
                        channel.clone(),
                        Some("speculative_overflow".to_string()),
                    )
                    .with_cache_read_tokens(u64::from(conv_response.token_usage.cache_read_tokens))
                    .with_cache_write_tokens(u64::from(
                        conv_response.token_usage.cache_write_tokens,
                    ));
                    if let Err(error) = ledger.record(event).await {
                        warn!(
                            session = %session_key,
                            error = %error,
                            "failed to record overflow usage event"
                        );
                    }
                }
            }

            // If a slash command was handled while this overflow task was
            // running, suppress the response so it doesn't preempt the
            // command reply (GitHub issue #21).
            if overflow_cancelled.load(Ordering::Acquire) {
                info!(
                    session = %session_key,
                    "overflow task cancelled by command, suppressing response"
                );
                if let Some(notice) =
                    snapshot_workspace_turn_for_path(&session_key, user_workspace.clone(), &content)
                        .await
                {
                    emit_workspace_snapshot_notice(
                        &out_tx,
                        &channel,
                        &chat_id,
                        overflow_reply_to.clone(),
                        sender_user_id.as_deref(),
                        notice,
                    )
                    .await;
                }
                // Still decrement and return — skip sending any reply.
                overflow_counter.fetch_sub(1, Ordering::Release);
                return;
            }

            match result {
                Ok(
                    ConversationOutcome::Complete(conv_response)
                    | ConversationOutcome::Incomplete {
                        partial: conv_response,
                    },
                ) => {
                    // Phase 4 (docs/ROBRIX-PHASE4-APPROVAL-FLOW-ADR.md):
                    // concurrent overflow turns have no pending-approval
                    // store (they run detached from the actor), so a
                    // rule-matched tool call cannot suspend here. Tell the
                    // user to retry serially instead of dropping silently.
                    if conv_response.pending_approval.is_some() {
                        let _ = out_tx
                            .send(OutboundMessage {
                                channel: channel.clone(),
                                chat_id: chat_id.clone(),
                                content: "This request needs a human approval, which is not \
                                          supported for concurrent turns. Please send it again \
                                          after the current turn finishes."
                                    .to_string(),
                                reply_to: None,
                                media: vec![],
                                metadata: serde_json::json!({}),
                            })
                            .await;
                        // Decrement before the early return, like the
                        // workspace-snapshot path above. Otherwise this
                        // speculative-overflow task leaks an active-task slot,
                        // permanently inflating the counter and eventually
                        // blocking master continuations / new overflow turns.
                        overflow_counter.fetch_sub(1, Ordering::Release);
                        return;
                    }
                    let final_content = if incomplete {
                        conv_response.content.clone()
                    } else {
                        finalize_assistant_content(
                            &session_key,
                            &user_workspace,
                            &conv_response.content,
                        )
                    };
                    // Save ONLY the final assistant reply to session history.
                    // Intermediate tool_call/tool_result messages are NOT saved
                    // to avoid tool_call ID collisions when multiple overflow
                    // tasks run concurrently (e.g. two deep_search_0 IDs).
                    //
                    // Capture the committed seq + timestamp so the outbound
                    // fanout below can carry `_session_result` metadata. The
                    // ApiChannel routes that metadata through
                    // `broadcast_session_event` → watchers, which survives
                    // the primary turn's SSE stream completion. Without this,
                    // the overflow reply would only route through
                    // `pending[session_id]` — already removed when the
                    // primary turn completed — and would be silently dropped
                    // (FA-11 defect B).
                    let final_reply_timestamp = chrono::Utc::now();
                    // PR A: typed assistant-message construction for the
                    // speculative-overflow path. Issue #740 fix: pre-stamp
                    // `thread_id` with the overflow user's own cmid.
                    // Without this, when multiple rapid-fire overflow tasks
                    // finalise in an out-of-order sequence (e.g. Q2's reply
                    // lands after Q5's user message has been persisted),
                    // `add_message_with_seq`'s derivation fallback picks
                    // the latest user (Q5) instead of THIS overflow's
                    // originating user (Q2), and the persisted JSONL row
                    // mis-binds the reply under Q5's bubble on reload.
                    // Mirrors PR #739's BackgroundResult fix for the
                    // speculative-overflow code path.
                    let mut final_reply = match overflow_client_message_id.as_deref() {
                        Some(tid) if !tid.is_empty() => Message::assistant_with_thread(
                            final_content.clone(),
                            octos_core::ThreadId::new(tid),
                        ),
                        _ => {
                            // PR F (M8.10): non-API channels arrive
                            // without cmid. Derive from history under
                            // the session_handle lock so the persist
                            // succeeds with the new-write fail-closed
                            // split. See `fallback_thread_id_for_assistant`.
                            let handle = session_handle.lock().await;
                            let tid = fallback_thread_id_for_assistant(&handle.session().messages);
                            drop(handle);
                            Message::assistant_with_thread(
                                final_content.clone(),
                                octos_core::ThreadId::new(tid),
                            )
                        }
                    };
                    final_reply.reasoning_content = conv_response.reasoning_content.clone();
                    final_reply.timestamp = final_reply_timestamp;
                    let final_reply_for_context = final_reply.clone();
                    let committed_seq = {
                        let mut handle = session_handle.lock().await;
                        match handle.add_message_with_seq(final_reply).await {
                            Ok(seq) => {
                                let committed = committed_message_or_fallback(
                                    &handle,
                                    seq,
                                    &final_reply_for_context,
                                );
                                record_context_manager_message(
                                    &context_manager,
                                    &session_key,
                                    &data_dir,
                                    &committed,
                                    seq,
                                );
                                Some(seq)
                            }
                            Err(error) => {
                                warn!(
                                    session = %session_key,
                                    error = %error,
                                    "failed to persist overflow assistant message"
                                );
                                None
                            }
                        }
                    };

                    let reply = display_incomplete(strip_think_tags(&final_content), incomplete);
                    // Prepend thinking content when show_thinking is enabled
                    let reply = if user_status_config.show_thinking {
                        let prefix =
                            format_thinking_prefix(conv_response.reasoning_content.as_deref());
                        format!("{prefix}{reply}")
                    } else {
                        reply
                    };
                    // Check session activity — if inactive, skip streaming edit
                    // so the reply goes through proxy → pending buffer.
                    let session_active = {
                        let my_topic = session_key.topic().unwrap_or("");
                        let base_key = session_key.base_key();
                        let active_topic = active_sessions
                            .read()
                            .await
                            .get_active_topic(base_key)
                            .to_string();
                        my_topic == active_topic
                    };
                    let already_streamed = session_active
                        && stream_result
                            .as_ref()
                            .is_some_and(|sr| sr.message_id.is_some());
                    // Update the existing overflow bubble, never send the
                    // partial body again as a second non-API message. API
                    // watchers still get the one committed session_result
                    // below, even if the primary already closed its stream.
                    if incomplete && already_streamed {
                        if let (Some(si), Some(mid)) = (
                            status_indicator.as_ref(),
                            stream_result.as_ref().and_then(|sr| sr.message_id.as_ref()),
                        ) {
                            let _ = si.channel().finish_stream(&chat_id, mid, &reply).await;
                        }
                    }
                    // Review finding #6: an app-card tool already delivered the
                    // reply — don't also emit conv_response.content as a text
                    // bubble on this overflow turn.
                    let app_reply_suppressed = !incomplete
                        && stream_result
                            .as_ref()
                            .is_some_and(|sr| sr.suppressed_by_app_reply);

                    // FA-12 defect C: `already_streamed` is an unreliable
                    // "content already delivered" signal for ApiChannel —
                    // its `send_with_id` always returns `Some("sse-{chat_id}")`
                    // so the first stream_forwarder flush marks the overflow
                    // as "streamed", even if subsequent chunks silently no-op
                    // because `pending[chat_id]` was removed by the primary
                    // turn's `_completion`. Decouple the durable metadata
                    // emission from the user-facing content rendering: when
                    // we have a committed seq, always emit `_session_result`
                    // metadata so `ApiChannel::send` routes via
                    // `broadcast_session_event` → watchers (the durable
                    // fanout that survives primary-turn completion). When
                    // the channel already rendered the content inline, emit
                    // with empty body so non-API channels don't produce a
                    // duplicate bubble and the web side doesn't double-render.
                    let have_durable_metadata = committed_seq.is_some();
                    let should_emit = !reply.trim().is_empty()
                        && !app_reply_suppressed
                        && (have_durable_metadata || !already_streamed);

                    if should_emit {
                        let mut metadata = serde_json::Map::new();
                        metadata.insert(
                            "_history_persisted".to_string(),
                            serde_json::Value::Bool(have_durable_metadata),
                        );
                        if let Some(topic) = session_key.topic() {
                            metadata.insert("topic".to_string(), serde_json::Value::from(topic));
                        }
                        if let Some(seq) = committed_seq {
                            metadata.insert(
                                "_session_result".to_string(),
                                serde_json::json!({
                                    "seq": seq,
                                    "role": "assistant",
                                    "content": reply.clone(),
                                    "timestamp": final_reply_timestamp.to_rfc3339(),
                                    "media": Vec::<String>::new(),
                                    "response_to_client_message_id": overflow_reply_to.clone(),
                                }),
                            );
                        }
                        let mut metadata = serde_json::Value::Object(metadata);
                        mark_incomplete(&mut metadata, incomplete);
                        if let Some(result) = metadata.get_mut("_session_result") {
                            if incomplete {
                                mark_incomplete_usage(result, &conv_response.token_usage);
                            }
                        }
                        let outbound_content = if already_streamed {
                            String::new()
                        } else {
                            reply
                        };
                        // M8.10 PR #2: tag the overflow assistant reply
                        // with the overflow user's cmid so any wire events
                        // ApiChannel emits (replace, file, …) carry the
                        // correct thread_id. The done event for the overflow
                        // is the primary completion's done — that one is
                        // tagged with the primary's cmid, so an overflow
                        // can render before the primary completes.
                        if let Some(ref tid) = overflow_client_message_id {
                            metadata.as_object_mut().expect("metadata object").insert(
                                "thread_id".to_string(),
                                serde_json::Value::String(tid.clone()),
                            );
                        }
                        let _ = out_tx
                            .send(OutboundMessage {
                                channel: channel.clone(),
                                chat_id: chat_id.clone(),
                                content: outbound_content,
                                reply_to: overflow_reply_to.clone(),
                                media: vec![],
                                metadata,
                            })
                            .await;
                    }
                }
                Ok(ConversationOutcome::Failed(e)) => {
                    tracing::error!(session = %session_key, error = %e, "overflow agent task failed");
                    let content = format!("Error: {e}");
                    let _ = persist_terminal_reply_and_fanout(
                        &session_handle,
                        Some(&context_manager),
                        &session_key,
                        &data_dir,
                        &out_tx,
                        &channel,
                        &chat_id,
                        overflow_reply_to.clone(),
                        content,
                        vec![],
                        overflow_client_message_id.as_deref(),
                    )
                    .await;
                }
                Err(_) => {
                    record_timeout("overflow_turn");
                    let content = "Processing timed out.".to_string();
                    let _ = persist_terminal_reply_and_fanout(
                        &session_handle,
                        Some(&context_manager),
                        &session_key,
                        &data_dir,
                        &out_tx,
                        &channel,
                        &chat_id,
                        overflow_reply_to.clone(),
                        content,
                        vec![],
                        overflow_client_message_id.as_deref(),
                    )
                    .await;
                }
            }

            if let Some(notice) =
                snapshot_workspace_turn_for_path(&session_key, user_workspace, &content).await
            {
                emit_workspace_snapshot_notice(
                    &out_tx,
                    &channel,
                    &chat_id,
                    overflow_reply_to.clone(),
                    sender_user_id.as_deref(),
                    notice,
                )
                .await;
            }
            // Decrement active overflow counter
            overflow_counter.fetch_sub(1, Ordering::Release);
        });
    }

    async fn process_inbound(
        &mut self,
        inbound: InboundMessage,
        image_media: Vec<String>,
        attachment_media: Vec<String>,
        attachment_prompt: Option<String>,
    ) {
        // #2605: every turn follows the host's durable kernel tool list.
        self.apply_host_session_tool_list();
        // Reset per-turn token accounting so a turn that fails / produces no
        // response charges 0 to the goal budget (set to the real usage below
        // once the LLM response is in hand).
        self.last_turn_total_tokens = 0;
        // Consecutive-recovery cap reset
        // (feat/spawn-only-failure-feedback-loop): user-initiated turns
        // break the "recovery chain" — once the user re-engages we no
        // longer count the prior auto-recoveries against the cap. Master
        // continuations are server-driven and don't represent user
        // re-engagement, so they're excluded too. The recovery path stamps
        // `_recovery_turn = true` in metadata via
        // `synthetic_master_continuation_inbound`; any inbound without that
        // flag counts as user-initiated for this reset.
        let is_recovery_turn = inbound_is_recovery_turn(&inbound);
        // A completion-review turn (event-driven background acknowledgment) is
        // server-driven too — it must NOT reset the consecutive-auto-turn cap,
        // otherwise a review that spawns more background work could review its
        // own follow-ups without bound.
        let is_completion_review = inbound
            .metadata
            .get("_completion_review")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let is_master_continuation_inbound = inbound_is_master_continuation(&inbound);
        let is_approval_continuation = inbound_is_approval_continuation(&inbound);
        if !is_recovery_turn
            && !is_completion_review
            && !is_master_continuation_inbound
            && !is_approval_continuation
        {
            self.reset_consecutive_recovery_turns();
        }

        // Capture the platform message ID for reply threading
        let inbound_message_id = inbound.message_id.clone();
        // M8.10 PR #2: capture the user's client_message_id so every
        // OutboundMessage we emit (assistant reply, _completion, errors)
        // carries `thread_id` metadata. The API channel reads it back to
        // tag SSE payloads with the right per-cmid thread.
        let client_message_id = inbound_client_message_id(&inbound);
        let is_master_continuation = inbound_is_master_continuation(&inbound);
        let status_prompt = if is_master_continuation {
            "supervised agent continuation"
        } else if is_approval_continuation {
            "approved tool continuation"
        } else {
            inbound.content.as_str()
        };
        let is_runtime_internal_inbound = runtime_internal_inbound(&inbound);

        // Acquire concurrency permit
        let _permit = match self.semaphore.clone().acquire_owned().await {
            Ok(p) => p,
            Err(_) => return, // semaphore closed
        };
        if !self.admit_turn_incarnation(&inbound).await {
            return;
        }

        // M8.6 per-turn worktree-missing check: the spawn-time sanitize runs
        // exactly once when the actor is created and cached in
        // ActorRegistry. If the workspace dir is deleted out-of-band between
        // turns, the cached actor would otherwise serve a stale in-memory
        // transcript whose tool calls reference state that no longer exists.
        // Clear the transcript and recreate the workspace so the next LLM
        // call starts from a known-empty state.
        if !self.user_workspace.exists() {
            warn!(
                session = %self.session_key,
                path = %self.user_workspace.display(),
                "per-turn worktree check: workspace missing on disk — \
                 clearing in-memory transcript before next LLM call"
            );
            {
                let mut handle = self.session_handle.lock().await;
                handle.clear_messages_for_unsafe_resume();
                let messages = handle.session().messages.clone();
                drop(handle);
                reset_context_manager_from_history(
                    &self.context_manager,
                    &self.session_key,
                    &self.data_dir,
                    &messages,
                );
            }
            if let Err(e) = std::fs::create_dir_all(&self.user_workspace) {
                warn!(
                    session = %self.session_key,
                    path = %self.user_workspace.display(),
                    "per-turn worktree check: failed to recreate workspace: {e}"
                );
            }
        }

        let persisted_user_content =
            Self::persisted_user_content(&inbound, &image_media, &attachment_media);

        if self
            .maybe_start_forced_background_workflow(
                &inbound,
                &image_media,
                &attachment_media,
                attachment_prompt.as_deref(),
                &persisted_user_content,
                inbound_message_id.clone(),
            )
            .await
        {
            self.cancelled.store(false, Ordering::Release);
            return;
        }

        // M16-D2: the production pre-turn prompt history comes from the
        // ContextManager. If the active context is over threshold this installs
        // a compacted generation before the model call; raw session history
        // remains durable and unchanged.
        // #2135 round-3 P1: same readiness requirement as the speculative
        // path above — the threshold derives from context_window().
        self.agent.llm_provider().ensure_ready().await;
        let history: Vec<Message> = self.context_history_for_agent("pre_turn");

        // Token tracker for status indicator
        let token_tracker = Arc::new(TokenTracker::new());

        // Matrix app-reply hook (see process_inbound_speculative for rationale).
        let app_reply_tools: Arc<HashSet<String>> = Arc::new(
            self.agent
                .tool_registry()
                .names_with_tag("app_reply")
                .into_iter()
                .collect(),
        );
        let channel_is_matrix = self
            .status_indicator
            .as_ref()
            .map(|si| si.channel().name() == "matrix")
            .unwrap_or(false);
        let persist_visible_status = !channel_is_matrix || app_reply_tools.is_empty();

        // Start status indicator
        //
        // PR F (M8.10) — codex review P1 #1: bind the inbound's cmid
        // to the status composer so its wire events route to the
        // correct turn under rapid-fire concurrent writes.
        let status_handle = self.status_indicator.as_ref().map(|si| {
            let voice_transcript = inbound
                .metadata
                .get("voice_transcript")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());

            si.start_with_thread(
                self.chat_id.clone(),
                status_prompt,
                Arc::clone(&token_tracker),
                voice_transcript,
                &self.user_status_config,
                self.sender_user_id.clone(),
                client_message_id.clone(),
                persist_visible_status,
            )
        });

        // Set up progressive streaming reporter if we have a channel.
        //
        // M8.10 follow-up (#636): bind the inbound's `client_message_id`
        // to the reporter (matching the speculative-overflow path at
        // line 4006) so SSE payloads from this serial-delivery path
        // also carry `thread_id`. Most callers of `process_inbound`
        // are non-API channels (telegram/etc) where cmid is None, but
        // the recovery-hint path here is also reached from the API
        // channel and must thread cmid through for parity.
        let (stream_tx, stream_rx) = crate::stream_reporter::stream_event_channel();
        let reporter = Arc::new(
            crate::stream_reporter::ChannelStreamReporter::new(
                stream_tx
                    .clone()
                    .with_cancel_flag(Arc::clone(&self.cancelled)),
            )
            .with_thread_id(client_message_id.clone()),
        );
        self.agent.set_reporter(reporter);

        // Wire adaptive router status callback for failover notifications
        if let Some(ref router) = self.adaptive_router {
            let status_tx = stream_tx.clone();
            router.set_status_callback(Some(Arc::new(move |message: String| {
                status_tx.send_noncritical(
                    crate::stream_reporter::StreamProgressEvent::LlmStatus { message },
                );
            })));
        }

        // Drop the original stream_tx — clones live in reporter + callback.
        // Without this, the stream forwarder await deadlocks.
        drop(stream_tx);

        // Set provider layer on the status composer
        if let Some(ref handle) = status_handle {
            handle.set_provider(self.agent.provider_name(), self.agent.model_id());
        }

        // Spawn stream forwarder task — edits a channel message as text arrives.
        // Only for channels that support message editing/streaming (Discord,
        // Telegram, Feishu, WeCom bot). Channels without edit support (Slack,
        // etc.) skip streaming to avoid sending duplicate messages.
        let stream_forwarder = if let Some(ref si) = self.status_indicator {
            let channel = Arc::clone(si.channel());
            if channel.supports_edit() {
                let cancel_status = status_handle.as_ref().map(|h| Arc::clone(&h.cancelled));
                let status_msg_id = status_handle.as_ref().map(|h| Arc::clone(&h.status_msg_id));
                let op_updater = status_handle.as_ref().map(|h| h.operation_updater());
                Some(crate::stream_reporter::spawn_stream_forwarder(
                    stream_rx,
                    channel,
                    self.chat_id.clone(),
                    cancel_status,
                    status_msg_id,
                    Arc::clone(&self.active_sessions),
                    self.session_key.clone(),
                    self.sender_user_id.clone(),
                    op_updater,
                    // #649 follow-up (rapid-fire): forward this turn's
                    // cmid so streaming chunks stamp it on the wire.
                    client_message_id.clone(),
                    Arc::clone(&app_reply_tools),
                ))
            } else {
                drop(stream_rx);
                None
            }
        } else {
            // No channel available — drop the receiver so events are discarded
            drop(stream_rx);
            None
        };

        // Process through agent (potentially long LLM call).
        //
        // Wave-4 B3.4 — stamp `RouterContext` so AdaptiveRouter's failover
        // publisher attributes events to this session. The gateway-side
        // failover forwarder filters strictly on `originating_session_id`
        // (a `None` stamp would leak failovers to every concurrent
        // session on a shared profile-scoped router), so we MUST set it
        // here.
        // #2003 — keep this session's in-flight marker fresh WHILE the turn is
        // genuinely producing, so a legitimately long turn is never mistaken
        // for an abandoned one and un-protected mid-flight.
        //
        // The refresh is gated on OBSERVABLE PROGRESS (the shared TokenTracker
        // advancing), not on the turn merely existing. A plain timer would keep
        // re-stamping in exactly the case the staleness horizon is for — a turn
        // wedged forever awaiting something that never resolves — and would
        // silently revert #2004. A turn that has stopped producing tokens stops
        // being refreshed and ages out normally.
        //
        // `touch_goal_dispatch_in_flight` is a no-op when this session has no
        // marker (an ordinary interactive turn), so this costs nothing there.
        // Refresh gated on the turn's own LLM work PRODUCING. The other proof
        // of life — this session having non-terminal background-task agents,
        // i.e. a turn blocked awaiting sub-agents, which emits no tokens at all
        // — is evaluated inside `is_goal_dispatch_in_flight` itself, next to
        // the marker, because the orchestrator already receives that state via
        // `upsert_background_task_agent` and needs no plumbing to see it.
        let in_flight_heartbeat = {
            let tracker = Arc::clone(&token_tracker);
            let session_key = self.session_key.clone();
            tokio::spawn(async move {
                use std::sync::atomic::Ordering as AtomicOrdering;
                let mut last = 0_u64;
                loop {
                    tokio::time::sleep(IN_FLIGHT_HEARTBEAT_INTERVAL).await;
                    let seen = u64::from(tracker.input_tokens.load(AtomicOrdering::Relaxed))
                        + u64::from(tracker.output_tokens.load(AtomicOrdering::Relaxed));
                    if seen > last {
                        last = seen;
                        default_agent_orchestrator().touch_goal_dispatch_in_flight(&session_key);
                    }
                }
            })
        };
        // Abort on EVERY exit path from the turn below (including error and
        // cancellation) — the guard drops with the enclosing scope.
        let _in_flight_heartbeat = AbortOnDrop(in_flight_heartbeat);

        let llm_start = Instant::now();
        let result = octos_llm::with_router_context(
            octos_llm::RouterContext {
                session_id: Some(self.session_key.to_string()),
                turn_id: client_message_id.clone(),
            },
            tokio::time::timeout(
                self.session_timeout,
                self.agent.process_message_tracked_with_attachments(
                    &inbound.content,
                    &history,
                    image_media,
                    self.build_turn_attachment_context(
                        attachment_media,
                        attachment_prompt,
                        Self::inbound_live_video(&inbound),
                    ),
                    std::sync::Arc::clone(&token_tracker),
                ),
            ),
        )
        .await;
        let llm_latency = llm_start.elapsed();
        eprintln!(
            "[DEBUG] process_inbound: agent returned in {}ms, ok={}",
            llm_latency.as_millis(),
            result.is_ok()
        );

        // Feed latency to the gateway-local observer + (when present)
        // the AdaptiveRouter's per-session state machine. The gateway
        // owns the queue_mode flip + "⚡" chat notification (preserves
        // legacy behavior on single-provider profiles where there is no
        // router to flip). The router (when present) owns the global
        // AdaptiveMode flip, decoupled from the gateway-only UX so
        // `octos serve`'s `run_standalone_turn` benefits from the same
        // signal.
        self.responsiveness.record(llm_latency);
        if let Some(ref router) = self.adaptive_router {
            let session_id = self.session_key.to_string();
            router.record_turn_latency(&session_id, llm_latency);
        }
        if self.responsiveness.should_activate() {
            warn!(
                session = %self.session_key,
                baseline_ms = ?self.responsiveness.baseline().map(|b| b.as_millis()),
                latency_ms = llm_latency.as_millis(),
                consecutive_slow = self.responsiveness.consecutive_slow_count(),
                "sustained latency degradation detected, activating auto-protection"
            );
            self.responsiveness.set_active(true);
            self.queue_mode = QueueMode::Speculative;
            if self.adaptive_router.is_some() {
                let _ = self.out_tx.send(OutboundMessage {
                    channel: self.channel.clone(),
                    chat_id: self.chat_id.clone(),
                    content: "⚡ Detected slow responses. Enabling hedge racing + speculative queue — you won't be blocked.".to_string(),
                    reply_to: None,
                    media: vec![],
                    metadata: serde_json::json!({}),
                }).await;
            }
        } else if self.responsiveness.should_deactivate() {
            info!(session = %self.session_key, "provider recovered, reverting to normal mode");
            self.responsiveness.set_active(false);
            self.queue_mode = QueueMode::Followup;
        }

        // Reset reporter to silent (drop the stream sender → forwarder will finish)
        self.agent
            .set_reporter(Arc::new(octos_agent::SilentReporter));

        // Clear adaptive router status callback
        if let Some(ref router) = self.adaptive_router {
            router.set_status_callback(None);
        }

        // Wait for stream forwarder to complete and get its result
        let stream_result = if let Some(handle) = stream_forwarder {
            (handle.await).ok()
        } else {
            None
        };

        // Stop status indicator (if stream forwarder didn't already cancel it)
        if let Some(handle) = status_handle {
            handle.stop().await;
        }

        // Capture annotation data before match moves result
        let result = result.map(ConversationOutcome::from_result);
        let incomplete = result
            .as_ref()
            .is_ok_and(ConversationOutcome::is_incomplete);
        let incomplete_usage = incomplete.then(|| {
            result
                .as_ref()
                .ok()
                .and_then(ConversationOutcome::response)
                .expect("incomplete response")
                .token_usage
                .clone()
        });
        let annotation_data: Option<(String, u32, u32, u64)> = result
            .as_ref()
            .ok()
            .and_then(ConversationOutcome::response)
            .map(|cr| {
                (
                    cr.provider_metadata
                        .as_ref()
                        .map(|meta| meta.display_label())
                        .unwrap_or_else(|| {
                            format!("{}/{}", self.agent.provider_name(), self.agent.model_id())
                        }),
                    cr.token_usage.input_tokens,
                    cr.token_usage.output_tokens,
                    llm_latency.as_secs(),
                )
            });
        if let Some(cr) = result.as_ref().ok().and_then(ConversationOutcome::response) {
            self.record_usage_event(cr, client_message_id.as_deref(), None)
                .await;
            // Attribute this turn's real token usage so a goal continuation
            // charges its budget correctly (read by
            // `maybe_advance_goal_runtime_after_turn`).
            //
            // #1650 — include cache reads/writes (disjoint from
            // `input_tokens`) so a cache-heavy `GoalContinue` drained
            // through this SessionActor (CLI/gateway) path charges the
            // goal its TRUE cost, matching the AppUI `run_standalone_turn`
            // sum. Without this, cache-heavy goal turns on this path
            // undercount `tokens_used` and can slip past `token_budget`.
            self.last_turn_total_tokens = u64::from(cr.token_usage.input_tokens)
                .saturating_add(u64::from(cr.token_usage.output_tokens))
                .saturating_add(u64::from(cr.token_usage.cache_read_tokens))
                .saturating_add(u64::from(cr.token_usage.cache_write_tokens));
        }

        let mut turn_persistence_error: Option<String> = None;
        match result {
            Ok(
                ConversationOutcome::Complete(conv_response)
                | ConversationOutcome::Incomplete {
                    partial: conv_response,
                },
            ) => {
                let final_content = if incomplete {
                    conv_response.content.clone()
                } else {
                    finalize_assistant_content(
                        &self.session_key,
                        &self.user_workspace,
                        &conv_response.content,
                    )
                };
                // Save all messages from the agent (user msg, tool calls, tool
                // results, assistant replies) so the full context is preserved
                // for subsequent calls.
                {
                    let mut handle = self.session_handle.lock().await;
                    // Auto-generate summary from first user message
                    {
                        let session = handle.get_or_create();
                        if !is_runtime_internal_inbound
                            && session.summary.is_none()
                            && !inbound.content.trim().is_empty()
                        {
                            let summary: String = inbound.content.chars().take(100).collect();
                            session.summary = Some(summary);
                        }
                    }

                    // PR F (M8.10): cache the linear-channel fallback
                    // once per turn so intermediate Assistant/Tool rows
                    // share a stable thread_id when no `client_message_id`
                    // is supplied. See codex's PR-F review P1 #2.
                    let recovery_linear_fallback: Option<String> = if client_message_id
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .is_none()
                    {
                        Some(fallback_thread_id_for_assistant(&handle.session().messages))
                    } else {
                        None
                    };
                    let mut persisted_user_message = false;
                    for msg in &conv_response.messages {
                        if turn_persistence_error.is_some() {
                            break;
                        }
                        if is_runtime_internal_inbound
                            && !persisted_user_message
                            && msg.role == MessageRole::User
                        {
                            persisted_user_message = true;
                            debug!(
                                session = %self.session_key,
                                approval_continuation = is_approval_continuation,
                                master_continuation = is_master_continuation,
                                "skipping durable user-row persist for internal continuation"
                            );
                            continue;
                        }
                        let message_to_save =
                            if !persisted_user_message && msg.role == MessageRole::User {
                                persisted_user_message = true;
                                let mut sanitized = msg.clone();
                                sanitized.content = persisted_user_content.clone();
                                // Issue #738 fix: stamp the inbound's
                                // `client_message_id` onto the persisted user
                                // Message. The agent's `process_message`
                                // builds the user Message with
                                // `client_message_id: None` so without this
                                // override, recovery turns (whose synthetic
                                // InboundMessage carries the originating cmid
                                // in metadata) lose the cmid before reaching
                                // the SessionHandle — leaving the eventual
                                // successful retry's deliverables stranded
                                // under an orphan thread_id with no DOM bubble.
                                if sanitized.client_message_id.is_none() {
                                    sanitized.client_message_id = client_message_id.clone();
                                }
                                sanitized
                            } else {
                                let mut to_save = msg.clone();
                                // Issue #740 fix: pre-stamp `thread_id` on
                                // Assistant / Tool messages so the persisted
                                // JSONL row is pinned to THIS turn's cmid
                                // rather than letting `add_message_with_seq`
                                // derive it from the most-recent user in
                                // history (which can be a sibling rapid-fire
                                // turn that landed in the JSONL between this
                                // turn's user persist and assistant persist).
                                //
                                // PR F (M8.10): when client_message_id is
                                // absent (linear channels), use the cached
                                // recovery_linear_fallback so intermediate
                                // rows pass the fail-closed split.
                                if to_save.thread_id.is_none()
                                    && matches!(
                                        to_save.role,
                                        MessageRole::Assistant | MessageRole::Tool
                                    )
                                {
                                    if let Some(ref tid) = client_message_id {
                                        if !tid.is_empty() {
                                            to_save.thread_id = Some(tid.clone());
                                        }
                                    } else if let Some(ref tid) = recovery_linear_fallback {
                                        to_save.thread_id = Some(tid.clone());
                                    }
                                }
                                to_save
                            };
                        match handle.add_message_with_seq(message_to_save.clone()).await {
                            Ok(seq) => {
                                let committed =
                                    committed_message_or_fallback(&handle, seq, &message_to_save);
                                record_context_manager_message(
                                    &self.context_manager,
                                    &self.session_key,
                                    &self.data_dir,
                                    &committed,
                                    seq,
                                );
                            }
                            Err(e) => {
                                turn_persistence_error = Some(format!(
                                    "operation=intermediate_message session={} turn={} role={}: {e:#}",
                                    self.session_key.0,
                                    client_message_id.as_deref().unwrap_or("<linear>"),
                                    msg.role,
                                ));
                                warn!(session = %self.session_key, role = ?msg.role, error = %e, "failed to persist message");
                            }
                        }
                    }

                    // The agent's ConversationResponse puts the final assistant
                    // text in `content` but may not include it as a Message in
                    // `messages` (EndTurn returns early without appending).
                    // Persist it explicitly so session history is complete.
                    if !conv_response.content.is_empty() && turn_persistence_error.is_none() {
                        // PR A: when we know the originating cmid, build the
                        // assistant Message via the typed constructor — that
                        // requires the ThreadId argument at the type level so
                        // a future regression cannot silently drop the
                        // pre-stamp. Issue #740 fix: pre-stamp `thread_id`
                        // from the originating turn's cmid so reload pairs
                        // the assistant under the correct user bubble.
                        // Sibling fix to PR #739's M8.9 recovery path.
                        //
                        // PR F (M8.10): linear-channel fallback when no
                        // cmid is present. See site 1 above.
                        let mut assistant_msg = match client_message_id.as_deref() {
                            Some(tid) if !tid.is_empty() => Message::assistant_with_thread(
                                final_content.clone(),
                                octos_core::ThreadId::new(tid),
                            ),
                            _ => {
                                let tid =
                                    fallback_thread_id_for_assistant(&handle.session().messages);
                                Message::assistant_with_thread(
                                    final_content.clone(),
                                    octos_core::ThreadId::new(tid),
                                )
                            }
                        };
                        assistant_msg.reasoning_content = conv_response.reasoning_content.clone();
                        match handle.add_message_with_seq(assistant_msg.clone()).await {
                            Ok(seq) => {
                                let committed =
                                    committed_message_or_fallback(&handle, seq, &assistant_msg);
                                record_context_manager_message(
                                    &self.context_manager,
                                    &self.session_key,
                                    &self.data_dir,
                                    &committed,
                                    seq,
                                );
                            }
                            Err(e) => {
                                turn_persistence_error = Some(format!(
                                    "operation=final_assistant session={} turn={}: {e:#}",
                                    self.session_key.0,
                                    client_message_id.as_deref().unwrap_or("<linear>"),
                                ));
                                warn!(session = %self.session_key, error = %e, "failed to persist assistant reply");
                            }
                        }
                    }

                    // M16-D2: ContextManager owns production prompt
                    // compaction. Keep the user-facing session history raw
                    // here; rewriting it through the legacy in-memory
                    // compactor would create a second model-context truth and
                    // force a stale rebuild over the compacted context ledger.
                }

                // Phase 4: suspend-and-resume human approval (see
                // process_inbound_speculative for rationale). The turn is
                // over — release the concurrency permit before suspending.
                if turn_persistence_error.is_none() {
                    if let Some(draft) = conv_response.pending_approval.clone() {
                        drop(_permit);
                        self.handle_pending_approval(&inbound, draft).await;
                        return;
                    }
                }

                // Send reply — always goes to this actor's chat (no race!)
                let content = display_incomplete(strip_think_tags(&final_content), incomplete);

                let is_cron = inbound.channel == "system" && inbound.sender_id == "cron";
                let is_silent = content.trim().is_empty()
                    || content.contains("[SILENT]")
                    || content.contains("[NO_CHANGE]");

                if turn_persistence_error.is_some() || incomplete || !(is_cron && is_silent) {
                    let display_content = if content.trim().is_empty() && !is_cron {
                        tracing::warn!(session = %self.session_key, "LLM returned empty content, sending fallback");
                        "(The model returned an empty response. Please try again.)".to_string()
                    } else {
                        content
                            .trim_start()
                            .strip_prefix("[SILENT]")
                            .or_else(|| content.trim_start().strip_prefix("[NO_CHANGE]"))
                            .unwrap_or(&content)
                            .to_string()
                    };

                    // Prepend thinking content when show_thinking is enabled
                    let display_content = if self.user_status_config.show_thinking {
                        let prefix =
                            format_thinking_prefix(conv_response.reasoning_content.as_deref());
                        format!("{prefix}{display_content}")
                    } else {
                        display_content
                    };

                    // Append annotation as last line for non-API channels
                    let display_content = if self.channel != "api" {
                        if let Some((ref model, tok_in, tok_out, secs)) = annotation_data {
                            format!(
                                "{display_content}\n\n{}",
                                format_annotation(model, tok_in as u64, tok_out as u64, secs)
                            )
                        } else {
                            display_content
                        }
                    } else {
                        display_content
                    };

                    let display_content = append_history_persistence_warning(
                        display_content,
                        turn_persistence_error.as_deref(),
                    );

                    // If stream forwarder already sent a message AND this session
                    // is active, do a final edit. When inactive, skip the edit so
                    // the reply goes through the proxy → pending buffer path.
                    let session_active = self.is_active().await;
                    let streamed = if session_active {
                        if let Some(ref sr) = stream_result {
                            if let Some(ref mid) = sr.message_id {
                                if let Some(ref si) = self.status_indicator {
                                    let _ = si
                                        .channel()
                                        .finish_stream(&self.chat_id, mid, &display_content)
                                        .await;
                                }
                                true
                            } else {
                                false
                            }
                        } else {
                            false
                        }
                    } else {
                        false
                    };

                    if !streamed {
                        // M8.10 PR #2: tag the assistant reply with the
                        // turn's thread_id so the API channel can stamp
                        // it onto the SSE `replace` event it emits.
                        let mut reply_metadata = serde_json::json!({});
                        mark_incomplete(&mut reply_metadata, incomplete);
                        if let Some(error) = turn_persistence_error.as_deref() {
                            mark_history_persistence_failure(&mut reply_metadata, error);
                        }
                        if let Some(ref tid) = client_message_id {
                            if let Some(map) = reply_metadata.as_object_mut() {
                                map.insert(
                                    "thread_id".to_string(),
                                    serde_json::Value::String(tid.clone()),
                                );
                            }
                        }
                        let _ = self
                            .out_tx
                            .send(OutboundMessage {
                                channel: self.channel.clone(),
                                chat_id: self.chat_id.clone(),
                                content: display_content,
                                reply_to: inbound_message_id.clone(),
                                media: vec![],
                                metadata: reply_metadata,
                            })
                            .await;
                    }
                }
            }
            Ok(ConversationOutcome::Failed(e)) => {
                tracing::error!(session = %self.session_key, error = %e, "agent processing failed");
                let content = format!("Error: {e}");
                let _ = persist_terminal_reply_and_fanout(
                    &self.session_handle,
                    Some(&self.context_manager),
                    &self.session_key,
                    &self.data_dir,
                    &self.out_tx,
                    &self.channel,
                    &self.chat_id,
                    inbound_message_id.clone(),
                    content,
                    vec![],
                    client_message_id.as_deref(),
                )
                .await;
            }
            Err(_) => {
                record_timeout("session_turn");
                tracing::error!(session = %self.session_key, "session processing timed out");
                let content = "Processing timed out. Please try again.".to_string();
                let _ = persist_terminal_reply_and_fanout(
                    &self.session_handle,
                    Some(&self.context_manager),
                    &self.session_key,
                    &self.data_dir,
                    &self.out_tx,
                    &self.channel,
                    &self.chat_id,
                    inbound_message_id.clone(),
                    content,
                    vec![],
                    client_message_id.as_deref(),
                )
                .await;
            }
        }

        self.snapshot_workspace_turn_if_needed(status_prompt, inbound_message_id.clone())
            .await;
        self.emit_turn_end_hook(status_prompt).await;

        // Reset per-session cancellation flag so the next message starts fresh.
        self.cancelled.store(false, Ordering::Release);

        // Send completion marker so the API channel can close the SSE stream.
        if self.channel == "api" {
            // M8.10 PR #2: tag the completion with the turn's thread_id
            // so ApiChannel stamps it onto the SSE `done` payload.
            let mut completion_metadata = serde_json::json!({"_completion": true});
            mark_incomplete(&mut completion_metadata, incomplete);
            if let Some(usage) = incomplete_usage {
                mark_incomplete_usage(&mut completion_metadata, &usage);
            }
            if let Some(ref tid) = client_message_id {
                if let Some(map) = completion_metadata.as_object_mut() {
                    map.insert(
                        "thread_id".to_string(),
                        serde_json::Value::String(tid.clone()),
                    );
                }
            }
            if let Some(error) = turn_persistence_error.as_deref() {
                mark_history_persistence_failure(&mut completion_metadata, error);
            }
            let _ = self
                .out_tx
                .send(OutboundMessage {
                    channel: self.channel.clone(),
                    chat_id: self.chat_id.clone(),
                    content: String::new(),
                    reply_to: None,
                    media: vec![],
                    metadata: completion_metadata,
                })
                .await;
        }
    }
}

/// Strip `<think>...</think>` blocks that some models embed inline.
/// Collapses runs of 3+ newlines left behind to avoid blank gaps.
fn strip_think_tags(s: &str) -> String {
    let mut result = s.to_string();
    while let Some(start) = result.find("<think>") {
        if let Some(end) = result[start..].find("</think>") {
            result.replace_range(start..start + end + "</think>".len(), "");
        } else {
            result.truncate(start);
            break;
        }
    }
    result = strip_invoke_tags(&result);
    // Collapse runs of 3+ newlines (left behind after stripping) to double newline
    while result.contains("\n\n\n") {
        result = result.replace("\n\n\n", "\n\n");
    }
    result.trim().to_string()
}

/// Strip inline XML-style tool invocation markup:
/// `<invoke name="tool">...</invoke>` and self-closing `<invoke ... />`.
fn strip_invoke_tags(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;

    loop {
        let Some(start) = rest.find("<invoke") else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..start]);
        let from_tag = &rest[start..];

        let Some(open_end) = from_tag.find('>') else {
            out.push_str(from_tag);
            break;
        };
        let open_tag = &from_tag[..=open_end];
        let after_open = &from_tag[open_end + 1..];

        if open_tag.trim_end().ends_with("/>") {
            rest = after_open;
            continue;
        }

        if let Some(close_rel) = after_open.find("</invoke>") {
            rest = &after_open[close_rel + "</invoke>".len()..];
        } else {
            // Unclosed invoke tag: drop the remainder to avoid leaking tool markup.
            break;
        }
    }

    out
}

/// Format token count with K suffix for readability (e.g. 22173 → "22.2K").
fn fmt_tokens(n: u64) -> String {
    if n >= 1000 {
        format!("{:.1}K", n as f64 / 1000.0)
    } else {
        n.to_string()
    }
}

/// Format annotation line: model · tokens in/out · duration
fn format_annotation(model: &str, tok_in: u64, tok_out: u64, secs: u64) -> String {
    format!(
        "_{model} · {in_} in · {out_} out · {secs}s_",
        in_ = fmt_tokens(tok_in),
        out_ = fmt_tokens(tok_out),
    )
}

/// Format reasoning/thinking content for display, prepended to the response.
/// Truncates long reasoning to avoid flooding the channel.
fn format_thinking_prefix(reasoning: Option<&str>) -> String {
    const MAX_THINKING_LEN: usize = 1000;
    match reasoning {
        Some(r) if !r.trim().is_empty() => {
            let trimmed = r.trim();
            let display = if trimmed.chars().count() > MAX_THINKING_LEN {
                let truncated: String = trimmed.chars().take(MAX_THINKING_LEN).collect();
                format!("{truncated}...")
            } else {
                trimmed.to_string()
            };
            format!("💭 *Thinking:*\n{display}\n\n---\n\n")
        }
        _ => String::new(),
    }
}

#[cfg(test)]
#[path = "session_actor_tests.rs"]
mod tests;

/// evo-goal-verifier GAP-6/7 test hook: construct a SessionActor directly
/// with the pieces the goal-accountant path reads (session_handle, verifier
/// lane, data_dir) so the REAL `maybe_advance_goal_runtime_after_turn` can
/// be driven end-to-end without a full registry bootstrap.
#[cfg(test)]
#[allow(clippy::too_many_arguments, private_interfaces)]
pub(crate) fn session_actor_for_goal_test(
    session_key: SessionKey,
    agent: Arc<Agent>,
    session_handle: Arc<Mutex<SessionHandle>>,
    out_tx: mpsc::Sender<OutboundMessage>,
    inbox: mpsc::Receiver<ActorMessage>,
    self_tx: mpsc::Sender<ActorMessage>,
    data_dir: std::path::PathBuf,
    goal_verifier_llm: Option<Arc<dyn LlmProvider>>,
) -> SessionActor {
    let (dummy_spawn_tx, _dummy_spawn_rx): (
        mpsc::Sender<ActorMessage>,
        mpsc::Receiver<ActorMessage>,
    ) = mpsc::channel(1);
    let actor = SessionActor {
        start: None,
        publish: None,
        startup_complete: Arc::new(AtomicBool::new(false)),
        ticket: None,
        construction_semaphore: None,
        session_key,
        channel: "api".to_owned(),
        chat_id: String::new(),
        tenant_id: None,
        gateway_permissions: None,
        permission_binding_stale: false,
        inbox,
        agent,
        hooks: None,
        hook_context: None,
        session_handle,
        out_tx,
        status_indicator: None,
        sender_user_id: None,
        user_status_config: UserStatusConfig::default(),
        data_dir: data_dir.clone(),
        usage_ledger: None,
        session_usage: octos_agent::SharedSessionUsage::default(),
        max_history: Arc::new(std::sync::atomic::AtomicUsize::new(50)),
        idle_timeout: Duration::from_secs(60),
        session_timeout: Duration::from_secs(120),
        semaphore: Arc::new(tokio::sync::Semaphore::new(4)),
        global_shutdown: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        cancelled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        queue_mode: QueueMode::Followup,
        responsiveness: ResponsivenessObserver::new(),
        adaptive_router: None,
        lane_routing: None,
        memory_store: None,
        usage_profile_id: "gap67-prof".to_owned(),
        active_overflow_tasks: Arc::new(std::sync::atomic::AtomicU32::new(0)),
        overflow_cancelled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        active_sessions: Arc::new(RwLock::new(
            ActiveSessionStore::open(std::path::Path::new("/tmp/octos-gap67-active-sessions"))
                .expect("active session store"),
        )),
        user_workspace: data_dir.clone(),
        cron_tool: None,
        self_tx,
        pending_approvals: HumanPendingApprovalStore::default(),
        approvals_audit: Arc::new(crate::approvals_audit::ApprovalsAuditLog::new(
            &data_dir,
            crate::approvals_audit::ApprovalsAuditConfig::from_env(),
        )),
        persistent_retry_state: Arc::new(std::sync::Mutex::new(LoopRetryState::default())),
        context_manager: Arc::new(std::sync::Mutex::new(ContextManager::new("gap67", None))),
        episode_handoff: None,
        retry_state_path: Some(data_dir.clone().join("retry_state.json")),
        recovered_tasks: Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
        consecutive_recovery_turns: Arc::new(std::sync::Mutex::new(0)),
        current_command_cmid: None,
        last_turn_total_tokens: 0,
        goal_verifier_llm,
    };
    let _ = dummy_spawn_tx;
    actor
}

//! UI Protocol v1 WebSocket transport.

/// `let v = or_reply!(ws, id, result);` unwraps `Ok`, or sends the `Err` as the
/// RPC error reply for `id` and returns (or runs the given exit, e.g. `continue`).
macro_rules! or_reply {
    ($ws:expr, $id:expr, $result:expr) => {
        or_reply!($ws, $id, $result, return)
    };
    ($ws:expr, $id:expr, $result:expr, $exit:expr) => {
        match $result {
            Ok(value) => value,
            Err(error) => {
                let _ = send_rpc_error($ws, Some($id), error);
                $exit
            }
        }
    };
}

use octos_ui_protocol::ui_protocol::user_question_cancelled_reasons;

#[path = "oup/server_runtime.rs"]
pub(crate) mod server_runtime;
pub use server_runtime::ServerRuntime;
#[path = "ui_protocol_chat_connector.rs"]
mod chat_connector;
#[cfg(unix)]
#[path = "ui_protocol_delivered_text.rs"]
mod delivered_text;
#[path = "ui_protocol_transport/dto.rs"]
mod dto;
#[path = "ui_protocol_durable_delivery.rs"]
mod durable_delivery;
#[path = "ui_protocol_external_turns.rs"]
mod external_turns;
#[path = "ui_protocol_im_bridge.rs"]
pub mod im_bridge;
#[path = "ui_protocol_im_config.rs"]
mod im_config;
#[path = "ui_protocol_im_feishu.rs"]
mod im_feishu;
#[path = "ui_protocol_transport/im_status.rs"]
pub mod im_status;
#[path = "ui_protocol_im_telegram.rs"]
mod im_telegram;
#[path = "ui_protocol_im_wecom.rs"]
mod im_wecom;
#[path = "ui_protocol_installed_skills.rs"]
mod installed_skills;
#[path = "ui_protocol_memory_entries.rs"]
mod memory_entries;
#[path = "ui_protocol_memory_profile.rs"]
mod memory_profile;
#[path = "ui_protocol_memory_records.rs"]
mod memory_records;
use memory_profile::{auth_or_error, resolve_memory_profile_id, resolve_memory_profile_runtime};
#[path = "ui_protocol_background_runs.rs"]
pub(super) mod background_run_rpc;
#[path = "ui_protocol_browser.rs"]
mod browser_view;
#[path = "ui_protocol_cover_workflow.rs"]
mod cover_workflow;
#[path = "ui_protocol_doctor.rs"]
mod doctor_rpc;
#[path = "ui_protocol_group_bindings.rs"]
mod group_bindings;
#[path = "ui_protocol_mcp_text.rs"]
mod mcp_text;
#[path = "ui_protocol_memory_requests.rs"]
mod memory_requests;
#[path = "ui_protocol_notifications.rs"]
mod notification_rpc;
#[path = "ui_protocol_pptx_dispatch.rs"]
mod pptx_dispatch;
#[cfg(unix)]
#[path = "ui_protocol_session_instructions.rs"]
mod session_instructions;
#[path = "ui_protocol_session_turn_service.rs"]
mod session_turn_service;
#[path = "ui_protocol_skill_workflow.rs"]
mod skill_workflow;
#[path = "ui_protocol_spend.rs"]
mod spend_rpc;
#[path = "ui_protocol_turn_connection.rs"]
mod turn_connection;
#[path = "ui_protocol_persistence.rs"]
mod ui_protocol_persistence;
#[path = "ui_protocol_workflow_activity.rs"]
mod workflow_activity;
#[path = "ui_protocol_workspace_team.rs"]
mod workspace_team_rpc;
#[path = "ui_protocol_transport/writer.rs"]
mod writer;
use super::delivered_media::store_delivered_media_copies;
pub(crate) use dto::*;
pub use im_config::start_serve_im;
pub(crate) use octos_ui_protocol::autonomy_rpc::{AutonomyCommand, parse_autonomy_command};
use session_turn_service::{SessionTurnService, TurnCaller};
use turn_connection::TurnConnection;

use durable_delivery::{
    emit_session_compact_notifications, prepare_durable_send, prepare_lifecycle_send,
    warn_ledger_failure,
};
use memory_entries::{handle_memory_delete, handle_memory_edit, handle_memory_entries};
use memory_requests::{handle_memory_promote, handle_memory_request};
use ui_protocol_persistence::*;

use crate::api::session_side_metadata::{
    SessionCompactionStore, SessionSideEntry, session_side_get, session_side_insert,
};
use crate::peers::workspace_team;
use crate::runtime::session_permissions::{
    SessionPermissionError, StoredSessionPermissionProfile, session_permission_profiles,
};

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex as StdMutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use axum::Extension;
use axum::extract::State;
use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::http::{HeaderMap, Uri};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use futures::{FutureExt, StreamExt};
use octos_agent::{
    BackgroundResultKind, BackgroundResultPayload, PromptContextManager, PromptContextPhase,
    PromptContextReport, PromptContextRequest, ToolApprovalDecision, ToolApprovalRequest,
    UserQuestionOutcome, UserQuestionRequest,
};
use octos_core::{
    AgentId, InboundMessage, MAIN_PROFILE_ID, Message, MessageOrigin, MessageRole, SessionKey,
    TaskId,
};
use octos_llm::pricing::model_pricing;
use octos_ui_protocol::app_ui_codec::{self, AppUiFrame, MAX_TEXT_FRAME_BYTES};
use octos_ui_protocol::ui_protocol::{
    AgentOutputDeltaEvent, AgentUpdatedEvent, ApprovalAutoResolvedEvent, ApprovalCancelledEvent,
    ApprovalCommandDetails, ApprovalDecidedEvent, ApprovalDecision, ApprovalId,
    ApprovalRenderHints, ApprovalRequestedEvent, ApprovalTypedDetails, AttachmentOwnerV2,
    CRON_MANAGEMENT_FEATURE, ContentBulkDeleteParams, ContentDeleteParams, ContentListParams,
    ContextCompactionCompletedEvent, ContextCompactionStartedEvent,
    ContextNormalizationReportedEvent, CronListParams, CronToggleParams, EnvelopeTokenUsage,
    EnvelopeV2, EnvelopeV2Notification, FileRef, HydratedMessage, HydratedTurn, InputItem,
    MEMORY_INGEST_MAX_RECORDS, MEMORY_SEARCH_DEFAULT_LIMIT, MEMORY_SEARCH_MAX_LIMIT,
    MemoryEntityParams, MemoryIngestParams, MemoryLoadParams, MemoryOverviewParams,
    MemorySearchParams, MessageDeltaEvent, MessageMeta, OutputCursor, PayloadV2, PeerClosedEvent,
    PeerStagedEvent, PeerUpdatedEvent, ProfileDeleteParams, ProfileDeleteResult, ProfileListEntry,
    ProfileListParams, ProfileListResult, ProfileSetDefaultParams, ProfileSetDefaultResult,
    ReplayLossyEvent, RpcError, RpcErrorResponse, RpcRequest, RpcResponse,
    SESSION_APPEND_MESSAGE_MAX_CONTENT_CHARS, SESSION_APPEND_MESSAGE_MAX_SOURCE_CHARS,
    SESSION_HYDRATE_INCLUDE_MAX, SESSION_MESSAGES_PAGE_DEFAULT_LIMIT,
    SESSION_MESSAGES_PAGE_MAX_LIMIT, SESSION_MESSAGES_PAGE_MAX_OFFSET, SESSION_TITLE_SET_MAX_CHARS,
    SessionAppendMessageParams, SessionAppendMessageResult, SessionBtwParams, SessionDeleteParams,
    SessionFilesListParams, SessionFilesReadParams, SessionHydrateParams, SessionHydrateResult,
    SessionListParams, SessionMessagesPageParams, SessionOpenParams, SessionOpenResult,
    SessionOpened, SessionOrchestrationEvent, SessionRollbackParams, SessionRollbackResult,
    SessionSnapshotParams, SessionStatusGetParams, SessionTasksListParams, SessionTitleSetParams,
    SessionWorkspaceGetParams, SkillActionJobUpdatedEvent, SystemStatusGetParams,
    TaskArtifactListParams, TaskArtifactListResult, TaskArtifactReadParams, TaskArtifactReadResult,
    TaskArtifactRecord, TaskCancelParams, TaskCancelResult, TaskListEntry, TaskListParams,
    TaskListResult, TaskOutputDeltaEvent, TaskRestartFromNodeParams, TaskRestartFromNodeResult,
    TaskRuntimeState as UiTaskRuntimeState, TaskUpdatedEvent, ThreadGraphEntry,
    ThreadGraphGetParams, ThreadGraphGetResult, TurnCompletedEvent, TurnErrorEvent,
    TurnErrorPartialResult, TurnId, TurnInterruptParams, TurnInterruptResult, TurnLifecycleState,
    TurnSessionResult, TurnStartParams, TurnStateGetParams, TurnStateGetResult, TurnTerminalError,
    TurnTerminalOutcome, UI_PROTOCOL_FEATURE_APPROVAL_TYPED_V1,
    UI_PROTOCOL_FEATURE_AUXILIARY_REST_TO_WS_V1, UI_PROTOCOL_FEATURE_BACKGROUND_ACTIVITY_V1,
    UI_PROTOCOL_FEATURE_CATALOG_BOOTSTRAP_V1, UI_PROTOCOL_FEATURE_CODING_AGENT_CONTROL_V1,
    UI_PROTOCOL_FEATURE_CODING_AUTONOMY_V1, UI_PROTOCOL_FEATURE_CODING_GOAL_RUNTIME_V1,
    UI_PROTOCOL_FEATURE_CODING_LOOP_RUNTIME_V1, UI_PROTOCOL_FEATURE_CODING_MONITOR_RUNTIME_V1,
    UI_PROTOCOL_FEATURE_CONTEXT_LIFECYCLE_V1, UI_PROTOCOL_FEATURE_CONTEXT_SEMANTIC_CACHE_V1,
    UI_PROTOCOL_FEATURE_FILE_ATTACHED_V1, UI_PROTOCOL_FEATURE_HARNESS_TASK_ARTIFACTS_V1,
    UI_PROTOCOL_FEATURE_HARNESS_TASK_CONTROL_V1, UI_PROTOCOL_FEATURE_MEMORY_SESSION_SCOPE_V1,
    UI_PROTOCOL_FEATURE_PANE_SNAPSHOTS_V1, UI_PROTOCOL_FEATURE_PLAN_TODOS_V1,
    UI_PROTOCOL_FEATURE_PROJECTION_ENVELOPE_V2, UI_PROTOCOL_FEATURE_REVIEW_START_V1,
    UI_PROTOCOL_FEATURE_SESSION_HYDRATE_V1, UI_PROTOCOL_FEATURE_SESSION_SANDBOX_V1,
    UI_PROTOCOL_FEATURE_SESSION_WORKSPACE_CWD_V1, UI_PROTOCOL_FEATURE_SPAWN_COMPLETE_V1,
    UI_PROTOCOL_FEATURE_THREAD_GRAPH_V1, UI_PROTOCOL_FEATURE_TURN_STATE_GET_V1,
    UI_PROTOCOL_FEATURE_TURN_STEER_ACTIVE_ONLY_V1, UI_PROTOCOL_FEATURE_TURN_STEER_DROPPED_V1,
    UI_PROTOCOL_FEATURE_USER_QUESTION_V1, UI_PROTOCOL_FEATURE_VOICE_AUDIO_V1, UiAgentRecord,
    UiArtifactPaneItem, UiArtifactPaneSnapshot, UiCommand, UiContextCompactionRecord,
    UiContextNormalizationReport, UiContextState, UiCursor, UiFileMutationNotice, UiGitHistoryItem,
    UiGitPaneSnapshot, UiGitStatusItem, UiNotification, UiPaneSnapshot, UiPaneSnapshotLimitation,
    UiProgressEvent, UiProgressMetadata, UiProtocolCapabilities, UiRpcResult, UiWorkspacePaneEntry,
    UiWorkspacePaneSnapshot, UnsupportedCapabilityReport, UserQuestionCancelledEvent,
    UserQuestionRequestedEvent, UserQuestionRespondParams, VoiceAudioChunkEvent, WorkMode,
    approval_cancelled_reasons, approval_kinds, hydrate_sections, thread_status,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufWriter};
use tokio::sync::{Mutex as TokioMutex, mpsc, oneshot};
use tokio::task::AbortHandle;
use tracing::{Instrument, debug, info, warn};

use super::AppState;
use super::metrics::MetricsReporter;
use super::router::AuthIdentity;
use super::skill_action_jobs::{
    DismissError, SkillActionJobRecord, SkillActionProjectionMetadata, dismiss_skill_action_job,
    load_skill_action_jobs, project_skill_action_job, project_skill_action_jobs,
    visible_skill_action_jobs, with_skill_action_result,
};
use super::ui_protocol_audit::log_decision_tracing;
use super::ui_protocol_ledger::{
    ConnectionId, LedgerConfig, LedgerError, LedgeredUiProtocolEvent, UiProtocolLedger,
    UiProtocolLedgerEvent, spawn_eviction_task,
};
use super::ui_protocol_progress::{
    ProgressMappingContext, UiProgressMapping, background_task_to_progress_json, map_progress_json,
    replay_task_updated_notification,
};
use super::ui_protocol_sanitize::sanitize_display_path;
use super::ui_protocol_scope::{ApprovalScopeKind, match_key_for};
use super::ui_protocol_task_output;
use super::voice_turn::VoiceAsrStatus;
use super::ws_slash;
// Phase 3 (goal-in-chat): the contract stores now live outside the `api` gate
// so `octos chat --peers` shares the identical process-global registry.
use crate::autonomy::agent_orchestrator::{
    AgentArtifactReadRequest, AgentListRequest, AgentOrchestrator, AgentOutputRequest,
    AgentRequest, FleetKeeperSeed, GoalSessionRequest, GoalSetRequest, InProcessAgentOrchestrator,
    LoopControlKind, LoopControlRequest, LoopCreateRequest, LoopListRequest, MonitorControlKind,
    MonitorControlRequest, MonitorCreateRequest, MonitorListRequest, NativeSpecialistAppUiEvent,
    NativeSpecialistLaunchRequest, default_agent_orchestrator, master_continuation_prompt,
    master_continuation_reason_name, monitor_invalid_spec_error, parse_agent_output_cursor,
    upsert_background_task_agent, wire_key_from_goal_key,
};
use crate::autonomy::master_continuation_scheduler::{
    MasterContinuationReason, MasterContinuationRuntimeState, QueuedMasterContinuation,
};
use crate::autonomy::specialist_runner::{
    AppUiSupervisorEventSink, SpecialistArtifactSpec, SupervisedCliSpecialist,
    SupervisedSpecialistSpec, run_supervised_cli_specialist,
};
use crate::context_manager::{
    CompactContextPolicy, ContextCompactionBudgetOutcome, ContextCompactionRecord,
    ContextCompactionStatus, ContextEventKind, ContextManager, ForkPolicy, PromptBuildPolicy,
    PromptFrame, context_ledger_path, load_context_manager_snapshot,
    load_or_rebuild_context_manager, persist_context_manager_snapshot, prompt_message_matches,
    record_prompt_messages_not_covered_by_context,
};
use crate::peers::*;
use crate::ui_stores::UiProtocolContractStores;
use crate::ui_stores::approvals::PendingApprovalStore;
use crate::ui_stores::diff::PendingDiffPreviewStore;
use crate::ui_stores::questions::PendingQuestionStore;
use crate::ui_stores::scope::{MatchKey, ScopePolicy};
use crate::ui_stores::voice_admission::VoiceAdmissionClaim;
use crate::usage_ledger::{
    PersistentUsageLedger, USAGE_LEDGER_FILE, UsageCostSource, UsageEvent, UsageTotals,
};
use crate::user_store::UserRole;

#[path = "oup/connection.rs"]
mod connection;
#[path = "oup/constants.rs"]
mod constants;
#[path = "oup/context_compaction.rs"]
mod context_compaction;
#[path = "oup/driver.rs"]
mod driver;
#[path = "oup/rpc_autonomy.rs"]
mod rpc_autonomy;
#[path = "oup/rpc_history_append.rs"]
mod rpc_history_append;

#[path = "oup/rpc_history_content.rs"]
mod rpc_history_content;
#[path = "oup/rpc_peers.rs"]
mod rpc_peers;
#[path = "oup/rpc_pending.rs"]
mod rpc_pending;
#[path = "oup/rpc_profile_secrets.rs"]
mod rpc_profile_secrets;

#[path = "oup/rpc_peer_auth_rotate.rs"]
mod rpc_peer_auth_rotate;

#[path = "oup/rpc_profile.rs"]
mod rpc_profile;
#[path = "oup/rpc_profile_llm.rs"]
mod rpc_profile_llm;
#[path = "oup/rpc_session.rs"]
mod rpc_session;
#[path = "oup/rpc_skills.rs"]
pub(crate) mod rpc_skills;
#[path = "oup/rpc_turn.rs"]
pub(crate) mod rpc_turn;
#[path = "oup/turn_agent_task.rs"]
mod turn_agent_task;
#[path = "oup/turn_context.rs"]
mod turn_context;
#[path = "oup/turn_events.rs"]
mod turn_events;
#[path = "oup/turn_finish.rs"]
mod turn_finish;
#[path = "oup/turn_goal.rs"]
mod turn_goal;
#[path = "oup/turn_helpers.rs"]
mod turn_helpers;
#[path = "oup/turn_interrupt.rs"]
mod turn_interrupt;
#[path = "oup/turn_prompt.rs"]
mod turn_prompt;
#[path = "oup/turn_review.rs"]
mod turn_review;
#[path = "oup/turn_roster.rs"]
mod turn_roster;
#[path = "oup/turn_service.rs"]
mod turn_service;
#[path = "oup/turn_tools.rs"]
mod turn_tools;
#[path = "oup/turn_voice.rs"]
mod turn_voice;
#[path = "oup/turn_voice_input.rs"]
mod turn_voice_input;
#[path = "oup/turn_wrapup.rs"]
mod turn_wrapup;
#[path = "oup/wire_delivery.rs"]
mod wire_delivery;

use connection::*;
use constants::*;
use context_compaction::*;
use driver::*;
use rpc_autonomy::*;
use rpc_history_content::*;
use rpc_peers::*;
use rpc_pending::*;
use rpc_profile::*;
use rpc_profile_llm::*;
use rpc_session::*;
use rpc_skills::*;
use rpc_turn::*;
use turn_helpers::*;
use turn_review::*;
use turn_service::*;
use wire_delivery::*;

pub use driver::{
    EmbeddedStdioControl, embedded_stdio_connection_with_io, stdio_connection, ws_handler,
};
pub use rpc_peers::enqueue_boot_owed_peer_fleet_synthesis;
pub use rpc_profile_llm::ProfileRuntimeStatus;
pub use rpc_turn::{
    spawn_background_activity_sink, spawn_global_master_continuation_drain,
    spawn_monitor_expired_sink,
};

pub(crate) use connection::{
    ActiveTurn, ConnectionMetrics, ConnectionUiFeatures, FrameSink, SendError,
    SessionContextStatusStore, SessionWorkspaceStore, WsConnection,
};
pub(crate) use constants::{MAX_ACTIVE_SKILL_ACTION_BATCHES, SharedActiveTurns};
pub(crate) use context_compaction::{
    AppUiContextPersistLocks, AppUiSessionContextManagerRegistry, SessionOpenProfileStore,
    clear_session_side_metadata, event_ledger, prompt_cache_lane_identity,
    session_bound_profile_id,
};
pub(crate) use driver::{
    SessionIngressScope, WireContextWindow, parse_raw_params, ws_handler_for_session_ingress,
};
pub(crate) use rpc_peers::mark_reopened_peer_synthesized_through;
pub(crate) use rpc_profile::{
    create_or_get_local_solo_profile, mcp_status_list_result, supports_local_solo_profile_create,
    supports_server_shutdown,
};
pub(crate) use rpc_profile_llm::{
    ProfileLlmRuntimeTransition, commit_profile_llm_runtime_transition, raw_scoped_llm_profile_id,
    snapshot_context_for_session,
};
pub(crate) use rpc_session::{
    ensure_session_profile_runtime, refresh_profile_runtime_after_profile_update,
    resolve_session_profile_runtime, session_workspace_root_for_profile,
    session_workspace_root_for_state, validate_session_scope,
};
#[cfg(any(test, feature = "test-util"))]
pub(crate) use rpc_turn::TURN_ADMISSION_TEST_PAUSES;
pub(crate) use rpc_turn::{TurnAdmission, session_has_active_turn};
pub(crate) use turn_helpers::{SteerReturnSink, runtime_unavailable_error, settle_leftover_steers};
pub(crate) use turn_review::peer_send_input_occurrence_id;
pub(crate) use wire_delivery::{send_rpc_error, send_rpc_result};

#[path = "session_history.rs"]
mod session_history;
#[path = "session_history_search.rs"]
mod session_history_search;

include!("ui_protocol_session_open_quota.rs");

#[path = "postturn_context_batch.rs"]
mod postturn_context_batch;

#[path = "progress_delivery.rs"]
mod progress_delivery;

#[path = "ui_protocol_turn_commit.rs"]
mod turn_commit;

#[path = "ui_protocol_session_authorization.rs"]
mod session_authorization;

include!("ui_protocol_session_discovery.rs");
include!("ui_protocol_chat_workspace.rs");
include!("ui_protocol_session_store.rs");

include!("ui_protocol_hydrate_handler.rs");
include!("ui_protocol_hydrate_response.rs");

include!("ui_protocol_turn_projection.rs");

// This WS-to-REST adapter forwards the request headers and auth identity
// alongside the connection state and negotiated features, pushing the
// handler past clippy's 7-arg lint; the parameters are a flat dependency
// list, not a missing struct.
include!("ui_protocol_session_list.rs");
include!("ui_protocol_launch_resolve.rs");
include!("ui_protocol_session_mutations.rs");

include!("ui_protocol_file_mutation_diff.rs");
include!("ui_protocol_connection_abort.rs");

#[path = "ui_protocol_peer_purge.rs"]
mod peer_purge;

#[cfg(any(test, feature = "test-util"))]
#[path = "ui_protocol_test_support.rs"]
pub(crate) mod test_support;

//! Core types, task model, and protocols for octos.
//!
//! This crate defines the foundational types used across all octos crates:
//! - Task model (Task, TaskStatus, TaskKind)
//! - Agent roles and identifiers
//! - Message protocol between agents
//! - Context and result types

pub mod abort;
pub mod agent_repo_git;
pub mod app_ui;
pub mod app_ui_codec;
pub mod autonomy_rpc;
pub mod bounded_read;
pub mod env_hygiene;
mod error;
pub mod file_handle;
pub mod gateway;
pub mod git_worktree;
pub mod media;
mod message;
pub mod notifications;
pub mod resume;
pub mod secret_redaction;
pub mod session_scope;
pub mod snapshot_shares;
pub mod spend;
mod task;
pub mod task_inputs;
#[cfg(feature = "test-tracing")]
pub mod test_tracing;
mod types;
pub mod ui_protocol;
mod utils;

pub use abort::{abort_response, is_abort_trigger};
pub use env_hygiene::{
    BLOCKED_ENV_VARS, is_registered_secret_env_name, is_secret_env_name, register_secret_env_names,
    sanitize_git_command_env, sanitize_git_config_group_env,
};
pub use error::{Error, ErrorKind, Result};
pub use gateway::{InboundMessage, METADATA_SENDER_USER_ID, MessageOrigin, OutboundMessage};
pub use git_worktree::{
    PreparedWorktree, RecordedCheckout, branch_commit_and_tree, clean_checkout_command,
    clean_checkout_path, clear_worktree_admin_entry, commit_has_regular_file,
    deliverable_commit_command, git_ref_exists, inspect_recorded_checkout, is_git_repo,
    is_work_checkout, new_work_checkout, prepare_clean_checkout_dir, prepare_fleet_worktree,
    probe_git_repo, recovery_snapshot_command, remove_checkout_keep_branch, sweep_task_checkouts,
    worktree_populate_command,
};
pub use message::AgentMessage;
pub use resume::{ReplacementStateRef, SanitizeError, SanitizeOutcome, SessionSanitizeReport};
pub use session_scope::{
    DEFAULT_MULTI_TENANT_SHARED_ZONE_NAMES, HiddenFolders, MULTI_TENANT_USERS_DIR_NAME,
    MULTI_TENANT_WORKSPACE_DIR_NAME, PathClassification, ReadOnlyView,
    SESSION_SCOPE_SCHEMA_VERSION, ScopeMode, SessionScope, SessionScopeError, canonical_root_lossy,
    canonicalize_lossy, canonicalize_skill_read_zones, is_safe_session_id,
};
pub use task::{
    DecisionRecord, FileRecord, SESSION_SUMMARY_SCHEMA_VERSION, STALE_DECISION_PREFIX,
    SessionSummary, TASK_RESULT_SCHEMA_VERSION, Task, TaskContext, TaskKind, TaskResult,
    TaskStatus, TokenUsage, UnsupportedSessionSummaryVersion,
};
pub use types::{
    AgentId, ClientMessageId, EpisodeRef, IdentityError, IdentityKind, MAIN_PROFILE_ID,
    MESSAGE_PARTICIPANT_MAX_BYTES, Message, MessageRole, SessionKey, TaskId, ThreadId, ToolCall,
    TurnId, is_reserved_channel_name,
};
pub use ui_protocol::{EventEnvelope, TurnContext};
pub use utils::{
    SAFE_FILENAME_MAX_BYTES, TruncatedBy, TruncationReport, constant_time_eq, safe_filename,
    tool_output_limit, truncate_head_tail, truncate_head_tail_report, truncate_utf8,
    truncated_utf8,
};

//! Minimal Octos UI Protocol (OUP v2) wire types, JSON-RPC 2.0 codec, and shared REST DTOs.
//!
//! Aligned with the `v3-slim` minimal API surface for `octos` <-> `octoscode-web`.

pub mod board;
pub mod notebook;
pub mod oasp;
pub mod peers;
pub mod rpc;
pub mod tree;
pub mod types;

pub use board::*;
pub use notebook::*;
pub use oasp::*;
pub use peers::*;
pub use rpc::*;
pub use tree::*;
pub use types::*;

/// Protocol identifier negotiated for Octos 3.0 OUP v2 (slim wire surface).
pub const UI_PROTOCOL_V2: &str = "octos-ui/v2";

/// Schema version for OUP v2 payloads.
pub const UI_PROTOCOL_V2_SCHEMA_VERSION: u32 = 2;

/// Active protocol schema version advertised by this crate (OUP v2).
pub const UI_PROTOCOL_SCHEMA_VERSION: u32 = UI_PROTOCOL_V2_SCHEMA_VERSION;

/// Capabilities envelope schema version advertised by `config/capabilities/list`.
pub const UI_PROTOCOL_CAPABILITIES_SCHEMA_VERSION: u32 = 2;

/// Legacy Octos 2.x OUP v1 protocol identifier; retained only for migration and compatibility checks.
#[deprecated(note = "Octos 3.0 speaks OUP v2 (`UI_PROTOCOL_V2`)")]
pub const UI_PROTOCOL_V1: &str = "octos-ui/v1alpha1";

/// JSON-RPC version string.
pub const JSON_RPC_VERSION: &str = "2.0";

/// Maximum accepted JSON-RPC text frame size (1 MiB).
pub const MAX_TEXT_FRAME_BYTES: usize = 1024 * 1024;

/// Supported feature flags advertised by `config/capabilities/list`.
pub mod features {
    pub const APPROVAL_TYPED_V1: &str = "approval.typed.v1";
    pub const SESSION_WORKSPACE_CWD_V1: &str = "session.workspace_cwd.v1";
    pub const STATE_SESSION_HYDRATE_V1: &str = "state.session_hydrate.v1";
    pub const STATE_TURN_STATE_GET_V1: &str = "state.turn_state_get.v1";
    pub const TURN_EFFORT_DEFAULT_V1: &str = "turn.effort_default.v1";
    pub const TURN_STEER_ACTIVE_ONLY_V1: &str = "turn.steer_active_only.v1";
    pub const TURN_FOLLOW_UP_V1: &str = "turn.follow_up.v1";
    pub const EVENT_TURN_STEER_DROPPED_V1: &str = "event.turn_steer_dropped.v1";
    pub const SESSION_FILES_READ_V1: &str = "session.files.read.v1";
    pub const EVENT_FILE_ATTACHED_V1: &str = "event.file_attached.v1";
    pub const USER_QUESTION_V1: &str = "user_question.v1";
    pub const PLAN_TODOS_V1: &str = "plan.todos.v1";
    pub const ONBOARDING_WORKSPACE_BROWSE_V1: &str = "onboarding.workspace_browse.v1";
    pub const MCP_CONNECTOR_MANAGE_V1: &str = "mcp.connector.manage.v1";
    pub const GOALS_V1: &str = "goals.v1";
    pub const NOTEBOOK_V1: &str = "notebook.v1";
    pub const NOTEBOOK_NOTE_IF_UNCHANGED_V1: &str = "notebook.note_if_unchanged.v1";
    pub const MEMORY_V1: &str = "memory.v1";
    pub const PEERS_V1: &str = "peers.v1";
    pub const PEERS_APP_BINDING_V1: &str = "peers.app_binding.v1";
    pub const BOARD_V1: &str = "board.v1";
    pub const OASP_CONTROL_V1: &str = "oasp.control.v1";
    pub const CODEMODE_V1: &str = "codemode.v1";
    pub const SESSION_TREE_V1: &str = "session.tree.v1";
    pub const SESSION_CHECKPOINTS_V1: &str = "session.checkpoints.v1";
    pub const EXTENSIONS_V1: &str = "extensions.v1";
    pub const COMMANDS_V1: &str = "commands.v1";
    pub const TEAM_WORKSPACES_V1: &str = "team.workspaces.v1";
    pub const TEAM_CONDITIONAL_WRITES_V1: &str = "team.conditional-writes.v1";

    pub const BASE_FEATURES: &[&str] = &[
        APPROVAL_TYPED_V1,
        SESSION_WORKSPACE_CWD_V1,
        STATE_SESSION_HYDRATE_V1,
        STATE_TURN_STATE_GET_V1,
        TURN_EFFORT_DEFAULT_V1,
        SESSION_FILES_READ_V1,
        EVENT_FILE_ATTACHED_V1,
        USER_QUESTION_V1,
        PLAN_TODOS_V1,
        ONBOARDING_WORKSPACE_BROWSE_V1,
        MCP_CONNECTOR_MANAGE_V1,
        GOALS_V1,
        NOTEBOOK_V1,
        NOTEBOOK_NOTE_IF_UNCHANGED_V1,
        MEMORY_V1,
        PEERS_V1,
        PEERS_APP_BINDING_V1,
        BOARD_V1,
        OASP_CONTROL_V1,
        CODEMODE_V1,
        SESSION_TREE_V1,
        SESSION_CHECKPOINTS_V1,
        EXTENSIONS_V1,
        COMMANDS_V1,
    ];
}

/// JSON-RPC 2.0 client -> server method names.
pub mod methods {
    // Capabilities & server
    pub const CONFIG_CAPABILITIES_LIST: &str = "config/capabilities/list";
    pub const SERVER_INSTANCE_GET: &str = "server/instance.get";
    pub const SERVER_SHUTDOWN: &str = "server/shutdown";

    // Session & turn
    pub const SESSION_OPEN: &str = "session/open";
    pub const SESSION_LIST: &str = "session/list";
    pub const SESSION_HYDRATE: &str = "session/hydrate";
    pub const SESSION_MESSAGES_PAGE: &str = "session/messages_page";
    pub const SESSION_STATUS_READ: &str = "session/status/read";
    pub const SESSION_TITLE_SET: &str = "session/title.set";
    pub const SESSION_DELETE: &str = "session/delete";
    pub const SESSION_FORK: &str = "session/fork";
    pub const SESSION_ROLLBACK: &str = "session/rollback";
    pub const SESSION_TREE_GET: &str = "session/tree/get";
    pub const SESSION_TREE_SWITCH: &str = "session/tree/switch";
    pub const SESSION_CHECKPOINTS_LIST: &str = "session/checkpoints/list";
    pub const SESSION_CHECKPOINT_RESTORE: &str = "session/checkpoint/restore";
    pub const SESSION_APPEND_MESSAGE: &str = "session/append_message";
    pub const SESSION_SEARCH: &str = "session/search";
    pub const USAGE_SUMMARY: &str = "usage/summary";
    pub const TURN_START: &str = "turn/start";
    pub const TURN_STEER: &str = "turn/steer";
    pub const TURN_FOLLOW_UP: &str = "turn/follow_up";
    pub const TURN_INTERRUPT: &str = "turn/interrupt";
    pub const TURN_STATE_GET: &str = "turn/state/get";

    // Approvals, questions & permissions
    pub const APPROVAL_RESPOND: &str = "approval/respond";
    pub const APPROVAL_SCOPES_LIST: &str = "approval/scopes/list";
    pub const USER_QUESTION_RESPOND: &str = "user_question/respond";
    pub const PERMISSION_PROFILE_LIST: &str = "permission/profile/list";
    pub const PERMISSION_PROFILE_SET: &str = "permission/profile/set";

    // Workspace files & diffs
    pub const SESSION_FILES_LIST: &str = "session/files.list";
    pub const SESSION_FILES_READ: &str = "session/files/read";
    pub const DIFF_PREVIEW_GET: &str = "diff/preview/get";
    pub const DIFF_WORKSPACE_GET: &str = "diff/workspace/get";
    pub const ONBOARDING_WORKSPACE_LIST: &str = "onboarding/workspace_list";
    pub const ONBOARDING_WORKSPACE_CREATE: &str = "onboarding/workspace_create";

    // Profile & LLM
    pub const PROFILE_LOCAL_CREATE: &str = "profile/local/create";
    pub const PROFILE_LLM_CATALOG: &str = "profile/llm/catalog";
    pub const PROFILE_LLM_LIST: &str = "profile/llm/list";
    pub const PROFILE_LLM_UPSERT: &str = "profile/llm/upsert";
    pub const PROFILE_LLM_DELETE: &str = "profile/llm/delete";
    pub const PROFILE_LLM_SELECT: &str = "profile/llm/select";
    pub const PROFILE_LLM_FETCH_MODELS: &str = "profile/llm/fetch_models";
    pub const PROFILE_LLM_TEST: &str = "profile/llm/test";

    // MCP, tools & skills
    pub const MCP_STATUS_LIST: &str = "mcp/status/list";
    pub const MCP_CONNECTOR_CREATE: &str = "mcp/connector/create";
    pub const MCP_CONNECTOR_UPDATE: &str = "mcp/connector/update";
    pub const MCP_CONNECTOR_DELETE: &str = "mcp/connector/delete";
    pub const MCP_CONNECTOR_SET_ENABLED: &str = "mcp/connector/set_enabled";
    pub const MCP_CONNECTOR_RECONNECT: &str = "mcp/connector/reconnect";
    pub const MCP_CONNECTOR_TEST: &str = "mcp/connector/test";
    pub const MCP_OAUTH_START: &str = "mcp/oauth/start";
    pub const MCP_OAUTH_COMPLETE: &str = "mcp/oauth/complete";
    pub const MCP_OAUTH_CANCEL: &str = "mcp/oauth/cancel";
    pub const MCP_OAUTH_REVOKE: &str = "mcp/oauth/revoke";
    pub const MCP_OAUTH_DEVICE_POLL: &str = "mcp/oauth/device/poll";
    pub const MCP_OAUTH_PROVIDER_LIST: &str = "mcp/oauth/provider/list";
    pub const MCP_OAUTH_PROVIDER_SET: &str = "mcp/oauth/provider/set";
    pub const MCP_OAUTH_PROVIDER_DELETE: &str = "mcp/oauth/provider/delete";
    pub const TOOL_STATUS_LIST: &str = "tool/status/list";
    pub const SKILL_LIST: &str = "skill/list";
    pub const SKILL_READ: &str = "skill/read";
    pub const SKILL_INSTALL: &str = "skill/install";
    pub const SKILL_REMOVE: &str = "skill/remove";
    pub const EXTENSION_LIST: &str = "extension/list";
    pub const COMMAND_LIST: &str = "command/list";
    pub const COMMAND_EXPAND: &str = "command/expand";

    // Goals
    pub const GOAL_LIST: &str = "goal/list";
    pub const GOAL_CREATE: &str = "goal/create";
    pub const GOAL_GET: &str = "goal/get";
    pub const GOAL_UPDATE: &str = "goal/update";
    pub const GOAL_RUN_NOW: &str = "goal/run_now";
    pub const GOAL_DELETE: &str = "goal/delete";
    pub const GOAL_RUNS_LIST: &str = "goal/runs/list";
    pub const GOAL_REDELIVER: &str = "goal/redeliver";

    // Notebook sources & notes (notebook.v1)
    pub const NOTEBOOK_SOURCE_LIST: &str = "notebook/source/list";
    pub const NOTEBOOK_SOURCE_ADD: &str = "notebook/source/add";
    pub const NOTEBOOK_SOURCE_UPDATE: &str = "notebook/source/update";
    pub const NOTEBOOK_SOURCE_REMOVE: &str = "notebook/source/remove";
    pub const NOTEBOOK_SOURCE_SEARCH: &str = "notebook/source/search";
    pub const NOTEBOOK_SOURCE_CHUNKS: &str = "notebook/source/chunks";
    pub const NOTEBOOK_NOTE_LIST: &str = "notebook/note/list";
    pub const NOTEBOOK_NOTE_UPSERT: &str = "notebook/note/upsert";
    pub const NOTEBOOK_NOTE_DELETE: &str = "notebook/note/delete";
    pub const NOTEBOOK_NOTE_PROMOTE_TO_SOURCE: &str = "notebook/note/promote_to_source";

    // Core memory (three-tier personal memory & recall index)
    pub const MEMORY_OVERVIEW: &str = "memory/overview";
    pub const MEMORY_ENTRIES: &str = "memory/entries";
    pub const MEMORY_EDIT: &str = "memory/edit";
    pub const MEMORY_DELETE: &str = "memory/delete";
    pub const MEMORY_SEARCH: &str = "memory/search";
    pub const MEMORY_LOAD: &str = "memory/load";
    pub const MEMORY_REQUEST: &str = "memory/request";
    pub const MEMORY_RECORDS: &str = "memory/records";
    pub const MEMORY_RECORD_SOURCES: &str = "memory/record_sources";
    pub const MEMORY_RECORD_DELETE: &str = "memory/record_delete";
    pub const MEMORY_INGEST: &str = "memory/ingest";
    pub const MEMORY_CONSOLIDATE: &str = "memory/consolidate";

    // Peers & host-owned app bindings (peers.v1 / peers.app_binding.v1)
    pub const PEER_PREPARE: &str = "peer/prepare";
    pub const PEER_LIST: &str = "peer/list";
    pub const PEER_GET: &str = "peer/get";
    pub const PEER_SEND_INPUT: &str = "peer/send_input";
    pub const PEER_FORK: &str = "peer/fork";
    pub const PEER_GATHER: &str = "peer/gather";
    pub const PEER_CLOSE: &str = "peer/close";
    pub const PEER_REOPEN: &str = "peer/reopen";
    pub const PEER_PURGE: &str = "peer/purge";
    pub const PEER_CONTEXT_OPEN: &str = "peer/context/open";
    pub const PEER_CONTEXT_CLOSE: &str = "peer/context/close";
    pub const PEER_TOOLS_REGISTER: &str = "peer/tools/register";
    pub const PEER_TOOL_RESULT: &str = "peer/tool/result";

    // Agent blackboard (board.v1)
    pub const BOARD_POST: &str = "board/post";
    pub const BOARD_READ: &str = "board/read";
    pub const BOARD_TASK_CREATE: &str = "board/task/create";
    pub const BOARD_TASK_LIST: &str = "board/task/list";
    pub const BOARD_TASK_CLAIM: &str = "board/task/claim";
    pub const BOARD_TASK_UPDATE: &str = "board/task/update";

    // Native OASP control (oasp.control.v1)
    pub const OASP_STATUS: &str = "oasp/status";
    pub const OASP_ANCHORS_LIST: &str = "oasp/anchors/list";
    pub const OASP_ANCHOR_PREFETCH: &str = "oasp/anchor/prefetch";
    pub const OASP_ANCHOR_DROP: &str = "oasp/anchor/drop";

    // Team workspaces
    pub const TEAM_OWNER_SET: &str = "team/owner/set";
    pub const TEAM_WORKSPACE_CREATE: &str = "team/workspace/create";
    pub const TEAM_WORKSPACE_LIST: &str = "team/workspace/list";
    pub const TEAM_WORKSPACE_FILES_LIST: &str = "team/workspace/files/list";
    pub const TEAM_WORKSPACE_PREVIEW_SIGN: &str = "team/workspace/preview/sign";
    pub const TEAM_ROSTER_GET: &str = "team/roster/get";
    pub const TEAM_INVITATION_CREATE: &str = "team/invitation/create";
    pub const TEAM_INVITATION_PREVIEW: &str = "team/invitation/preview";
    pub const TEAM_INVITATION_ACCEPT: &str = "team/invitation/accept";
    pub const TEAM_INVITATION_REVOKE: &str = "team/invitation/revoke";
    pub const TEAM_INVITATION_RESEND: &str = "team/invitation/resend";
    pub const TEAM_MEMBER_SEAT_SET: &str = "team/member/seat/set";
    pub const TEAM_MEMBER_REMOVE: &str = "team/member/remove";
    pub const TEAM_MEMBER_LOGIN_LINK: &str = "team/member/login_link";

    pub const ALL_BASE_METHODS: &[&str] = &[
        CONFIG_CAPABILITIES_LIST,
        SERVER_INSTANCE_GET,
        SESSION_OPEN,
        SESSION_LIST,
        SESSION_HYDRATE,
        SESSION_MESSAGES_PAGE,
        SESSION_STATUS_READ,
        SESSION_TITLE_SET,
        SESSION_DELETE,
        SESSION_FORK,
        SESSION_ROLLBACK,
        SESSION_TREE_GET,
        SESSION_TREE_SWITCH,
        SESSION_CHECKPOINTS_LIST,
        SESSION_CHECKPOINT_RESTORE,
        SESSION_APPEND_MESSAGE,
        SESSION_SEARCH,
        USAGE_SUMMARY,
        TURN_START,
        TURN_INTERRUPT,
        TURN_STATE_GET,
        APPROVAL_RESPOND,
        APPROVAL_SCOPES_LIST,
        USER_QUESTION_RESPOND,
        PERMISSION_PROFILE_LIST,
        PERMISSION_PROFILE_SET,
        SESSION_FILES_LIST,
        SESSION_FILES_READ,
        DIFF_PREVIEW_GET,
        DIFF_WORKSPACE_GET,
        ONBOARDING_WORKSPACE_LIST,
        ONBOARDING_WORKSPACE_CREATE,
        PROFILE_LOCAL_CREATE,
        PROFILE_LLM_CATALOG,
        PROFILE_LLM_LIST,
        PROFILE_LLM_UPSERT,
        PROFILE_LLM_DELETE,
        PROFILE_LLM_SELECT,
        PROFILE_LLM_FETCH_MODELS,
        PROFILE_LLM_TEST,
        MCP_STATUS_LIST,
        MCP_CONNECTOR_CREATE,
        MCP_CONNECTOR_UPDATE,
        MCP_CONNECTOR_DELETE,
        MCP_CONNECTOR_SET_ENABLED,
        MCP_CONNECTOR_RECONNECT,
        MCP_CONNECTOR_TEST,
        MCP_OAUTH_START,
        MCP_OAUTH_COMPLETE,
        MCP_OAUTH_CANCEL,
        MCP_OAUTH_REVOKE,
        MCP_OAUTH_DEVICE_POLL,
        MCP_OAUTH_PROVIDER_LIST,
        MCP_OAUTH_PROVIDER_SET,
        MCP_OAUTH_PROVIDER_DELETE,
        TOOL_STATUS_LIST,
        SKILL_LIST,
        SKILL_READ,
        SKILL_INSTALL,
        SKILL_REMOVE,
        EXTENSION_LIST,
        COMMAND_LIST,
        COMMAND_EXPAND,
        GOAL_LIST,
        GOAL_CREATE,
        GOAL_GET,
        GOAL_UPDATE,
        GOAL_RUN_NOW,
        GOAL_DELETE,
        GOAL_RUNS_LIST,
        GOAL_REDELIVER,
        NOTEBOOK_SOURCE_LIST,
        NOTEBOOK_SOURCE_ADD,
        NOTEBOOK_SOURCE_UPDATE,
        NOTEBOOK_SOURCE_REMOVE,
        NOTEBOOK_SOURCE_SEARCH,
        NOTEBOOK_SOURCE_CHUNKS,
        NOTEBOOK_NOTE_LIST,
        NOTEBOOK_NOTE_UPSERT,
        NOTEBOOK_NOTE_DELETE,
        NOTEBOOK_NOTE_PROMOTE_TO_SOURCE,
        MEMORY_OVERVIEW,
        MEMORY_ENTRIES,
        MEMORY_EDIT,
        MEMORY_DELETE,
        MEMORY_SEARCH,
        MEMORY_LOAD,
        MEMORY_REQUEST,
        MEMORY_RECORDS,
        MEMORY_RECORD_SOURCES,
        MEMORY_RECORD_DELETE,
        MEMORY_INGEST,
        MEMORY_CONSOLIDATE,
        PEER_PREPARE,
        PEER_LIST,
        PEER_GET,
        PEER_SEND_INPUT,
        PEER_FORK,
        PEER_GATHER,
        PEER_CLOSE,
        PEER_REOPEN,
        PEER_PURGE,
        PEER_CONTEXT_OPEN,
        PEER_CONTEXT_CLOSE,
        PEER_TOOLS_REGISTER,
        PEER_TOOL_RESULT,
        BOARD_POST,
        BOARD_READ,
        BOARD_TASK_CREATE,
        BOARD_TASK_LIST,
        BOARD_TASK_CLAIM,
        BOARD_TASK_UPDATE,
        OASP_STATUS,
        OASP_ANCHORS_LIST,
        OASP_ANCHOR_PREFETCH,
        OASP_ANCHOR_DROP,
    ];

    pub const TEAM_METHODS: &[&str] = &[
        TEAM_OWNER_SET,
        TEAM_WORKSPACE_CREATE,
        TEAM_WORKSPACE_LIST,
        TEAM_WORKSPACE_FILES_LIST,
        TEAM_WORKSPACE_PREVIEW_SIGN,
        TEAM_ROSTER_GET,
        TEAM_INVITATION_CREATE,
        TEAM_INVITATION_PREVIEW,
        TEAM_INVITATION_ACCEPT,
        TEAM_INVITATION_REVOKE,
        TEAM_INVITATION_RESEND,
        TEAM_MEMBER_SEAT_SET,
        TEAM_MEMBER_REMOVE,
        TEAM_MEMBER_LOGIN_LINK,
    ];
}

/// Server -> client push notification method names.
pub mod events {
    pub const TURN_STARTED: &str = "turn/started";
    pub const TURN_STEER_APPLIED: &str = "turn/steer_applied";
    pub const TURN_STEER_DROPPED: &str = "turn/steer_dropped";
    pub const TURN_FOLLOW_UP_APPLIED: &str = "turn/follow_up_applied";
    pub const TURN_COMPLETED: &str = "turn/completed";
    pub const TURN_FOLLOWUP_SUGGESTED: &str = "turn/followup_suggested";
    pub const SESSION_TITLE_UPDATED: &str = "session/title_updated";
    pub const TURN_ERROR: &str = "turn/error";
    pub const MODEL_RESPONSE: &str = "model/response";
    pub const MESSAGE_DELTA: &str = "message/delta";
    pub const MESSAGE_REASONING_DELTA: &str = "message/reasoning_delta";
    pub const TOOL_STARTED: &str = "tool/started";
    pub const TOOL_PROGRESS: &str = "tool/progress";
    pub const TOOL_COMPLETED: &str = "tool/completed";
    pub const APPROVAL_REQUESTED: &str = "approval/requested";
    pub const APPROVAL_AUTO_RESOLVED: &str = "approval/auto_resolved";
    pub const APPROVAL_DECIDED: &str = "approval/decided";
    pub const APPROVAL_CANCELLED: &str = "approval/cancelled";
    pub const USER_QUESTION_REQUESTED: &str = "user_question/requested";
    pub const USER_QUESTION_ANSWERED: &str = "user_question/answered";
    pub const USER_QUESTION_CANCELLED: &str = "user_question/cancelled";
    pub const FILE_ATTACHED: &str = "file/attached";
    pub const PLAN_UPDATED: &str = "plan/updated";
    pub const PROGRESS_UPDATED: &str = "progress/updated";
    pub const WARNING: &str = "warning";
    pub const PROTOCOL_REPLAY_LOSSY: &str = "protocol/replay_lossy";
    pub const TEAM_GRANT_REVOKED: &str = "team/grant/revoked";
    pub const GOAL_UPDATED: &str = "goal/updated";
    pub const NOTEBOOK_SOURCE_UPDATED: &str = "notebook/source/updated";
    pub const NOTEBOOK_NOTE_UPDATED: &str = "notebook/note/updated";
    pub const PEER_UPDATED: &str = "peer/updated";
    pub const PEER_INPUT: &str = "peer/input";
    pub const PEER_TOOL_CALL: &str = "peer/tool/call";
    pub const PEER_TOOL_CANCEL: &str = "peer/tool/cancel";
    pub const BOARD_POST_CREATED: &str = "board/post/created";
    pub const BOARD_TASK_UPDATED: &str = "board/task/updated";
    pub const BUDGET_WARNING: &str = "budget/warning";
    pub const SUBAGENT_UPDATED: &str = "subagent/updated";

    pub const ALL_BASE_EVENTS: &[&str] = &[
        TURN_STARTED,
        TURN_COMPLETED,
        TURN_FOLLOWUP_SUGGESTED,
        SESSION_TITLE_UPDATED,
        TURN_ERROR,
        MODEL_RESPONSE,
        MESSAGE_DELTA,
        MESSAGE_REASONING_DELTA,
        TOOL_STARTED,
        TOOL_PROGRESS,
        TOOL_COMPLETED,
        APPROVAL_REQUESTED,
        APPROVAL_AUTO_RESOLVED,
        APPROVAL_DECIDED,
        APPROVAL_CANCELLED,
        USER_QUESTION_REQUESTED,
        USER_QUESTION_ANSWERED,
        USER_QUESTION_CANCELLED,
        FILE_ATTACHED,
        PLAN_UPDATED,
        PROGRESS_UPDATED,
        WARNING,
        PROTOCOL_REPLAY_LOSSY,
        GOAL_UPDATED,
        NOTEBOOK_SOURCE_UPDATED,
        NOTEBOOK_NOTE_UPDATED,
        PEER_UPDATED,
        PEER_INPUT,
        PEER_TOOL_CALL,
        PEER_TOOL_CANCEL,
        BOARD_POST_CREATED,
        BOARD_TASK_UPDATED,
        BUDGET_WARNING,
        SUBAGENT_UPDATED,
    ];

    pub const TEAM_EVENTS: &[&str] = &[TEAM_GRANT_REVOKED];
}

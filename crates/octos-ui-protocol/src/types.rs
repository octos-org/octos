//! Typed payloads for OUP JSON-RPC methods, push events, and minimal auth/admin REST APIs.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

// ---------------------------------------------------------------------------
// Auth & User REST DTOs
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UserRole {
    Admin,
    User,
}

impl UserRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::User => "user",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "admin" => Some(Self::Admin),
            "user" => Some(Self::User),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserRecord {
    pub id: String,
    pub email: String,
    pub name: String,
    pub role: UserRole,
    pub created_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_login_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthStatusResponse {
    pub bootstrap_mode: bool,
    pub email_login_enabled: bool,
    pub admin_token_login_enabled: bool,
    pub allow_self_registration: bool,
    pub local_solo: bool,
    pub local_solo_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub solo_profile_exists: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeResponse {
    pub user_id: String,
    pub email: String,
    pub name: String,
    pub role: UserRole,
    pub is_admin: bool,
    pub is_admin_token: bool,
    pub is_team_owner: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyResponse {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<UserRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SoloLoginResponse {
    pub token: String,
    pub user: UserRecord,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SoloCreateResponse {
    #[serde(flatten)]
    pub result: ProfileLocalCreateResult,
    pub token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoginLinkResponse {
    pub token: String,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminTokenStatusResponse {
    pub configured: bool,
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminTokenRotateResponse {
    pub token: String,
}

// ---------------------------------------------------------------------------
// Capabilities & Server
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiProtocolVersion {
    pub protocol: String,
    pub schema_version: u32,
    pub jsonrpc: String,
}

impl UiProtocolVersion {
    pub fn current() -> Self {
        Self {
            protocol: crate::UI_PROTOCOL_V2.to_string(),
            schema_version: crate::UI_PROTOCOL_V2_SCHEMA_VERSION,
            jsonrpc: crate::JSON_RPC_VERSION.to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CapabilitiesPayload {
    pub protocol: String,
    pub schema_version: u32,
    pub version: UiProtocolVersion,
    pub capabilities_schema_version: u32,
    pub supported_methods: Vec<String>,
    pub supported_notifications: Vec<String>,
    pub supported_features: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CapabilitiesListResult {
    pub capabilities: CapabilitiesPayload,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerInstanceResult {
    pub instance_id: String,
    pub version: String,
    pub protocol: String,
    pub solo_mode: bool,
    pub multi_user: bool,
}

// ---------------------------------------------------------------------------
// Sessions, Messages & Turns
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PermissionProfile {
    ReadOnly,
    #[default]
    Sandbox,
    Full,
}

impl PermissionProfile {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::Sandbox => "sandbox",
            Self::Full => "full",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "read_only" | "readonly" | "read-only" => Some(Self::ReadOnly),
            "sandbox" => Some(Self::Sandbox),
            "full" | "full_access" => Some(Self::Full),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaAttachment {
    /// Downloadable uploads use `up/...`. A `v2-ref:` returned by session
    /// history is display-only and cannot be submitted to `turn/start`.
    pub handle: String,
    pub filename: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TurnUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semantic_boundary_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semantic_restored_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semantic_anchor_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tok_per_s: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallRecord {
    pub tool_call_id: String,
    pub name: String,
    #[serde(default)]
    pub arguments: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(default)]
    pub is_error: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageRecord {
    pub id: String,
    pub session_id: String,
    pub seq: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    pub role: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCallRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub media: Vec<MediaAttachment>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub citations: Vec<crate::CitationRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TurnUsage>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSummary {
    pub session_id: String,
    pub owner_user_id: String,
    pub profile_id: String,
    pub workspace_root: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team_workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seat: Option<TeamSeat>,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_mode: Option<crate::WorkMode>,
    pub permission_profile: PermissionProfile,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    pub message_count: usize,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionOpenParams {
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub profile_id: Option<String>,
    #[serde(default)]
    pub workspace_root: Option<String>,
    #[serde(default)]
    pub team_workspace_id: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub work_mode: Option<crate::WorkMode>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionOpenResult {
    pub session: SessionSummary,
    pub created: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionListParams {
    #[serde(default)]
    pub workspace_root: Option<String>,
    #[serde(default)]
    pub team_workspace_id: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub offset: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionListResult {
    pub sessions: Vec<SessionSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionHydrateParams {
    pub session_id: String,
    #[serde(default)]
    pub after_seq: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingApproval {
    pub request_id: String,
    pub session_id: String,
    pub turn_id: String,
    pub tool_name: String,
    pub summary: String,
    #[serde(default)]
    pub input: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested_scope: Option<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserQuestionItem {
    pub id: String,
    pub question: String,
    #[serde(default)]
    pub options: Vec<String>,
    #[serde(default)]
    pub multi_select: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingUserQuestion {
    pub request_id: String,
    pub session_id: String,
    pub turn_id: String,
    pub questions: Vec<UserQuestionItem>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActiveToolSnapshot {
    pub tool_call_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments_preview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_progress: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_preview: Option<String>,
    pub status: String,
    pub started_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnStateSnapshot {
    pub session_id: String,
    pub running: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
    pub pending_approvals: Vec<PendingApproval>,
    pub pending_questions: Vec<PendingUserQuestion>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_tools: Vec<ActiveToolSnapshot>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub has_model_activity: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionHydrateResult {
    pub session: SessionSummary,
    pub messages: Vec<MessageRecord>,
    pub turn_state: TurnStateSnapshot,
    pub approval_scopes: Vec<ApprovalScope>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMessagesPageParams {
    pub session_id: String,
    #[serde(default)]
    pub before_seq: Option<i64>,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMessagesPageResult {
    pub session_id: String,
    pub messages: Vec<MessageRecord>,
    pub has_more: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_before_seq: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionIdParams {
    pub session_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionTitleSetParams {
    pub session_id: String,
    pub title: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionForkParams {
    pub session_id: String,
    #[serde(default)]
    pub up_to_seq: Option<i64>,
    #[serde(default)]
    pub title: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRollbackParams {
    pub session_id: String,
    pub to_seq: i64,
    #[serde(default)]
    pub restore_files: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionAppendMessageParams {
    pub session_id: String,
    pub role: String,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnStartParams {
    pub session_id: String,
    pub input: String,
    #[serde(default)]
    pub media: Vec<MediaAttachment>,
    #[serde(default)]
    pub permission_profile: Option<PermissionProfile>,
    #[serde(default)]
    pub model: Option<String>,
    /// Omit to keep the session selection. With `turn.effort_default.v1`,
    /// "default" clears it and applies the profile to this turn.
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub grounding_mode: Option<crate::GroundingMode>,
    /// Omitted uses the session selection. An explicit empty selection stays empty.
    #[serde(
        default,
        deserialize_with = "crate::notebook::deserialize_source_ids",
        skip_serializing_if = "Option::is_none"
    )]
    pub source_ids: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnStartResult {
    pub session_id: String,
    pub turn_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum TurnSteerInput {
    Text { text: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnSteerParams {
    pub session_id: String,
    #[serde(default)]
    pub expected_turn_id: Option<String>,
    #[serde(default)]
    pub require_active: bool,
    pub input: Vec<TurnSteerInput>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnSteerResult {
    pub turn_id: String,
    pub steered: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnFollowUpParams {
    pub session_id: String,
    #[serde(default)]
    pub expected_turn_id: Option<String>,
    #[serde(default)]
    pub require_active: bool,
    pub input: Vec<TurnSteerInput>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnFollowUpResult {
    pub turn_id: String,
    pub queued: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnInterruptParams {
    pub session_id: String,
    /// When supplied, only cancel this turn. Omission targets the session's current turn.
    #[serde(default)]
    pub turn_id: Option<String>,
}

// ---------------------------------------------------------------------------
// Approvals, Questions & Permission Profiles
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    AllowOnce,
    AllowSession,
    Deny,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalRespondParams {
    pub session_id: String,
    pub request_id: String,
    pub decision: ApprovalDecision,
    #[serde(default)]
    pub scope: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalScope {
    pub scope: String,
    pub granted_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserQuestionRespondParams {
    pub session_id: String,
    pub request_id: String,
    pub answers: Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PermissionProfileListParams {
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub team_workspace_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PermissionProfileSetParams {
    pub session_id: String,
    pub profile: PermissionProfile,
}

// ---------------------------------------------------------------------------
// Workspace Files, Diffs & Onboarding
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileEntry {
    pub name: String,
    pub path: String,
    pub kind: String, // "file" | "dir" | "symlink"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    /// The file's own modification time, when provided by the filesystem.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionFilesListParams {
    pub session_id: String,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionFilesListResult {
    pub entries: Vec<FileEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionFilesReadParams {
    pub session_id: String,
    pub path: String,
    #[serde(default)]
    pub max_bytes: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionFilesReadResult {
    pub path: String,
    pub content: String,
    pub truncated: bool,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffPreviewGetParams {
    pub session_id: String,
    #[serde(default)]
    pub path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffWorkspaceGetParams {
    pub session_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffResult {
    pub diff: String,
    pub files_changed: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WorkspaceListParams {
    #[serde(default)]
    pub path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceListResult {
    pub current_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_path: Option<String>,
    pub entries: Vec<FileEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceCreateParams {
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceCreateResult {
    pub path: String,
    pub created: bool,
}

// ---------------------------------------------------------------------------
// Profile & LLM Config
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProfileLocalCreateParams {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub workspace_root: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileSummary {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_root: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileLocalCreateResult {
    pub profile: ProfileSummary,
    pub user: UserRecord,
    pub created: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmProviderCatalogItem {
    pub provider: String,
    pub display_name: String,
    pub default_base_url: String,
    pub default_models: Vec<String>,
    pub supports_effort: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmRouteConfig {
    pub id: String,
    pub profile_id: String,
    pub provider: String,
    pub label: String,
    pub base_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_masked: Option<String>,
    pub has_api_key: bool,
    pub models: Vec<String>,
    pub is_default: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileLlmUpsertParams {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub profile_id: Option<String>,
    pub provider: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub is_default: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileLlmDeleteParams {
    pub id: String,
    #[serde(default)]
    pub profile_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileLlmSelectParams {
    #[serde(default)]
    pub profile_id: Option<String>,
    pub model: String,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub route_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileLlmTestParams {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub profile_id: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileLlmTestResult {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_code: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default)]
    pub models: Vec<String>,
}

// ---------------------------------------------------------------------------
// MCP Connectors, Tools & Skills
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum McpTransport {
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
    },
    Http {
        url: String,
        #[serde(default)]
        headers: BTreeMap<String, String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpConnectorConfig {
    pub id: String,
    pub profile_id: String,
    pub name: String,
    pub transport: McpTransport,
    pub enabled: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpToolInfo {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_schema: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpConnectorStatus {
    pub connector: McpConnectorConfig,
    pub state: String, // "connected" | "disabled" | "disconnected" | "error"
    #[serde(default)]
    pub tools: Vec<McpToolInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorization: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth_provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth_ready_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpConnectorCreateParams {
    #[serde(default)]
    pub profile_id: Option<String>,
    pub name: String,
    pub transport: McpTransport,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpConnectorUpdateParams {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub transport: Option<McpTransport>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub clear_headers: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpOAuthStartParams {
    #[serde(default)]
    pub session_id: Option<String>,
    pub connector_id: String,
    #[serde(default)]
    pub redirect_uri: Option<String>,
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub client_secret: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpOAuthCompleteParams {
    #[serde(default)]
    pub session_id: Option<String>,
    pub flow_id: String,
    pub callback_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpOAuthCancelParams {
    #[serde(default)]
    pub session_id: Option<String>,
    pub flow_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpOAuthRevokeParams {
    #[serde(default)]
    pub session_id: Option<String>,
    pub connector_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpOAuthDevicePollParams {
    #[serde(default)]
    pub session_id: Option<String>,
    pub flow_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpOAuthProviderSetParams {
    pub provider: String,
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub client_secret: Option<String>,
    /// Optional raw GCP `client_secret_*.json` content (`web` or `installed`) to import directly.
    #[serde(default)]
    pub credentials_json: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpOAuthProviderDeleteParams {
    pub provider: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpConnectorIdParams {
    pub id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpConnectorTestParams {
    #[serde(default, alias = "connector_id")]
    pub id: Option<String>,
    #[serde(default)]
    pub transport: Option<McpTransport>,
    #[serde(default)]
    pub clear_headers: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpConnectorTestResult {
    pub ok: bool,
    pub state: String, // "connected" | "auth_required" | "error"
    pub latency_ms: u64,
    pub tool_count: usize,
    #[serde(default)]
    pub tools: Vec<McpToolInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorization: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpConnectorSetEnabledParams {
    pub id: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolStatusItem {
    pub name: String,
    pub source: String, // "builtin" | "mcp:<name>"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillSummary {
    pub name: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillInstallParams {
    pub source: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub rev: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillRemoveParams {
    pub name: String,
}

// ---------------------------------------------------------------------------
// Minimal Team Workspaces & RBAC
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TeamSeat {
    Owner,
    Editor,
    #[serde(alias = "viewer")]
    Reviewer,
}

impl TeamSeat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Editor => "editor",
            Self::Reviewer => "reviewer",
        }
    }

    pub fn parse_grant(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "editor" => Some(Self::Editor),
            "reviewer" | "viewer" => Some(Self::Reviewer),
            _ => None,
        }
    }

    pub fn can_write(self) -> bool {
        matches!(self, Self::Owner | Self::Editor)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamWorkspaceSummary {
    pub workspace_id: String,
    pub label: String,
    pub root: String,
    pub seat: TeamSeat,
    pub grant_revision: i64,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamRosterGrant {
    pub workspace_id: String,
    pub workspace_label: String,
    pub seat: TeamSeat,
    pub revision: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamMemberSummary {
    pub membership_id: String,
    pub user_id: String,
    pub email: String,
    pub name: String,
    pub is_owner: bool,
    pub revision: i64,
    pub grants: Vec<TeamRosterGrant>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamInvitationSummary {
    pub invitation_id: String,
    pub email: String,
    pub workspace_id: String,
    pub workspace_label: String,
    pub seat: TeamSeat,
    pub status: String, // "pending" | "accepted" | "revoked" | "expired"
    pub expires_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamRosterResult {
    pub owner_user_id: Option<String>,
    pub workspaces: Vec<TeamWorkspaceSummary>,
    pub members: Vec<TeamMemberSummary>,
    pub invitations: Vec<TeamInvitationSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamOwnerSetParams {
    pub user_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamWorkspaceCreateParams {
    pub label: String,
    #[serde(default)]
    pub root: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamWorkspaceFilesListParams {
    pub workspace_id: String,
    #[serde(default)]
    pub path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamPreviewSignParams {
    pub workspace_id: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamPreviewSignResult {
    pub url: String,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamInvitationCreateParams {
    pub email: String,
    pub workspace_id: String,
    pub seat: TeamSeat,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamInvitationCreateResult {
    pub invitation: TeamInvitationSummary,
    pub token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamTokenParams {
    pub token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamInvitationIdParams {
    pub invitation_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamInvitationPreviewResult {
    pub invitation_id: String,
    pub email: String,
    pub workspace_id: String,
    pub workspace_label: String,
    pub seat: TeamSeat,
    pub status: String,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamMemberSeatSetParams {
    pub user_id: String,
    pub workspace_id: String,
    pub seat: TeamSeat,
    #[serde(default)]
    pub expected_revision: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamMemberRemoveParams {
    pub user_id: String,
    #[serde(default)]
    pub expected_revision: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamMemberLoginLinkParams {
    pub user_id: String,
}

// ---------------------------------------------------------------------------
// Push Event Envelopes (Server -> Client)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventEnvelope<P = Value> {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    pub event_seq: u64,
    pub event_type: String,
    pub payload: P,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanStep {
    pub id: String,
    pub title: String,
    pub status: String, // "pending" | "in_progress" | "completed" | "failed"
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamGrantRevokedPayload {
    pub user_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    pub reason: String,
}

// ---------------------------------------------------------------------------
// Minimal Usage Summary & Cross-Session Search
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageTotals {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub turns: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DailyUsage {
    pub date: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub turns: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UsageSummaryParams {
    #[serde(default)]
    pub profile_id: Option<String>,
    #[serde(default)]
    pub since_unix_secs: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageSummaryResult {
    pub profile_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_unix_secs: Option<i64>,
    pub totals: UsageTotals,
    pub daily: Vec<DailyUsage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSearchParams {
    pub query: String,
    #[serde(default)]
    pub profile_id: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSearchHit {
    pub session_id: String,
    pub title: String,
    pub workspace_root: String,
    pub matched_in: String, // "title" | "message"
    pub snippet: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_seq: Option<i64>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSearchResult {
    pub query: String,
    pub hits: Vec<SessionSearchHit>,
}

// ---------------------------------------------------------------------------
// Goals (Minimal Persistent Autonomous Goals)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalStatus {
    Active,
    Paused,
    WaitingApproval,
    Completed,
    Failed,
    Cancelled,
}

impl GoalStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Paused => "paused",
            Self::WaitingApproval => "waiting_approval",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "active" => Some(Self::Active),
            "paused" => Some(Self::Paused),
            "waiting_approval" => Some(Self::WaitingApproval),
            "completed" => Some(Self::Completed),
            "failed" => Some(Self::Failed),
            "cancelled" | "canceled" => Some(Self::Cancelled),
            _ => None,
        }
    }
}

fn default_calendar_lead_mins() -> u32 {
    15
}

/// Optional event-driven or one-shot proactive trigger attached to a [`GoalRecord`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GoalTrigger {
    /// Zero-LLM periodic preflight check calling an MCP tool (Gmail, GitHub, etc.).
    /// Only wakes the LLM agent when new external IDs appear relative to the stored cursor.
    McpPoll {
        connector_id: String,
        tool_name: String,
        #[serde(default)]
        arguments: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        item_path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id_field: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        match_contains: Option<String>,
    },
    /// Zero-LLM upcoming-meeting watcher (e.g. Google Calendar `-15m` briefing).
    CalendarUpcoming {
        connector_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_name: Option<String>,
        #[serde(default = "default_calendar_lead_mins")]
        lead_mins: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        calendar_id: Option<String>,
    },
    /// Push-driven IM watcher triggered on Feishu / Telegram / WeChat `@` mention or keywords.
    ImEvent {
        channel_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        chat_id: Option<String>,
        #[serde(default)]
        on_mention: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        keywords: Vec<String>,
    },
    /// Push-driven public signed webhook (`POST /api/goals/webhook/{goal_id}/{secret}`).
    Webhook {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        secret_hash: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        event_filter: Vec<String>,
    },
    /// One-shot exact UTC millisecond timestamp trigger.
    RunAt { at_ms: i64 },
}

impl GoalTrigger {
    pub fn is_poll(&self) -> bool {
        matches!(self, Self::McpPoll { .. } | Self::CalendarUpcoming { .. })
    }

    pub fn is_recurring(&self) -> bool {
        !matches!(self, Self::RunAt { .. })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoalRecord {
    pub id: String,
    pub profile_id: String,
    pub workspace_root: String,
    pub title: String,
    pub prompt: String,
    pub status: GoalStatus,
    pub session_id: String,
    pub max_turns: u32,
    pub turns_run: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cron_expr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<GoalTrigger>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_checked_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_channel_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_chat_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_delivery_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_delivery_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_approval: Option<PendingApproval>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GoalListParams {
    #[serde(default)]
    pub profile_id: Option<String>,
    #[serde(default)]
    pub status: Option<GoalStatus>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoalListResult {
    pub goals: Vec<GoalRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoalCreateParams {
    #[serde(default)]
    pub profile_id: Option<String>,
    #[serde(default)]
    pub workspace_root: Option<String>,
    #[serde(default)]
    pub team_workspace_id: Option<String>,
    pub title: String,
    pub prompt: String,
    #[serde(default)]
    pub max_turns: Option<u32>,
    #[serde(default)]
    pub interval_secs: Option<u64>,
    #[serde(default)]
    pub cron_expr: Option<String>,
    #[serde(default)]
    pub timezone: Option<String>,
    #[serde(default)]
    pub trigger: Option<GoalTrigger>,
    #[serde(default)]
    pub delivery_channel_id: Option<String>,
    #[serde(default)]
    pub delivery_chat_id: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoalIdParams {
    pub goal_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoalUpdateParams {
    pub goal_id: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub status: Option<GoalStatus>,
    #[serde(default)]
    pub max_turns: Option<u32>,
    #[serde(default)]
    pub interval_secs: Option<Option<u64>>,
    #[serde(default)]
    pub cron_expr: Option<Option<String>>,
    #[serde(default)]
    pub timezone: Option<Option<String>>,
    #[serde(default)]
    pub trigger: Option<Option<GoalTrigger>>,
    #[serde(default)]
    pub delivery_channel_id: Option<Option<String>>,
    #[serde(default)]
    pub delivery_chat_id: Option<Option<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoalDeliverableRecord {
    pub handle: String,
    pub filename: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoalRunRecord {
    pub id: String,
    pub goal_id: String,
    pub turn_id: String,
    pub turn_number: u32,
    pub status: String,
    pub started_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_error: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deliverables: Vec<GoalDeliverableRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoalRunsListParams {
    pub goal_id: String,
    #[serde(default)]
    pub limit: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoalRunsListResult {
    pub runs: Vec<GoalRunRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoalRedeliverParams {
    pub goal_id: String,
    #[serde(default)]
    pub run_id: Option<String>,
}

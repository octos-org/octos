//! OUP v2 wire types for single-session tree branching (`session.tree.v1`) and
//! workspace file checkpoints (`session.checkpoints.v1`).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::MessageRecord;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionTreeGetParams {
    pub session_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionTreeNode {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    pub seq: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    pub role: String,
    pub preview: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_summary: Option<String>,
    pub is_active_path: bool,
    pub child_count: usize,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionTreeGetResult {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_leaf_id: Option<String>,
    pub nodes: Vec<SessionTreeNode>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionTreeSwitchParams {
    pub session_id: String,
    /// Target message ID to become the new active branch leaf, or `None` to start a new root branch.
    #[serde(default)]
    pub target_message_id: Option<String>,
    /// Optional summary note attached to the previous branch leaf when switching away.
    #[serde(default)]
    pub branch_summary: Option<String>,
    /// When true and `branch_summary` is omitted, automatically summarize the abandoned branch via LLM.
    #[serde(default)]
    pub summarize: bool,
    /// When true, inject the branch summary once into the next turn's prompt on the new branch.
    #[serde(default)]
    pub inject_summary: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionTreeSwitchResult {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_leaf_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generated_summary: Option<String>,
    pub messages: Vec<MessageRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionCheckpointsListParams {
    pub session_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceCheckpointInfo {
    pub checkpoint_id: String,
    pub session_id: String,
    pub turn_id: String,
    pub label: String,
    pub changed_files: usize,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionCheckpointsListResult {
    pub session_id: String,
    pub checkpoints: Vec<WorkspaceCheckpointInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionCheckpointRestoreParams {
    pub session_id: String,
    pub checkpoint_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionCheckpointRestoreResult {
    pub session_id: String,
    pub checkpoint_id: String,
    pub removed_added_files: Vec<String>,
    pub restored_modified_files: Vec<String>,
    pub recreated_deleted_files: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtensionListParams {
    pub session_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtensionSummary {
    pub name: String,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub tools: Vec<String>,
    pub hooks: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtensionListResult {
    pub session_id: String,
    pub extensions: Vec<ExtensionSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandListParams {
    pub session_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandSummary {
    pub name: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argument_hint: Option<String>,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandListResult {
    pub session_id: String,
    pub commands: Vec<CommandSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandExpandParams {
    pub session_id: String,
    pub name: String,
    #[serde(default)]
    pub arguments: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandExpandResult {
    pub command: CommandSummary,
    pub prompt: String,
}

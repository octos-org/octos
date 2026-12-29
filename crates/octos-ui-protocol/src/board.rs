//! OUP v2 wire types for the shared Agent Blackboard (`board.v1`).

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoardTaskStatusDto {
    Open,
    InProgress,
    Blocked,
    Completed,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardPostDto {
    pub id: String,
    pub board_id: String,
    pub seq: u64,
    pub author: String,
    pub topic: String,
    pub body: String,
    #[serde(default)]
    pub mentions: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oasp_anchor_id: Option<String>,
    pub created_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardTaskDto {
    pub id: String,
    pub board_id: String,
    pub title: String,
    pub description: String,
    pub status: BoardTaskStatusDto,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    pub created_by: String,
    #[serde(default)]
    pub blocked_by: Vec<String>,
    #[serde(default)]
    pub write_scopes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_summary: Option<String>,
    pub revision: u64,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardScopeOverlapDto {
    pub other_task_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub other_owner: Option<String>,
    pub overlapping_scope: String,
    pub other_scope: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoardPostParams {
    pub board_id: String,
    pub topic: String,
    pub body: String,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub mentions: Vec<String>,
    #[serde(default)]
    pub oasp_anchor_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoardPostResult {
    pub post: BoardPostDto,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoardReadParams {
    pub board_id: String,
    #[serde(default)]
    pub since_seq: u64,
    #[serde(default)]
    pub topic: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoardReadResult {
    pub board_id: String,
    pub last_seq: u64,
    pub posts: Vec<BoardPostDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoardTaskCreateParams {
    pub board_id: String,
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub created_by: Option<String>,
    #[serde(default)]
    pub blocked_by: Vec<String>,
    #[serde(default)]
    pub write_scopes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoardTaskCreateResult {
    pub task: BoardTaskDto,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoardTaskListParams {
    pub board_id: String,
    #[serde(default)]
    pub status: Option<BoardTaskStatusDto>,
    #[serde(default)]
    pub owner: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoardTaskListResult {
    pub board_id: String,
    pub tasks: Vec<BoardTaskDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoardTaskClaimParams {
    pub board_id: String,
    pub task_id: String,
    #[serde(default)]
    pub owner: Option<String>,
    pub expected_revision: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoardTaskClaimResult {
    pub task: BoardTaskDto,
    #[serde(default)]
    pub scope_warnings: Vec<BoardScopeOverlapDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoardTaskUpdateParams {
    pub board_id: String,
    pub task_id: String,
    pub expected_revision: u64,
    pub status: BoardTaskStatusDto,
    #[serde(default)]
    pub result_summary: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoardTaskUpdateResult {
    pub task: BoardTaskDto,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn board_task_claim_params_roundtrip() {
        let p = BoardTaskClaimParams {
            board_id: "ses_1".into(),
            task_id: "task_1".into(),
            owner: Some("peer:backend".into()),
            expected_revision: 3,
        };
        let v = serde_json::to_value(&p).unwrap();
        let back: BoardTaskClaimParams = serde_json::from_value(v).unwrap();
        assert_eq!(back.expected_revision, 3);
        assert_eq!(back.owner.as_deref(), Some("peer:backend"));
    }
}

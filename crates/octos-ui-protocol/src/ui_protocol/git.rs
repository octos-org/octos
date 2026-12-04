//! Git pane snapshots and turn-local commit operations.
use super::{TurnId, UiPaneSnapshotLimitation};
use octos_core::SessionKey;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiGitPaneSnapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    pub clean: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub status: Vec<UiGitStatusItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<UiGitHistoryItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub limitations: Vec<UiPaneSnapshotLimitation>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiGitStatusItem {
    pub code: String,
    pub path: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiGitHistoryItem {
    pub commit: String,
    pub summary: String,
}

/// Select server-recorded mutations for a completed Code turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnCommitPrepareParams {
    pub session_id: SessionKey,
    pub turn_id: TurnId,
}

/// Confirm the review and choose the local branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnCommitApplyParams {
    pub session_id: SessionKey,
    pub turn_id: TurnId,
    pub review_id: String,
    pub message: String,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub new_branch: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnCommitFile {
    pub path: String,
    pub patch: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnCommitReview {
    pub session_id: SessionKey,
    pub turn_id: TurnId,
    pub review_id: String,
    pub branch: String,
    pub head: String,
    pub files: Vec<TurnCommitFile>,
    pub suggested_message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnCommitApplyResult {
    pub session_id: SessionKey,
    pub turn_id: TurnId,
    pub review_id: String,
    pub branch: String,
    pub commit: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum TurnCommitPrepareResult {
    Review(TurnCommitReview),
    Published(TurnCommitApplyResult),
}

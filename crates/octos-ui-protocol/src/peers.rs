//! OUP v2 wire types for Task Peers, Host-Owned App Peers, Request Contexts, and Host Tools.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerKindDto {
    Task,
    HostApp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerStatusDto {
    Idle,
    Running,
    Closed,
    Purged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnOriginKindDto {
    Person,
    SystemAgent,
    App,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnOriginDto {
    pub kind: TurnOriginKindDto,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerSummaryDto {
    pub slug: String,
    pub originator_session_id: String,
    pub peer_session_id: String,
    pub kind: PeerKindDto,
    pub status: PeerStatusDto,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_namespace: Option<String>,
    pub board_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerContextSummaryDto {
    pub peer_slug: String,
    pub context_id: String,
    pub session_id: String,
    pub cwd: String,
    pub memory_namespace: String,
    pub closed: bool,
    pub read_parent: bool,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerPrepareParams {
    pub slug: String,
    pub session_id: String,
    #[serde(default)]
    pub kind: Option<PeerKindDto>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub worktree: bool,
    #[serde(default)]
    pub memory_namespace: Option<String>,
    #[serde(default)]
    pub host_token: Option<String>,
    #[serde(default)]
    pub board_id: Option<String>,
    #[serde(default)]
    pub group_id: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerPrepareResult {
    pub peer: PeerSummaryDto,
    pub created: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_token: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PeerListParams {
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub include_purged: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerListResult {
    pub peers: Vec<PeerSummaryDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerGetParams {
    pub slug: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerGetResult {
    pub peer: PeerSummaryDto,
    pub contexts: Vec<PeerContextSummaryDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerSendInputParams {
    pub slug: String,
    pub input: String,
    #[serde(default)]
    pub origin: Option<TurnOriginDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerSendInputResult {
    pub peer_slug: String,
    pub session_id: String,
    pub delivered: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerForkParams {
    pub slug: String,
    pub session_id: String,
    #[serde(default)]
    pub source_session_id: Option<String>,
    #[serde(default)]
    pub worktree: bool,
    #[serde(default)]
    pub anchor_id: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PeerGatherParams {
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub slugs: Vec<String>,
    #[serde(default)]
    pub wait: bool,
    #[serde(default)]
    pub wait_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerSlugParams {
    pub slug: String,
    #[serde(default)]
    pub host_token: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ShareHistoryParamsDto {
    #[serde(default)]
    pub last_n: Option<u32>,
    #[serde(default)]
    pub max_bytes: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerContextOpenParams {
    pub slug: String,
    pub context_id: String,
    #[serde(default)]
    pub host_token: Option<String>,
    #[serde(default)]
    pub share_history: Option<ShareHistoryParamsDto>,
    #[serde(default)]
    pub read_parent: bool,
    #[serde(default)]
    pub initial_permission: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerContextOpenResult {
    pub context: PeerContextSummaryDto,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerContextCloseParams {
    pub slug: String,
    pub context_id: String,
    #[serde(default)]
    pub host_token: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerToolsRegisterParams {
    #[serde(default)]
    pub peer: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub host_token: Option<String>,
    #[serde(default)]
    pub if_version: Option<u64>,
    pub tools: Vec<Value>,
    #[serde(default)]
    pub generic_tools: Option<Vec<String>>,
    #[serde(default)]
    pub options: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerToolsRegisterResult {
    pub scope_key: String,
    pub version: u64,
    pub tool_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerToolResultParams {
    pub call_id: String,
    pub ok: bool,
    #[serde(default)]
    pub content: Value,
    #[serde(default)]
    pub error: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RpcRequest, parse_text_frame, to_compact_json};

    #[test]
    fn peer_prepare_and_tool_result_wire_roundtrip() {
        let params = PeerPrepareParams {
            slug: "calendar".into(),
            session_id: "ses_root".into(),
            kind: Some(PeerKindDto::HostApp),
            cwd: Some("/tmp/cal".into()),
            worktree: false,
            memory_namespace: Some("app/calendar".into()),
            host_token: None,
            board_id: Some("ses_root".into()),
            group_id: None,
            model: None,
            effort: None,
        };
        let req = RpcRequest::new(
            "req_1",
            crate::methods::PEER_PREPARE,
            serde_json::to_value(&params).unwrap(),
        );
        let raw = to_compact_json(&req).unwrap();
        let frame = parse_text_frame(&raw).unwrap();
        match frame {
            crate::AppUiFrame::Request(decoded) => {
                assert_eq!(decoded.method, "peer/prepare");
                let back: PeerPrepareParams = serde_json::from_value(decoded.params).unwrap();
                assert_eq!(back.slug, "calendar");
                assert_eq!(back.kind, Some(PeerKindDto::HostApp));
            }
            _ => panic!("expected request frame"),
        }
    }
}

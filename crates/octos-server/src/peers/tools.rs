//! Model-visible peer agent coordination tools (`peer_*`).

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use octos_harness::{Block, Output, ToolCall, ToolSpec, Tools};
use octos_store::peers::PeerKind;
use octos_ui_protocol::ApprovalDecision;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::manager::{MIN_GATHER_WAIT_MS, PeerManager, PreparePeerRequest};
use super::turn_origin::{TurnOrigin, TurnOriginKind};

pub const PEER_TOOL_NAMES: &[&str] = &[
    "peer_spawn",
    "peer_fork",
    "peer_send_input",
    "peer_list",
    "peer_gather",
    "peer_respond",
    "peer_close",
    "peer_reopen",
];

/// Tool set attached to a parent session's `Agent` allowing it to spawn, fork,
/// message, gather, close, and reopen persistent Task Peers.
pub struct PeerTools {
    pub manager: Arc<PeerManager>,
    pub originator_session_id: String,
    pub owner_user_id: String,
    pub profile_id: String,
    pub actor_is_admin: bool,
    pub workspace_root: PathBuf,
    pub team_workspace_id: Option<String>,
    pub board_id: String,
}

fn spec(name: &str, description: &str, required: &[&str], properties: Value) -> ToolSpec {
    ToolSpec {
        name: name.into(),
        description: description.into(),
        parameters: json!({
            "type": "object",
            "properties": properties,
            "required": required,
        }),
    }
}

fn json_ok(val: Value) -> Output {
    let text = serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string());
    Output {
        content: vec![Block::Text { text }],
        is_error: false,
    }
}

#[async_trait]
impl Tools for PeerTools {
    fn specs(&self) -> Vec<ToolSpec> {
        let string = json!({"type": "string"});
        let boolean = json!({"type": "boolean"});
        let int = json!({"type": "integer", "minimum": 0});
        vec![
            spec(
                "peer_spawn",
                "Create (or resume) a persistent Task Peer with its own session, shared blackboard access, and optional isolated git worktree (`worktree: true`). Optionally provide an initial `prompt` to start working immediately.",
                &["slug"],
                json!({
                    "slug": string,
                    "prompt": string,
                    "worktree": boolean,
                    "model": string,
                    "effort": string
                }),
            ),
            spec(
                "peer_fork",
                "Fork the current session (or another peer's session) into a new persistent Task Peer, copying history and warming OASP `ctx.fork` / `anchor_id`.",
                &["slug"],
                json!({
                    "slug": string,
                    "source_peer": string,
                    "worktree": boolean,
                    "anchor_id": string,
                    "prompt": string
                }),
            ),
            spec(
                "peer_send_input",
                "Send a prompt or steering message to an existing peer agent. Task Peers start or steer an async turn; Host-Owned App Peers deliver `peer/input` to the host.",
                &["slug", "input"],
                json!({
                    "slug": string,
                    "input": string,
                    "label": string
                }),
            ),
            spec(
                "peer_list",
                "List peers owned by this session with their current status, workspace, and latest summary/error.",
                &[],
                json!({}),
            ),
            spec(
                "peer_gather",
                "Wait for one or more running peers to settle (enforces a minimum 10s blocking wait when `wait=true` to avoid busy-polling) and return deduped terminal status snapshots.",
                &[],
                json!({
                    "slugs": { "type": "array", "items": string },
                    "wait": boolean,
                    "wait_ms": int
                }),
            ),
            spec(
                "peer_respond",
                "Answer a pending tool approval request on a Task Peer (`allow_once`, `allow_session`, `deny`). Always refused for Host-Owned App Peers.",
                &["slug", "request_id", "decision"],
                json!({
                    "slug": string,
                    "request_id": string,
                    "decision": {
                        "type": "string",
                        "enum": ["allow_once", "allow_session", "deny"]
                    }
                }),
            ),
            spec(
                "peer_close",
                "Stop any active turn on a peer and mark it closed (releasing its OASP context).",
                &["slug"],
                json!({ "slug": string }),
            ),
            spec(
                "peer_reopen",
                "Reopen a closed peer so it can accept new turns again.",
                &["slug"],
                json!({ "slug": string }),
            ),
        ]
    }

    fn read_only(&self, call: &ToolCall) -> bool {
        matches!(call.name.as_str(), "peer_list" | "peer_gather")
    }

    async fn run(&self, call: &ToolCall, _cancel: &CancellationToken) -> Output {
        match call.name.as_str() {
            "peer_spawn" => {
                let Some(slug) = call.arguments["slug"].as_str() else {
                    return Output::error("peer_spawn requires `slug`");
                };
                let worktree = call.arguments["worktree"].as_bool().unwrap_or(false);
                let model = call.arguments["model"].as_str().map(str::to_owned);
                let effort = call.arguments["effort"].as_str().map(str::to_owned);
                let repo_ceiling = (!self.actor_is_admin).then(|| self.workspace_root.clone());
                let prepared = match self.manager.prepare_peer(PreparePeerRequest {
                    slug: slug.to_string(),
                    originator_session_id: self.originator_session_id.clone(),
                    owner_user_id: self.owner_user_id.clone(),
                    profile_id: self.profile_id.clone(),
                    cwd: self.workspace_root.clone(),
                    team_workspace_id: self.team_workspace_id.clone(),
                    repo_ceiling,
                    kind: PeerKind::Task,
                    worktree,
                    memory_namespace: None,
                    host_token: None,
                    board_id: Some(self.board_id.clone()),
                    group_id: None,
                    model,
                    effort,
                    connection_id: None,
                }) {
                    Ok(res) => res,
                    Err(err) => return Output::error(err),
                };
                let mut turn_info = Value::Null;
                if let Some(prompt) = call.arguments["prompt"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    match self
                        .manager
                        .send_input(
                            &prepared.peer.slug,
                            &self.owner_user_id,
                            self.actor_is_admin,
                            prompt,
                            TurnOrigin {
                                kind: TurnOriginKind::SystemAgent,
                                label: Some("lead".into()),
                            },
                        )
                        .await
                    {
                        Ok(sent) => turn_info = json!(sent),
                        Err(err) => return Output::error(err),
                    }
                }
                json_ok(json!({
                    "peer": prepared.peer,
                    "created": prepared.created,
                    "turn": turn_info,
                }))
            }
            "peer_fork" => {
                let Some(slug) = call.arguments["slug"].as_str() else {
                    return Output::error("peer_fork requires `slug`");
                };
                let source_session = if let Some(src_peer) = call.arguments["source_peer"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    match self.manager.store().get_peer(src_peer) {
                        Ok(Some(p)) if p.owner_user_id == self.owner_user_id => p.peer_session_id,
                        Ok(Some(_)) => {
                            return Output::error(format!(
                                "forbidden: source peer `{src_peer}` belongs to another user"
                            ));
                        }
                        Ok(None) => {
                            return Output::error(format!("source peer `{src_peer}` not found"));
                        }
                        Err(e) => return Output::error(e.to_string()),
                    }
                } else {
                    self.originator_session_id.clone()
                };
                let worktree = call.arguments["worktree"].as_bool().unwrap_or(false);
                let anchor_id = call.arguments["anchor_id"].as_str();
                let repo_ceiling = (!self.actor_is_admin).then(|| self.workspace_root.clone());
                let prepared = match self
                    .manager
                    .fork_peer(
                        slug,
                        &source_session,
                        &self.originator_session_id,
                        &self.owner_user_id,
                        &self.profile_id,
                        self.workspace_root.clone(),
                        self.team_workspace_id.clone(),
                        repo_ceiling,
                        worktree,
                        anchor_id,
                    )
                    .await
                {
                    Ok(res) => res,
                    Err(err) => return Output::error(err),
                };
                let mut turn_info = Value::Null;
                if let Some(prompt) = call.arguments["prompt"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    match self
                        .manager
                        .send_input(
                            &prepared.peer.slug,
                            &self.owner_user_id,
                            self.actor_is_admin,
                            prompt,
                            TurnOrigin {
                                kind: TurnOriginKind::SystemAgent,
                                label: Some("lead".into()),
                            },
                        )
                        .await
                    {
                        Ok(sent) => turn_info = json!(sent),
                        Err(err) => return Output::error(err),
                    }
                }
                json_ok(json!({
                    "peer": prepared.peer,
                    "forked_from": source_session,
                    "turn": turn_info,
                }))
            }
            "peer_send_input" => {
                let Some(slug) = call.arguments["slug"].as_str() else {
                    return Output::error("peer_send_input requires `slug`");
                };
                let Some(input) = call.arguments["input"].as_str() else {
                    return Output::error("peer_send_input requires `input`");
                };
                let label = call.arguments["label"].as_str().map(str::to_owned);
                match self
                    .manager
                    .send_input(
                        slug,
                        &self.owner_user_id,
                        self.actor_is_admin,
                        input,
                        TurnOrigin {
                            kind: TurnOriginKind::SystemAgent,
                            label,
                        },
                    )
                    .await
                {
                    Ok(res) => json_ok(json!(res)),
                    Err(err) => Output::error(err),
                }
            }
            "peer_list" => {
                match self.manager.store().list_peers(
                    Some(&self.owner_user_id),
                    Some(&self.originator_session_id),
                    false,
                ) {
                    Ok(peers) => json_ok(json!({ "peers": peers })),
                    Err(err) => Output::error(err.to_string()),
                }
            }
            "peer_gather" => {
                let slugs: Vec<String> = call
                    .arguments
                    .get("slugs")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                let wait = call.arguments["wait"].as_bool().unwrap_or(true);
                let wait_ms = call.arguments["wait_ms"]
                    .as_u64()
                    .unwrap_or(MIN_GATHER_WAIT_MS);
                match self
                    .manager
                    .gather_peers(
                        &self.owner_user_id,
                        Some(&self.originator_session_id),
                        &slugs,
                        wait,
                        wait_ms,
                    )
                    .await
                {
                    Ok(results) => json_ok(json!({ "peers": results })),
                    Err(err) => Output::error(err),
                }
            }
            "peer_respond" => {
                let Some(slug) = call.arguments["slug"].as_str() else {
                    return Output::error("peer_respond requires `slug`");
                };
                let Some(request_id) = call.arguments["request_id"].as_str() else {
                    return Output::error("peer_respond requires `request_id`");
                };
                let Some(dec_raw) = call.arguments["decision"].as_str() else {
                    return Output::error("peer_respond requires `decision`");
                };
                let decision = match dec_raw {
                    "allow_once" => ApprovalDecision::AllowOnce,
                    "allow_session" => ApprovalDecision::AllowSession,
                    "deny" => ApprovalDecision::Deny,
                    other => {
                        return Output::error(format!(
                            "invalid decision `{other}`; expected allow_once, allow_session, or deny"
                        ));
                    }
                };
                match self
                    .manager
                    .respond_peer_approval(slug, &self.owner_user_id, request_id, decision)
                    .await
                {
                    Ok(()) => {
                        json_ok(json!({ "ok": true, "slug": slug, "request_id": request_id }))
                    }
                    Err(err) => Output::error(err),
                }
            }
            "peer_close" => {
                let Some(slug) = call.arguments["slug"].as_str() else {
                    return Output::error("peer_close requires `slug`");
                };
                match self.manager.close_peer(slug, &self.owner_user_id).await {
                    Ok(peer) => json_ok(json!({ "peer": peer })),
                    Err(err) => Output::error(err),
                }
            }
            "peer_reopen" => {
                let Some(slug) = call.arguments["slug"].as_str() else {
                    return Output::error("peer_reopen requires `slug`");
                };
                match self.manager.reopen_peer(slug, &self.owner_user_id) {
                    Ok(peer) => json_ok(json!({ "peer": peer })),
                    Err(err) => Output::error(err),
                }
            }
            other => Output::error(format!("unknown peer tool `{other}`")),
        }
    }
}

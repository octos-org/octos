//! OUP handlers for generic remote Git push, Pull Request creation, and CI
//! status (`session.remote_pr.v1`, `UPCR-2026-N191`).

use std::path::{Path, PathBuf};
use std::time::Duration;

use octos_core::resource_rules::{Decision, Operation, Selector};
use octos_ui_protocol::notifications::EventKind;
use octos_ui_protocol::ui_protocol::{
    ApprovalDecision, ApprovalId, ApprovalRequestedEvent, TurnId, UiProtocolCapabilities, WorkMode,
};

use super::super::*;
use crate::api::notification_events::SessionNotificationEvent;
use crate::runtime::remote_forge::{
    CreatePrRequest, PrStatusRequest, create_pull_request, get_pull_request_status,
};
use crate::runtime::remote_git::{
    ForgeKind, PushRequest, RemoteTransport, allowed_private_hosts_from_env, current_branch,
    default_base_branch, git_push_with_token, parse_remote_url, remote_url, resolve_forge_token,
    validate_branch_name, validate_forge_api_url, validate_remote_name,
};
use crate::runtime::resource_rules::WorkspaceRules;

pub(in super::super) const FEATURE: &str = "session.remote_pr.v1";
const METHODS: [&str; 4] = [
    "session/remote/status",
    "session/remote/push",
    "session/remote/pr/create",
    "session/remote/pr/status",
];
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(300);

pub(in super::super) fn is_method(m: &str) -> bool {
    METHODS.contains(&m)
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Params {
    session_id: SessionKey,
    session_ref: Option<String>,
    remote: Option<String>,
    branch: Option<String>,
    head: Option<String>,
    base: Option<String>,
    title: Option<String>,
    body: Option<String>,
    draft: bool,
    pr_number: Option<u64>,
    forge: Option<ForgeKind>,
    api_base_url: Option<String>,
    token_env: Option<String>,
    force_with_lease: bool,
    set_upstream: Option<bool>,
}

fn err(code: i64, kind: &str, msg: impl Into<String>) -> RpcError {
    RpcError::new(code, msg.into()).with_data(json!({ "kind": kind }))
}

fn eligible_root(
    ws: &WsConnection,
    st: &AppState,
    op: &OpenedStore,
    wm: Option<WorkMode>,
) -> Option<PathBuf> {
    if ws.is_external()
        || ws.session_ingress
        || !ws.server_owns_turns()
        || wm == Some(WorkMode::Chat)
    {
        return None;
    }
    let root = dunce::canonicalize(&op.workspace.as_ref()?.root).ok()?;
    (root.is_dir() && !path_overlaps_chat_folders(st, &root)).then_some(root)
}

pub(in super::super) fn advertise(
    ws: &WsConnection,
    st: &AppState,
    op: &OpenedStore,
    wm: Option<WorkMode>,
    caps: &mut UiProtocolCapabilities,
) {
    if eligible_root(ws, st, op, wm).is_none() {
        return;
    }
    if !caps.supported_features.iter().any(|f| f == FEATURE) {
        caps.supported_features.push(FEATURE.to_owned());
    }
    for m in METHODS {
        if !caps.supported_methods.iter().any(|x| x == m) {
            caps.supported_methods.push(m.to_owned());
        }
    }
}

pub(in super::super) fn spawn_dispatch(
    ws: &WsConnection,
    st: &Arc<AppState>,
    contracts: &Arc<UiProtocolContractStores>,
    conn_profile: Option<&str>,
    id: String,
    req: &RpcRequest<Value>,
) {
    let (ws, st, contracts, req) = (
        ws.clone(),
        Arc::clone(st),
        Arc::clone(contracts),
        req.clone(),
    );
    let conn_profile = conn_profile.map(str::to_owned);
    tokio::spawn(async move {
        match dispatch(&ws, &st, &contracts, conn_profile.as_deref(), &req).await {
            Ok(result) => {
                let _ = send_rpc_result(&ws, id, result);
            }
            Err(error) => {
                let _ = send_rpc_error(&ws, Some(id), error);
            }
        }
    });
}

fn load_workspace_policy(
    ws: &WsConnection,
    st: &AppState,
    conn_profile: Option<&str>,
    profile_id: &str,
    data_dir: &Path,
    parent_root: &Path,
) -> Option<octos_store::resource_rules::Policy> {
    let identity = ws.notification_identity.as_ref()?;
    let generation = notification_rpc::check_owner(st, identity, conn_profile, profile_id).ok()?;
    let owner =
        crate::api::notification_events::owner_key_for_account(st, profile_id, generation).ok()?;
    WorkspaceRules::bind(data_dir, &owner, parent_root)
        .ok()?
        .policy()
        .ok()
}

struct PendingCancel {
    contracts: Arc<UiProtocolContractStores>,
    session: SessionKey,
    approval_id: ApprovalId,
    turn_id: TurnId,
    armed: bool,
}

impl Drop for PendingCancel {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.contracts.approvals.cancel_pending_approval(
                &self.session,
                &self.approval_id,
                &self.turn_id,
                "cancelled",
            );
        }
    }
}

struct ApprovalTarget<'a> {
    data_dir: &'a Path,
    parent_root: &'a Path,
    domain: &'a Selector,
    command: Option<&'a Selector>,
    tool_name: &'static str,
    title: String,
    body: String,
}

async fn require_write_approval(
    ws: &WsConnection,
    st: &AppState,
    contracts: &Arc<UiProtocolContractStores>,
    op: &OpenedStore,
    conn_profile: Option<&str>,
    target: ApprovalTarget<'_>,
) -> Result<&'static str, RpcError> {
    if let Some(policy) = load_workspace_policy(
        ws,
        st,
        conn_profile,
        &op.profile,
        target.data_dir,
        target.parent_root,
    ) && policy.managed
    {
        let dom_dec = policy.matching_decision(Operation::Write, target.domain);
        let cmd_dec = target
            .command
            .and_then(|c| policy.matching_decision(Operation::Execute, c));
        if dom_dec == Some(Decision::Deny) || cmd_dec == Some(Decision::Deny) {
            return Err(err(
                -32003,
                "policy_denied",
                "Blocked by workspace approval policy",
            ));
        }
        let cmd_ok = target.command.is_none() || cmd_dec == Some(Decision::Allow);
        if dom_dec == Some(Decision::Allow) && cmd_ok {
            return Ok("rule_allow");
        }
    }
    let approval_id = ApprovalId::new();
    let turn_id = TurnId::new();
    let event = ApprovalRequestedEvent::generic(
        op.wire_id.clone(),
        approval_id.clone(),
        turn_id.clone(),
        target.tool_name,
        target.title,
        target.body,
    );
    let rx = contracts.approvals.request_runtime_entry(
        event.clone(),
        Some(ws.connection_id().0),
        true,
        None,
        None,
        None,
        None,
    );
    let mut guard = PendingCancel {
        contracts: Arc::clone(contracts),
        session: op.wire_id.clone(),
        approval_id: approval_id.clone(),
        turn_id: turn_id.clone(),
        armed: true,
    };
    if send_notification_durable_offloaded_budgeted(
        ws,
        &op.ledger,
        UiNotification::ApprovalRequested(event),
    )
    .await
    .is_err()
    {
        return Err(err(
            -32003,
            "approval_denied",
            "Approval prompt unavailable",
        ));
    }
    notify_remote_event(
        st,
        op,
        target.data_dir,
        target.parent_root,
        SessionNotificationEvent {
            kind: EventKind::ApprovalRequested,
            occurrence_id: approval_id.0.to_string(),
            approval_id: Some(approval_id.0.to_string()),
            turn_id: Some(turn_id.0),
            expires_at: Some(
                Utc::now() + chrono::TimeDelta::seconds(APPROVAL_TIMEOUT.as_secs() as i64),
            ),
        },
    );
    let decision = tokio::time::timeout(APPROVAL_TIMEOUT, rx)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or(ApprovalDecision::Deny);
    guard.armed = false;
    match decision {
        ApprovalDecision::Approve => Ok("approved"),
        ApprovalDecision::Deny | ApprovalDecision::Unknown(_) => {
            Err(err(-32003, "approval_denied", "Remote operation denied"))
        }
    }
}

fn notify_remote_event(
    st: &AppState,
    op: &OpenedStore,
    data_dir: &Path,
    parent_root: &Path,
    event: SessionNotificationEvent,
) {
    if let Err(error) = op.ledger.notifications.record_session_event(
        st,
        &op.profile,
        data_dir,
        &op.wire_id,
        Some(parent_root),
        event,
    ) {
        tracing::warn!(%error, session = %op.wire_id.0, "failed to record remote PR notification");
    }
}

async fn check_can_write(
    ws: &WsConnection,
    st: &Arc<AppState>,
    conn_profile: Option<&str>,
    op: &OpenedStore,
) -> Result<(), RpcError> {
    crate::api::team_scope::authorize_session_workspace(
        st,
        ws.notification_identity.as_ref(),
        conn_profile.or(Some(op.profile.as_str())),
        &op.wire_id,
        crate::api::team_auth::TeamAction::Run,
    )?;
    let perms = effective_permissions_for_session(st, &op.wire_id, Some(&op.profile)).await?;
    if perms.permission_profile == octos_agent::PermissionProfile::ReadOnly {
        return Err(err(
            -32003,
            "read_only_session",
            "Read-only session cannot push or create pull requests",
        ));
    }
    Ok(())
}

pub(in super::super) async fn dispatch(
    ws: &WsConnection,
    st: &Arc<AppState>,
    contracts: &Arc<UiProtocolContractStores>,
    conn_profile: Option<&str>,
    req: &RpcRequest<Value>,
) -> Result<Value, RpcError> {
    if ws.is_external() || ws.session_ingress || !ws.server_owns_turns() {
        return Err(err(-32003, "permission_denied", "Remote Git unavailable"));
    }
    let p: Params = serde_json::from_value(req.params.clone())
        .map_err(|_| RpcError::invalid_params("Invalid remote Git parameters"))?;
    let op = ws
        .resolve_open_store(st, conn_profile, &p.session_id, p.session_ref.as_deref())?
        .ok_or_else(|| err(-32003, "workspace_unavailable", "Open workspace first"))?;
    let parent_root = eligible_root(ws, st, &op, None)
        .ok_or_else(|| err(-32003, "workspace_unavailable", "Remote Git unavailable"))?;
    let rt = resolve_session_profile_runtime(st, Some(&op.profile))
        .ok_or_else(|| err(-32004, "profile_unavailable", "Profile unavailable"))?;
    let profile_env = st
        .profile_store
        .as_ref()
        .and_then(|s| s.get(&op.profile).ok().flatten())
        .map(|pr| pr.config.env_vars)
        .unwrap_or_default();
    let repo_root =
        super::session_worktree::effective_git_root(st, &op.profile, &parent_root, &op.wire_id);
    let remote = validate_remote_name(p.remote.as_deref().unwrap_or("origin"))
        .map_err(RpcError::invalid_params)?;
    let raw_url = remote_url(&repo_root, &remote).map_err(|m| err(-32004, "remote_missing", m))?;
    let parsed = parse_remote_url(&raw_url).map_err(|m| err(-32602, "invalid_remote", m))?;
    let forge = p.forge.or(parsed.forge_hint).unwrap_or(ForgeKind::Gitea);
    let api_base = p
        .api_base_url
        .clone()
        .unwrap_or_else(|| parsed.default_api_base.clone());
    let allowed = allowed_private_hosts_from_env();
    let token = resolve_forge_token(&profile_env, forge, p.token_env.as_deref())
        .map_err(RpcError::invalid_params)?;

    match req.method.as_str() {
        "session/remote/status" => {
            let branch = match p.branch.as_deref() {
                Some(b) => validate_branch_name(b).map_err(RpcError::invalid_params)?,
                None => current_branch(&repo_root).unwrap_or_default(),
            };
            let head_sha = if branch.is_empty() {
                String::new()
            } else {
                std::process::Command::new("git")
                    .args([
                        "-C",
                        &repo_root.to_string_lossy(),
                        "rev-parse",
                        "--verify",
                        "--quiet",
                        &format!("refs/heads/{branch}"),
                    ])
                    .output()
                    .ok()
                    .filter(|o| o.status.success())
                    .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
                    .unwrap_or_default()
            };
            let can_write = check_can_write(ws, st, conn_profile, &op).await.is_ok();
            Ok(json!({
                "status": "ok",
                "remote": remote,
                "branch": branch,
                "head_sha": head_sha,
                "remote_url": parsed.sanitized_url,
                "forge": forge.as_str(),
                "host": parsed.host,
                "owner": parsed.owner,
                "repo": parsed.repo,
                "api_base_url": api_base,
                "token_configured": token.is_some(),
                "token_source": token.as_ref().map(|t| t.source().as_str()).unwrap_or("none"),
                "can_write": can_write,
            }))
        }
        "session/remote/push" => {
            check_can_write(ws, st, conn_profile, &op).await?;
            let branch = match p.branch.as_deref() {
                Some(b) => validate_branch_name(b).map_err(RpcError::invalid_params)?,
                None => current_branch(&repo_root).map_err(|m| err(-32602, "detached_head", m))?,
            };
            if matches!(
                parsed.transport,
                RemoteTransport::Http | RemoteTransport::Https
            ) {
                validate_forge_api_url(&parsed.sanitized_url, &allowed)
                    .await
                    .map_err(|m| err(-32003, "ssrf_blocked", m))?;
            }
            let domain = Selector::Domain {
                host: parsed.host.clone(),
                port: parsed.port,
                direct_subdomains: false,
            };
            let command = Selector::Command {
                program: PathBuf::from("git"),
                argv_prefix: vec!["git".into(), "push".into(), remote.clone(), branch.clone()],
            };
            let approval = require_write_approval(
                ws,
                st,
                contracts,
                &op,
                conn_profile,
                ApprovalTarget {
                    data_dir: &rt.data_dir,
                    parent_root: &parent_root,
                    domain: &domain,
                    command: Some(&command),
                    tool_name: "session/remote/push",
                    title: format!("Push branch `{branch}` to `{remote}`"),
                    body: format!("Push `{branch}` to {}", parsed.sanitized_url),
                },
            )
            .await?;
            let push_req = PushRequest {
                repo_root,
                remote,
                branch,
                force_with_lease: p.force_with_lease,
                set_upstream: p.set_upstream.unwrap_or(true),
            };
            let res =
                tokio::task::spawn_blocking(move || git_push_with_token(&push_req, token.as_ref()))
                    .await
                    .map_err(|e| RpcError::internal_error(format!("push task failed: {e}")))?
                    .map_err(|m| err(-32004, "push_failed", m))?;
            notify_remote_event(
                st,
                &op,
                &rt.data_dir,
                &parent_root,
                SessionNotificationEvent {
                    kind: EventKind::RemotePushed,
                    occurrence_id: format!("push:{}:{}:{}", res.remote, res.branch, res.head_sha),
                    approval_id: None,
                    turn_id: None,
                    expires_at: None,
                },
            );
            Ok(json!({
                "status": "ok",
                "remote": res.remote,
                "branch": res.branch,
                "head_sha": res.head_sha,
                "remote_url": res.remote_url,
                "approval": approval,
            }))
        }
        "session/remote/pr/create" => {
            check_can_write(ws, st, conn_profile, &op).await?;
            let token = token.ok_or_else(|| {
                err(
                    -32003,
                    "credential_missing",
                    "Configure a server-side forge token first",
                )
            })?;
            let head = match p.head.as_deref().or(p.branch.as_deref()) {
                Some(b) => validate_branch_name(b).map_err(RpcError::invalid_params)?,
                None => current_branch(&repo_root).map_err(|m| err(-32602, "detached_head", m))?,
            };
            let base = match p.base.as_deref() {
                Some(b) => validate_branch_name(b).map_err(RpcError::invalid_params)?,
                None => default_base_branch(&repo_root, &remote),
            };
            let title = p
                .title
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| RpcError::invalid_params("Pull request title is required"))?
                .to_owned();
            let (_, host, port, _) = validate_forge_api_url(&api_base, &allowed)
                .await
                .map_err(|m| err(-32003, "ssrf_blocked", m))?;
            let domain = Selector::Domain {
                host,
                port,
                direct_subdomains: false,
            };
            let approval = require_write_approval(
                ws,
                st,
                contracts,
                &op,
                conn_profile,
                ApprovalTarget {
                    data_dir: &rt.data_dir,
                    parent_root: &parent_root,
                    domain: &domain,
                    command: None,
                    tool_name: "session/remote/pr/create",
                    title: format!("Create PR `{title}` ({head} -> {base})"),
                    body: format!(
                        "Open {} PR on {}/{}",
                        forge.as_str(),
                        parsed.owner,
                        parsed.repo
                    ),
                },
            )
            .await?;
            let owner = parsed.owner;
            let repo = parsed.repo;
            let pr = create_pull_request(
                &CreatePrRequest {
                    forge,
                    api_base_url: api_base,
                    owner: owner.clone(),
                    repo: repo.clone(),
                    head,
                    base,
                    title,
                    body: p.body.unwrap_or_default(),
                    draft: p.draft,
                },
                &token,
                &allowed,
            )
            .await
            .map_err(|m| err(-32004, "pr_create_failed", m))?;
            notify_remote_event(
                st,
                &op,
                &rt.data_dir,
                &parent_root,
                SessionNotificationEvent {
                    kind: EventKind::PullRequestCreated,
                    occurrence_id: format!("pr:{}:{owner}/{repo}#{}", pr.forge.as_str(), pr.number),
                    approval_id: None,
                    turn_id: None,
                    expires_at: None,
                },
            );
            Ok(json!({ "status": "ok", "pr": pr, "approval": approval }))
        }
        "session/remote/pr/status" => {
            let head_branch = match p.pr_number {
                Some(_) => None,
                None => match p.branch.as_deref().or(p.head.as_deref()) {
                    Some(b) => Some(validate_branch_name(b).map_err(RpcError::invalid_params)?),
                    None => current_branch(&repo_root).ok(),
                },
            };
            let owner = parsed.owner;
            let repo = parsed.repo;
            let res = get_pull_request_status(
                &PrStatusRequest {
                    forge,
                    api_base_url: api_base,
                    owner: owner.clone(),
                    repo: repo.clone(),
                    pr_number: p.pr_number,
                    head_branch,
                },
                token.as_ref(),
                &allowed,
            )
            .await
            .map_err(|m| err(-32004, "pr_status_failed", m))?;
            if let Some(pr) = &res.pr {
                let kind = match res.checks.state.as_str() {
                    "passing" => Some(EventKind::PullRequestChecksPassed),
                    "failing" => Some(EventKind::PullRequestChecksFailed),
                    _ => None,
                };
                if let Some(kind) = kind {
                    let rev = if pr.head_sha.is_empty() {
                        pr.head.as_str()
                    } else {
                        pr.head_sha.as_str()
                    };
                    notify_remote_event(
                        st,
                        &op,
                        &rt.data_dir,
                        &parent_root,
                        SessionNotificationEvent {
                            kind,
                            occurrence_id: format!(
                                "ci:{}:{owner}/{repo}#{}:{rev}:{}",
                                pr.forge.as_str(),
                                pr.number,
                                res.checks.state
                            ),
                            approval_id: None,
                            turn_id: None,
                            expires_at: None,
                        },
                    );
                }
            }
            Ok(json!({ "status": "ok", "pr": res.pr, "checks": res.checks }))
        }
        other => Err(RpcError::method_not_found(other)),
    }
}

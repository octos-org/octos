//! JSON-RPC 2.0 handlers for `peer/*` (`peers.v1` and `peers.app_binding.v1`).
//!
//! Enforces session/tenant authorization, host-token verification for host-owned app peers,
//! and strict connection ownership for `peer/tools/register` and `peer/tool/result`.

use std::path::PathBuf;
use std::sync::Arc;

use octos_store::peers::{PeerContextRecord, PeerKind, PeerRecord, PeerStatus};
use octos_ui_protocol::{
    PeerContextCloseParams, PeerContextOpenParams, PeerContextOpenResult, PeerContextSummaryDto,
    PeerForkParams, PeerGatherParams, PeerGetParams, PeerGetResult, PeerKindDto, PeerListParams,
    PeerListResult, PeerPrepareParams, PeerPrepareResult, PeerSendInputParams, PeerSendInputResult,
    PeerSlugParams, PeerStatusDto, PeerSummaryDto, PeerToolResultParams, PeerToolsRegisterParams,
    PeerToolsRegisterResult, RpcError, TurnOriginDto, TurnOriginKindDto, methods,
};
use serde_json::{Value, json};

use crate::AppState;
use crate::auth::AuthIdentity;
use crate::rpc::{load_session_for_read, load_session_for_write, parse_params};

use super::app_binding::{host_token_matches, is_host_owned_peer};
use super::host_tools::{HostToolCallOutcome, ToolInput, ToolSetOptions};
use super::manager::{MIN_GATHER_WAIT_MS, OpenContextRequest, PreparePeerRequest};
use super::shared_history::ShareHistoryParams;
use super::turn_origin::{TurnOrigin, TurnOriginKind};

fn map_peer_err(err: String) -> RpcError {
    let lower = err.to_ascii_lowercase();
    if lower.contains("forbidden") || lower.contains("host_token") || lower.contains("does not own")
    {
        RpcError::permission_denied(err)
    } else if lower.contains("not found") || lower.contains("does not exist") {
        RpcError::not_found(err)
    } else if lower.contains("conflict")
        || lower.contains("already exists")
        || lower.contains("closed")
        || lower.contains("purged")
    {
        RpcError::conflict(err)
    } else {
        RpcError::invalid_params(err)
    }
}

fn to_peer_kind(k: PeerKind) -> PeerKindDto {
    match k {
        PeerKind::Task => PeerKindDto::Task,
        PeerKind::HostApp => PeerKindDto::HostApp,
    }
}

fn from_peer_kind(k: PeerKindDto) -> PeerKind {
    match k {
        PeerKindDto::Task => PeerKind::Task,
        PeerKindDto::HostApp => PeerKind::HostApp,
    }
}

fn to_peer_status(s: PeerStatus) -> PeerStatusDto {
    match s {
        PeerStatus::Idle => PeerStatusDto::Idle,
        PeerStatus::Running => PeerStatusDto::Running,
        PeerStatus::Closed => PeerStatusDto::Closed,
        PeerStatus::Purged => PeerStatusDto::Purged,
    }
}

fn to_peer_dto(r: PeerRecord) -> PeerSummaryDto {
    PeerSummaryDto {
        slug: r.slug,
        originator_session_id: r.originator_session_id,
        peer_session_id: r.peer_session_id,
        kind: to_peer_kind(r.kind),
        status: to_peer_status(r.status),
        cwd: r.cwd,
        worktree_branch: r.worktree_branch,
        memory_namespace: r.memory_namespace,
        board_id: r.board_id,
        group_id: r.group_id,
        model: r.model,
        effort: r.effort,
        last_summary: r.last_summary,
        last_error: r.last_error,
        created_at_ms: r.created_at_ms,
        updated_at_ms: r.updated_at_ms,
    }
}

fn to_ctx_dto(c: PeerContextRecord) -> PeerContextSummaryDto {
    PeerContextSummaryDto {
        peer_slug: c.peer_slug,
        context_id: c.context_id,
        session_id: c.session_id,
        cwd: c.cwd,
        memory_namespace: c.memory_namespace,
        closed: c.closed,
        read_parent: c.read_parent,
        created_at_ms: c.created_at_ms,
        updated_at_ms: c.updated_at_ms,
    }
}

fn to_turn_origin(dto: Option<TurnOriginDto>) -> TurnOrigin {
    match dto {
        Some(o) => TurnOrigin {
            kind: match o.kind {
                TurnOriginKindDto::Person => TurnOriginKind::Person,
                TurnOriginKindDto::SystemAgent => TurnOriginKind::SystemAgent,
                TurnOriginKindDto::App => TurnOriginKind::App,
            },
            label: o.label,
        },
        None => TurnOrigin {
            kind: TurnOriginKind::SystemAgent,
            label: None,
        },
    }
}

/// Resolve and authorize a writable workspace path for a non-admin caller, returning
/// `(canonical_path, optional_team_workspace_id, authorized_repo_ceiling)`.
fn resolve_non_admin_writable_workspace(
    state: &AppState,
    identity: &AuthIdentity,
    raw_path: &str,
) -> Result<(PathBuf, Option<String>, PathBuf), RpcError> {
    let (resolved, resolved_tws) =
        crate::rpc::resolve_non_admin_workspace_root(state, identity, Some(raw_path), false)?;
    let ceiling = if let Some(ref tws) = resolved_tws {
        match state
            .store
            .effective_grant_for_user(identity.team_actor(), tws)
            .map_err(crate::rpc::map_team_err)?
        {
            Some(g) if g.seat.can_write() => {
                std::fs::canonicalize(&g.workspace_root).unwrap_or(g.workspace_root)
            }
            Some(_) => {
                return Err(RpcError::permission_denied(
                    "reviewer seat is read-only; editor or owner seat required",
                ));
            }
            None => return Err(RpcError::permission_denied("no access to team workspace")),
        }
    } else {
        let personal = state
            .store
            .personal_workspace_dir(&identity.user.id)
            .map_err(crate::rpc::map_store_err)?;
        std::fs::canonicalize(&personal).unwrap_or(personal)
    };
    Ok((PathBuf::from(resolved), resolved_tws, ceiling))
}

fn verify_non_admin_worktree_repo(
    state: &AppState,
    identity: &AuthIdentity,
    cwd: &std::path::Path,
    ceiling: &std::path::Path,
) -> Result<(), RpcError> {
    if !(state.config.solo_mode || identity.is_admin())
        && let Some(repo_root) = super::worktree::git_repo_root_within(cwd, Some(ceiling))
    {
        let repo_str = repo_root.to_string_lossy();
        let _ = resolve_non_admin_writable_workspace(state, identity, &repo_str)?;
    }
    Ok(())
}

pub async fn dispatch(
    state: &Arc<AppState>,
    identity: &AuthIdentity,
    connection_id: Option<&str>,
    method: &str,
    params: Value,
) -> Result<Value, RpcError> {
    match method {
        methods::PEER_PREPARE => {
            let p: PeerPrepareParams = parse_params(params)?;
            let sess = load_session_for_write(state, identity, &p.session_id)?;
            if let Ok(Some(existing)) = state.store.get_peer(&p.slug) {
                let _ = load_session_for_write(state, identity, &existing.peer_session_id)?;
            }
            let kind = p.kind.map(from_peer_kind).unwrap_or(PeerKind::Task);
            let explicit_cwd = p.cwd.as_deref().map(str::trim).filter(|s| !s.is_empty());
            let (cwd, team_workspace_id, repo_ceiling) =
                if state.config.solo_mode || identity.is_admin() {
                    match explicit_cwd {
                        Some(raw) => {
                            let cwd_path = PathBuf::from(raw);
                            let keep_tws = sess.team_workspace_id.is_some()
                                && std::fs::canonicalize(&cwd_path)
                                    .ok()
                                    .zip(std::fs::canonicalize(&sess.workspace_root).ok())
                                    .is_some_and(|(c, s)| c.starts_with(s));
                            let tws = if keep_tws {
                                sess.team_workspace_id.clone()
                            } else {
                                None
                            };
                            (cwd_path, tws, None)
                        }
                        None => (
                            PathBuf::from(&sess.workspace_root),
                            sess.team_workspace_id.clone(),
                            None,
                        ),
                    }
                } else {
                    match explicit_cwd {
                        Some(raw) => {
                            let (resolved, resolved_tws, ceiling) =
                                resolve_non_admin_writable_workspace(state, identity, raw)?;
                            (resolved, resolved_tws, Some(ceiling))
                        }
                        None => {
                            let (resolved, resolved_tws, ceiling) =
                                resolve_non_admin_writable_workspace(
                                    state,
                                    identity,
                                    &sess.workspace_root,
                                )?;
                            (
                                resolved,
                                resolved_tws.or_else(|| sess.team_workspace_id.clone()),
                                Some(ceiling),
                            )
                        }
                    }
                };
            if p.worktree
                && let Some(ref ceiling) = repo_ceiling
            {
                verify_non_admin_worktree_repo(state, identity, &cwd, ceiling)?;
            }
            let board_id = match p
                .board_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(bid) if bid != sess.session_id => {
                    let _ = load_session_for_write(state, identity, bid)?;
                    Some(bid.to_string())
                }
                _ => Some(sess.session_id.clone()),
            };
            let res = state
                .peers
                .prepare_peer(PreparePeerRequest {
                    slug: p.slug,
                    originator_session_id: sess.session_id.clone(),
                    owner_user_id: identity.user.id.clone(),
                    profile_id: sess.profile_id.clone(),
                    cwd,
                    team_workspace_id,
                    repo_ceiling,
                    kind,
                    worktree: p.worktree,
                    memory_namespace: p.memory_namespace,
                    host_token: p.host_token,
                    board_id,
                    group_id: p.group_id,
                    model: p.model,
                    effort: p.effort,
                    connection_id: connection_id.map(str::to_owned),
                })
                .map_err(map_peer_err)?;
            Ok(serde_json::to_value(PeerPrepareResult {
                peer: to_peer_dto(res.peer),
                created: res.created,
                host_token: res.host_token,
            })
            .unwrap_or_else(|_| json!({})))
        }
        methods::PEER_LIST => {
            let p: PeerListParams = parse_params(params)?;
            if let Some(ref sid) = p.session_id {
                let _ = load_session_for_read(state, identity, sid)?;
            }
            let owner_filter = if identity.is_admin() && p.session_id.is_some() {
                None
            } else {
                Some(identity.user.id.as_str())
            };
            let peers = state
                .store
                .list_peers(owner_filter, p.session_id.as_deref(), p.include_purged)
                .map_err(|e| RpcError::internal(e.to_string()))?
                .into_iter()
                .map(to_peer_dto)
                .collect();
            Ok(serde_json::to_value(PeerListResult { peers }).unwrap_or_else(|_| json!({})))
        }
        methods::PEER_GET => {
            let p: PeerGetParams = parse_params(params)?;
            let peer = state
                .store
                .get_peer(&p.slug)
                .map_err(|e| RpcError::internal(e.to_string()))?
                .ok_or_else(|| RpcError::not_found(format!("peer `{}` not found", p.slug)))?;
            if peer.owner_user_id != identity.user.id && !identity.is_admin() {
                return Err(RpcError::permission_denied(format!(
                    "forbidden: peer `{}` belongs to another user",
                    p.slug
                )));
            }
            let contexts = state
                .store
                .list_peer_contexts(&peer.slug)
                .map_err(|e| RpcError::internal(e.to_string()))?
                .into_iter()
                .map(to_ctx_dto)
                .collect();
            Ok(serde_json::to_value(PeerGetResult {
                peer: to_peer_dto(peer),
                contexts,
            })
            .unwrap_or_else(|_| json!({})))
        }
        methods::PEER_SEND_INPUT => {
            let p: PeerSendInputParams = parse_params(params)?;
            let peer = state
                .store
                .get_peer(&p.slug)
                .map_err(|e| RpcError::internal(e.to_string()))?
                .ok_or_else(|| RpcError::not_found(format!("peer `{}` not found", p.slug)))?;
            let _ = load_session_for_write(state, identity, &peer.originator_session_id)?;
            let _ = load_session_for_write(state, identity, &peer.peer_session_id)?;
            let res = state
                .peers
                .send_input(
                    &p.slug,
                    &identity.user.id,
                    identity.is_admin(),
                    &p.input,
                    to_turn_origin(p.origin),
                )
                .await
                .map_err(map_peer_err)?;
            Ok(serde_json::to_value(PeerSendInputResult {
                peer_slug: res.peer_slug,
                session_id: res.session_id,
                delivered: res.delivered.to_string(),
                turn_id: res.turn_id,
            })
            .unwrap_or_else(|_| json!({})))
        }
        methods::PEER_FORK => {
            let p: PeerForkParams = parse_params(params)?;
            let sess = load_session_for_write(state, identity, &p.session_id)?;
            let (cwd, team_workspace_id, repo_ceiling) = if state.config.solo_mode
                || identity.is_admin()
            {
                (
                    PathBuf::from(&sess.workspace_root),
                    sess.team_workspace_id.clone(),
                    None,
                )
            } else {
                let (resolved, resolved_tws, ceiling) =
                    resolve_non_admin_writable_workspace(state, identity, &sess.workspace_root)?;
                (
                    resolved,
                    resolved_tws.or_else(|| sess.team_workspace_id.clone()),
                    Some(ceiling),
                )
            };
            if p.worktree
                && let Some(ref ceiling) = repo_ceiling
            {
                verify_non_admin_worktree_repo(state, identity, &cwd, ceiling)?;
            }
            let source_sid = if let Some(ref src) = p.source_session_id {
                let _ = load_session_for_read(state, identity, src)?;
                src.clone()
            } else {
                sess.session_id.clone()
            };
            if let Some(aid) = p
                .anchor_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                && let Some(oasp) = state.backend.session_oasp_state(&source_sid)
            {
                crate::oasp_api::verify_anchor_ownership(state, &oasp, Some(aid), None)
                    .await
                    .map_err(crate::oasp_api::ApiError::into_rpc)?;
            }
            let res = state
                .peers
                .fork_peer(
                    &p.slug,
                    &source_sid,
                    &sess.session_id,
                    &identity.user.id,
                    &sess.profile_id,
                    cwd,
                    team_workspace_id,
                    repo_ceiling,
                    p.worktree,
                    p.anchor_id.as_deref(),
                )
                .await
                .map_err(map_peer_err)?;
            Ok(serde_json::to_value(PeerPrepareResult {
                peer: to_peer_dto(res.peer),
                created: res.created,
                host_token: res.host_token,
            })
            .unwrap_or_else(|_| json!({})))
        }
        methods::PEER_GATHER => {
            let p: PeerGatherParams = parse_params(params)?;
            if let Some(ref sid) = p.session_id {
                let _ = load_session_for_read(state, identity, sid)?;
            }
            let wait_ms = p.wait_ms.unwrap_or(MIN_GATHER_WAIT_MS);
            let results = state
                .peers
                .gather_peers(
                    &identity.user.id,
                    p.session_id.as_deref(),
                    &p.slugs,
                    p.wait,
                    wait_ms,
                )
                .await
                .map_err(map_peer_err)?;
            Ok(json!({ "peers": results }))
        }
        methods::PEER_CLOSE => {
            let p: PeerSlugParams = parse_params(params)?;
            let peer = state
                .peers
                .close_peer(&p.slug, &identity.user.id)
                .await
                .map_err(map_peer_err)?;
            Ok(json!({ "peer": to_peer_dto(peer) }))
        }
        methods::PEER_REOPEN => {
            let p: PeerSlugParams = parse_params(params)?;
            let existing = state
                .store
                .get_peer(&p.slug)
                .map_err(|e| RpcError::internal(e.to_string()))?
                .ok_or_else(|| RpcError::not_found(format!("peer `{}` not found", p.slug)))?;
            let _ = load_session_for_write(state, identity, &existing.peer_session_id)?;
            let peer = state
                .peers
                .reopen_peer(&p.slug, &identity.user.id)
                .map_err(map_peer_err)?;
            Ok(json!({ "peer": to_peer_dto(peer) }))
        }
        methods::PEER_PURGE => {
            let p: PeerSlugParams = parse_params(params)?;
            state
                .peers
                .purge_peer(&p.slug, &identity.user.id, p.host_token.as_deref())
                .await
                .map_err(map_peer_err)?;
            Ok(json!({ "ok": true, "slug": p.slug }))
        }
        methods::PEER_CONTEXT_OPEN => {
            let p: PeerContextOpenParams = parse_params(params)?;
            let existing = state
                .store
                .get_peer(&p.slug)
                .map_err(|e| RpcError::internal(e.to_string()))?
                .ok_or_else(|| RpcError::not_found(format!("peer `{}` not found", p.slug)))?;
            let _ = load_session_for_write(state, identity, &existing.peer_session_id)?;
            let share_history = p.share_history.map(|sh| ShareHistoryParams {
                last_n: sh.last_n,
                max_bytes: sh.max_bytes,
            });
            let ctx = state
                .peers
                .open_context(
                    &identity.user.id,
                    OpenContextRequest {
                        peer_slug: p.slug,
                        context_id: p.context_id,
                        host_token: p.host_token,
                        share_history,
                        read_parent: p.read_parent,
                        initial_permission: p.initial_permission,
                    },
                )
                .map_err(map_peer_err)?;
            Ok(serde_json::to_value(PeerContextOpenResult {
                context: to_ctx_dto(ctx),
            })
            .unwrap_or_else(|_| json!({})))
        }
        methods::PEER_CONTEXT_CLOSE => {
            let p: PeerContextCloseParams = parse_params(params)?;
            state
                .peers
                .close_context(
                    &identity.user.id,
                    &p.slug,
                    &p.context_id,
                    p.host_token.as_deref(),
                )
                .await
                .map_err(map_peer_err)?;
            Ok(json!({ "ok": true, "slug": p.slug, "context_id": p.context_id }))
        }
        methods::PEER_TOOLS_REGISTER => {
            let p: PeerToolsRegisterParams = parse_params(params)?;
            let conn_id = connection_id.ok_or_else(|| {
                RpcError::permission_denied(
                    "peer/tools/register requires an active WS or stdio connection",
                )
            })?;
            let (scope_key, is_session_scope) = if let Some(ref slug) = p.peer {
                let peer = state
                    .store
                    .get_peer(slug)
                    .map_err(|e| RpcError::internal(e.to_string()))?
                    .ok_or_else(|| RpcError::not_found(format!("peer `{slug}` not found")))?;
                if peer.owner_user_id != identity.user.id && !identity.is_admin() {
                    return Err(RpcError::permission_denied("peer belongs to another user"));
                }
                let _ = load_session_for_write(state, identity, &peer.peer_session_id)?;
                if is_host_owned_peer(&peer)
                    && !host_token_matches(
                        peer.host_token_sha256.as_deref(),
                        p.host_token.as_deref(),
                    )
                {
                    return Err(RpcError::permission_denied(format!(
                        "invalid or missing host_token for peer `{slug}`"
                    )));
                }
                (format!("peer:{slug}"), false)
            } else if let Some(ref sid) = p.session_id {
                let _ = load_session_for_write(state, identity, sid)?;
                (format!("session:{sid}"), true)
            } else {
                return Err(RpcError::invalid_params(
                    "peer/tools/register requires `peer` or `session_id`",
                ));
            };

            let mut inputs = Vec::with_capacity(p.tools.len());
            for raw in p.tools {
                let input: ToolInput = serde_json::from_value(raw)
                    .map_err(|e| RpcError::invalid_params(format!("invalid tool spec: {e}")))?;
                inputs.push(input);
            }
            let opts: ToolSetOptions = match p.options {
                Some(v) => serde_json::from_value(v)
                    .map_err(|e| RpcError::invalid_params(format!("invalid options: {e}")))?,
                None => ToolSetOptions::default(),
            };
            let set = state
                .peers
                .host_tools
                .register_tool_set(
                    &state.store,
                    &scope_key,
                    conn_id,
                    is_session_scope,
                    p.if_version,
                    inputs,
                    p.generic_tools,
                    opts,
                )
                .map_err(map_peer_err)?;
            Ok(serde_json::to_value(PeerToolsRegisterResult {
                scope_key,
                version: set.version,
                tool_count: set.tools.len(),
            })
            .unwrap_or_else(|_| json!({})))
        }
        methods::PEER_TOOL_RESULT => {
            let p: PeerToolResultParams = parse_params(params)?;
            let conn_id = connection_id.ok_or_else(|| {
                RpcError::permission_denied(
                    "peer/tool/result requires an active WS or stdio connection",
                )
            })?;
            state
                .peers
                .host_tools
                .resolve_tool_result(
                    conn_id,
                    &p.call_id,
                    HostToolCallOutcome {
                        ok: p.ok,
                        content: p.content,
                        error: p.error,
                    },
                )
                .map_err(map_peer_err)?;
            Ok(json!({ "ok": true, "call_id": p.call_id }))
        }
        _ => Err(RpcError::method_not_found(method)),
    }
}

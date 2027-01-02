//! Flat JSON-RPC 2.0 method dispatcher aligned with the `v3-slim` minimal API surface.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use octos_store::TeamError;
use octos_ui_protocol::{
    ApprovalRespondParams, CapabilitiesListResult, CapabilitiesPayload, DiffPreviewGetParams,
    DiffWorkspaceGetParams, LoginLinkResponse, McpConnectorCreateParams, McpConnectorIdParams,
    McpConnectorSetEnabledParams, McpConnectorTestParams, McpConnectorUpdateParams,
    McpOAuthCancelParams, McpOAuthCompleteParams, McpOAuthDevicePollParams,
    McpOAuthProviderDeleteParams, McpOAuthProviderSetParams, McpOAuthRevokeParams,
    McpOAuthStartParams, McpTransport, PermissionProfile, PermissionProfileListParams,
    PermissionProfileSetParams, ProfileLlmDeleteParams, ProfileLlmSelectParams,
    ProfileLlmTestParams, ProfileLlmUpsertParams, ProfileLocalCreateParams, RpcError,
    ServerInstanceResult, SessionAppendMessageParams, SessionFilesListParams,
    SessionFilesReadParams, SessionForkParams, SessionHydrateParams, SessionHydrateResult,
    SessionIdParams, SessionListParams, SessionListResult, SessionMessagesPageParams,
    SessionMessagesPageResult, SessionOpenParams, SessionOpenResult, SessionRollbackParams,
    SessionSearchParams, SessionSearchResult, SessionSummary, SessionTitleSetParams,
    SkillInstallParams, SkillRemoveParams, TeamInvitationCreateParams, TeamInvitationCreateResult,
    TeamInvitationIdParams, TeamMemberLoginLinkParams, TeamMemberRemoveParams,
    TeamMemberSeatSetParams, TeamOwnerSetParams, TeamPreviewSignParams, TeamPreviewSignResult,
    TeamSeat, TeamTokenParams, TeamWorkspaceCreateParams, TeamWorkspaceFilesListParams,
    ToolStatusItem, TurnInterruptParams, UI_PROTOCOL_CAPABILITIES_SCHEMA_VERSION, UI_PROTOCOL_V2,
    UI_PROTOCOL_V2_SCHEMA_VERSION, UiProtocolVersion, UsageSummaryParams,
    UserQuestionRespondParams, UserRole, WorkspaceCreateParams, WorkspaceListParams, events,
    features, methods,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::AppState;
use crate::auth::{AuthIdentity, LOGIN_LINK_TTL_SECS, ensure_solo_user};
use crate::files::{
    browse_host_directory, create_host_workspace, git_diff_workspace, list_dir_entries,
    read_text_file, resolve_under_root, sign_team_preview,
};
use crate::goal::{
    handle_goal_create, handle_goal_delete, handle_goal_get, handle_goal_list,
    handle_goal_redeliver, handle_goal_run_now, handle_goal_runs_list, handle_goal_update,
};
use crate::mcp::{allow_private_urls, redact_connector_secrets};
use crate::skills::{
    install_skill_from_source, list_local_skills, read_confined_skill_file, remove_skill,
};

pub(crate) fn parse_params<T: DeserializeOwned>(params: Value) -> Result<T, RpcError> {
    serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))
}

pub(crate) fn map_team_err(err: TeamError) -> RpcError {
    match err {
        TeamError::NotOwner | TeamError::CannotRemoveOwner | TeamError::WrongAccount => {
            RpcError::permission_denied(err.to_string())
        }
        TeamError::InvalidInput(m) => RpcError::invalid_params(m),
        TeamError::NotFound(m) => RpcError::not_found(m),
        TeamError::Conflict(m) => RpcError::conflict(m),
        TeamError::Expired | TeamError::Revoked | TeamError::AlreadyAccepted => {
            RpcError::conflict(err.to_string())
        }
        TeamError::Internal(m) => RpcError::internal(m),
    }
}

pub(crate) fn map_store_err(err: eyre::Report) -> RpcError {
    RpcError::internal(err.to_string())
}

/// Check whether `identity` may read `session` (owner, admin, or active team workspace member).
pub fn authorize_session_read(
    state: &AppState,
    identity: &AuthIdentity,
    session: &SessionSummary,
) -> Result<(), RpcError> {
    if let Some(tws_id) = session.team_workspace_id.as_deref() {
        if identity.is_admin() {
            return Ok(());
        }
        let grant = state
            .store
            .effective_grant_for_user(identity.team_actor(), tws_id)
            .map_err(map_team_err)?;
        if grant.is_some() {
            return Ok(());
        }
        return Err(RpcError::permission_denied("no access to team workspace"));
    }
    if identity.is_admin() || session.owner_user_id == identity.user.id {
        return Ok(());
    }
    Err(RpcError::permission_denied("access to session denied"))
}

/// Check whether `identity` may write / run turns in `session`.
/// In a team workspace, reviewers are read-only; only `owner` or `editor` may run turns.
pub fn authorize_session_write(
    state: &AppState,
    identity: &AuthIdentity,
    session: &SessionSummary,
) -> Result<(), RpcError> {
    if let Some(tws_id) = session.team_workspace_id.as_deref() {
        let grant = state
            .store
            .effective_grant_for_user(identity.team_actor(), tws_id)
            .map_err(map_team_err)?;
        match grant {
            Some(g) if g.seat.can_write() => return Ok(()),
            Some(_) => {
                return Err(RpcError::permission_denied(
                    "reviewer seat is read-only; editor or owner seat required",
                ));
            }
            None if identity.is_admin() => return Ok(()),
            None => {
                return Err(RpcError::permission_denied("no access to team workspace"));
            }
        }
    }
    if identity.is_admin() || session.owner_user_id == identity.user.id {
        return Ok(());
    }
    Err(RpcError::permission_denied(
        "write access to session denied",
    ))
}

/// Preserve original v2 paths in the local store only. A client needs
/// just the filename and a non-resolvable marker for a missing attachment.
fn redact_legacy_paths(messages: &mut [octos_ui_protocol::MessageRecord]) {
    for attachment in messages.iter_mut().flat_map(|msg| &mut msg.media) {
        if attachment.handle.starts_with("v2-ref:") {
            attachment.handle.truncate("v2-ref:".len());
        }
    }
}

pub(crate) fn load_session_for_read(
    state: &AppState,
    identity: &AuthIdentity,
    session_id: &str,
) -> Result<SessionSummary, RpcError> {
    let sess = state
        .store
        .get_session(session_id)
        .map_err(map_store_err)?
        .ok_or_else(|| RpcError::not_found(format!("session not found: {session_id}")))?;
    authorize_session_read(state, identity, &sess)?;
    Ok(sess)
}

pub(crate) fn resolve_session_workspace(
    state: &AppState,
    identity: &AuthIdentity,
    requested: Option<&str>,
    team_workspace_id: Option<&str>,
) -> Result<(String, Option<String>), RpcError> {
    if let Some(tws_id) = team_workspace_id.filter(|s| !s.is_empty()) {
        let grant = state
            .store
            .effective_grant_for_user(identity.team_actor(), tws_id)
            .map_err(map_team_err)?
            .ok_or_else(|| RpcError::permission_denied("no access to team workspace"))?;
        Ok((
            grant.workspace_root.to_string_lossy().to_string(),
            Some(tws_id.to_string()),
        ))
    } else if state.config.solo_mode || identity.is_admin() {
        let ws = requested
            .map(str::to_owned)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| state.config.default_workspace.to_string_lossy().to_string());
        Ok((ws, None))
    } else {
        resolve_non_admin_workspace_root(state, identity, requested, true)
    }
}

pub(crate) fn load_session_for_write(
    state: &AppState,
    identity: &AuthIdentity,
    session_id: &str,
) -> Result<SessionSummary, RpcError> {
    let sess = state
        .store
        .get_session(session_id)
        .map_err(map_store_err)?
        .ok_or_else(|| RpcError::not_found(format!("session not found: {session_id}")))?;
    authorize_session_write(state, identity, &sess)?;
    Ok(sess)
}

fn attach_session_seat(
    state: &AppState,
    identity: &AuthIdentity,
    mut session: SessionSummary,
) -> Result<SessionSummary, RpcError> {
    session.seat = if let Some(tws_id) = session.team_workspace_id.as_deref() {
        state
            .store
            .effective_grant_for_user(identity.team_actor(), tws_id)
            .map_err(map_team_err)?
            .map(|g| g.seat)
    } else {
        None
    };
    Ok(session)
}

/// Dispatch one JSON-RPC 2.0 request without an associated persistent connection ID.
pub async fn dispatch(
    state: &Arc<AppState>,
    identity: &AuthIdentity,
    method: &str,
    params: Value,
) -> Result<Value, RpcError> {
    dispatch_with_connection(state, identity, None, method, params).await
}

/// Dispatch one JSON-RPC 2.0 request with optional WS/stdio `connection_id` ownership
/// (required for connection-bound host tools: `peer/tools/register`, `peer/tool/result`).
pub async fn dispatch_with_connection(
    state: &Arc<AppState>,
    identity: &AuthIdentity,
    connection_id: Option<&str>,
    method: &str,
    params: Value,
) -> Result<Value, RpcError> {
    dispatch_with_connection_and_origin(state, identity, connection_id, None, method, params).await
}

/// Dispatch one JSON-RPC 2.0 request with optional WS/stdio `connection_id` and verified browser
/// `Origin` (used to validate Web OAuth `redirect_uri` origins on reverse-proxied deployments).
pub async fn dispatch_with_connection_and_origin(
    state: &Arc<AppState>,
    identity: &AuthIdentity,
    connection_id: Option<&str>,
    connection_origin: Option<&str>,
    method: &str,
    params: Value,
) -> Result<Value, RpcError> {
    match method {
        // -------------------------------------------------------------------
        // 2.1 Capabilities & server
        // -------------------------------------------------------------------
        methods::CONFIG_CAPABILITIES_LIST => {
            let mut supported_methods: Vec<String> = methods::ALL_BASE_METHODS
                .iter()
                .map(|s| (*s).to_string())
                .collect();
            let mut supported_notifications: Vec<String> = events::ALL_BASE_EVENTS
                .iter()
                .map(|s| (*s).to_string())
                .collect();
            let mut supported_features: Vec<String> = features::BASE_FEATURES
                .iter()
                .map(|s| (*s).to_string())
                .collect();
            if state.backend.supports_steering() {
                supported_methods.push(methods::TURN_STEER.to_owned());
                supported_methods.push(methods::TURN_FOLLOW_UP.to_owned());
                supported_notifications.push(events::TURN_STEER_APPLIED.to_owned());
                supported_notifications.push(events::TURN_STEER_DROPPED.to_owned());
                supported_notifications.push(events::TURN_FOLLOW_UP_APPLIED.to_owned());
                supported_features.push(features::TURN_STEER_ACTIVE_ONLY_V1.to_owned());
                supported_features.push(features::TURN_FOLLOW_UP_V1.to_owned());
                supported_features.push(features::EVENT_TURN_STEER_DROPPED_V1.to_owned());
            }
            if state.config.solo_mode {
                supported_methods.push(methods::SERVER_SHUTDOWN.to_string());
            } else {
                supported_methods.extend(methods::TEAM_METHODS.iter().map(|s| (*s).to_string()));
                supported_notifications
                    .extend(events::TEAM_EVENTS.iter().map(|s| (*s).to_string()));
                supported_features.push(features::TEAM_WORKSPACES_V1.to_string());
                supported_features.push(features::TEAM_CONDITIONAL_WRITES_V1.to_string());
            }
            let res = CapabilitiesListResult {
                capabilities: CapabilitiesPayload {
                    protocol: UI_PROTOCOL_V2.to_string(),
                    schema_version: UI_PROTOCOL_V2_SCHEMA_VERSION,
                    version: UiProtocolVersion::current(),
                    capabilities_schema_version: UI_PROTOCOL_CAPABILITIES_SCHEMA_VERSION,
                    supported_methods,
                    supported_notifications,
                    supported_features,
                },
            };
            Ok(serde_json::to_value(res).unwrap_or(json!({})))
        }
        methods::SERVER_INSTANCE_GET => {
            let res = ServerInstanceResult {
                instance_id: state.instance_id.clone(),
                version: env!("CARGO_PKG_VERSION").to_string(),
                protocol: UI_PROTOCOL_V2.to_string(),
                solo_mode: state.config.solo_mode,
                multi_user: !state.config.solo_mode,
            };
            Ok(serde_json::to_value(res).unwrap_or(json!({})))
        }
        methods::SERVER_SHUTDOWN => {
            if !state.config.solo_mode {
                return Err(RpcError::permission_denied(
                    "server/shutdown is only available in --solo mode",
                ));
            }
            if let Some(tx) = &state.shutdown_tx {
                let _ = tx.send(true);
            }
            Ok(json!({ "ok": true }))
        }

        // -------------------------------------------------------------------
        // 2.2 Sessions & streaming turns
        // -------------------------------------------------------------------
        methods::SESSION_OPEN => {
            let p: SessionOpenParams = parse_params(params)?;
            if let Some(sid) = p.session_id.as_deref().filter(|s| !s.is_empty()) {
                octos_store::validate_session_id(sid)
                    .map_err(|e| RpcError::invalid_params(e.to_string()))?;
                if let Some(existing) = state.store.get_session(sid).map_err(map_store_err)? {
                    authorize_session_read(state, identity, &existing)?;
                    let session = attach_session_seat(state, identity, existing)?;
                    return Ok(serde_json::to_value(SessionOpenResult {
                        session,
                        created: false,
                    })
                    .unwrap_or(json!({})));
                }
            }
            let profile_id = resolve_scoped_profile_id(identity, p.profile_id.as_deref())?;
            let (workspace_root, team_ws_id) = resolve_session_workspace(
                state,
                identity,
                p.workspace_root.as_deref(),
                p.team_workspace_id.as_deref(),
            )?;

            let (mut session, created) = state
                .store
                .open_or_create_session(
                    p.session_id.as_deref(),
                    &identity.user.id,
                    profile_id,
                    &workspace_root,
                    team_ws_id.as_deref(),
                    p.title.as_deref(),
                )
                .map_err(map_store_err)?;
            if created && let Some(wm) = p.work_mode {
                let _ = state
                    .store
                    .update_session_work_mode(&session.session_id, wm);
                session.work_mode = Some(wm);
            }
            let session = attach_session_seat(state, identity, session)?;
            Ok(serde_json::to_value(SessionOpenResult { session, created }).unwrap_or(json!({})))
        }
        methods::SESSION_LIST => {
            let p: SessionListParams = parse_params(params)?;
            let (owner_filter, tws_seat) = if let Some(tws) = p.team_workspace_id.as_deref() {
                // Verify caller has access to that team workspace first
                let grant = state
                    .store
                    .effective_grant_for_user(identity.team_actor(), tws)
                    .map_err(map_team_err)?;
                if grant.is_none() && !identity.is_admin() {
                    return Err(RpcError::permission_denied("no access to team workspace"));
                }
                (None, grant.map(|g| g.seat))
            } else {
                (Some(identity.user.id.as_str()), None)
            };
            let mut sessions: Vec<SessionSummary> = state
                .store
                .list_sessions(
                    owner_filter,
                    p.workspace_root.as_deref(),
                    p.team_workspace_id.as_deref(),
                    p.limit.unwrap_or(50),
                    p.offset.unwrap_or(0),
                )
                .map_err(map_store_err)?
                .into_iter()
                .filter(|s| authorize_session_read(state, identity, s).is_ok())
                .collect();
            for s in &mut sessions {
                if p.team_workspace_id.is_some() {
                    s.seat = tws_seat;
                } else if s.team_workspace_id.is_some() {
                    *s = attach_session_seat(state, identity, s.clone())?;
                }
            }
            Ok(serde_json::to_value(SessionListResult { sessions }).unwrap_or(json!({})))
        }
        methods::SESSION_HYDRATE => {
            let p: SessionHydrateParams = parse_params(params)?;
            let session = attach_session_seat(
                state,
                identity,
                load_session_for_read(state, identity, &p.session_id)?,
            )?;
            let after_seq = p.after_seq.unwrap_or(0);
            let mut messages: Vec<_> = state
                .store
                .list_active_branch_messages(&p.session_id)
                .map_err(map_store_err)?
                .into_iter()
                .filter(|m| m.seq > after_seq)
                .collect();
            redact_legacy_paths(&mut messages);
            let turn_state = state.hub.turn_state(&p.session_id).await;
            let approval_scopes = state
                .store
                .list_approval_scopes(&p.session_id)
                .map_err(map_store_err)?;
            let res = SessionHydrateResult {
                session,
                messages,
                turn_state,
                approval_scopes,
            };
            Ok(serde_json::to_value(res).unwrap_or(json!({})))
        }
        methods::SESSION_MESSAGES_PAGE => {
            let p: SessionMessagesPageParams = parse_params(params)?;
            let _ = load_session_for_read(state, identity, &p.session_id)?;
            let (mut messages, has_more, next_before_seq) = state
                .store
                .list_messages_page(&p.session_id, p.before_seq, p.limit.unwrap_or(50))
                .map_err(map_store_err)?;
            redact_legacy_paths(&mut messages);
            let res = SessionMessagesPageResult {
                session_id: p.session_id,
                messages,
                has_more,
                next_before_seq,
            };
            Ok(serde_json::to_value(res).unwrap_or(json!({})))
        }
        methods::SESSION_STATUS_READ | methods::TURN_STATE_GET => {
            let p: SessionIdParams = parse_params(params)?;
            let _ = load_session_for_read(state, identity, &p.session_id)?;
            let snapshot = state.hub.turn_state(&p.session_id).await;
            Ok(serde_json::to_value(snapshot).unwrap_or(json!({})))
        }
        methods::SESSION_TITLE_SET => {
            let p: SessionTitleSetParams = parse_params(params)?;
            let _ = load_session_for_write(state, identity, &p.session_id)?;
            let trimmed = p.title.trim();
            state
                .store
                .update_session_title(&p.session_id, trimmed)
                .map_err(map_store_err)?;
            state.hub.emit_session_event(
                &p.session_id,
                None,
                events::SESSION_TITLE_UPDATED,
                json!({ "session_id": p.session_id, "title": trimmed }),
            );
            Ok(json!({ "ok": true, "session_id": p.session_id, "title": trimmed }))
        }
        methods::SESSION_DELETE => {
            let p: SessionIdParams = parse_params(params)?;
            let _ = load_session_for_write(state, identity, &p.session_id)?;
            state.hub.interrupt_turn(&p.session_id, None).await;
            state.backend.close_session(&p.session_id).await;
            state.checkpoints.clear_session(&p.session_id);
            state
                .store
                .delete_session(&p.session_id)
                .map_err(map_store_err)?;
            Ok(json!({ "ok": true, "session_id": p.session_id }))
        }
        methods::SESSION_FORK => {
            let p: SessionForkParams = parse_params(params)?;
            let _ = load_session_for_write(state, identity, &p.session_id)?;
            let caller_profile_id = resolve_scoped_profile_id(identity, None)?;
            let forked = state
                .store
                .fork_session(
                    &p.session_id,
                    &identity.user.id,
                    caller_profile_id,
                    p.up_to_seq,
                    p.title.as_deref(),
                )
                .map_err(map_store_err)?;
            let forked = attach_session_seat(state, identity, forked)?;
            Ok(json!({ "session": forked }))
        }
        methods::SESSION_ROLLBACK => {
            let p: SessionRollbackParams = parse_params(params)?;
            let _ = load_session_for_write(state, identity, &p.session_id)?;
            let lock = state.hub.lock_idle_session(&p.session_id).await?;
            state.backend.close_session(&p.session_id).await;
            let state = state.clone();
            let (deleted, restored) = tokio::task::spawn_blocking(move || {
                let _lock = lock;
                if p.restore_files {
                    state
                        .checkpoints
                        .rollback(&state.store, &p.session_id, p.to_seq)
                } else {
                    state
                        .store
                        .rollback_session(&p.session_id, p.to_seq)
                        .map(|n| (n, None))
                }
            })
            .await
            .map_err(|e| RpcError::internal(e.to_string()))?
            .map_err(map_store_err)?;
            Ok(json!({
                "ok": true,
                "deleted_messages": deleted,
                "restored_checkpoint": restored
            }))
        }
        methods::SESSION_TREE_GET => {
            crate::tree_rpc::handle_session_tree_get(state, identity, params).await
        }
        methods::SESSION_TREE_SWITCH => {
            crate::tree_rpc::handle_session_tree_switch(state, identity, params).await
        }
        methods::SESSION_CHECKPOINTS_LIST => {
            crate::tree_rpc::handle_session_checkpoints_list(state, identity, params).await
        }
        methods::SESSION_CHECKPOINT_RESTORE => {
            crate::tree_rpc::handle_session_checkpoint_restore(state, identity, params).await
        }
        methods::EXTENSION_LIST => {
            crate::tree_rpc::handle_extension_list(state, identity, params).await
        }
        methods::COMMAND_LIST => {
            crate::tree_rpc::handle_command_list(state, identity, params).await
        }
        methods::COMMAND_EXPAND => {
            crate::tree_rpc::handle_command_expand(state, identity, params).await
        }
        methods::SESSION_APPEND_MESSAGE => {
            let p: SessionAppendMessageParams = parse_params(params)?;
            let _ = load_session_for_write(state, identity, &p.session_id)?;
            let msg = state
                .store
                .append_message(
                    &p.session_id,
                    None,
                    &p.role,
                    &p.content,
                    None,
                    &[],
                    &[],
                    None,
                )
                .map_err(map_store_err)?;
            state.backend.close_session(&p.session_id).await;
            Ok(json!({ "message": msg }))
        }
        methods::SESSION_SEARCH => {
            let p: SessionSearchParams = parse_params(params)?;
            let profile_id = resolve_scoped_profile_id(identity, p.profile_id.as_deref())?;
            let hits = state
                .store
                .search_sessions(profile_id, &p.query, p.limit.unwrap_or(20))
                .map_err(map_store_err)?
                .into_iter()
                .filter(|hit| {
                    matches!(
                        state.store.get_session(&hit.session_id),
                        Ok(Some(sess)) if authorize_session_read(state, identity, &sess).is_ok()
                    )
                })
                .collect();
            let res = SessionSearchResult {
                query: p.query,
                hits,
            };
            Ok(serde_json::to_value(res).unwrap_or(json!({})))
        }
        methods::USAGE_SUMMARY => {
            let p: UsageSummaryParams = parse_params(params)?;
            let profile_id = resolve_scoped_profile_id(identity, p.profile_id.as_deref())?;
            let summary = state
                .store
                .usage_summary(profile_id, p.since_unix_secs)
                .map_err(map_store_err)?;
            Ok(serde_json::to_value(summary).unwrap_or(json!({})))
        }
        methods::TURN_START => Ok(json!(
            handle_turn_start(state, identity, parse_params(params)?).await?
        )),
        methods::TURN_STEER if state.backend.supports_steering() => Ok(json!(
            handle_turn_steer(state, identity, parse_params(params)?).await?
        )),
        methods::TURN_FOLLOW_UP if state.backend.supports_steering() => Ok(json!(
            handle_turn_follow_up(state, identity, parse_params(params)?).await?
        )),
        methods::TURN_INTERRUPT => {
            let p: TurnInterruptParams = parse_params(params)?;
            let _ = load_session_for_write(state, identity, &p.session_id)?;
            let interrupted = state
                .hub
                .interrupt_turn(&p.session_id, p.turn_id.as_deref())
                .await;
            Ok(json!({ "ok": true, "interrupted": interrupted }))
        }

        // -------------------------------------------------------------------
        // 2.3 Approvals, user questions & permission profiles
        // -------------------------------------------------------------------
        methods::APPROVAL_RESPOND => {
            let p: ApprovalRespondParams = parse_params(params)?;
            let _ = load_session_for_write(state, identity, &p.session_id)?;
            // If this approval was persisted by IM / Goal approval coordinator, resolve via the
            // canonical path so slow-path WaitingApproval Goals resume and IM cards update too.
            match crate::approval::resolve_approval(
                state,
                &p.session_id,
                &p.request_id,
                p.decision,
                p.scope.as_deref(),
                &format!("web:{}", identity.user.id),
                true,
            )
            .await
            {
                crate::approval::ResolveApprovalOutcome::Resolved { .. } => {
                    return Ok(json!({ "ok": true }));
                }
                crate::approval::ResolveApprovalOutcome::AlreadyResolved => {
                    return Ok(json!({ "ok": true, "already_resolved": true }));
                }
                crate::approval::ResolveApprovalOutcome::NotFound => {}
            }
            let pending_tool_name = state
                .hub
                .pending_approval_tool(&p.session_id, &p.request_id)
                .await;
            state
                .backend
                .respond_approval_with_scope(
                    &p.session_id,
                    &p.request_id,
                    p.decision,
                    p.scope.as_deref(),
                )
                .await
                .map_err(|e| RpcError::permission_denied(e.to_string()))?;
            if p.decision == octos_ui_protocol::ApprovalDecision::AllowSession {
                let scope = p
                    .scope
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .or(pending_tool_name);
                if let Some(scope) = scope.as_deref().filter(|s| !s.trim().is_empty()) {
                    state
                        .store
                        .add_approval_scope(&p.session_id, scope)
                        .map_err(map_store_err)?;
                }
            }
            state
                .hub
                .resolve_pending_approval(&p.session_id, &p.request_id)
                .await;
            Ok(json!({ "ok": true }))
        }
        methods::APPROVAL_SCOPES_LIST => {
            let p: SessionIdParams = parse_params(params)?;
            let _ = load_session_for_read(state, identity, &p.session_id)?;
            let scopes = state
                .store
                .list_approval_scopes(&p.session_id)
                .map_err(map_store_err)?;
            Ok(json!({ "scopes": scopes }))
        }
        methods::USER_QUESTION_RESPOND => {
            let p: UserQuestionRespondParams = parse_params(params)?;
            let _ = load_session_for_write(state, identity, &p.session_id)?;
            state
                .backend
                .respond_user_question(&p.session_id, &p.request_id, p.answers)
                .await
                .map_err(|e| RpcError::permission_denied(e.to_string()))?;
            state
                .hub
                .resolve_pending_question(&p.session_id, &p.request_id)
                .await;
            Ok(json!({ "ok": true }))
        }
        methods::PERMISSION_PROFILE_LIST => {
            let p: PermissionProfileListParams = if params.is_null() {
                PermissionProfileListParams::default()
            } else {
                parse_params(params)?
            };
            let current_profile = if let Some(sid) = p
                .session_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let session = load_session_for_read(state, identity, sid)?;
                Some(session.permission_profile)
            } else {
                None
            };
            let mut body = json!({
                "profiles": [
                    { "id": "read_only", "label": "Read Only", "description": "Inspect files without mutating workspace or running write commands" },
                    { "id": "sandbox", "label": "Sandbox", "description": "Workspace-scoped execution with approval for risky commands" },
                    { "id": "full", "label": "Full", "description": "Full local execution without confirmation prompts" }
                ]
            });
            if let Some(current) = current_profile {
                body["current_profile"] = json!(current);
            }
            Ok(body)
        }
        methods::PERMISSION_PROFILE_SET => {
            let p: PermissionProfileSetParams = parse_params(params)?;
            let _ = load_session_for_write(state, identity, &p.session_id)?;
            if p.profile == PermissionProfile::Full
                && !state.config.solo_mode
                && !identity.is_admin()
            {
                return Err(RpcError::permission_denied(
                    "full permission profile requires solo mode or admin authority",
                ));
            }
            state
                .store
                .update_session_permission(&p.session_id, p.profile)
                .map_err(map_store_err)?;
            Ok(json!({ "ok": true, "profile": p.profile }))
        }

        // -------------------------------------------------------------------
        // 2.4 Workspace files, diffs & onboarding
        // -------------------------------------------------------------------
        methods::SESSION_FILES_LIST => {
            let p: SessionFilesListParams = parse_params(params)?;
            let sess = load_session_for_read(state, identity, &p.session_id)?;
            let res = list_dir_entries(
                Path::new(&sess.workspace_root),
                p.path.as_deref(),
                p.cursor.as_deref(),
                p.limit.unwrap_or(200),
            )
            .map_err(|e| RpcError::invalid_params(e.to_string()))?;
            Ok(serde_json::to_value(res).unwrap_or(json!({})))
        }
        methods::SESSION_FILES_READ => {
            let p: SessionFilesReadParams = parse_params(params)?;
            let sess = load_session_for_read(state, identity, &p.session_id)?;
            let res = read_text_file(Path::new(&sess.workspace_root), &p.path, p.max_bytes)
                .map_err(|e| RpcError::invalid_params(e.to_string()))?;
            Ok(serde_json::to_value(res).unwrap_or(json!({})))
        }
        methods::DIFF_PREVIEW_GET => {
            let p: DiffPreviewGetParams = parse_params(params)?;
            let sess = load_session_for_read(state, identity, &p.session_id)?;
            let res = git_diff_workspace(Path::new(&sess.workspace_root), p.path.as_deref())
                .await
                .map_err(|e| RpcError::internal(e.to_string()))?;
            Ok(serde_json::to_value(res).unwrap_or(json!({})))
        }
        methods::DIFF_WORKSPACE_GET => {
            let p: DiffWorkspaceGetParams = parse_params(params)?;
            let sess = load_session_for_read(state, identity, &p.session_id)?;
            let res = git_diff_workspace(Path::new(&sess.workspace_root), None)
                .await
                .map_err(|e| RpcError::internal(e.to_string()))?;
            Ok(serde_json::to_value(res).unwrap_or(json!({})))
        }
        methods::ONBOARDING_WORKSPACE_LIST => {
            if !state.config.solo_mode && !identity.is_admin() {
                return Err(RpcError::permission_denied(
                    "host workspace browsing requires solo mode or admin",
                ));
            }
            let p: WorkspaceListParams = parse_params(params)?;
            let res = browse_host_directory(p.path.as_deref())
                .map_err(|e| RpcError::invalid_params(e.to_string()))?;
            Ok(serde_json::to_value(res).unwrap_or(json!({})))
        }
        methods::ONBOARDING_WORKSPACE_CREATE => {
            if !state.config.solo_mode && !identity.is_admin() {
                return Err(RpcError::permission_denied(
                    "workspace creation requires solo mode or admin",
                ));
            }
            let p: WorkspaceCreateParams = parse_params(params)?;
            let res = create_host_workspace(&p.path)
                .map_err(|e| RpcError::invalid_params(e.to_string()))?;
            Ok(serde_json::to_value(res).unwrap_or(json!({})))
        }

        // -------------------------------------------------------------------
        // 2.5 Profile & LLM configuration
        // -------------------------------------------------------------------
        methods::PROFILE_LOCAL_CREATE => {
            if !state.config.solo_mode {
                return Err(RpcError::permission_denied(
                    "profile/local/create is only available in --solo mode",
                ));
            }
            let p: ProfileLocalCreateParams = parse_params(params)?;
            let res = ensure_solo_user(state, p.name.as_deref(), p.workspace_root.as_deref())
                .map_err(map_store_err)?;
            Ok(serde_json::to_value(res).unwrap_or(json!({})))
        }
        methods::PROFILE_LLM_CATALOG => {
            let catalog = llm_catalog();
            Ok(json!({ "providers": catalog }))
        }
        methods::PROFILE_LLM_LIST => {
            let profile_id = resolve_scoped_profile_id(
                identity,
                params.get("profile_id").and_then(Value::as_str),
            )?;
            let (profile, routes) = state
                .store
                .profile_llm_settings(profile_id)
                .map_err(map_store_err)?;
            let routes: Vec<_> = routes.into_iter().map(|r| r.config).collect();
            Ok(json!({
                "routes": routes,
                "default_model": profile.as_ref().and_then(|p| p.default_model.clone()),
                "default_effort": profile.as_ref().and_then(|p| p.default_effort.clone()),
            }))
        }
        methods::PROFILE_LLM_UPSERT => {
            let p: ProfileLlmUpsertParams = parse_params(params)?;
            let requested_profile = p.profile_id.as_deref();
            let mut target_profile =
                resolve_scoped_profile_id(identity, requested_profile)?.to_string();
            if let Some(id) = p.id.as_deref().map(str::trim).filter(|s| !s.is_empty())
                && let Some(existing) = state.store.get_llm_route(id).map_err(map_store_err)?
                && existing.config.profile_id != target_profile
            {
                if identity.is_admin()
                    && requested_profile
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .is_none()
                {
                    target_profile = existing.config.profile_id;
                } else {
                    return Err(RpcError::permission_denied(
                        "cannot modify another profile's LLM route",
                    ));
                }
            }
            let label = p
                .label
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(&p.provider);
            let base_url = p
                .base_url
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| default_base_url_for_provider(&p.provider));
            crate::mcp::validate_llm_base_url_static(
                &p.provider,
                base_url,
                allow_private_urls(state.config.solo_mode),
            )
            .map_err(RpcError::permission_denied)?;
            let route = state
                .store
                .upsert_llm_route(
                    p.id.as_deref(),
                    &target_profile,
                    &p.provider,
                    label,
                    base_url,
                    p.api_key.as_deref(),
                    &p.models,
                    p.is_default.unwrap_or(true),
                )
                .map_err(map_store_err)?;
            Ok(json!({ "route": route }))
        }
        methods::PROFILE_LLM_DELETE => {
            let p: ProfileLlmDeleteParams = parse_params(params)?;
            let requested_profile = p.profile_id.as_deref();
            let scoped_profile = resolve_scoped_profile_id(identity, requested_profile)?;
            let Some(existing) = state.store.get_llm_route(&p.id).map_err(map_store_err)? else {
                return Ok(json!({ "ok": false }));
            };
            let target_profile = if existing.config.profile_id == scoped_profile {
                scoped_profile
            } else if identity.is_admin()
                && requested_profile
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .is_none()
            {
                existing.config.profile_id.as_str()
            } else {
                return Err(RpcError::permission_denied(
                    "cannot delete another profile's LLM route",
                ));
            };
            let deleted = state
                .store
                .delete_llm_route_for_profile(&p.id, target_profile)
                .map_err(map_store_err)?;
            Ok(json!({ "ok": deleted }))
        }
        methods::PROFILE_LLM_SELECT => {
            let p: ProfileLlmSelectParams = parse_params(params)?;
            let profile_id = resolve_scoped_profile_id(identity, p.profile_id.as_deref())?;
            let model_trimmed = p.model.trim();
            let target_route_id = if let Some(route_id) = p
                .route_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let Some(route) = state.store.get_llm_route(route_id).map_err(map_store_err)?
                else {
                    return Err(RpcError::not_found(format!(
                        "llm route not found: {route_id}"
                    )));
                };
                if route.config.profile_id != profile_id {
                    return Err(RpcError::permission_denied(
                        "cannot select another profile's LLM route",
                    ));
                }
                Some(route.config.id)
            } else {
                state
                    .store
                    .list_llm_routes(profile_id)
                    .map_err(map_store_err)?
                    .into_iter()
                    .find(|route| {
                        route
                            .config
                            .models
                            .iter()
                            .any(|m| m.trim() == model_trimmed)
                    })
                    .map(|route| route.config.id)
            };
            let profile = state
                .store
                .select_profile_model(
                    profile_id,
                    model_trimmed,
                    p.effort.as_deref(),
                    target_route_id.as_deref(),
                )
                .map_err(map_store_err)?;
            Ok(json!({ "profile": profile }))
        }
        methods::PROFILE_LLM_FETCH_MODELS | methods::PROFILE_LLM_TEST => {
            let p: ProfileLlmTestParams = parse_params(params)?;
            let fetch_only = method == methods::PROFILE_LLM_FETCH_MODELS;
            let res = test_or_fetch_llm_models(state, identity, p, fetch_only).await?;
            Ok(serde_json::to_value(res).unwrap_or(json!({})))
        }

        // -------------------------------------------------------------------
        // 2.6 MCP external plugins, tools & local skills
        // -------------------------------------------------------------------
        methods::MCP_STATUS_LIST => {
            let profile_id = resolve_scoped_profile_id(
                identity,
                params.get("profile_id").and_then(Value::as_str),
            )?;
            let allow_stdio = state.config.solo_mode || identity.is_admin();
            let connectors = state
                .mcp
                .status_list(
                    &state.store,
                    profile_id,
                    allow_private_urls(state.config.solo_mode),
                    allow_stdio,
                )
                .await
                .map_err(map_store_err)?;
            Ok(json!({ "connectors": connectors }))
        }
        methods::MCP_CONNECTOR_CREATE => {
            const MAX_MCP_CONNECTORS_PER_PROFILE: usize = 32;
            let p: McpConnectorCreateParams = parse_params(params)?;
            let profile_id = resolve_scoped_profile_id(identity, p.profile_id.as_deref())?;
            authorize_mcp_transport(state, identity, &p.transport)?;
            let Some(connector) = state
                .store
                .create_mcp_connector_with_limit(
                    profile_id,
                    &p.name,
                    &p.transport,
                    p.enabled,
                    MAX_MCP_CONNECTORS_PER_PROFILE,
                )
                .map_err(map_store_err)?
            else {
                return Err(RpcError::invalid_params(format!(
                    "MCP connector limit reached ({MAX_MCP_CONNECTORS_PER_PROFILE})"
                )));
            };
            Ok(json!({ "connector": redact_connector_secrets(&connector) }))
        }
        methods::MCP_CONNECTOR_UPDATE => {
            let p: McpConnectorUpdateParams = parse_params(params)?;
            let existing = state
                .store
                .get_mcp_connector(&p.id)
                .map_err(map_store_err)?
                .ok_or_else(|| RpcError::not_found("mcp connector not found"))?;
            let target_profile =
                resolve_scoped_profile_id(identity, Some(existing.profile_id.as_str()))?;
            let mut updated_transport = p.transport;
            if !p.clear_headers
                && let Some(McpTransport::Http {
                    ref url,
                    ref mut headers,
                }) = updated_transport
                && headers.is_empty()
                && let McpTransport::Http {
                    url: ref existing_url,
                    headers: ref existing_headers,
                } = existing.transport
                && !existing_headers.is_empty()
                && crate::mcp_oauth::urls_match_for_credential_reuse(existing_url, url)
            {
                *headers = existing_headers.clone();
            }
            if let Some(ref transport) = updated_transport {
                authorize_mcp_transport(state, identity, transport)?;
            } else if p.enabled.unwrap_or(existing.enabled) {
                authorize_mcp_transport(state, identity, &existing.transport)?;
            }
            let oauth_target_changed = match (&existing.transport, updated_transport.as_ref()) {
                (
                    McpTransport::Http {
                        url: existing_url, ..
                    },
                    Some(McpTransport::Http { url: next_url, .. }),
                ) => !crate::mcp_oauth::urls_match_for_credential_reuse(existing_url, next_url),
                (_, Some(_)) => true,
                (_, None) => false,
            };
            let connector = state
                .store
                .update_mcp_connector_for_profile(
                    &p.id,
                    target_profile,
                    p.name.as_deref(),
                    updated_transport.as_ref(),
                    p.enabled,
                )
                .map_err(map_store_err)?
                .ok_or_else(|| RpcError::not_found("mcp connector not found"))?;
            if oauth_target_changed {
                state.mcp_oauth.cancel_connector_flows(&p.id);
                let _ = crate::mcp_oauth::delete_oauth_record(&state.store, &p.id);
            }
            state.mcp.remove_cached(&p.id).await;
            Ok(json!({ "connector": redact_connector_secrets(&connector) }))
        }
        methods::MCP_CONNECTOR_DELETE => {
            let p: McpConnectorIdParams = parse_params(params)?;
            let Some(existing) = state
                .store
                .get_mcp_connector(&p.id)
                .map_err(map_store_err)?
            else {
                return Ok(json!({ "ok": false }));
            };
            let target_profile =
                resolve_scoped_profile_id(identity, Some(existing.profile_id.as_str()))?;
            let ok = state
                .store
                .delete_mcp_connector_for_profile(&p.id, target_profile)
                .map_err(map_store_err)?;
            state.mcp_oauth.cancel_connector_flows(&p.id);
            let _ = crate::mcp_oauth::delete_oauth_record(&state.store, &p.id);
            state.mcp.remove_cached(&p.id).await;
            Ok(json!({ "ok": ok }))
        }
        methods::MCP_CONNECTOR_SET_ENABLED => {
            let p: McpConnectorSetEnabledParams = parse_params(params)?;
            let Some(existing) = state
                .store
                .get_mcp_connector(&p.id)
                .map_err(map_store_err)?
            else {
                return Ok(json!({ "ok": false, "enabled": p.enabled }));
            };
            let target_profile =
                resolve_scoped_profile_id(identity, Some(existing.profile_id.as_str()))?;
            if p.enabled {
                authorize_mcp_transport(state, identity, &existing.transport)?;
            }
            let ok = state
                .store
                .set_mcp_connector_enabled_for_profile(&p.id, target_profile, p.enabled)
                .map_err(map_store_err)?;
            if !p.enabled {
                state.mcp.remove_cached(&p.id).await;
            }
            Ok(json!({ "ok": ok, "enabled": p.enabled }))
        }
        methods::MCP_CONNECTOR_RECONNECT => {
            let p: McpConnectorIdParams = parse_params(params)?;
            let connector = state
                .store
                .get_mcp_connector(&p.id)
                .map_err(map_store_err)?
                .ok_or_else(|| RpcError::not_found("mcp connector not found"))?;
            let _ = resolve_scoped_profile_id(identity, Some(connector.profile_id.as_str()))?;
            authorize_mcp_transport(state, identity, &connector.transport)?;
            let status = state
                .mcp
                .reconnect(
                    &state.store,
                    connector,
                    allow_private_urls(state.config.solo_mode),
                )
                .await;
            Ok(json!({ "status": status }))
        }
        methods::MCP_CONNECTOR_TEST => {
            let p: McpConnectorTestParams = parse_params(params)?;
            let allow_private = allow_private_urls(state.config.solo_mode);
            if let Some(id) = p.id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                let existing = state
                    .store
                    .get_mcp_connector(id)
                    .map_err(map_store_err)?
                    .ok_or_else(|| RpcError::not_found("mcp connector not found"))?;
                let _ = resolve_scoped_profile_id(identity, Some(existing.profile_id.as_str()))?;
                let stored_oauth = crate::mcp_oauth::has_oauth_record(&state.store, &existing.id);
                if let Some(mut draft_transport) = p.transport {
                    // Inherit stored headers/OAuth ONLY when the draft URL matches the saved
                    // endpoint (scheme + host + port + path, no query) so credentials cannot be
                    // redirected to a different path or tenant on a shared host.
                    let mut inherited_auth = false;
                    if !p.clear_headers
                        && let McpTransport::Http {
                            ref url,
                            ref mut headers,
                        } = draft_transport
                        && headers.is_empty()
                        && let McpTransport::Http {
                            url: ref existing_url,
                            headers: ref existing_headers,
                        } = existing.transport
                        && crate::mcp_oauth::urls_match_for_credential_reuse(existing_url, url)
                    {
                        if !existing_headers.is_empty() {
                            *headers = existing_headers.clone();
                        }
                        inherited_auth = true;
                    }
                    authorize_mcp_transport(state, identity, &draft_transport)?;
                    let effective_transport = if inherited_auth {
                        let mut probe_cfg = existing.clone();
                        probe_cfg.transport = draft_transport;
                        state
                            .mcp_oauth
                            .resolve_connector_with_oauth(&state.store, probe_cfg, allow_private)
                            .await
                            .transport
                    } else {
                        draft_transport
                    };
                    let result = state
                        .mcp
                        .test_transport(
                            &effective_transport,
                            allow_private,
                            inherited_auth && stored_oauth,
                        )
                        .await;
                    Ok(serde_json::to_value(result).unwrap_or_else(|_| json!({})))
                } else {
                    authorize_mcp_transport(state, identity, &existing.transport)?;
                    let result = state
                        .mcp
                        .test_saved_connector(&state.store, existing, allow_private)
                        .await;
                    Ok(serde_json::to_value(result).unwrap_or_else(|_| json!({})))
                }
            } else if let Some(transport) = p.transport {
                authorize_mcp_transport(state, identity, &transport)?;
                let result = state
                    .mcp
                    .test_transport(&transport, allow_private, false)
                    .await;
                Ok(serde_json::to_value(result).unwrap_or_else(|_| json!({})))
            } else {
                Err(RpcError::invalid_params(
                    "either id or transport is required",
                ))
            }
        }
        methods::MCP_OAUTH_START => {
            let p: McpOAuthStartParams = parse_params(params)?;
            let connector = state
                .store
                .get_mcp_connector(&p.connector_id)
                .map_err(map_store_err)?
                .ok_or_else(|| RpcError::not_found("mcp connector not found"))?;
            let profile_id =
                resolve_scoped_profile_id(identity, Some(connector.profile_id.as_str()))?;
            authorize_mcp_transport(state, identity, &connector.transport)?;
            // Auto-inherit Feishu IM channel app_id/app_secret if authorizing a Feishu MCP
            // without explicit credentials or saved provider config.
            let (mut cid, mut csec) = (p.client_id.clone(), p.client_secret.clone());
            if cid.as_deref().map(str::trim).unwrap_or("").is_empty()
                && let McpTransport::Http { ref url, .. } = connector.transport
                && crate::mcp_oauth::oauth_provider_for_url(url) == Some("feishu")
                && crate::mcp_oauth::load_provider_oauth_client_with_bootstrap(
                    &state.store,
                    profile_id,
                    "feishu",
                )
                .is_none()
                && let Some(ch) = state.im.store.list_all().into_iter().find(|ch| {
                    ch.enabled
                        && ch.provider == crate::im::store::ImProvider::Feishu
                        && crate::im::can_manage_channel(identity, ch)
                        && ch
                            .credentials
                            .app_id
                            .as_deref()
                            .is_some_and(|s| !s.trim().is_empty())
                        && ch
                            .credentials
                            .app_secret
                            .as_deref()
                            .is_some_and(|s| !s.trim().is_empty())
                })
            {
                cid = ch.credentials.app_id;
                csec = ch.credentials.app_secret;
            }
            let started = state
                .mcp_oauth
                .start_flow(
                    &state.store,
                    &connector,
                    profile_id,
                    &identity.user.id,
                    p.redirect_uri.as_deref(),
                    connection_origin,
                    cid.as_deref(),
                    csec.as_deref(),
                    allow_private_urls(state.config.solo_mode),
                )
                .await
                .map_err(|e| RpcError::invalid_params(e.to_string()))?;
            Ok(serde_json::to_value(started).unwrap_or_else(|_| json!({})))
        }
        methods::MCP_OAUTH_DEVICE_POLL => {
            let p: McpOAuthDevicePollParams = parse_params(params)?;
            let profile_id = resolve_scoped_profile_id(identity, None)?;
            let allow_private = allow_private_urls(state.config.solo_mode);
            match state
                .mcp_oauth
                .poll_device_flow(
                    &state.store,
                    &p.flow_id,
                    profile_id,
                    &identity.user.id,
                    identity.is_admin(),
                    allow_private,
                )
                .await
                .map_err(|e| {
                    let msg = e.to_string();
                    if msg.contains("permission denied") {
                        RpcError::permission_denied(msg)
                    } else {
                        RpcError::invalid_params(msg)
                    }
                })? {
                crate::mcp_oauth::DevicePollOutcome::Pending { poll_interval_secs } => Ok(json!({
                    "completed": false,
                    "pending": true,
                    "poll_interval_secs": poll_interval_secs,
                })),
                crate::mcp_oauth::DevicePollOutcome::Completed(record) => {
                    let connector = state
                        .store
                        .get_mcp_connector(&record.connector_id)
                        .map_err(map_store_err)?
                        .ok_or_else(|| RpcError::not_found("mcp connector not found"))?;
                    let _ =
                        resolve_scoped_profile_id(identity, Some(connector.profile_id.as_str()))?;
                    authorize_mcp_transport(state, identity, &connector.transport)?;
                    state.mcp.remove_cached(&connector.id).await;
                    let status = state
                        .mcp
                        .reconnect(&state.store, connector.clone(), allow_private)
                        .await;
                    let mut conn_val = serde_json::to_value(redact_connector_secrets(&connector))
                        .unwrap_or_else(|_| json!({}));
                    if let Some(obj) = conn_val.as_object_mut() {
                        obj.insert("oauth".into(), json!(true));
                    }
                    Ok(json!({
                        "completed": true,
                        "pending": false,
                        "connector": conn_val,
                        "status": status,
                        "runtime": {
                            "restart_required": false,
                            "effective_from": "now",
                            "runtime_error": status.error,
                        }
                    }))
                }
            }
        }
        methods::MCP_OAUTH_PROVIDER_LIST => {
            let profile_id = resolve_scoped_profile_id(identity, None)?;
            let providers = crate::mcp_oauth::list_provider_oauth_clients(&state.store, profile_id);
            Ok(json!({
                "providers": providers,
                "broker_enabled": crate::mcp_oauth::oauth_broker_url().is_some(),
            }))
        }
        methods::MCP_OAUTH_PROVIDER_SET => {
            let p: McpOAuthProviderSetParams = parse_params(params)?;
            let profile_id = resolve_scoped_profile_id(identity, None)?;
            let (cid, csec) = if let Some(raw_json) = p
                .credentials_json
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                crate::mcp_oauth::parse_google_credentials_json(raw_json)
                    .map_err(|e| RpcError::invalid_params(e.to_string()))?
            } else {
                let id = p
                    .client_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        RpcError::invalid_params("client_id or credentials_json is required")
                    })?
                    .to_string();
                let sec = p
                    .client_secret
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                (id, sec)
            };
            crate::mcp_oauth::save_provider_oauth_client(
                &state.store,
                profile_id,
                &p.provider,
                &cid,
                csec.as_deref(),
            )
            .map_err(|e| RpcError::invalid_params(e.to_string()))?;
            state.mcp.clear_cache().await;
            Ok(json!({
                "ok": true,
                "providers": crate::mcp_oauth::list_provider_oauth_clients(&state.store, profile_id),
            }))
        }
        methods::MCP_OAUTH_PROVIDER_DELETE => {
            let p: McpOAuthProviderDeleteParams = parse_params(params)?;
            let profile_id = resolve_scoped_profile_id(identity, None)?;
            let deleted = crate::mcp_oauth::delete_provider_oauth_client(
                &state.store,
                profile_id,
                &p.provider,
            )
            .map_err(map_store_err)?;
            state.mcp.clear_cache().await;
            Ok(json!({
                "ok": true,
                "deleted": deleted,
                "providers": crate::mcp_oauth::list_provider_oauth_clients(&state.store, profile_id),
            }))
        }
        methods::MCP_OAUTH_COMPLETE => {
            let p: McpOAuthCompleteParams = parse_params(params)?;
            let profile_id = resolve_scoped_profile_id(identity, None)?;
            let allow_private = allow_private_urls(state.config.solo_mode);
            let record = state
                .mcp_oauth
                .complete_flow(
                    &state.store,
                    &p.flow_id,
                    profile_id,
                    &identity.user.id,
                    identity.is_admin(),
                    &p.callback_url,
                    allow_private,
                )
                .await
                .map_err(|e| {
                    let msg = e.to_string();
                    tracing::warn!(
                        flow_id = %p.flow_id,
                        error = %msg,
                        "MCP OAuth callback exchange failed"
                    );
                    if msg.contains("permission denied") {
                        RpcError::permission_denied(msg)
                    } else {
                        RpcError::invalid_params(msg)
                    }
                })?;
            let connector = state
                .store
                .get_mcp_connector(&record.connector_id)
                .map_err(map_store_err)?
                .ok_or_else(|| RpcError::not_found("mcp connector not found"))?;
            let _ = resolve_scoped_profile_id(identity, Some(connector.profile_id.as_str()))?;
            authorize_mcp_transport(state, identity, &connector.transport)?;
            state.mcp.remove_cached(&connector.id).await;
            let status = state
                .mcp
                .reconnect(&state.store, connector.clone(), allow_private)
                .await;
            let mut conn_val = serde_json::to_value(redact_connector_secrets(&connector))
                .unwrap_or_else(|_| json!({}));
            if let Some(obj) = conn_val.as_object_mut() {
                obj.insert("oauth".into(), json!(true));
            }
            Ok(json!({
                "completed": true,
                "connector": conn_val,
                "status": status,
                "runtime": {
                    "restart_required": false,
                    "effective_from": "now",
                    "runtime_error": status.error,
                }
            }))
        }
        methods::MCP_OAUTH_CANCEL => {
            let p: McpOAuthCancelParams = parse_params(params)?;
            let profile_id = resolve_scoped_profile_id(identity, None)?;
            state
                .mcp_oauth
                .cancel_flow(
                    &p.flow_id,
                    profile_id,
                    &identity.user.id,
                    identity.is_admin(),
                )
                .map_err(|e| RpcError::permission_denied(e.to_string()))?;
            Ok(json!({ "ok": true }))
        }
        methods::MCP_OAUTH_REVOKE => {
            let p: McpOAuthRevokeParams = parse_params(params)?;
            let connector = state
                .store
                .get_mcp_connector(&p.connector_id)
                .map_err(map_store_err)?
                .ok_or_else(|| RpcError::not_found("mcp connector not found"))?;
            let _ = resolve_scoped_profile_id(identity, Some(connector.profile_id.as_str()))?;
            let allow_private = allow_private_urls(state.config.solo_mode);
            let revoked = state
                .mcp_oauth
                .revoke_connector(&state.store, &connector.id, allow_private)
                .await
                .map_err(|e| RpcError::internal(e.to_string()))?;
            state.mcp.remove_cached(&connector.id).await;
            let mut conn_val = serde_json::to_value(redact_connector_secrets(&connector))
                .unwrap_or_else(|_| json!({}));
            if let Some(obj) = conn_val.as_object_mut() {
                obj.insert("oauth".into(), json!(true));
            }
            Ok(json!({
                "revoked": revoked,
                "connector": conn_val,
                "runtime": {
                    "restart_required": false,
                    "effective_from": "now"
                }
            }))
        }
        methods::TOOL_STATUS_LIST => {
            let profile_id = resolve_scoped_profile_id(
                identity,
                params.get("profile_id").and_then(Value::as_str),
            )?;
            let allow_stdio = state.config.solo_mode || identity.is_admin();
            let mut tools = state.backend.list_builtin_tools().await;
            if let Ok(statuses) = state
                .mcp
                .status_list(
                    &state.store,
                    profile_id,
                    allow_private_urls(state.config.solo_mode),
                    allow_stdio,
                )
                .await
            {
                for st in statuses {
                    for t in st.tools {
                        tools.push(ToolStatusItem {
                            name: t.name,
                            source: format!("mcp:{}", st.connector.name),
                            description: t.description,
                            enabled: st.connector.enabled,
                        });
                    }
                }
            }
            Ok(json!({ "tools": tools }))
        }
        methods::SKILL_LIST => {
            let _ = resolve_scoped_profile_id(
                identity,
                params.get("profile_id").and_then(Value::as_str),
            )?;
            let ws_buf: PathBuf = if state.config.solo_mode || identity.is_admin() {
                params
                    .get("workspace_root")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from)
                    .unwrap_or_else(|| state.config.default_workspace.clone())
            } else {
                let (ws, _) = resolve_non_admin_workspace_root(
                    state,
                    identity,
                    params.get("workspace_root").and_then(Value::as_str),
                    false,
                )?;
                PathBuf::from(ws)
            };
            let skills = list_local_skills(&[ws_buf.as_path(), state.store.data_dir()]);
            Ok(json!({ "skills": skills }))
        }
        methods::SKILL_READ => {
            let raw_path = params
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::invalid_params("path is required"))?;
            let roots: Vec<PathBuf> = if state.config.solo_mode || identity.is_admin() {
                vec![
                    state.config.default_workspace.clone(),
                    state.store.data_dir().to_path_buf(),
                ]
            } else {
                let mut r = vec![
                    state
                        .store
                        .personal_workspace_dir(&identity.user.id)
                        .map_err(map_store_err)?,
                    state.store.data_dir().to_path_buf(),
                ];
                if let Ok(tws_list) = state
                    .store
                    .list_team_workspaces_for_user(identity.team_actor())
                {
                    for tws in tws_list {
                        r.push(PathBuf::from(tws.root));
                    }
                }
                r
            };
            let root_refs: Vec<&Path> = roots.iter().map(PathBuf::as_path).collect();
            let allowed = list_local_skills(&root_refs);
            if !allowed.iter().any(|s| s.path == raw_path) {
                return Err(RpcError::permission_denied(
                    "skill path is not in allowed roots",
                ));
            }
            let mut read_roots = roots;
            if let Some(bundled) = octos_harness::bundled_skills_dir() {
                read_roots.push(bundled);
            }
            let read_root_refs: Vec<&Path> = read_roots.iter().map(PathBuf::as_path).collect();
            let content = read_confined_skill_file(&read_root_refs, raw_path)
                .map_err(|e| RpcError::permission_denied(e.to_string()))?;
            Ok(json!({ "path": raw_path, "content": content }))
        }
        methods::SKILL_INSTALL => {
            if !state.config.solo_mode && !identity.is_admin() {
                return Err(RpcError::permission_denied(
                    "admin authority or solo mode required to install skills",
                ));
            }
            let p: SkillInstallParams = parse_params(params)?;
            let skills = install_skill_from_source(
                state.store.data_dir(),
                &p.source,
                p.rev.as_deref(),
                p.name.as_deref(),
            )
            .await
            .map_err(|e| RpcError::invalid_params(e.to_string()))?;
            Ok(json!({
                "skill": skills.first(),
                "skills": skills,
            }))
        }
        methods::SKILL_REMOVE => {
            if !state.config.solo_mode && !identity.is_admin() {
                return Err(RpcError::permission_denied(
                    "admin authority or solo mode required to remove skills",
                ));
            }
            let p: SkillRemoveParams = parse_params(params)?;
            let removed = remove_skill(state.store.data_dir(), &p.name)
                .map_err(|e| RpcError::invalid_params(e.to_string()))?;
            Ok(json!({ "ok": removed, "name": p.name }))
        }

        // -------------------------------------------------------------------
        // 2.6b Minimal persistent goals
        // -------------------------------------------------------------------
        methods::GOAL_LIST => handle_goal_list(state, identity, parse_params(params)?).await,
        methods::GOAL_CREATE => handle_goal_create(state, identity, parse_params(params)?).await,
        methods::GOAL_GET => handle_goal_get(state, identity, parse_params(params)?).await,
        methods::GOAL_UPDATE => handle_goal_update(state, identity, parse_params(params)?).await,
        methods::GOAL_RUN_NOW => handle_goal_run_now(state, identity, parse_params(params)?).await,
        methods::GOAL_DELETE => handle_goal_delete(state, identity, parse_params(params)?).await,
        methods::GOAL_RUNS_LIST => {
            handle_goal_runs_list(state, identity, parse_params(params)?).await
        }
        methods::GOAL_REDELIVER => {
            handle_goal_redeliver(state, identity, parse_params(params)?).await
        }

        // -------------------------------------------------------------------
        // 2.6c Core three-tier memory & recall index
        // -------------------------------------------------------------------
        methods::MEMORY_OVERVIEW => {
            crate::memory::handle_memory_overview(state, identity, params).await
        }
        methods::MEMORY_ENTRIES => {
            crate::memory::handle_memory_entries(state, identity, params).await
        }
        methods::MEMORY_EDIT => crate::memory::handle_memory_edit(state, identity, params).await,
        methods::MEMORY_DELETE => {
            crate::memory::handle_memory_delete(state, identity, params).await
        }
        methods::MEMORY_SEARCH => {
            crate::memory::handle_memory_search(state, identity, params).await
        }
        methods::MEMORY_LOAD => crate::memory::handle_memory_load(state, identity, params).await,
        methods::MEMORY_REQUEST => {
            crate::memory::handle_memory_request(state, identity, params).await
        }
        methods::MEMORY_RECORDS => {
            crate::memory::handle_memory_records(state, identity, params).await
        }
        methods::MEMORY_RECORD_SOURCES => {
            crate::memory::handle_memory_record_sources(state, identity, params).await
        }
        methods::MEMORY_RECORD_DELETE => {
            crate::memory::handle_memory_record_delete(state, identity, params).await
        }
        methods::MEMORY_INGEST => {
            crate::memory::handle_memory_ingest(state, identity, params).await
        }
        methods::MEMORY_CONSOLIDATE => {
            crate::memory::handle_memory_consolidate(state, identity, params).await
        }

        // -------------------------------------------------------------------
        // 2.7 Minimal team workspaces & RBAC
        // -------------------------------------------------------------------
        methods::TEAM_OWNER_SET => {
            if !identity.is_admin() {
                return Err(RpcError::permission_denied("admin authority required"));
            }
            let p: TeamOwnerSetParams = parse_params(params)?;
            state
                .store
                .set_team_owner(&p.user_id)
                .map_err(map_team_err)?;
            Ok(json!({ "ok": true, "owner_user_id": p.user_id }))
        }
        methods::TEAM_WORKSPACE_CREATE => {
            let p: TeamWorkspaceCreateParams = parse_params(params)?;
            let validated_root = match p.root.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(raw) if identity.is_admin() => Some(raw.to_string()),
                Some(raw) => Some(validate_team_workspace_custom_root(state, raw)?),
                None => None,
            };
            let ws = state
                .store
                .create_team_workspace(&identity.user.id, &p.label, validated_root.as_deref())
                .map_err(map_team_err)?;
            Ok(json!({ "workspace": ws }))
        }
        methods::TEAM_WORKSPACE_LIST => {
            let workspaces = state
                .store
                .list_team_workspaces_for_user(identity.team_actor())
                .map_err(map_team_err)?;
            Ok(json!({ "workspaces": workspaces }))
        }
        methods::TEAM_WORKSPACE_FILES_LIST => {
            let p: TeamWorkspaceFilesListParams = parse_params(params)?;
            let grant = state
                .store
                .effective_grant_for_user(identity.team_actor(), &p.workspace_id)
                .map_err(map_team_err)?
                .ok_or_else(|| RpcError::permission_denied("no access to team workspace"))?;
            let res = list_dir_entries(&grant.workspace_root, p.path.as_deref(), None, 200)
                .map_err(|e| RpcError::invalid_params(e.to_string()))?;
            Ok(serde_json::to_value(res).unwrap_or(json!({})))
        }
        methods::TEAM_WORKSPACE_PREVIEW_SIGN => {
            let p: TeamPreviewSignParams = parse_params(params)?;
            let grant = state
                .store
                .effective_grant_for_user(identity.team_actor(), &p.workspace_id)
                .map_err(map_team_err)?
                .ok_or_else(|| RpcError::permission_denied("no access to team workspace"))?;
            // Ensure file exists and stays inside workspace root before signing.
            let _ = resolve_under_root(&grant.workspace_root, Some(&p.path))
                .map_err(|e| RpcError::not_found(e.to_string()))?;
            let (url, expires_at) =
                sign_team_preview(state, &p.workspace_id, &p.path).map_err(map_store_err)?;
            Ok(
                serde_json::to_value(TeamPreviewSignResult { url, expires_at })
                    .unwrap_or(json!({})),
            )
        }
        methods::TEAM_ROSTER_GET => {
            let roster = state
                .store
                .get_team_roster(&identity.user.id)
                .map_err(map_team_err)?;
            Ok(serde_json::to_value(roster).unwrap_or(json!({})))
        }
        methods::TEAM_INVITATION_CREATE => {
            let p: TeamInvitationCreateParams = parse_params(params)?;
            let (invitation, token) = state
                .store
                .create_invitation(&identity.user.id, &p.email, &p.workspace_id, p.seat)
                .map_err(map_team_err)?;
            Ok(
                serde_json::to_value(TeamInvitationCreateResult { invitation, token })
                    .unwrap_or(json!({})),
            )
        }
        methods::TEAM_INVITATION_PREVIEW => {
            let p: TeamTokenParams = parse_params(params)?;
            let preview = state
                .store
                .preview_invitation(&p.token)
                .map_err(map_team_err)?;
            Ok(serde_json::to_value(preview).unwrap_or(json!({})))
        }
        methods::TEAM_INVITATION_ACCEPT => {
            let p: TeamTokenParams = parse_params(params)?;
            let grant = state
                .store
                .accept_invitation(&p.token, identity.team_actor(), &identity.user.email)
                .map_err(map_team_err)?;
            Ok(json!({
                "ok": true,
                "workspace_id": grant.workspace_id,
                "seat": grant.seat,
                "revision": grant.grant_revision,
            }))
        }
        methods::TEAM_INVITATION_REVOKE => {
            let p: TeamInvitationIdParams = parse_params(params)?;
            state
                .store
                .revoke_invitation(&identity.user.id, &p.invitation_id)
                .map_err(map_team_err)?;
            Ok(json!({ "ok": true }))
        }
        methods::TEAM_INVITATION_RESEND => {
            let p: TeamInvitationIdParams = parse_params(params)?;
            let (invitation, token) = state
                .store
                .resend_invitation(&identity.user.id, &p.invitation_id)
                .map_err(map_team_err)?;
            Ok(
                serde_json::to_value(TeamInvitationCreateResult { invitation, token })
                    .unwrap_or(json!({})),
            )
        }
        methods::TEAM_MEMBER_SEAT_SET => {
            let p: TeamMemberSeatSetParams = parse_params(params)?;
            let rev = state
                .store
                .set_member_seat(
                    &identity.user.id,
                    &p.user_id,
                    &p.workspace_id,
                    p.seat,
                    p.expected_revision,
                )
                .map_err(map_team_err)?;
            if p.seat == TeamSeat::Reviewer {
                state
                    .hub
                    .revoke_user(
                        &p.user_id,
                        Some(&p.workspace_id),
                        "seat downgraded to reviewer",
                    )
                    .await;
            }
            Ok(json!({ "ok": true, "revision": rev, "seat": p.seat }))
        }
        methods::TEAM_MEMBER_REMOVE => {
            let p: TeamMemberRemoveParams = parse_params(params)?;
            state
                .store
                .remove_member(&identity.user.id, &p.user_id, p.expected_revision)
                .map_err(map_team_err)?;
            state
                .hub
                .revoke_user(&p.user_id, None, "removed from team")
                .await;
            Ok(json!({ "ok": true }))
        }
        methods::TEAM_MEMBER_LOGIN_LINK => {
            let p: TeamMemberLoginLinkParams = parse_params(params)?;
            let is_owner = state
                .store
                .get_team_owner()
                .map_err(map_team_err)?
                .as_deref()
                == Some(identity.user.id.as_str());
            if !is_owner && !identity.is_admin() {
                return Err(RpcError::permission_denied("team owner authority required"));
            }
            if !state
                .store
                .is_team_member(&p.user_id)
                .map_err(map_team_err)?
            {
                return Err(RpcError::not_found("target user is not a team member"));
            }
            let target_user = state
                .store
                .get_user(&p.user_id)
                .map_err(map_store_err)?
                .ok_or_else(|| RpcError::not_found("target user not found"))?;
            if !identity.is_admin() && target_user.role == UserRole::Admin {
                return Err(RpcError::permission_denied(
                    "team owner cannot mint login links for a server admin",
                ));
            }
            let (token, expires_at) = state
                .store
                .create_login_link(&p.user_id, LOGIN_LINK_TTL_SECS)
                .map_err(map_store_err)?;
            Ok(serde_json::to_value(LoginLinkResponse { token, expires_at }).unwrap_or(json!({})))
        }

        m if m.starts_with("notebook/") => {
            crate::notebook_rpc::dispatch(state, identity, m, params).await
        }
        m if m.starts_with("peer/") => {
            crate::peers::rpc::dispatch(state, identity, connection_id, m, params).await
        }
        m if m.starts_with("board/") => {
            crate::board_rpc::dispatch(state, identity, m, params).await
        }
        m if m.starts_with("oasp/") => crate::oasp_rpc::dispatch(state, identity, m, params).await,

        _ => Err(RpcError::method_not_found(method)),
    }
}

mod llm_probe;
pub(crate) mod turn;

use llm_probe::{
    authorize_mcp_transport, default_base_url_for_provider, llm_catalog, test_or_fetch_llm_models,
    validate_team_workspace_custom_root,
};
pub(crate) use llm_probe::{
    parse_openai_models, resolve_non_admin_workspace_root, resolve_scoped_profile_id,
};
use turn::{handle_turn_follow_up, handle_turn_start, handle_turn_steer};

#[cfg(test)]
mod tests;

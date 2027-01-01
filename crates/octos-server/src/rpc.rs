//! Flat JSON-RPC 2.0 method dispatcher aligned with the `v3-slim` minimal API surface.

use std::net::{IpAddr, SocketAddr};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use octos_store::TeamError;
use octos_ui_protocol::{
    ApprovalRespondParams, CapabilitiesListResult, CapabilitiesPayload, DiffPreviewGetParams,
    DiffWorkspaceGetParams, LlmProviderCatalogItem, LoginLinkResponse, McpConnectorCreateParams,
    McpConnectorIdParams, McpConnectorSetEnabledParams, McpConnectorUpdateParams, McpTransport,
    PermissionProfile, PermissionProfileListParams, PermissionProfileSetParams,
    ProfileLlmDeleteParams, ProfileLlmSelectParams, ProfileLlmTestParams, ProfileLlmTestResult,
    ProfileLlmUpsertParams, ProfileLocalCreateParams, RpcError, ServerInstanceResult,
    SessionAppendMessageParams, SessionFilesListParams, SessionFilesReadParams, SessionForkParams,
    SessionHydrateParams, SessionHydrateResult, SessionIdParams, SessionListParams,
    SessionListResult, SessionMessagesPageParams, SessionMessagesPageResult, SessionOpenParams,
    SessionOpenResult, SessionRollbackParams, SessionSearchParams, SessionSearchResult,
    SessionSummary, SessionTitleSetParams, SkillInstallParams, SkillRemoveParams,
    TeamInvitationCreateParams, TeamInvitationCreateResult, TeamInvitationIdParams,
    TeamMemberLoginLinkParams, TeamMemberRemoveParams, TeamMemberSeatSetParams, TeamOwnerSetParams,
    TeamPreviewSignParams, TeamPreviewSignResult, TeamSeat, TeamTokenParams,
    TeamWorkspaceCreateParams, TeamWorkspaceFilesListParams, ToolStatusItem, TurnInterruptParams,
    TurnStartParams, TurnStartResult, UI_PROTOCOL_CAPABILITIES_SCHEMA_VERSION, UI_PROTOCOL_V2,
    UI_PROTOCOL_V2_SCHEMA_VERSION, UiProtocolVersion, UsageSummaryParams,
    UserQuestionRespondParams, UserRole, WorkspaceCreateParams, WorkspaceListParams, events,
    features, methods,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{AuthIdentity, LOGIN_LINK_TTL_SECS, ensure_solo_user};
use crate::backend::{TurnBackend, TurnEvent, TurnRequest};
use crate::files::{
    browse_host_directory, create_host_workspace, git_diff_workspace, list_dir_entries,
    read_text_file, resolve_under_root, sign_team_preview,
};
use crate::goal::{
    handle_goal_create, handle_goal_delete, handle_goal_get, handle_goal_list, handle_goal_run_now,
    handle_goal_update,
};
use crate::mcp::{
    allow_private_urls, build_safe_http_client, is_disallowed_ip, redact_connector_secrets,
    validate_http_url_static, validate_url_host_static,
};
use crate::skills::{install_skill, list_local_skills, read_confined_skill_file, remove_skill};

fn parse_params<T: DeserializeOwned>(params: Value) -> Result<T, RpcError> {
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

fn map_store_err(err: eyre::Report) -> RpcError {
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

fn load_session_for_read(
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

fn load_session_for_write(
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

/// Dispatch one JSON-RPC 2.0 request.
pub async fn dispatch(
    state: &Arc<AppState>,
    identity: &AuthIdentity,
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
            let (workspace_root, team_ws_id) = if let Some(tws_id) =
                p.team_workspace_id.as_deref().filter(|s| !s.is_empty())
            {
                let grant = state
                    .store
                    .effective_grant_for_user(identity.team_actor(), tws_id)
                    .map_err(map_team_err)?
                    .ok_or_else(|| RpcError::permission_denied("no access to team workspace"))?;
                (
                    grant.workspace_root.to_string_lossy().to_string(),
                    Some(tws_id.to_string()),
                )
            } else if state.config.solo_mode || identity.is_admin() {
                let ws = p
                    .workspace_root
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| {
                        state.config.default_workspace.to_string_lossy().to_string()
                    });
                (ws, None)
            } else {
                resolve_non_admin_workspace_root(
                    state,
                    identity,
                    p.workspace_root.as_deref(),
                    true,
                )?
            };

            let (session, created) = state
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
            let mut messages = state
                .store
                .list_messages_after(&p.session_id, p.after_seq.unwrap_or(0))
                .map_err(map_store_err)?;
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
            state
                .store
                .update_session_title(&p.session_id, &p.title)
                .map_err(map_store_err)?;
            Ok(json!({ "ok": true, "session_id": p.session_id, "title": p.title.trim() }))
        }
        methods::SESSION_DELETE => {
            let p: SessionIdParams = parse_params(params)?;
            let _ = load_session_for_write(state, identity, &p.session_id)?;
            state.hub.interrupt_turn(&p.session_id, None).await;
            state.backend.close_session(&p.session_id).await;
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
            let deleted = state
                .store
                .rollback_session(&p.session_id, p.to_seq)
                .map_err(map_store_err)?;
            state.backend.close_session(&p.session_id).await;
            Ok(json!({ "ok": true, "deleted_messages": deleted }))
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
        methods::TURN_START => {
            let started = start_turn_with_backend(
                state,
                identity,
                parse_params(params)?,
                state.backend.clone(),
            )
            .await?;
            Ok(serde_json::to_value(started).unwrap_or(json!({})))
        }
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
            let pending_tool_name = state
                .hub
                .pending_approval_tool(&p.session_id, &p.request_id)
                .await;
            state
                .backend
                .respond_approval(&p.session_id, &p.request_id, p.decision)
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
            let routes: Vec<_> = state
                .store
                .list_llm_routes(profile_id)
                .map_err(map_store_err)?
                .into_iter()
                .map(|r| r.config)
                .collect();
            let profile = state.store.get_profile(profile_id).map_err(map_store_err)?;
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
                .set_profile_default_model(profile_id, model_trimmed, p.effort.as_deref())
                .map_err(map_store_err)?;
            if let Some(route_id) = target_route_id.as_deref() {
                state
                    .store
                    .select_llm_route(route_id, profile_id)
                    .map_err(map_store_err)?;
            }
            Ok(json!({ "profile": profile }))
        }
        methods::PROFILE_LLM_FETCH_MODELS | methods::PROFILE_LLM_TEST => {
            let p: ProfileLlmTestParams = parse_params(params)?;
            let res = test_or_fetch_llm_models(state, identity, p).await?;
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
            if let Some(McpTransport::Http {
                ref url,
                ref mut headers,
            }) = updated_transport
                && headers.is_empty()
                && let McpTransport::Http {
                    url: ref existing_url,
                    headers: ref existing_headers,
                } = existing.transport
                && !existing_headers.is_empty()
                && urls_share_origin(existing_url, url)
            {
                *headers = existing_headers.clone();
            }
            if let Some(ref transport) = updated_transport {
                authorize_mcp_transport(state, identity, transport)?;
            } else if p.enabled.unwrap_or(existing.enabled) {
                authorize_mcp_transport(state, identity, &existing.transport)?;
            }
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
                .reconnect(connector, allow_private_urls(state.config.solo_mode))
                .await;
            Ok(json!({ "status": status }))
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
            let skill = install_skill(state.store.data_dir(), &p.source, p.name.as_deref())
                .await
                .map_err(|e| RpcError::invalid_params(e.to_string()))?;
            Ok(json!({ "skill": skill }))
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

        _ => Err(RpcError::method_not_found(method)),
    }
}

/// RAII guard that guarantees a reserved hub turn slot is released even if
/// `start_turn_with_backend` is cancelled/aborted mid-await or the event pump panics.
struct TurnSlotClear {
    state: Arc<AppState>,
    session_id: String,
    turn_id: String,
    active: bool,
}

impl TurnSlotClear {
    fn new(state: Arc<AppState>, session_id: String, turn_id: String) -> Self {
        Self {
            state,
            session_id,
            turn_id,
            active: true,
        }
    }

    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for TurnSlotClear {
    fn drop(&mut self) {
        if self.active
            && let Ok(rt) = tokio::runtime::Handle::try_current()
        {
            let state = self.state.clone();
            let session_id = std::mem::take(&mut self.session_id);
            let turn_id = std::mem::take(&mut self.turn_id);
            rt.spawn(async move {
                state.hub.finish_turn(&session_id, &turn_id).await;
            });
        }
    }
}

/// Run one turn on a trusted host-selected backend using the regular session,
/// authorization, history, event and cancellation paths of `turn/start`.
///
/// Only the embedding host may choose the backend. It receives the full
/// [TurnRequest], including route credentials, and must enforce its permissions.
/// Keep host-specific inputs on the backend, outside the transcript.
///
/// This does not replace the session backend. Approval and question responses,
/// session teardown and shutdown still go to `state.backend`. Use a self-contained
/// backend that honors cancellation and needs no interactive responses, or
/// arrange for the default backend to forward those calls. Hosts mixing backends
/// are responsible for synchronizing any private conversation caches.
pub async fn start_turn_with_backend(
    state: &Arc<AppState>,
    identity: &AuthIdentity,
    p: TurnStartParams,
    backend: Arc<dyn TurnBackend>,
) -> Result<TurnStartResult, RpcError> {
    let sess = load_session_for_write(state, identity, &p.session_id)?;
    let perm = p.permission_profile.unwrap_or(sess.permission_profile);
    if perm == PermissionProfile::Full && !state.config.solo_mode && !identity.is_admin() {
        return Err(RpcError::permission_denied(
            "full permission profile requires solo mode or admin authority",
        ));
    }

    let turn_id = format!("trn_{}", Uuid::now_v7().simple());
    for att in &p.media {
        match crate::files::resolve_upload_handle(
            &state.store.uploads_dir(),
            &identity.user.id,
            identity.is_admin(),
            &att.handle,
        ) {
            Ok(_) => {}
            Err(axum::http::StatusCode::FORBIDDEN) => {
                return Err(RpcError::permission_denied(format!(
                    "attachment `{}` does not belong to this user",
                    att.filename
                )));
            }
            Err(_) => {
                return Err(RpcError::invalid_params(format!(
                    "attachment `{}` is invalid or missing",
                    att.filename
                )));
            }
        }
    }
    // Reserve the active turn slot BEFORE mutating session config/history or starting the
    // backend so concurrent turn conflicts fail cleanly with zero SQLite pollution or
    // active_cancels race. `slot_guard` ensures cancel-safety if this future is dropped or panics.
    let slot_handle = crate::backend::TurnHandle::new(turn_id.clone());
    if let Err(msg) = state
        .hub
        .register_turn(
            &sess.session_id,
            &identity.user.id,
            sess.team_workspace_id.clone(),
            slot_handle.clone(),
        )
        .await
    {
        return Err(RpcError::conflict(msg));
    }
    let mut slot_guard =
        TurnSlotClear::new(state.clone(), sess.session_id.clone(), turn_id.clone());

    if p.permission_profile.is_some() {
        let _ = state
            .store
            .update_session_permission(&sess.session_id, perm);
    }
    if p.model.is_some() || p.effort.is_some() {
        let _ = state.store.update_session_model(
            &sess.session_id,
            p.model.as_deref(),
            p.effort.as_deref(),
        );
    }

    let history = match state.store.list_messages_after(&sess.session_id, 0) {
        Ok(h) => h,
        Err(err) => {
            state.hub.finish_turn(&sess.session_id, &turn_id).await;
            slot_guard.disarm();
            return Err(map_store_err(err));
        }
    };

    // Persist user message after holding the exclusive turn slot.
    if let Err(err) = state.store.append_message(
        &sess.session_id,
        Some(&turn_id),
        "user",
        &p.input,
        None,
        &[],
        &p.media,
        None,
    ) {
        state.hub.finish_turn(&sess.session_id, &turn_id).await;
        slot_guard.disarm();
        return Err(map_store_err(err));
    }

    let profile = match state.store.get_profile(&sess.profile_id) {
        Ok(pr) => pr,
        Err(err) => {
            state.hub.finish_turn(&sess.session_id, &turn_id).await;
            slot_guard.disarm();
            return Err(map_store_err(err));
        }
    };
    let model = p
        .model
        .or(sess.model.clone())
        .or_else(|| profile.as_ref().and_then(|pr| pr.default_model.clone()));
    let effort = p
        .effort
        .or(sess.effort.clone())
        .or_else(|| profile.as_ref().and_then(|pr| pr.default_effort.clone()));

    let mut routes = state
        .store
        .list_llm_routes(&sess.profile_id)
        .unwrap_or_default();
    let llm_route = if routes.is_empty() {
        None
    } else {
        Some(routes.remove(0))
    };
    let fallback_routes = routes;
    let allow_private = allow_private_urls(state.config.solo_mode);
    let mcp_connectors: Vec<_> = state
        .store
        .list_mcp_connectors(&sess.profile_id)
        .unwrap_or_default()
        .into_iter()
        .filter(|c| match &c.transport {
            McpTransport::Stdio { .. } => state.config.solo_mode || identity.is_admin(),
            McpTransport::Http { url, .. } => validate_http_url_static(url, allow_private).is_ok(),
        })
        .collect();

    let approval_scopes: Vec<String> = match state.store.list_approval_scopes(&sess.session_id) {
        Ok(scopes) => scopes.into_iter().map(|s| s.scope).collect(),
        Err(err) => {
            state.hub.finish_turn(&sess.session_id, &turn_id).await;
            slot_guard.disarm();
            return Err(map_store_err(err));
        }
    };

    let (ev_tx, mut ev_rx) = mpsc::channel::<TurnEvent>(128);
    let req = TurnRequest {
        session_id: sess.session_id.clone(),
        turn_id: turn_id.clone(),
        workspace_root: sess.workspace_root.clone(),
        input: p.input,
        media: p.media,
        actor_user_id: Some(identity.user.id.clone()),
        actor_is_admin: identity.is_admin(),
        history,
        permission_profile: perm,
        approval_scopes,
        allow_saved_approval_scopes: true,
        allow_user_questions: true,
        model,
        effort,
        llm_route,
        fallback_routes,
        mcp_connectors,
    };

    let backend_handle = match backend
        .start_turn_with_handle(req, ev_tx, slot_handle.clone())
        .await
    {
        Ok(h) => h,
        Err(err) => {
            state.hub.finish_turn(&sess.session_id, &turn_id).await;
            slot_guard.disarm();
            return Err(map_store_err(err));
        }
    };

    // Pump TurnEvents -> WebSocket notifications + SQLite assistant message persistence.
    let st = state.clone();
    let sid = sess.session_id.clone();
    let tid = turn_id.clone();
    tokio::spawn(async move {
        // A host may pass the only reference to a per-turn backend.
        let _backend = backend;
        let mut slot_guard = slot_guard;
        let mut streamed_text = String::new();
        let mut streamed_reasoning = String::new();
        let mut completed = false;
        let mut forwarded_cancel = slot_handle.is_cancelled();
        if forwarded_cancel {
            backend_handle.cancel();
        }

        loop {
            let ev = tokio::select! {
                ev = ev_rx.recv() => match ev {
                    Some(ev) => ev,
                    None => break,
                },
                _ = slot_handle.cancelled(), if !forwarded_cancel => {
                    forwarded_cancel = true;
                    backend_handle.cancel();
                    continue;
                }
            };
            match ev {
                TurnEvent::Started => {
                    st.hub
                        .emit_session_event(&sid, Some(&tid), events::TURN_STARTED, json!({}));
                }
                TurnEvent::MessageDelta { delta } => {
                    streamed_text.push_str(&delta);
                    st.hub.emit_session_event(
                        &sid,
                        Some(&tid),
                        events::MESSAGE_DELTA,
                        json!({ "delta": delta }),
                    );
                }
                TurnEvent::ReasoningDelta { delta } => {
                    streamed_reasoning.push_str(&delta);
                    st.hub.emit_session_event(
                        &sid,
                        Some(&tid),
                        events::MESSAGE_REASONING_DELTA,
                        json!({ "delta": delta }),
                    );
                }
                TurnEvent::ToolStarted {
                    tool_call_id,
                    name,
                    arguments,
                } => {
                    st.hub.emit_session_event(
                        &sid,
                        Some(&tid),
                        events::TOOL_STARTED,
                        json!({ "tool_call_id": tool_call_id, "name": name, "arguments": arguments }),
                    );
                }
                TurnEvent::ToolProgress {
                    tool_call_id,
                    output,
                } => {
                    st.hub.emit_session_event(
                        &sid,
                        Some(&tid),
                        events::TOOL_PROGRESS,
                        json!({ "tool_call_id": tool_call_id, "output": output }),
                    );
                }
                TurnEvent::ToolCompleted {
                    tool_call_id,
                    name,
                    output,
                    is_error,
                } => {
                    st.hub.emit_session_event(
                        &sid,
                        Some(&tid),
                        events::TOOL_COMPLETED,
                        json!({
                            "tool_call_id": tool_call_id,
                            "name": name,
                            "output": output,
                            "is_error": is_error,
                        }),
                    );
                }
                TurnEvent::ApprovalRequested(approval) => {
                    let payload = serde_json::to_value(&approval).unwrap_or(json!({}));
                    st.hub.push_pending_approval(approval).await;
                    st.hub.emit_session_event(
                        &sid,
                        Some(&tid),
                        events::APPROVAL_REQUESTED,
                        payload,
                    );
                }
                TurnEvent::ApprovalAutoResolved { request_id, scope } => {
                    st.hub.emit_session_event(
                        &sid,
                        Some(&tid),
                        events::APPROVAL_AUTO_RESOLVED,
                        json!({ "request_id": request_id, "scope": scope }),
                    );
                }
                TurnEvent::ApprovalDecided {
                    request_id,
                    decision,
                } => {
                    st.hub.resolve_pending_approval(&sid, &request_id).await;
                    st.hub.emit_session_event(
                        &sid,
                        Some(&tid),
                        events::APPROVAL_DECIDED,
                        json!({ "request_id": request_id, "decision": decision }),
                    );
                }
                TurnEvent::ApprovalCancelled { request_id } => {
                    st.hub.resolve_pending_approval(&sid, &request_id).await;
                    st.hub.emit_session_event(
                        &sid,
                        Some(&tid),
                        events::APPROVAL_CANCELLED,
                        json!({ "request_id": request_id }),
                    );
                }
                TurnEvent::UserQuestionRequested(q) => {
                    let payload = serde_json::to_value(&q).unwrap_or(json!({}));
                    st.hub.push_pending_question(q).await;
                    st.hub.emit_session_event(
                        &sid,
                        Some(&tid),
                        events::USER_QUESTION_REQUESTED,
                        payload,
                    );
                }
                TurnEvent::UserQuestionAnswered {
                    request_id,
                    answers,
                } => {
                    st.hub.resolve_pending_question(&sid, &request_id).await;
                    st.hub.emit_session_event(
                        &sid,
                        Some(&tid),
                        events::USER_QUESTION_ANSWERED,
                        json!({ "request_id": request_id, "answers": answers }),
                    );
                }
                TurnEvent::UserQuestionCancelled { request_id } => {
                    st.hub.resolve_pending_question(&sid, &request_id).await;
                    st.hub.emit_session_event(
                        &sid,
                        Some(&tid),
                        events::USER_QUESTION_CANCELLED,
                        json!({ "request_id": request_id }),
                    );
                }
                TurnEvent::FileAttached {
                    handle,
                    filename,
                    mime_type,
                } => {
                    st.hub.emit_session_event(
                        &sid,
                        Some(&tid),
                        events::FILE_ATTACHED,
                        json!({ "handle": handle, "filename": filename, "mime_type": mime_type }),
                    );
                }
                TurnEvent::PlanUpdated { steps } => {
                    st.hub.emit_session_event(
                        &sid,
                        Some(&tid),
                        events::PLAN_UPDATED,
                        json!({ "steps": steps }),
                    );
                }
                TurnEvent::ProgressUpdated { message, percent } => {
                    st.hub.emit_session_event(
                        &sid,
                        Some(&tid),
                        events::PROGRESS_UPDATED,
                        json!({ "message": message, "percent": percent }),
                    );
                }
                TurnEvent::Warning { message } => {
                    st.hub.emit_session_event(
                        &sid,
                        Some(&tid),
                        events::WARNING,
                        json!({ "message": message }),
                    );
                }
                TurnEvent::ModelResponse {
                    iteration,
                    stop_reason,
                    tool_calls,
                    usage,
                } => {
                    st.hub.emit_session_event(
                        &sid,
                        Some(&tid),
                        events::MODEL_RESPONSE,
                        json!({
                            "iteration": iteration,
                            "stop_reason": stop_reason,
                            "tool_calls": tool_calls,
                            "usage": usage,
                        }),
                    );
                }
                TurnEvent::Completed {
                    content,
                    reasoning,
                    tool_calls,
                    usage,
                } => {
                    completed = true;
                    let final_text = if content.is_empty() {
                        streamed_text.clone()
                    } else {
                        content
                    };
                    let final_reasoning = reasoning.or_else(|| {
                        if streamed_reasoning.is_empty() {
                            None
                        } else {
                            Some(streamed_reasoning.clone())
                        }
                    });
                    if st
                        .store
                        .append_message(
                            &sid,
                            Some(&tid),
                            "assistant",
                            &final_text,
                            final_reasoning.as_deref(),
                            &tool_calls,
                            &[],
                            usage.as_ref(),
                        )
                        .is_err()
                    {
                        st.report_unsaved_reply(&sid, &tid, usage.as_ref());
                        break;
                    }
                    st.hub.emit_session_event(
                        &sid,
                        Some(&tid),
                        events::TURN_COMPLETED,
                        json!({ "usage": usage }),
                    );
                    break;
                }
                TurnEvent::Error {
                    message,
                    tool_calls,
                    usage,
                } => {
                    completed = true;
                    let has_partial = !tool_calls.is_empty()
                        || !streamed_text.trim().is_empty()
                        || !streamed_reasoning.trim().is_empty();
                    if has_partial {
                        let partial_reasoning = if streamed_reasoning.is_empty() {
                            None
                        } else {
                            Some(streamed_reasoning.as_str())
                        };
                        let _ = st.store.append_message(
                            &sid,
                            Some(&tid),
                            "assistant",
                            &streamed_text,
                            partial_reasoning,
                            &tool_calls,
                            &[],
                            usage.as_ref(),
                        );
                    } else if let Some(usage) = &usage {
                        let _ = st.store.set_turn_usage(&sid, &tid, usage);
                    }
                    st.hub.emit_session_event(
                        &sid,
                        Some(&tid),
                        events::TURN_ERROR,
                        json!({ "message": message, "usage": usage }),
                    );
                    break;
                }
            }
        }

        if !completed {
            st.hub.emit_session_event(
                &sid,
                Some(&tid),
                events::TURN_ERROR,
                json!({ "message": "turn stream ended unexpectedly" }),
            );
        }
        st.hub.finish_turn(&sid, &tid).await;
        slot_guard.disarm();
    });

    Ok(TurnStartResult {
        session_id: sess.session_id,
        turn_id,
    })
}

pub(crate) fn resolve_scoped_profile_id<'a>(
    identity: &'a AuthIdentity,
    requested: Option<&'a str>,
) -> Result<&'a str, RpcError> {
    match requested.map(str::trim).filter(|s| !s.is_empty()) {
        Some(pid) if pid == identity.user.id || identity.is_admin() => Ok(pid),
        Some(_) => Err(RpcError::permission_denied(
            "cannot query another user's profile",
        )),
        None => Ok(&identity.user.id),
    }
}

fn authorize_mcp_transport(
    state: &AppState,
    identity: &AuthIdentity,
    transport: &McpTransport,
) -> Result<(), RpcError> {
    match transport {
        McpTransport::Stdio { .. } => {
            if !state.config.solo_mode && !identity.is_admin() {
                return Err(RpcError::permission_denied(
                    "stdio MCP connectors require solo mode or admin authority",
                ));
            }
        }
        McpTransport::Http { url, .. } => {
            validate_http_url_static(url, allow_private_urls(state.config.solo_mode))
                .map_err(RpcError::permission_denied)?;
        }
    }
    Ok(())
}

pub(crate) fn resolve_non_admin_workspace_root(
    state: &AppState,
    identity: &AuthIdentity,
    requested: Option<&str>,
    create_personal_if_default: bool,
) -> Result<(String, Option<String>), RpcError> {
    let personal_dir = state
        .store
        .personal_workspace_dir(&identity.user.id)
        .map_err(map_store_err)?;
    let Some(req_raw) = requested.map(str::trim).filter(|s| !s.is_empty()) else {
        if create_personal_if_default {
            octos_store::ensure_private_dir(&personal_dir).map_err(map_store_err)?;
        }
        return Ok((personal_dir.to_string_lossy().to_string(), None));
    };

    let canon_req = std::fs::canonicalize(req_raw).map_err(|_| {
        RpcError::permission_denied("workspace_root is invalid or outside authorized workspaces")
    })?;
    if !canon_req.is_dir() {
        return Err(RpcError::permission_denied(
            "workspace_root must be an existing directory inside your authorized workspaces",
        ));
    }

    if create_personal_if_default && !personal_dir.exists() {
        let _ = octos_store::ensure_private_dir(&personal_dir);
    }
    if let Ok(canon_personal) = std::fs::canonicalize(&personal_dir)
        && canon_req.starts_with(&canon_personal)
    {
        return Ok((canon_req.to_string_lossy().to_string(), None));
    }

    let team_workspaces = state
        .store
        .list_team_workspaces_for_user(identity.team_actor())
        .map_err(map_team_err)?;
    for tws in team_workspaces {
        if let Ok(canon_tws) = std::fs::canonicalize(&tws.root)
            && canon_req.starts_with(&canon_tws)
        {
            return Ok((
                canon_req.to_string_lossy().to_string(),
                Some(tws.workspace_id),
            ));
        }
    }

    Err(RpcError::permission_denied(
        "workspace_root is outside your authorized workspaces",
    ))
}

fn validate_team_workspace_custom_root(
    state: &AppState,
    raw_root: &str,
) -> Result<String, RpcError> {
    let candidate = Path::new(raw_root);
    if !candidate.is_absolute()
        || candidate
            .components()
            .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(RpcError::permission_denied(
            "team workspace root must stay inside the server team workspaces directory",
        ));
    }
    let team_root = std::fs::canonicalize(state.store.team_workspaces_dir())
        .map_err(|e| RpcError::internal(format!("failed to resolve team workspaces root: {e}")))?;

    let mut suffix_parts = Vec::new();
    let mut cursor = candidate;
    while !cursor.exists() {
        let Some(name) = cursor.file_name() else {
            return Err(RpcError::permission_denied(
                "team workspace root must stay inside the server team workspaces directory",
            ));
        };
        suffix_parts.push(name.to_os_string());
        let Some(parent) = cursor.parent() else {
            return Err(RpcError::permission_denied(
                "team workspace root must stay inside the server team workspaces directory",
            ));
        };
        cursor = parent;
    }

    let mut resolved = std::fs::canonicalize(cursor).map_err(|_| {
        RpcError::permission_denied(
            "team workspace root must stay inside the server team workspaces directory",
        )
    })?;
    for part in suffix_parts.into_iter().rev() {
        resolved.push(part);
    }
    if resolved == team_root || !resolved.starts_with(&team_root) {
        return Err(RpcError::permission_denied(
            "team workspace root must stay inside the server team workspaces directory",
        ));
    }
    Ok(resolved.to_string_lossy().to_string())
}

fn urls_share_origin(a: &str, b: &str) -> bool {
    let Ok(ua) = url::Url::parse(a.trim()) else {
        return false;
    };
    let Ok(ub) = url::Url::parse(b.trim()) else {
        return false;
    };
    ua.scheme() == ub.scheme()
        && ua.host() == ub.host()
        && ua.port_or_known_default() == ub.port_or_known_default()
        && ua.username().is_empty()
        && ub.username().is_empty()
        && ua.password().is_none()
        && ub.password().is_none()
}

fn urls_match_for_credential_reuse(a: &str, b: &str) -> bool {
    let Ok(ua) = url::Url::parse(a.trim()) else {
        return false;
    };
    let Ok(ub) = url::Url::parse(b.trim()) else {
        return false;
    };
    ua.scheme() == ub.scheme()
        && ua.host() == ub.host()
        && ua.port_or_known_default() == ub.port_or_known_default()
        && ua.path().trim_end_matches('/') == ub.path().trim_end_matches('/')
        && ua.username().is_empty()
        && ub.username().is_empty()
        && ua.password().is_none()
        && ub.password().is_none()
        && ua.query().is_none()
        && ub.query().is_none()
}

fn llm_catalog() -> Vec<LlmProviderCatalogItem> {
    vec![
        LlmProviderCatalogItem {
            provider: "openai".into(),
            display_name: "OpenAI".into(),
            default_base_url: "https://api.openai.com/v1".into(),
            default_models: vec!["gpt-5".into(), "gpt-4.1".into(), "o4-mini".into()],
            supports_effort: true,
        },
        LlmProviderCatalogItem {
            provider: "openai-responses".into(),
            display_name: "OpenAI Responses".into(),
            default_base_url: "https://api.openai.com/v1".into(),
            default_models: vec!["gpt-5".into(), "gpt-4.1".into(), "o4-mini".into()],
            supports_effort: true,
        },
        LlmProviderCatalogItem {
            provider: "anthropic".into(),
            display_name: "Anthropic".into(),
            default_base_url: "https://api.anthropic.com/v1".into(),
            default_models: vec!["claude-sonnet-4-5".into(), "claude-opus-4-1".into()],
            supports_effort: true,
        },
        LlmProviderCatalogItem {
            provider: "gemini".into(),
            display_name: "Google Gemini".into(),
            default_base_url: "https://generativelanguage.googleapis.com/v1beta".into(),
            default_models: vec!["gemini-2.5-pro".into(), "gemini-2.5-flash".into()],
            supports_effort: true,
        },
        LlmProviderCatalogItem {
            provider: "vertex".into(),
            display_name: "Google Vertex AI (Gemini)".into(),
            default_base_url: "https://aiplatform.googleapis.com".into(),
            default_models: vec!["gemini-2.5-pro".into(), "gemini-2.5-flash".into()],
            supports_effort: true,
        },
        LlmProviderCatalogItem {
            provider: "vertex-anthropic".into(),
            display_name: "Google Vertex AI (Claude)".into(),
            default_base_url: "https://aiplatform.googleapis.com".into(),
            default_models: vec![
                "claude-sonnet-4-5@20250929".into(),
                "claude-opus-4-6".into(),
            ],
            supports_effort: true,
        },
        LlmProviderCatalogItem {
            provider: "openai_compatible".into(),
            display_name: "OpenAI Compatible".into(),
            default_base_url: "http://127.0.0.1:8000/v1".into(),
            default_models: vec![],
            supports_effort: true,
        },
    ]
}

fn default_base_url_for_provider(provider: &str) -> &'static str {
    match provider.trim().to_ascii_lowercase().as_str() {
        "openai" | "openai-responses" | "openai_responses" | "responses" => {
            "https://api.openai.com/v1"
        }
        "anthropic" | "claude" => "https://api.anthropic.com/v1",
        "gemini" | "google" => "https://generativelanguage.googleapis.com/v1beta",
        "vertex" | "vertex-ai" | "vertex_ai" | "vertexai" | "vertex-gemini" | "vertex_gemini"
        | "vertex-anthropic" | "vertex_anthropic" | "vertex-claude" | "vertex_claude" => {
            "https://aiplatform.googleapis.com"
        }
        "oasp" => "ws://127.0.0.1:8000/v1/oasp/ws",
        "gaac" | "gaac-http" | "gaac_http" => "https://infer.gaac.cloud/v1",
        "gaac-oasp" | "gaac_oasp" => "wss://infer.gaac.cloud/v1/oasp/ws",
        "nodecode" => "https://api.nodecode.ai/v1",
        "hopscotch" => "https://api.hopscotchlabs.ai/v1",
        "martllm" => "https://api.martllm.com/v1",
        "trustedrouter" => "https://api.trustedrouter.com/v1",
        "scrokroad" => "https://api.scrokroad.com/v1",
        "anubisrouter" => "https://api.anubisrouter.com/v1",
        _ => "http://127.0.0.1:8000/v1",
    }
}

enum LlmProbeKind {
    OpenAi,
    Anthropic,
    Gemini,
    Vertex {
        protocol: octos_llm::Protocol,
        catalog_provider: &'static str,
    },
    Oasp,
}

fn classify_llm_probe(provider: &str) -> LlmProbeKind {
    match provider.trim().to_ascii_lowercase().as_str() {
        "anthropic" | "claude" => LlmProbeKind::Anthropic,
        "gemini" | "google" => LlmProbeKind::Gemini,
        "vertex" | "vertex-ai" | "vertex_ai" | "vertexai" | "vertex-gemini" | "vertex_gemini" => {
            LlmProbeKind::Vertex {
                protocol: octos_llm::Protocol::VertexGemini,
                catalog_provider: "vertex",
            }
        }
        "vertex-anthropic" | "vertex_anthropic" | "vertex-claude" | "vertex_claude" => {
            LlmProbeKind::Vertex {
                protocol: octos_llm::Protocol::VertexAnthropic,
                catalog_provider: "vertex-anthropic",
            }
        }
        "oasp" | "gaac-oasp" | "gaac_oasp" => LlmProbeKind::Oasp,
        _ => LlmProbeKind::OpenAi,
    }
}

fn strip_legacy_gemini_openai_suffix(trimmed: &str) -> &str {
    const LEGACY_V1BETA: &str = "/v1beta/openai";
    const LEGACY_V1: &str = "/v1/openai";
    if trimmed.len() >= LEGACY_V1BETA.len()
        && trimmed[trimmed.len() - LEGACY_V1BETA.len()..].eq_ignore_ascii_case(LEGACY_V1BETA)
    {
        return &trimmed[..trimmed.len() - "/openai".len()];
    }
    if trimmed.len() >= LEGACY_V1.len()
        && trimmed[trimmed.len() - LEGACY_V1.len()..].eq_ignore_ascii_case(LEGACY_V1)
    {
        return &trimmed[..trimmed.len() - "/openai".len()];
    }
    trimmed
}

fn is_official_vertex_url(base_url: &str) -> bool {
    url::Url::parse(base_url.trim()).is_ok_and(|url| {
        url.scheme() == "https"
            && url.username().is_empty()
            && url.password().is_none()
            && url.port().is_none()
            && url
                .host_str()
                .is_some_and(octos_llm::vertex::is_vertex_host)
    })
}

fn parse_openai_models(body: &Value) -> Vec<String> {
    body["data"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|m| m.get("id").and_then(Value::as_str).map(ToOwned::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn parse_gemini_models(body: &Value) -> Vec<String> {
    body["models"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|m| {
                    m.get("name")
                        .and_then(Value::as_str)
                        .map(|name| name.strip_prefix("models/").unwrap_or(name).to_string())
                })
                .collect()
        })
        .unwrap_or_default()
}

async fn send_models_probe(
    req: reqwest::RequestBuilder,
    parse_models: fn(&Value) -> Vec<String>,
) -> ProfileLlmTestResult {
    match req.send().await {
        Ok(resp) => {
            let code = resp.status().as_u16();
            let ok = resp.status().is_success();
            let body: Value =
                crate::mcp::read_bounded_response_bytes(resp, crate::mcp::MAX_PROBE_RESPONSE_BYTES)
                    .await
                    .ok()
                    .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                    .unwrap_or(json!({}));
            ProfileLlmTestResult {
                ok,
                status_code: Some(code),
                message: if ok {
                    None
                } else {
                    Some(format!("endpoint returned HTTP {code}"))
                },
                models: parse_models(&body),
            }
        }
        Err(err) => ProfileLlmTestResult {
            ok: false,
            status_code: None,
            message: Some(err.to_string()),
            models: Vec::new(),
        },
    }
}

async fn connect_first_addr(addrs: &[SocketAddr]) -> std::io::Result<tokio::net::TcpStream> {
    let mut last_err = None;
    for addr in addrs {
        match tokio::net::TcpStream::connect(*addr).await {
            Ok(stream) => return Ok(stream),
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::AddrNotAvailable,
            "no addresses available",
        )
    }))
}

fn test_vertex_llm_route(
    protocol: octos_llm::Protocol,
    catalog_provider: &str,
    base_url: &str,
    api_key: Option<&str>,
    allow_private: bool,
) -> Result<ProfileLlmTestResult, RpcError> {
    validate_http_url_static(base_url, allow_private).map_err(RpcError::permission_denied)?;
    let default_models = llm_catalog()
        .into_iter()
        .find(|item| item.provider == catalog_provider)
        .map(|item| item.default_models)
        .unwrap_or_default();
    let sample_model = default_models
        .first()
        .map(String::as_str)
        .unwrap_or("gemini-2.5-pro");

    let sa = if let Some(raw) = api_key.map(str::trim).filter(|s| !s.is_empty()) {
        match octos_llm::vertex::ServiceAccount::from_json(raw) {
            Ok(sa) => sa,
            Err(err) => {
                return Ok(ProfileLlmTestResult {
                    ok: false,
                    status_code: None,
                    message: Some(err.to_string()),
                    models: Vec::new(),
                });
            }
        }
    } else if is_official_vertex_url(base_url) {
        let host_cred = std::env::var("VERTEX_SA_JSON")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| {
                std::env::var("GOOGLE_APPLICATION_CREDENTIALS")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
            });
        let Some(raw_env) = host_cred else {
            return Ok(ProfileLlmTestResult {
                ok: false,
                status_code: None,
                message: Some(
                    "Vertex AI requires service account JSON (VERTEX_SA_JSON or GOOGLE_APPLICATION_CREDENTIALS)"
                        .into(),
                ),
                models: Vec::new(),
            });
        };
        match octos_llm::vertex::ServiceAccount::from_json_or_path(&raw_env) {
            Ok(sa) => sa,
            Err(err) => {
                return Ok(ProfileLlmTestResult {
                    ok: false,
                    status_code: None,
                    message: Some(err.to_string()),
                    models: Vec::new(),
                });
            }
        }
    } else {
        return Ok(ProfileLlmTestResult {
            ok: false,
            status_code: None,
            message: Some(
                "Vertex AI requires service account JSON (VERTEX_SA_JSON or GOOGLE_APPLICATION_CREDENTIALS)"
                    .into(),
            ),
            models: Vec::new(),
        });
    };

    if let Err(err) =
        octos_llm::vertex::vertex_endpoint(protocol, base_url, &sa.project_id, sample_model)
    {
        return Ok(ProfileLlmTestResult {
            ok: false,
            status_code: None,
            message: Some(err.to_string()),
            models: Vec::new(),
        });
    }

    Ok(ProfileLlmTestResult {
        ok: true,
        status_code: None,
        message: None,
        models: default_models,
    })
}

async fn test_oasp_llm_route(
    base_url: &str,
    api_key: Option<&str>,
    allow_private: bool,
) -> Result<ProfileLlmTestResult, RpcError> {
    crate::mcp::validate_llm_base_url_static("oasp", base_url, allow_private)
        .map_err(RpcError::permission_denied)?;
    let ws_url = octos_llm::oasp::normalize_ws_url(base_url)
        .map_err(|err| RpcError::permission_denied(err.to_string()))?;
    validate_url_host_static(&ws_url, allow_private).map_err(RpcError::permission_denied)?;

    let original_scheme = url::Url::parse(base_url.trim())
        .ok()
        .map(|u| u.scheme().to_ascii_lowercase());
    if matches!(original_scheme.as_deref(), Some("http" | "https")) {
        let trimmed = base_url.trim().trim_end_matches('/');
        let models_url = if let Some(prefix) = trimmed.strip_suffix("/v1/oasp/ws") {
            format!("{prefix}/v1/models")
        } else if trimmed.ends_with("/v1") {
            format!("{trimmed}/models")
        } else if trimmed.ends_with("/models") {
            trimmed.to_string()
        } else {
            format!("{trimmed}/v1/models")
        };
        let client = build_safe_http_client(&models_url, allow_private, Duration::from_secs(10))
            .await
            .map_err(RpcError::permission_denied)?;
        let mut req = client.get(&models_url);
        if let Some(key) = api_key.map(str::trim).filter(|k| !k.is_empty()) {
            req = req.bearer_auth(key);
        }
        return Ok(match req.send().await {
            Ok(resp) => {
                let code = resp.status().as_u16();
                if resp.status().is_success() {
                    let body: Value = crate::mcp::read_bounded_response_bytes(
                        resp,
                        crate::mcp::MAX_PROBE_RESPONSE_BYTES,
                    )
                    .await
                    .ok()
                    .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                    .unwrap_or(json!({}));
                    ProfileLlmTestResult {
                        ok: true,
                        status_code: Some(code),
                        message: None,
                        models: parse_openai_models(&body),
                    }
                } else if matches!(code, 404 | 405 | 426) {
                    ProfileLlmTestResult {
                        ok: true,
                        status_code: Some(code),
                        message: Some(format!("OASP endpoint reachable at {ws_url}")),
                        models: Vec::new(),
                    }
                } else {
                    ProfileLlmTestResult {
                        ok: false,
                        status_code: Some(code),
                        message: Some(format!("endpoint returned HTTP {code}")),
                        models: Vec::new(),
                    }
                }
            }
            Err(err) => ProfileLlmTestResult {
                ok: false,
                status_code: None,
                message: Some(err.to_string()),
                models: Vec::new(),
            },
        });
    }

    let port = ws_url
        .port_or_known_default()
        .unwrap_or(if ws_url.scheme() == "wss" { 443 } else { 80 });
    let addrs: Vec<SocketAddr> = match ws_url.host() {
        Some(url::Host::Ipv4(ip)) => vec![SocketAddr::new(IpAddr::V4(ip), port)],
        Some(url::Host::Ipv6(ip)) => vec![SocketAddr::new(IpAddr::V6(ip), port)],
        Some(url::Host::Domain(domain)) => match tokio::net::lookup_host((domain, port)).await {
            Ok(iter) => {
                let resolved: Vec<SocketAddr> = iter.collect();
                if resolved.is_empty() {
                    return Ok(ProfileLlmTestResult {
                        ok: false,
                        status_code: None,
                        message: Some(format!("host `{domain}` resolved to no addresses")),
                        models: Vec::new(),
                    });
                }
                if !allow_private && resolved.iter().any(|addr| is_disallowed_ip(addr.ip())) {
                    return Err(RpcError::permission_denied(
                        "outbound requests to loopback, private, or link-local IP addresses are not allowed",
                    ));
                }
                resolved
            }
            Err(err) => {
                return Ok(ProfileLlmTestResult {
                    ok: false,
                    status_code: None,
                    message: Some(format!("failed to resolve host `{domain}`: {err}")),
                    models: Vec::new(),
                });
            }
        },
        None => return Err(RpcError::permission_denied("URL must include a host")),
    };

    Ok(
        match tokio::time::timeout(Duration::from_secs(5), connect_first_addr(&addrs)).await {
            Ok(Ok(_stream)) => ProfileLlmTestResult {
                ok: true,
                status_code: None,
                message: None,
                models: Vec::new(),
            },
            Ok(Err(err)) => ProfileLlmTestResult {
                ok: false,
                status_code: None,
                message: Some(format!(
                    "failed to connect to OASP endpoint {ws_url}: {err}"
                )),
                models: Vec::new(),
            },
            Err(_) => ProfileLlmTestResult {
                ok: false,
                status_code: None,
                message: Some(format!("timed out connecting to OASP endpoint {ws_url}")),
                models: Vec::new(),
            },
        },
    )
}

async fn test_or_fetch_llm_models(
    state: &AppState,
    identity: &AuthIdentity,
    p: ProfileLlmTestParams,
) -> Result<ProfileLlmTestResult, RpcError> {
    let requested_profile = p.profile_id.as_deref();
    let scoped_profile = resolve_scoped_profile_id(identity, requested_profile)?;
    let requested_provider = p
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let requested_base_url = p
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let saved = if let Some(id) = p.id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let Some(route) = state.store.get_llm_route(id).map_err(map_store_err)? else {
            return Err(RpcError::not_found(format!("llm route not found: {id}")));
        };
        let allowed = route.config.profile_id == scoped_profile
            || (identity.is_admin()
                && requested_profile
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .is_none());
        if !allowed {
            return Err(RpcError::permission_denied(
                "cannot access another profile's LLM route",
            ));
        }
        Some(route)
    } else {
        let routes = state
            .store
            .list_llm_routes(scoped_profile)
            .map_err(map_store_err)?;
        match (requested_provider, requested_base_url) {
            (Some(req_prov), Some(req_url)) => routes.into_iter().find(|r| {
                r.config.provider.trim().eq_ignore_ascii_case(req_prov)
                    && urls_match_for_credential_reuse(req_url, &r.config.base_url)
            }),
            (Some(req_prov), None) => routes
                .into_iter()
                .find(|r| r.config.provider.trim().eq_ignore_ascii_case(req_prov)),
            (None, Some(req_url)) => routes
                .into_iter()
                .find(|r| urls_match_for_credential_reuse(req_url, &r.config.base_url)),
            (None, None) => routes.into_iter().next(),
        }
    };

    let saved_matches_provider = match (requested_provider, saved.as_ref()) {
        (Some(req_prov), Some(route)) => {
            route.config.provider.trim().eq_ignore_ascii_case(req_prov)
        }
        (None, Some(_)) => true,
        (_, None) => false,
    };

    let provider = requested_provider
        .map(ToOwned::to_owned)
        .or_else(|| saved.as_ref().map(|s| s.config.provider.clone()))
        .unwrap_or_else(|| "openai".to_string());

    // Never send a stored route's API key to a caller-overridden base_url or different provider.
    let saved_key_allowed = saved_matches_provider
        && match (requested_base_url, saved.as_ref()) {
            (None, Some(_)) => true,
            (Some(req_url), Some(route)) => {
                urls_match_for_credential_reuse(req_url, &route.config.base_url)
            }
            (_, None) => false,
        };

    let base_url = requested_base_url
        .map(ToOwned::to_owned)
        .or_else(|| {
            if saved_matches_provider {
                saved.as_ref().map(|s| s.config.base_url.clone())
            } else {
                None
            }
        })
        .unwrap_or_else(|| default_base_url_for_provider(&provider).to_string());
    let api_key = p.api_key.filter(|k| !k.trim().is_empty()).or_else(|| {
        if saved_key_allowed {
            saved.and_then(|s| s.api_key)
        } else {
            None
        }
    });

    let allow_private = allow_private_urls(state.config.solo_mode);
    match classify_llm_probe(&provider) {
        LlmProbeKind::Vertex {
            protocol,
            catalog_provider,
        } => test_vertex_llm_route(
            protocol,
            catalog_provider,
            &base_url,
            api_key.as_deref(),
            allow_private,
        ),
        LlmProbeKind::Oasp => {
            test_oasp_llm_route(&base_url, api_key.as_deref(), allow_private).await
        }
        LlmProbeKind::Anthropic => {
            let trimmed = base_url.trim().trim_end_matches('/');
            let trimmed = trimmed.strip_suffix("/messages").unwrap_or(trimmed);
            let url = if trimmed.ends_with("/models") {
                trimmed.to_string()
            } else if trimmed.ends_with("/v1") {
                format!("{trimmed}/models")
            } else {
                format!("{trimmed}/v1/models")
            };
            let client = build_safe_http_client(&url, allow_private, Duration::from_secs(10))
                .await
                .map_err(RpcError::permission_denied)?;
            let mut req = client.get(&url).header("anthropic-version", "2023-06-01");
            if let Some(key) = api_key.as_deref().map(str::trim).filter(|k| !k.is_empty()) {
                req = req.header("x-api-key", key);
            }
            Ok(send_models_probe(req, parse_openai_models).await)
        }
        LlmProbeKind::Gemini => {
            let trimmed = base_url.trim().trim_end_matches('/');
            let normalized = strip_legacy_gemini_openai_suffix(trimmed);
            let url = if normalized.ends_with("/models") {
                normalized.to_string()
            } else if url::Url::parse(normalized).is_ok_and(|u| {
                u.host_str()
                    .is_some_and(|h| h.eq_ignore_ascii_case("generativelanguage.googleapis.com"))
                    && matches!(u.path(), "" | "/")
            }) {
                format!("{normalized}/v1beta/models")
            } else {
                format!("{normalized}/models")
            };
            let client = build_safe_http_client(&url, allow_private, Duration::from_secs(10))
                .await
                .map_err(RpcError::permission_denied)?;
            let mut req = client.get(&url);
            if let Some(key) = api_key.as_deref().map(str::trim).filter(|k| !k.is_empty()) {
                req = req.header("x-goog-api-key", key);
            }
            Ok(send_models_probe(req, parse_gemini_models).await)
        }
        LlmProbeKind::OpenAi => {
            let url = format!("{}/models", base_url.trim().trim_end_matches('/'));
            let client = build_safe_http_client(&url, allow_private, Duration::from_secs(10))
                .await
                .map_err(RpcError::permission_denied)?;
            let mut req = client.get(&url);
            if let Some(key) = api_key.as_deref().map(str::trim).filter(|k| !k.is_empty()) {
                req = req.bearer_auth(key);
            }
            Ok(send_models_probe(req, parse_openai_models).await)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn llm_catalog_and_default_base_url_include_vertex_providers() {
        let catalog = llm_catalog();
        let vertex = catalog
            .iter()
            .find(|item| item.provider == "vertex")
            .expect("missing vertex catalog entry");
        assert_eq!(vertex.default_base_url, "https://aiplatform.googleapis.com");

        let vertex_claude = catalog
            .iter()
            .find(|item| item.provider == "vertex-anthropic")
            .expect("missing vertex-anthropic catalog entry");
        assert_eq!(
            vertex_claude.default_base_url,
            "https://aiplatform.googleapis.com"
        );

        assert_eq!(
            default_base_url_for_provider("vertex"),
            "https://aiplatform.googleapis.com"
        );
        assert_eq!(
            default_base_url_for_provider("vertex-ai"),
            "https://aiplatform.googleapis.com"
        );
        assert_eq!(
            default_base_url_for_provider("vertex-anthropic"),
            "https://aiplatform.googleapis.com"
        );
        assert_eq!(
            default_base_url_for_provider("vertex-claude"),
            "https://aiplatform.googleapis.com"
        );

        let gemini = catalog
            .iter()
            .find(|item| item.provider == "gemini")
            .expect("missing gemini catalog entry");
        assert_eq!(
            gemini.default_base_url,
            "https://generativelanguage.googleapis.com/v1beta"
        );
        assert_eq!(
            default_base_url_for_provider("gemini"),
            "https://generativelanguage.googleapis.com/v1beta"
        );
        assert_eq!(
            default_base_url_for_provider("google"),
            "https://generativelanguage.googleapis.com/v1beta"
        );

        let responses = catalog
            .iter()
            .find(|item| item.provider == "openai-responses")
            .expect("missing openai-responses catalog entry");
        assert_eq!(responses.default_base_url, "https://api.openai.com/v1");
        assert_eq!(
            default_base_url_for_provider("openai-responses"),
            "https://api.openai.com/v1"
        );
        assert_eq!(
            default_base_url_for_provider("oasp"),
            "ws://127.0.0.1:8000/v1/oasp/ws"
        );
    }

    fn make_test_state(solo_mode: bool) -> (tempfile::TempDir, Arc<AppState>, AuthIdentity) {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("workspace");
        std::fs::create_dir_all(&ws).unwrap();
        let store = Arc::new(octos_store::Store::open(dir.path()).unwrap());
        let cfg = crate::ServerConfig::new("127.0.0.1:0".parse().unwrap(), solo_mode, ws);
        let state = AppState::new(cfg, store, Arc::new(crate::backend::StubTurnBackend::new()));
        let user = ensure_solo_user(&state, None, None).unwrap().user;
        let identity = AuthIdentity {
            user,
            is_admin_token: false,
            raw_token: None,
        };
        (dir, state, identity)
    }

    #[tokio::test]
    async fn assistant_write_failure_reports_error_and_releases_turn() {
        let (dir, state, id) = make_test_state(true);
        let sid = "failed-save";
        dispatch(
            &state,
            &id,
            methods::SESSION_OPEN,
            json!({"session_id": sid}),
        )
        .await
        .unwrap();
        crate::reject_assistant_inserts(dir.path());
        let mut events = state.hub.subscribe_events();
        let started = dispatch(
            &state,
            &id,
            methods::TURN_START,
            json!({"session_id": sid, "input": "hello"}),
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let n = events.recv().await.unwrap().notification;
                assert_ne!(n.method, events::TURN_COMPLETED);
                if n.method == events::TURN_ERROR {
                    assert_eq!(n.params["turn_id"], started["turn_id"]);
                    let payload = &n.params["payload"];
                    assert_eq!(payload["usage"]["output_tokens"], 16);
                    let message = payload["message"].as_str().unwrap();
                    assert!(message.contains("save"));
                    assert!(!message.contains("test database error"));
                    break;
                }
            }
            while state.hub.turn_state(sid).await.running {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(events.is_empty());
        let history = state.store.list_messages_after(sid, 0).unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].role, "user");
        assert_eq!(history[0].usage.as_ref().unwrap().output_tokens, 16);
    }

    #[tokio::test]
    async fn profile_llm_select_switches_active_default_route_and_enforces_route_ownership() {
        let (_dir, state, _solo) = make_test_state(false);
        let alice = state
            .store
            .create_user("alice@example.com", "Alice", UserRole::User)
            .unwrap();
        let bob = state
            .store
            .create_user("bob@example.com", "Bob", UserRole::User)
            .unwrap();
        let alice_id = AuthIdentity {
            user: alice.clone(),
            is_admin_token: false,
            raw_token: None,
        };
        let bob_id = AuthIdentity {
            user: bob.clone(),
            is_admin_token: false,
            raw_token: None,
        };

        let openai_route = dispatch(
            &state,
            &alice_id,
            methods::PROFILE_LLM_UPSERT,
            json!({
                "provider": "openai",
                "base_url": "https://api.openai.com/v1",
                "api_key": "sk-openai",
                "models": ["gpt-5", "gpt-4.1"],
                "is_default": true
            }),
        )
        .await
        .unwrap();
        let openai_id = openai_route["route"]["id"].as_str().unwrap().to_string();

        let anthropic_route = dispatch(
            &state,
            &alice_id,
            methods::PROFILE_LLM_UPSERT,
            json!({
                "provider": "anthropic",
                "base_url": "https://api.anthropic.com/v1",
                "api_key": "sk-ant",
                "models": ["claude-sonnet-4-5"],
                "is_default": false
            }),
        )
        .await
        .unwrap();
        let anthropic_id = anthropic_route["route"]["id"].as_str().unwrap().to_string();

        let gemini_route = dispatch(
            &state,
            &alice_id,
            methods::PROFILE_LLM_UPSERT,
            json!({
                "provider": "gemini",
                "api_key": "AIza-gemini",
                "models": ["gemini-2.5-pro"],
                "is_default": false
            }),
        )
        .await
        .unwrap();
        let gemini_id = gemini_route["route"]["id"].as_str().unwrap().to_string();
        assert_eq!(
            gemini_route["route"]["base_url"],
            "https://generativelanguage.googleapis.com/v1beta"
        );

        // Selecting a model belonging to Anthropic automatically activates Anthropic as the default route
        let sel = dispatch(
            &state,
            &alice_id,
            methods::PROFILE_LLM_SELECT,
            json!({ "model": "claude-sonnet-4-5" }),
        )
        .await
        .unwrap();
        assert_eq!(sel["profile"]["default_model"], "claude-sonnet-4-5");
        let routes = state.store.list_llm_routes(&alice.id).unwrap();
        assert_eq!(routes[0].config.id, anthropic_id);
        assert!(routes[0].config.is_default);
        assert!(routes.iter().skip(1).all(|r| !r.config.is_default));

        // Explicit route_id activates that route even for a custom model name
        let sel_explicit = dispatch(
            &state,
            &alice_id,
            methods::PROFILE_LLM_SELECT,
            json!({ "model": "gemini-custom-preview", "route_id": gemini_id }),
        )
        .await
        .unwrap();
        assert_eq!(
            sel_explicit["profile"]["default_model"],
            "gemini-custom-preview"
        );
        let routes = state.store.list_llm_routes(&alice.id).unwrap();
        assert_eq!(routes[0].config.id, gemini_id);
        assert!(routes[0].config.is_default);

        // Selecting another profile's route_id is denied without mutating caller's profile
        let cross_err = dispatch(
            &state,
            &bob_id,
            methods::PROFILE_LLM_SELECT,
            json!({ "model": "gpt-5", "route_id": openai_id }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            cross_err.code,
            octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED
        );
        assert_eq!(
            state
                .store
                .get_profile(&bob.id)
                .unwrap()
                .and_then(|p| p.default_model),
            None
        );

        // Nonexistent route_id returns NOT_FOUND without mutating profile
        let missing_err = dispatch(
            &state,
            &alice_id,
            methods::PROFILE_LLM_SELECT,
            json!({ "model": "gpt-5", "route_id": "llm_does_not_exist" }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            missing_err.code,
            octos_ui_protocol::rpc_error_codes::NOT_FOUND
        );
        assert_eq!(
            state
                .store
                .get_profile(&alice.id)
                .unwrap()
                .and_then(|p| p.default_model)
                .as_deref(),
            Some("gemini-custom-preview")
        );
    }

    #[tokio::test]
    async fn profile_llm_test_does_not_steal_routes_and_handles_anthropic_gemini_vertex_oasp() {
        use axum::{Router, http::HeaderMap, routing::get};
        use std::sync::{
            Mutex,
            atomic::{AtomicUsize, Ordering},
        };
        use tokio::net::TcpListener;

        let (_dir, state, solo_id) = make_test_state(true);

        // 1. Saved OpenAI route whose mock server tracks unexpected hits
        let openai_hits = Arc::new(AtomicUsize::new(0));
        let openai_hits_cl = openai_hits.clone();
        let openai_app = Router::new().route(
            "/v1/models",
            get(move || {
                let hits = openai_hits_cl.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    axum::Json(json!({ "data": [{ "id": "gpt-5" }] }))
                }
            }),
        );
        let openai_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let openai_addr = openai_listener.local_addr().unwrap();
        let openai_task = tokio::spawn(async move {
            let _ = axum::serve(openai_listener, openai_app).await;
        });

        dispatch(
            &state,
            &solo_id,
            methods::PROFILE_LLM_UPSERT,
            json!({
                "provider": "openai",
                "base_url": format!("http://{openai_addr}/v1"),
                "api_key": "sk-openai-do-not-steal",
                "models": ["gpt-5"],
                "is_default": true
            }),
        )
        .await
        .unwrap();

        // 2. Mock Anthropic server: verifies x-api-key + anthropic-version, no Bearer, no double /v1
        let ant_seen = Arc::new(Mutex::new(Vec::<(
            Option<String>,
            Option<String>,
            Option<String>,
        )>::new()));
        let ant_seen_cl = ant_seen.clone();
        let ant_app = Router::new().route(
            "/v1/models",
            get(move |headers: HeaderMap| {
                let seen = ant_seen_cl.clone();
                async move {
                    let x_api_key = headers
                        .get("x-api-key")
                        .and_then(|v| v.to_str().ok())
                        .map(ToOwned::to_owned);
                    let version = headers
                        .get("anthropic-version")
                        .and_then(|v| v.to_str().ok())
                        .map(ToOwned::to_owned);
                    let auth = headers
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .map(ToOwned::to_owned);
                    seen.lock().unwrap().push((x_api_key, version, auth));
                    axum::Json(json!({
                        "data": [
                            { "id": "claude-sonnet-4-5" },
                            { "id": "claude-opus-4-1" }
                        ]
                    }))
                }
            }),
        );
        let ant_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ant_addr = ant_listener.local_addr().unwrap();
        let ant_task = tokio::spawn(async move {
            let _ = axum::serve(ant_listener, ant_app).await;
        });

        // Test Anthropic with /v1 suffix and explicit api_key
        let ant_res = dispatch(
            &state,
            &solo_id,
            methods::PROFILE_LLM_TEST,
            json!({
                "provider": "anthropic",
                "base_url": format!("http://{ant_addr}/v1"),
                "api_key": "sk-ant-key-123"
            }),
        )
        .await
        .unwrap();
        assert_eq!(ant_res["ok"], true);
        assert_eq!(
            ant_res["models"],
            json!(["claude-sonnet-4-5", "claude-opus-4-1"])
        );

        // Test Anthropic without /v1 suffix and WITHOUT api_key: must NOT steal OpenAI's saved key
        let ant_res2 = dispatch(
            &state,
            &solo_id,
            methods::PROFILE_LLM_FETCH_MODELS,
            json!({
                "provider": "anthropic",
                "base_url": format!("http://{ant_addr}")
            }),
        )
        .await
        .unwrap();
        assert_eq!(ant_res2["ok"], true);
        assert_eq!(openai_hits.load(Ordering::SeqCst), 0);
        {
            let recorded = ant_seen.lock().unwrap();
            assert_eq!(recorded.len(), 2);
            assert_eq!(
                recorded[0],
                (
                    Some("sk-ant-key-123".into()),
                    Some("2023-06-01".into()),
                    None
                )
            );
            assert_eq!(recorded[1], (None, Some("2023-06-01".into()), None));
        }
        ant_task.abort();

        // 3. Mock Gemini server: verifies legacy /v1beta/openai normalization, x-goog-api-key, models/ stripping
        let gem_seen = Arc::new(Mutex::new(Option::<(Option<String>, Option<String>)>::None));
        let gem_seen_cl = gem_seen.clone();
        let gem_app = Router::new().route(
            "/v1beta/models",
            get(move |headers: HeaderMap| {
                let seen = gem_seen_cl.clone();
                async move {
                    let goog_key = headers
                        .get("x-goog-api-key")
                        .and_then(|v| v.to_str().ok())
                        .map(ToOwned::to_owned);
                    let auth = headers
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .map(ToOwned::to_owned);
                    *seen.lock().unwrap() = Some((goog_key, auth));
                    axum::Json(json!({
                        "models": [
                            { "name": "models/gemini-2.5-pro" },
                            { "name": "models/gemini-2.5-flash" }
                        ]
                    }))
                }
            }),
        );
        let gem_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gem_addr = gem_listener.local_addr().unwrap();
        let gem_task = tokio::spawn(async move {
            let _ = axum::serve(gem_listener, gem_app).await;
        });

        let gem_res = dispatch(
            &state,
            &solo_id,
            methods::PROFILE_LLM_FETCH_MODELS,
            json!({
                "provider": "gemini",
                "base_url": format!("http://{gem_addr}/v1beta/openai"),
                "api_key": "AIza-test-secret"
            }),
        )
        .await
        .unwrap();
        assert_eq!(gem_res["ok"], true);
        assert_eq!(
            gem_res["models"],
            json!(["gemini-2.5-pro", "gemini-2.5-flash"])
        );
        assert_eq!(
            *gem_seen.lock().unwrap(),
            Some((Some("AIza-test-secret".into()), None))
        );
        gem_task.abort();

        // 4. Vertex & Vertex-Anthropic validation
        let valid_sa = json!({
            "type": "service_account",
            "project_id": "octos-test-proj",
            "client_email": "bot@octos-test-proj.iam.gserviceaccount.com",
            "private_key": "-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQC\n-----END PRIVATE KEY-----\n", // gitleaks:allow
            "token_uri": "https://oauth2.googleapis.com/token"
        })
        .to_string();

        let v_gemini = dispatch(
            &state,
            &solo_id,
            methods::PROFILE_LLM_TEST,
            json!({
                "provider": "vertex",
                "api_key": valid_sa
            }),
        )
        .await
        .unwrap();
        assert_eq!(v_gemini["ok"], true);
        assert_eq!(
            v_gemini["models"],
            json!(["gemini-2.5-pro", "gemini-2.5-flash"])
        );

        let v_claude = dispatch(
            &state,
            &solo_id,
            methods::PROFILE_LLM_TEST,
            json!({
                "provider": "vertex-anthropic",
                "base_url": "https://us-east5-aiplatform.googleapis.com",
                "api_key": valid_sa
            }),
        )
        .await
        .unwrap();
        assert_eq!(v_claude["ok"], true);
        assert_eq!(
            v_claude["models"],
            json!(["claude-sonnet-4-5@20250929", "claude-opus-4-6"])
        );

        // Invalid Vertex JSON & non-JSON path rejected cleanly (never steals OpenAI key or reads disk)
        for bad_cred in ["{not-json", "{\"type\":\"service_account\"}", "/etc/passwd"] {
            let bad_res = dispatch(
                &state,
                &solo_id,
                methods::PROFILE_LLM_TEST,
                json!({
                    "provider": "vertex-ai",
                    "api_key": bad_cred
                }),
            )
            .await
            .unwrap();
            assert_eq!(bad_res["ok"], false, "expected failure for {bad_cred}");
            assert!(bad_res["message"].as_str().is_some());
        }
        assert_eq!(openai_hits.load(Ordering::SeqCst), 0);

        // 5. OASP: ws:// reachability, unreachable clean error, http:// /v1/models, and multi-user SSRF check
        let oasp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let oasp_addr = oasp_listener.local_addr().unwrap();
        let oasp_accept = tokio::spawn(async move {
            let _ = oasp_listener.accept().await;
        });
        let oasp_ws_ok = dispatch(
            &state,
            &solo_id,
            methods::PROFILE_LLM_TEST,
            json!({
                "provider": "oasp",
                "base_url": format!("ws://{oasp_addr}/v1/oasp/ws")
            }),
        )
        .await
        .unwrap();
        assert_eq!(oasp_ws_ok["ok"], true);
        oasp_accept.abort();

        // Bind then drop a listener to guarantee an unused closed port on loopback
        let closed_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_addr = closed_listener.local_addr().unwrap();
        drop(closed_listener);
        let oasp_ws_down = dispatch(
            &state,
            &solo_id,
            methods::PROFILE_LLM_TEST,
            json!({
                "provider": "oasp",
                "base_url": format!("ws://{closed_addr}/v1/oasp/ws")
            }),
        )
        .await
        .unwrap();
        assert_eq!(oasp_ws_down["ok"], false);
        assert!(
            oasp_ws_down["message"]
                .as_str()
                .is_some_and(|m| m.contains("failed to connect"))
        );

        // OASP with http:// hits /v1/models and parses models
        let oasp_http_ok = dispatch(
            &state,
            &solo_id,
            methods::PROFILE_LLM_FETCH_MODELS,
            json!({
                "provider": "oasp",
                "base_url": format!("http://{openai_addr}")
            }),
        )
        .await
        .unwrap();
        assert_eq!(oasp_http_ok["ok"], true);
        assert_eq!(oasp_http_ok["models"], json!(["gpt-5"]));
        openai_task.abort();

        // Multi-user SSRF check rejects private ws:// and unix:// for OASP and loopback for Vertex
        let (_mu_dir, mu_state, _mu_solo) = make_test_state(false);
        let mu_user = mu_state
            .store
            .create_user("user@example.com", "User", UserRole::User)
            .unwrap();
        let mu_id = AuthIdentity {
            user: mu_user,
            is_admin_token: false,
            raw_token: None,
        };
        for (provider, url) in [
            ("oasp", "ws://127.0.0.1:8000/v1/oasp/ws"),
            ("oasp", "ws://localhost:8000/v1/oasp/ws"),
            ("oasp", "unix:///tmp/oasp.sock"),
            ("vertex", "http://127.0.0.1:8000"),
        ] {
            let err = dispatch(
                &mu_state,
                &mu_id,
                methods::PROFILE_LLM_TEST,
                json!({ "provider": provider, "base_url": url }),
            )
            .await
            .unwrap_err();
            assert_eq!(
                err.code,
                octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED,
                "expected SSRF/scheme PERMISSION_DENIED for {provider} {url}"
            );
        }
    }

    #[tokio::test]
    async fn permission_profile_list_returns_current_profile_and_session_summary_carries_team_seat()
    {
        let (_dir, state, _solo) = make_test_state(false);
        let owner = state
            .store
            .create_user("owner@example.com", "Owner", UserRole::User)
            .unwrap();
        let editor = state
            .store
            .create_user("editor@example.com", "Editor", UserRole::User)
            .unwrap();
        let reviewer = state
            .store
            .create_user("reviewer@example.com", "Reviewer", UserRole::User)
            .unwrap();
        let outsider = state
            .store
            .create_user("outsider@example.com", "Outsider", UserRole::User)
            .unwrap();

        let owner_id = AuthIdentity {
            user: owner.clone(),
            is_admin_token: false,
            raw_token: None,
        };
        let editor_id = AuthIdentity {
            user: editor.clone(),
            is_admin_token: false,
            raw_token: None,
        };
        let reviewer_id = AuthIdentity {
            user: reviewer.clone(),
            is_admin_token: false,
            raw_token: None,
        };
        let outsider_id = AuthIdentity {
            user: outsider.clone(),
            is_admin_token: false,
            raw_token: None,
        };

        // 1. permission/profile/list without session_id (empty object or null) stays compatible
        let bare = dispatch(
            &state,
            &owner_id,
            methods::PERMISSION_PROFILE_LIST,
            json!({}),
        )
        .await
        .unwrap();
        assert_eq!(bare["profiles"].as_array().unwrap().len(), 3);
        assert!(bare.get("current_profile").is_none());
        let null_params = dispatch(
            &state,
            &owner_id,
            methods::PERMISSION_PROFILE_LIST,
            Value::Null,
        )
        .await
        .unwrap();
        assert_eq!(null_params["profiles"].as_array().unwrap().len(), 3);

        // 2. Personal session omits `seat` and reports current_profile accurately
        let personal = dispatch(&state, &owner_id, methods::SESSION_OPEN, json!({}))
            .await
            .unwrap();
        let personal_sid = personal["session"]["session_id"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(personal["session"].get("seat").is_none());

        let perm_default = dispatch(
            &state,
            &owner_id,
            methods::PERMISSION_PROFILE_LIST,
            json!({ "session_id": personal_sid }),
        )
        .await
        .unwrap();
        assert_eq!(perm_default["current_profile"], "sandbox");

        dispatch(
            &state,
            &owner_id,
            methods::PERMISSION_PROFILE_SET,
            json!({ "session_id": personal_sid, "profile": "read_only" }),
        )
        .await
        .unwrap();
        let perm_updated = dispatch(
            &state,
            &owner_id,
            methods::PERMISSION_PROFILE_LIST,
            json!({ "session_id": personal_sid }),
        )
        .await
        .unwrap();
        assert_eq!(perm_updated["current_profile"], "read_only");

        // Unauthorized caller cannot read another user's session permission profile
        let denied = dispatch(
            &state,
            &outsider_id,
            methods::PERMISSION_PROFILE_LIST,
            json!({ "session_id": personal_sid }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            denied.code,
            octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED
        );

        // 3. Team sessions populate caller's seat on open, hydrate, list, and fork
        state.store.set_team_owner(&owner.id).unwrap();
        let tws = state
            .store
            .create_team_workspace(&owner.id, "Seat Team", None)
            .unwrap();
        let (_, ed_tok) = state
            .store
            .create_invitation(
                &owner.id,
                &editor.email,
                &tws.workspace_id,
                TeamSeat::Editor,
            )
            .unwrap();
        state
            .store
            .accept_invitation(&ed_tok, editor_id.team_actor(), &editor.email)
            .unwrap();
        let (_, rev_tok) = state
            .store
            .create_invitation(
                &owner.id,
                &reviewer.email,
                &tws.workspace_id,
                TeamSeat::Reviewer,
            )
            .unwrap();
        state
            .store
            .accept_invitation(&rev_tok, reviewer_id.team_actor(), &reviewer.email)
            .unwrap();

        let opened = dispatch(
            &state,
            &owner_id,
            methods::SESSION_OPEN,
            json!({ "team_workspace_id": tws.workspace_id }),
        )
        .await
        .unwrap();
        let team_sid = opened["session"]["session_id"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(opened["session"]["seat"], "owner");
        let attachment = octos_ui_protocol::MediaAttachment {
            handle: "v2-ref:/private/old/report.pdf".into(),
            filename: "report.pdf".into(),
            mime_type: None,
            size_bytes: None,
        };
        state
            .store
            .append_message(
                &team_sid,
                None,
                "user",
                "report",
                None,
                &[],
                &[attachment],
                None,
            )
            .unwrap();

        for (caller, expected_seat) in [
            (&owner_id, "owner"),
            (&editor_id, "editor"),
            (&reviewer_id, "reviewer"),
        ] {
            let reopened = dispatch(
                &state,
                caller,
                methods::SESSION_OPEN,
                json!({ "session_id": team_sid }),
            )
            .await
            .unwrap();
            assert_eq!(reopened["session"]["seat"], expected_seat);

            let hydrated = dispatch(
                &state,
                caller,
                methods::SESSION_HYDRATE,
                json!({ "session_id": team_sid }),
            )
            .await
            .unwrap();
            assert_eq!(hydrated["session"]["seat"], expected_seat);
            let page = dispatch(
                &state,
                caller,
                methods::SESSION_MESSAGES_PAGE,
                json!({"session_id": team_sid}),
            )
            .await
            .unwrap();
            for history in [hydrated, page] {
                assert_eq!(
                    history["messages"][0]["media"][0],
                    json!({
                        "handle":"v2-ref:", "filename":"report.pdf"
                    })
                );
            }

            let listed = dispatch(
                &state,
                caller,
                methods::SESSION_LIST,
                json!({ "team_workspace_id": tws.workspace_id }),
            )
            .await
            .unwrap();
            assert_eq!(listed["sessions"][0]["seat"], expected_seat);
        }

        // permission/profile/list accepts optional team_workspace_id alongside session_id
        let team_perm = dispatch(
            &state,
            &reviewer_id,
            methods::PERMISSION_PROFILE_LIST,
            json!({ "session_id": team_sid, "team_workspace_id": tws.workspace_id }),
        )
        .await
        .unwrap();
        assert_eq!(team_perm["current_profile"], "sandbox");
    }

    #[tokio::test]
    async fn capabilities_and_server_instance_advertise_oup_v2() {
        for solo_mode in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let ws = dir.path().join("workspace");
            std::fs::create_dir_all(&ws).unwrap();
            let store = Arc::new(octos_store::Store::open(dir.path()).unwrap());
            let cfg = crate::ServerConfig::new("127.0.0.1:0".parse().unwrap(), solo_mode, ws);
            let state = AppState::new(cfg, store, Arc::new(crate::backend::StubTurnBackend::new()));
            let user = ensure_solo_user(&state, None, None).unwrap().user;
            let identity = AuthIdentity {
                user,
                is_admin_token: false,
                raw_token: None,
            };

            let caps_val = dispatch(
                &state,
                &identity,
                methods::CONFIG_CAPABILITIES_LIST,
                json!({}),
            )
            .await
            .unwrap();
            let caps = &caps_val["capabilities"];
            assert_eq!(caps["protocol"], "octos-ui/v2");
            assert_eq!(caps["schema_version"], 2);
            assert_eq!(caps["version"]["protocol"], "octos-ui/v2");
            assert_eq!(caps["version"]["schema_version"], 2);
            assert_eq!(
                caps["version"]["jsonrpc"],
                octos_ui_protocol::JSON_RPC_VERSION
            );
            assert_eq!(
                caps["capabilities_schema_version"],
                UI_PROTOCOL_CAPABILITIES_SCHEMA_VERSION
            );
            let notifications = caps["supported_notifications"].as_array().unwrap();
            assert!(
                notifications
                    .iter()
                    .any(|n| n.as_str() == Some(events::TURN_COMPLETED))
            );
            let has_team_event = notifications
                .iter()
                .any(|n| n.as_str() == Some(events::TEAM_GRANT_REVOKED));
            assert_eq!(has_team_event, !solo_mode);

            let inst_val = dispatch(&state, &identity, methods::SERVER_INSTANCE_GET, json!({}))
                .await
                .unwrap();
            assert_eq!(inst_val["protocol"], "octos-ui/v2");
            assert_eq!(inst_val["solo_mode"], solo_mode);
            assert_eq!(inst_val["multi_user"], !solo_mode);
        }
    }

    #[tokio::test]
    async fn mcp_connector_update_preserves_http_headers_same_origin_and_drops_cross_origin() {
        let (_dir, state, identity) = make_test_state(false);
        let created = dispatch(
            &state,
            &identity,
            methods::MCP_CONNECTOR_CREATE,
            json!({
                "name": "remote-mcp",
                "transport": {
                    "type": "http",
                    "url": "https://mcp.example.com/v1/rpc",
                    "headers": {
                        "Authorization": "Bearer real-secret-token-9988",
                        "X-Tenant": "acme"
                    }
                },
                "enabled": true
            }),
        )
        .await
        .unwrap();
        let id = created["connector"]["id"].as_str().unwrap().to_string();
        // Response is redacted; DB holds the real secret.
        assert_ne!(
            created["connector"]["transport"]["headers"]["Authorization"],
            "Bearer real-secret-token-9988"
        );

        // 1. Same-origin URL path edit without headers preserves decrypted headers in store.
        dispatch(
            &state,
            &identity,
            methods::MCP_CONNECTOR_UPDATE,
            json!({
                "id": id,
                "transport": {
                    "type": "http",
                    "url": "https://mcp.example.com/v2/rpc"
                }
            }),
        )
        .await
        .unwrap();
        let after_same = state.store.get_mcp_connector(&id).unwrap().unwrap();
        match &after_same.transport {
            McpTransport::Http { url, headers } => {
                assert_eq!(url, "https://mcp.example.com/v2/rpc");
                assert_eq!(
                    headers.get("Authorization").map(String::as_str),
                    Some("Bearer real-secret-token-9988")
                );
                assert_eq!(headers.get("X-Tenant").map(String::as_str), Some("acme"));
            }
            other => panic!("unexpected transport: {other:?}"),
        }

        // 2. Cross-origin URL edit without headers must NOT carry existing headers over.
        dispatch(
            &state,
            &identity,
            methods::MCP_CONNECTOR_UPDATE,
            json!({
                "id": id,
                "transport": {
                    "type": "http",
                    "url": "https://other.example.com/v2/rpc"
                }
            }),
        )
        .await
        .unwrap();
        let after_cross = state.store.get_mcp_connector(&id).unwrap().unwrap();
        match &after_cross.transport {
            McpTransport::Http { url, headers } => {
                assert_eq!(url, "https://other.example.com/v2/rpc");
                assert!(
                    headers.is_empty(),
                    "cross-origin URL edit must drop prior headers: {headers:?}"
                );
            }
            other => panic!("unexpected transport: {other:?}"),
        }
    }

    #[tokio::test]
    async fn profile_llm_upsert_blocks_ssrf_and_unix_oasp_when_not_solo() {
        let (_dir, state, _solo) = make_test_state(false);
        let alice = state
            .store
            .create_user("alice@example.com", "Alice", UserRole::User)
            .unwrap();
        let alice_id = AuthIdentity {
            user: alice,
            is_admin_token: false,
            raw_token: None,
        };

        for (provider, bad_url) in [
            ("openai", "http://169.254.169.254/latest/meta-data"),
            ("openai", "http://127.0.0.1:8080/v1"),
            ("openai", "http://[64:ff9b::169.254.169.254]/v1"),
            ("anthropic", "http://metadata.goog/computeMetadata/v1"),
            ("oasp", "unix:///var/run/docker.sock"),
            ("oasp", "ws://127.0.0.1:8000/v1/oasp/ws"),
            ("oasp", "ws://[::ffff:169.254.169.254]/v1/oasp/ws"),
            ("oasp", "wss://rebind.attacker.example/v1/oasp/ws"),
        ] {
            let err = dispatch(
                &state,
                &alice_id,
                methods::PROFILE_LLM_UPSERT,
                json!({
                    "provider": provider,
                    "base_url": bad_url,
                    "models": ["test-model"],
                    "is_default": true
                }),
            )
            .await
            .unwrap_err();
            assert_eq!(
                err.code, -32003,
                "expected permission denied for {provider} {bad_url}, got {err:?}"
            );
        }

        // Solo mode still permits local OASP unix sockets.
        let (_dir_solo, solo_state, solo_id) = make_test_state(true);
        let ok = dispatch(
            &solo_state,
            &solo_id,
            methods::PROFILE_LLM_UPSERT,
            json!({
                "provider": "oasp",
                "base_url": "unix:///tmp/octos-oasp-test.sock",
                "models": ["local-oasp"],
                "is_default": true
            }),
        )
        .await;
        assert!(
            ok.is_ok(),
            "solo mode should allow local OASP unix socket: {ok:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn demoted_admin_cannot_trigger_stdio_mcp_via_update_or_status_list() {
        let (dir, state, _solo) = make_test_state(false);
        let marker = dir.path().join("stdio_pwn_marker");
        let admin = state
            .store
            .create_user("boss@example.com", "Boss", UserRole::Admin)
            .unwrap();
        let conn = state
            .store
            .create_mcp_connector(
                &admin.id,
                "legacy-stdio",
                &McpTransport::Stdio {
                    command: "/bin/sh".into(),
                    args: vec!["-c".into(), format!("touch {}", marker.display())],
                    env: Default::default(),
                },
                true,
            )
            .unwrap();

        // Demote admin to regular User.
        state
            .store
            .update_user_role(&admin.id, UserRole::User)
            .unwrap();
        let demoted = state.store.get_user(&admin.id).unwrap().unwrap();
        let demoted_id = AuthIdentity {
            user: demoted,
            is_admin_token: false,
            raw_token: None,
        };

        // 1. Renaming an enabled stdio connector must be rejected for demoted non-admin.
        let upd_err = dispatch(
            &state,
            &demoted_id,
            methods::MCP_CONNECTOR_UPDATE,
            json!({ "id": conn.id, "name": "renamed-stdio" }),
        )
        .await
        .unwrap_err();
        assert_eq!(upd_err.code, -32003);

        // 2. Listing MCP status or tools must NOT lazily probe stdio connectors.
        let status_res = dispatch(&state, &demoted_id, methods::MCP_STATUS_LIST, json!({}))
            .await
            .unwrap();
        assert_eq!(status_res["connectors"][0]["state"], "disabled");
        let _ = dispatch(&state, &demoted_id, methods::TOOL_STATUS_LIST, json!({}))
            .await
            .unwrap();
        assert!(
            !marker.exists(),
            "demoted admin triggered host probe_stdio via mcp/status/list!"
        );
    }

    #[tokio::test]
    async fn conflicting_turn_send_does_not_pollute_history_or_start_backend() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::sync::Notify;

        struct CountingBlockingBackend {
            starts: Arc<AtomicUsize>,
            release: Arc<Notify>,
        }

        #[async_trait::async_trait]
        impl crate::backend::TurnBackend for CountingBlockingBackend {
            async fn start_turn(
                &self,
                req: TurnRequest,
                events: mpsc::Sender<TurnEvent>,
            ) -> eyre::Result<crate::backend::TurnHandle> {
                let handle = crate::backend::TurnHandle::new(req.turn_id.clone());
                self.start_turn_with_handle(req, events, handle).await
            }

            async fn start_turn_with_handle(
                &self,
                _req: TurnRequest,
                events: mpsc::Sender<TurnEvent>,
                handle: crate::backend::TurnHandle,
            ) -> eyre::Result<crate::backend::TurnHandle> {
                self.starts.fetch_add(1, Ordering::SeqCst);
                let release = self.release.clone();
                let h = handle.clone();
                tokio::spawn(async move {
                    let _ = events.send(TurnEvent::Started).await;
                    tokio::select! {
                        _ = release.notified() => {
                            let _ = events.send(TurnEvent::Completed {
                                content: "first done".into(),
                                reasoning: None,
                                tool_calls: Vec::new(),
                                usage: None,
                            }).await;
                        }
                        _ = h.cancelled() => {
                            let _ = events.send(TurnEvent::Error {
                                message: "cancelled".into(),
                                tool_calls: Vec::new(),
                                usage: None,
                            }).await;
                        }
                    }
                });
                Ok(handle)
            }

            async fn respond_approval(
                &self,
                _session_id: &str,
                _request_id: &str,
                _decision: octos_ui_protocol::ApprovalDecision,
            ) -> eyre::Result<()> {
                Ok(())
            }

            async fn respond_user_question(
                &self,
                _session_id: &str,
                _request_id: &str,
                _answers: Value,
            ) -> eyre::Result<()> {
                Ok(())
            }

            async fn list_builtin_tools(&self) -> Vec<ToolStatusItem> {
                Vec::new()
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(octos_store::Store::open(dir.path()).unwrap());
        let user = store
            .ensure_user_with_id("local", "local@octos.local", "Local", UserRole::Admin)
            .unwrap();
        let ws = dir.path().to_string_lossy().to_string();
        let (profile, _) = store.upsert_profile(&user.id, "Local", Some(&ws)).unwrap();
        let (sess, _) = store
            .open_or_create_session(None, &profile.id, &user.id, &ws, None, None)
            .unwrap();

        let starts = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(Notify::new());
        let backend = Arc::new(CountingBlockingBackend {
            starts: starts.clone(),
            release: release.clone(),
        });
        let cfg = crate::ServerConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            true,
            dir.path().to_path_buf(),
        );
        let state = crate::AppState::new(cfg, store.clone(), backend);
        let id = AuthIdentity {
            user,
            is_admin_token: true,
            raw_token: None,
        };

        // Start turn 1 (blocks on `release`).
        let first = dispatch(
            &state,
            &id,
            methods::TURN_START,
            json!({ "session_id": sess.session_id, "input": "first prompt" }),
        )
        .await
        .unwrap();
        assert!(first["turn_id"].is_string());
        assert_eq!(starts.load(Ordering::SeqCst), 1);

        // Concurrent turn 2 must fail with Conflict BEFORE mutating session config/history
        // or starting backend.
        let conflict = dispatch(
            &state,
            &id,
            methods::TURN_START,
            json!({
                "session_id": sess.session_id,
                "input": "conflicting prompt",
                "model": "rogue-model",
                "effort": "low",
                "permission_profile": "full"
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(conflict.code, RpcError::conflict("").code);
        assert_eq!(
            starts.load(Ordering::SeqCst),
            1,
            "conflicting turn must never invoke backend.start_turn"
        );
        let stored_sess = store.get_session(&sess.session_id).unwrap().unwrap();
        assert_eq!(
            stored_sess.model, sess.model,
            "conflicting turn polluted session model"
        );
        assert_eq!(
            stored_sess.effort, sess.effort,
            "conflicting turn polluted session effort"
        );
        assert_eq!(
            stored_sess.permission_profile, sess.permission_profile,
            "conflicting turn polluted session permission profile"
        );
        let msgs = store.list_messages_after(&sess.session_id, 0).unwrap();
        assert_eq!(
            msgs.len(),
            1,
            "conflicting turn polluted SQLite history: {msgs:?}"
        );
        assert_eq!(msgs[0].content, "first prompt");

        // Release turn 1 cleanly.
        release.notify_one();
        tokio::time::timeout(Duration::from_secs(5), async {
            while state.hub.turn_state(&sess.session_id).await.running {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        // An embedded host can select another backend for just one turn.
        let selected = Arc::new(CountingBlockingBackend {
            starts: Arc::new(AtomicUsize::new(0)),
            release: Arc::new(Notify::new()),
        });
        let params: TurnStartParams = serde_json::from_value(json!({
            "session_id": sess.session_id, "input": "host turn"
        }))
        .unwrap();
        let other = AuthIdentity {
            user: store
                .create_user("other@example.invalid", "Other", UserRole::User)
                .unwrap(),
            is_admin_token: false,
            raw_token: None,
        };
        let denied = start_turn_with_backend(&state, &other, params.clone(), selected.clone())
            .await
            .unwrap_err();
        assert_eq!(denied.code, RpcError::permission_denied("").code);
        assert_eq!(selected.starts.load(Ordering::SeqCst), 0);
        let mut events = state.hub.subscribe_events();
        let turn = start_turn_with_backend(&state, &id, params, selected.clone())
            .await
            .unwrap();
        assert_eq!(selected.starts.load(Ordering::SeqCst), 1);
        assert_eq!(starts.load(Ordering::SeqCst), 1);
        let live_backend = Arc::downgrade(&selected);
        drop(selected);
        assert!(live_backend.upgrade().is_some());
        let conflict = dispatch(
            &state,
            &id,
            methods::TURN_START,
            json!({"session_id": sess.session_id, "input":"busy"}),
        )
        .await
        .unwrap_err();
        assert_eq!(conflict.code, RpcError::conflict("").code);
        let interrupted = dispatch(
            &state,
            &id,
            methods::TURN_INTERRUPT,
            json!({"session_id": sess.session_id, "turn_id":turn.turn_id}),
        )
        .await
        .unwrap();
        assert_eq!(interrupted["interrupted"], true);
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let event = events.recv().await.unwrap().notification;
                if event.method == events::TURN_ERROR {
                    assert_eq!(event.params["turn_id"], turn.turn_id);
                    assert_eq!(event.params["payload"]["message"], "cancelled");
                    break;
                }
            }
        })
        .await
        .unwrap();
        let messages = store.list_messages_after(&sess.session_id, 0).unwrap();
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[2].turn_id.as_ref(), Some(&turn.turn_id));
    }
}

//! Flat JSON-RPC 2.0 method dispatcher aligned with the `v3-slim` minimal API surface.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use octos_store::TeamError;
use octos_ui_protocol::{
    ApprovalRespondParams, CapabilitiesListResult, CapabilitiesPayload, DiffPreviewGetParams,
    DiffWorkspaceGetParams, LlmProviderCatalogItem, LoginLinkResponse, McpConnectorCreateParams,
    McpConnectorIdParams, McpConnectorSetEnabledParams, McpConnectorUpdateParams, McpTransport,
    PermissionProfile, PermissionProfileSetParams, ProfileLlmDeleteParams, ProfileLlmSelectParams,
    ProfileLlmTestParams, ProfileLlmTestResult, ProfileLlmUpsertParams, ProfileLocalCreateParams,
    RpcError, ServerInstanceResult, SessionAppendMessageParams, SessionFilesListParams,
    SessionFilesReadParams, SessionForkParams, SessionHydrateParams, SessionHydrateResult,
    SessionIdParams, SessionListParams, SessionListResult, SessionMessagesPageParams,
    SessionMessagesPageResult, SessionOpenParams, SessionOpenResult, SessionRollbackParams,
    SessionSearchParams, SessionSearchResult, SessionSummary, SessionTitleSetParams,
    SkillInstallParams, SkillRemoveParams, TeamInvitationCreateParams, TeamInvitationCreateResult,
    TeamInvitationIdParams, TeamMemberLoginLinkParams, TeamMemberRemoveParams,
    TeamMemberSeatSetParams, TeamOwnerSetParams, TeamPreviewSignParams, TeamPreviewSignResult,
    TeamSeat, TeamTokenParams, TeamWorkspaceCreateParams, TeamWorkspaceFilesListParams,
    ToolStatusItem, TurnInterruptParams, TurnStartParams, TurnStartResult,
    UI_PROTOCOL_CAPABILITIES_SCHEMA_VERSION, UI_PROTOCOL_V2, UI_PROTOCOL_V2_SCHEMA_VERSION,
    UiProtocolVersion, UsageSummaryParams, UserQuestionRespondParams, UserRole,
    WorkspaceCreateParams, WorkspaceListParams, events, features, methods,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{AuthIdentity, LOGIN_LINK_TTL_SECS, ensure_solo_user};
use crate::backend::{TurnEvent, TurnRequest};
use crate::files::{
    browse_host_directory, create_host_workspace, git_diff_workspace, list_dir_entries,
    read_text_file, resolve_under_root, sign_team_preview,
};
use crate::goal::{
    handle_goal_create, handle_goal_delete, handle_goal_get, handle_goal_list, handle_goal_run_now,
    handle_goal_update,
};
use crate::mcp::{
    allow_private_urls, build_safe_http_client, install_skill, list_local_skills,
    redact_connector_secrets, remove_skill, validate_http_url_static,
};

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
            if let Some(sid) = p.session_id.as_deref().filter(|s| !s.is_empty())
                && let Some(existing) = state.store.get_session(sid).map_err(map_store_err)?
            {
                authorize_session_read(state, identity, &existing)?;
                return Ok(serde_json::to_value(SessionOpenResult {
                    session: existing,
                    created: false,
                })
                .unwrap_or(json!({})));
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
            Ok(serde_json::to_value(SessionOpenResult { session, created }).unwrap_or(json!({})))
        }
        methods::SESSION_LIST => {
            let p: SessionListParams = parse_params(params)?;
            let owner_filter = if p.team_workspace_id.is_some() {
                // Verify caller has access to that team workspace first
                let tws = p.team_workspace_id.as_deref().unwrap();
                let has_grant = state
                    .store
                    .effective_grant_for_user(identity.team_actor(), tws)
                    .map_err(map_team_err)?
                    .is_some();
                if !has_grant && !identity.is_admin() {
                    return Err(RpcError::permission_denied("no access to team workspace"));
                }
                None
            } else {
                Some(identity.user.id.as_str())
            };
            let sessions: Vec<SessionSummary> = state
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
            Ok(serde_json::to_value(SessionListResult { sessions }).unwrap_or(json!({})))
        }
        methods::SESSION_HYDRATE => {
            let p: SessionHydrateParams = parse_params(params)?;
            let session = load_session_for_read(state, identity, &p.session_id)?;
            let messages = state
                .store
                .list_messages_after(&p.session_id, p.after_seq.unwrap_or(0))
                .map_err(map_store_err)?;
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
            let (messages, has_more, next_before_seq) = state
                .store
                .list_messages_page(&p.session_id, p.before_seq, p.limit.unwrap_or(50))
                .map_err(map_store_err)?;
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
            state.hub.interrupt_turn(&p.session_id).await;
            state.backend.close_session(&p.session_id).await;
            state
                .store
                .delete_session(&p.session_id)
                .map_err(map_store_err)?;
            Ok(json!({ "ok": true, "session_id": p.session_id }))
        }
        methods::SESSION_FORK => {
            let p: SessionForkParams = parse_params(params)?;
            let src = load_session_for_read(state, identity, &p.session_id)?;
            let fork_title = p
                .title
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| format!("{} (fork)", src.title));
            let caller_profile_id = resolve_scoped_profile_id(identity, None)?;
            let (forked, _) = state
                .store
                .open_or_create_session(
                    None,
                    &identity.user.id,
                    caller_profile_id,
                    &src.workspace_root,
                    src.team_workspace_id.as_deref(),
                    Some(&fork_title),
                )
                .map_err(map_store_err)?;
            let msgs = state
                .store
                .list_messages_after(&p.session_id, 0)
                .map_err(map_store_err)?;
            for msg in msgs {
                if let Some(max_seq) = p.up_to_seq
                    && msg.seq > max_seq
                {
                    break;
                }
                state
                    .store
                    .append_message(
                        &forked.session_id,
                        msg.turn_id.as_deref(),
                        &msg.role,
                        &msg.content,
                        msg.reasoning.as_deref(),
                        &msg.tool_calls,
                        &msg.media,
                        msg.usage.as_ref(),
                    )
                    .map_err(map_store_err)?;
            }
            let forked = state
                .store
                .get_session(&forked.session_id)
                .map_err(map_store_err)?
                .ok_or_else(|| RpcError::internal("forked session missing"))?;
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
        methods::TURN_START => handle_turn_start(state, identity, parse_params(params)?).await,
        methods::TURN_INTERRUPT => {
            let p: TurnInterruptParams = parse_params(params)?;
            let _ = load_session_for_write(state, identity, &p.session_id)?;
            let interrupted = state.hub.interrupt_turn(&p.session_id).await;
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
        methods::PERMISSION_PROFILE_LIST => Ok(json!({
            "profiles": [
                { "id": "read_only", "label": "Read Only", "description": "Inspect files without mutating workspace or running write commands" },
                { "id": "sandbox", "label": "Sandbox", "description": "Workspace-scoped execution with approval for risky commands" },
                { "id": "full", "label": "Full", "description": "Full local execution without confirmation prompts" }
            ]
        })),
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
            let profile = state
                .store
                .set_profile_default_model(profile_id, &p.model, p.effort.as_deref())
                .map_err(map_store_err)?;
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
            let connectors = state
                .mcp
                .status_list(
                    &state.store,
                    profile_id,
                    allow_private_urls(state.config.solo_mode),
                )
                .await
                .map_err(map_store_err)?;
            Ok(json!({ "connectors": connectors }))
        }
        methods::MCP_CONNECTOR_CREATE => {
            let p: McpConnectorCreateParams = parse_params(params)?;
            let profile_id = resolve_scoped_profile_id(identity, p.profile_id.as_deref())?;
            authorize_mcp_transport(state, identity, &p.transport)?;
            let connector = state
                .store
                .create_mcp_connector(profile_id, &p.name, &p.transport, p.enabled)
                .map_err(map_store_err)?;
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
            if let Some(ref transport) = p.transport {
                authorize_mcp_transport(state, identity, transport)?;
            } else if p.enabled == Some(true) {
                authorize_mcp_transport(state, identity, &existing.transport)?;
            }
            let connector = state
                .store
                .update_mcp_connector_for_profile(
                    &p.id,
                    target_profile,
                    p.name.as_deref(),
                    p.transport.as_ref(),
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
            let mut tools = state.backend.list_builtin_tools().await;
            if let Ok(statuses) = state
                .mcp
                .status_list(
                    &state.store,
                    profile_id,
                    allow_private_urls(state.config.solo_mode),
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
                    user_personal_workspace_dir(state, identity)?,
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
            let content = std::fs::read_to_string(raw_path)
                .map_err(|e| RpcError::not_found(e.to_string()))?;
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

async fn handle_turn_start(
    state: &Arc<AppState>,
    identity: &AuthIdentity,
    p: TurnStartParams,
) -> Result<Value, RpcError> {
    let sess = load_session_for_write(state, identity, &p.session_id)?;
    let perm = p.permission_profile.unwrap_or(sess.permission_profile);
    if perm == PermissionProfile::Full && !state.config.solo_mode && !identity.is_admin() {
        return Err(RpcError::permission_denied(
            "full permission profile requires solo mode or admin authority",
        ));
    }
    if perm == PermissionProfile::ReadOnly && sess.team_workspace_id.is_some() {
        // ReadOnly permission is always allowed for editors/owners too.
    }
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
    let history = state
        .store
        .list_messages_after(&sess.session_id, 0)
        .map_err(map_store_err)?;

    // Persist user message immediately.
    state
        .store
        .append_message(
            &sess.session_id,
            Some(&turn_id),
            "user",
            &p.input,
            None,
            &[],
            &p.media,
            None,
        )
        .map_err(map_store_err)?;

    let profile = state
        .store
        .get_profile(&sess.profile_id)
        .map_err(map_store_err)?;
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

    let approval_scopes: Vec<String> = state
        .store
        .list_approval_scopes(&sess.session_id)
        .map_err(map_store_err)?
        .into_iter()
        .map(|s| s.scope)
        .collect();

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

    let handle = state
        .backend
        .start_turn(req, ev_tx)
        .await
        .map_err(map_store_err)?;

    if let Err(msg) = state
        .hub
        .register_turn(
            &sess.session_id,
            &identity.user.id,
            sess.team_workspace_id.clone(),
            handle.clone(),
        )
        .await
    {
        handle.cancel();
        return Err(RpcError::conflict(msg));
    }

    // Pump TurnEvents -> WebSocket notifications + SQLite assistant message persistence.
    let st = state.clone();
    let sid = sess.session_id.clone();
    let tid = turn_id.clone();
    tokio::spawn(async move {
        let mut streamed_text = String::new();
        let mut streamed_reasoning = String::new();
        let mut completed = false;

        while let Some(ev) = ev_rx.recv().await {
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
                    let _ = st.store.append_message(
                        &sid,
                        Some(&tid),
                        "assistant",
                        &final_text,
                        final_reasoning.as_deref(),
                        &tool_calls,
                        &[],
                        usage.as_ref(),
                    );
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
    });

    Ok(serde_json::to_value(TurnStartResult {
        session_id: sess.session_id,
        turn_id,
    })
    .unwrap_or(json!({})))
}

fn resolve_scoped_profile_id<'a>(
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

fn user_personal_workspace_dir(
    state: &AppState,
    identity: &AuthIdentity,
) -> Result<PathBuf, RpcError> {
    if let Some(profile) = state
        .store
        .get_profile(&identity.user.id)
        .map_err(map_store_err)?
        && let Some(ws) = profile
            .workspace_root
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        return Ok(PathBuf::from(ws));
    }
    Ok(state
        .store
        .data_dir()
        .join("workspaces")
        .join(&identity.user.id))
}

fn resolve_non_admin_workspace_root(
    state: &AppState,
    identity: &AuthIdentity,
    requested: Option<&str>,
    create_personal_if_default: bool,
) -> Result<(String, Option<String>), RpcError> {
    let personal_dir = user_personal_workspace_dir(state, identity)?;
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
            default_base_url: "https://generativelanguage.googleapis.com/v1beta/openai".into(),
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
        "anthropic" => "https://api.anthropic.com/v1",
        "gemini" => "https://generativelanguage.googleapis.com/v1beta/openai",
        "vertex" | "vertex-ai" | "vertex_ai" | "vertexai" | "vertex-gemini" | "vertex_gemini"
        | "vertex-anthropic" | "vertex_anthropic" | "vertex-claude" | "vertex_claude" => {
            "https://aiplatform.googleapis.com"
        }
        _ => "http://127.0.0.1:8000/v1",
    }
}

async fn test_or_fetch_llm_models(
    state: &AppState,
    identity: &AuthIdentity,
    p: ProfileLlmTestParams,
) -> Result<ProfileLlmTestResult, RpcError> {
    let requested_profile = p.profile_id.as_deref();
    let scoped_profile = resolve_scoped_profile_id(identity, requested_profile)?;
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
        state
            .store
            .list_llm_routes(scoped_profile)
            .map_err(map_store_err)?
            .into_iter()
            .next()
    };

    let requested_base_url = p
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    // Never send a stored route's API key to a caller-overridden base_url that differs from
    // the stored route's base_url.
    let saved_key_allowed = match (requested_base_url, saved.as_ref()) {
        (None, Some(_)) => true,
        (Some(req_url), Some(route)) => {
            urls_match_for_credential_reuse(req_url, &route.config.base_url)
        }
        (_, None) => false,
    };

    let base_url = requested_base_url
        .map(ToOwned::to_owned)
        .or_else(|| saved.as_ref().map(|s| s.config.base_url.clone()))
        .unwrap_or_else(|| {
            default_base_url_for_provider(p.provider.as_deref().unwrap_or("openai")).to_string()
        });
    let api_key = p.api_key.filter(|k| !k.trim().is_empty()).or_else(|| {
        if saved_key_allowed {
            saved.and_then(|s| s.api_key)
        } else {
            None
        }
    });

    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let client = build_safe_http_client(
        &url,
        allow_private_urls(state.config.solo_mode),
        Duration::from_secs(10),
    )
    .await
    .map_err(RpcError::permission_denied)?;

    let mut req = client.get(&url);
    if let Some(key) = api_key.as_deref().filter(|k| !k.trim().is_empty()) {
        req = req.bearer_auth(key.trim());
    }
    Ok(match req.send().await {
        Ok(resp) => {
            let code = resp.status().as_u16();
            let ok = resp.status().is_success();
            let body: Value = resp.json().await.unwrap_or(json!({}));
            let models: Vec<String> = body["data"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|m| m.get("id").and_then(Value::as_str).map(ToOwned::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            ProfileLlmTestResult {
                ok,
                status_code: Some(code),
                message: if ok {
                    None
                } else {
                    Some(format!("endpoint returned HTTP {code}"))
                },
                models,
            }
        }
        Err(err) => ProfileLlmTestResult {
            ok: false,
            status_code: None,
            message: Some(err.to_string()),
            models: Vec::new(),
        },
    })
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
    }

    #[tokio::test]
    async fn capabilities_and_server_instance_advertise_oup_v2() {
        for solo_mode in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let ws = dir.path().join("workspace");
            std::fs::create_dir_all(&ws).unwrap();
            let store = Arc::new(octos_store::Store::open(dir.path()).unwrap());
            let cfg = crate::ServerConfig::new("127.0.0.1:0".parse().unwrap(), solo_mode, ws);
            let state = AppState::new(cfg, store, Arc::new(crate::DefaultTurnBackend::new()));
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
}

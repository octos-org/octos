//! Runtime authority, revocation broadcast, and management/invitation OUP RPCs for team workspaces (N175).
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use chrono::{DateTime, Utc};
use eyre::Result;
use octos_store::team_audit::{TeamAuditInput, TeamAuditQuery};
use octos_store::team_auth::{EffectiveGrant, TeamAuthError, TeamSeat, TeamStore};
use octos_store::team_auth_ops::TeamActor;
use octos_ui_protocol::ui_protocol::{RpcError, RpcRequest, UiProtocolCapabilities};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::broadcast;

use super::AppState;
use super::router::AuthIdentity;
use crate::user_store::{User, UserRole};

pub const TEAM_FEATURE: &str = "team.workspaces.v1";
/// Conditional management writes: seat/set + member/remove accept the roster
/// revisions the client read and return `team_revision_conflict` on a race;
/// roster invitations carry `state` (pending/expired/revoked) and
/// `team/invitation/resend` re-issues a selected invitation.
pub const TEAM_CONDITIONAL_WRITES: &str = "team.conditional-writes.v1";
pub const TEAM_OWNERSHIP_TRANSFER_FEATURE: &str = "team.ownership-transfer.v1";
pub const TEAM_AUDIT_FEATURE: &str = "team.audit.v1";
pub const TEAM_GRANT_REVOKED: &str = "team/grant/revoked";
pub const TEAM_METHODS: &[&str] = &[
    "team/owner/set",
    "team/owner/transfer/create",
    "team/owner/transfer/get",
    "team/owner/transfer/accept",
    "team/owner/transfer/cancel",
    "team/audit/list",
    "team/workspace/create",
    "team/workspace/list",
    "team/invitation/create",
    "team/invitation/preview",
    "team/invitation/accept",
    "team/invitation/revoke",
    "team/invitation/resend",
    "team/roster/get",
    "team/member/seat/set",
    "team/member/remove",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TeamAction {
    Read,
    Preview,
    Download,
    Write,
    Run,
    Approve,
    Schedule,
}

impl TeamAction {
    pub fn requires_write(self) -> bool {
        matches!(
            self,
            Self::Write | Self::Run | Self::Approve | Self::Schedule
        )
    }

    pub fn audit_name(self) -> &'static str {
        match self {
            Self::Read => "workspace.read",
            Self::Preview => "workspace.preview",
            Self::Download => "workspace.download",
            Self::Write => "workspace.write",
            Self::Run => "workspace.run",
            Self::Approve => "workspace.approve",
            Self::Schedule => "workspace.schedule",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamRevocationEvent {
    pub membership_id: String,
    pub user_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_seat: Option<String>,
    pub member_revision: i64,
    pub grant_revision: i64,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct TeamFileToken {
    pub issuer_bearer: String,
    pub user_id: String,
    pub account_created_ms: i64,
    pub membership_id: String,
    pub member_revision: i64,
    pub workspace_id: String,
    pub grant_revision: i64,
    pub rel_path: String,
    pub expires_at: Instant,
    pub expires_at_utc: DateTime<Utc>,
}

pub struct TeamRuntime {
    store: TeamStore,
    revocations: broadcast::Sender<TeamRevocationEvent>,
    pub(crate) file_tokens: Mutex<HashMap<String, TeamFileToken>>,
}

fn env_team_enabled() -> bool {
    std::env::var("OCTOS_TEAM_WORKSPACES").is_ok_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

fn normalize_lexical(path: &Path) -> std::path::PathBuf {
    let mut out = std::path::PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

pub fn is_team_storage_path(data_dir: &Path, path: &Path) -> bool {
    let base = data_dir.join("team-workspaces");
    let canonical_base = std::fs::canonicalize(&base).unwrap_or_else(|_| normalize_lexical(&base));
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| normalize_lexical(path));
    canonical.starts_with(&canonical_base)
}

pub fn is_method(method: &str) -> bool {
    TEAM_METHODS.contains(&method)
        || super::team_scope::is_method(method)
        || super::team_spend::is_method(method)
}

pub fn available(
    state: &AppState,
    identity_present: bool,
    is_external: bool,
    session_ingress: bool,
    stdio_transport: bool,
) -> bool {
    state.team_workspaces.is_some()
        && !state.solo_login_enabled
        && state.host_managed.is_none()
        && !stdio_transport
        && !is_external
        && !session_ingress
        && identity_present
}

pub fn advertise(capabilities: &mut UiProtocolCapabilities) {
    for feature in [
        TEAM_FEATURE,
        TEAM_CONDITIONAL_WRITES,
        TEAM_OWNERSHIP_TRANSFER_FEATURE,
        TEAM_AUDIT_FEATURE,
        super::team_spend::TEAM_SPEND_FEATURE,
    ] {
        if !capabilities.supported_features.iter().any(|f| f == feature) {
            capabilities.supported_features.push(feature.to_owned());
        }
    }
    for method in TEAM_METHODS
        .iter()
        .chain(super::team_scope::TEAM_SCOPE_METHODS)
        .chain(super::team_spend::TEAM_SPEND_METHODS)
    {
        if !capabilities.supported_methods.iter().any(|m| m == method) {
            capabilities.supported_methods.push((*method).to_owned());
        }
    }
    if !capabilities
        .supported_notifications
        .iter()
        .any(|n| n == TEAM_GRANT_REVOKED)
    {
        capabilities
            .supported_notifications
            .push(TEAM_GRANT_REVOKED.to_owned());
    }
}

impl TeamRuntime {
    pub fn open_if_enabled(
        data_dir: &Path,
        tenant_id: &str,
        solo_login_enabled: bool,
        host_managed: bool,
        stdio: bool,
    ) -> Result<Option<Arc<Self>>> {
        if !env_team_enabled() || solo_login_enabled || host_managed || stdio {
            return Ok(None);
        }
        Self::open_for_dir(data_dir, tenant_id).map(Some)
    }

    pub fn open_for_dir(data_dir: &Path, tenant_id: &str) -> Result<Arc<Self>> {
        let store = TeamStore::open(&data_dir.join("team-workspaces"), tenant_id)?;
        let (revocations, _) = broadcast::channel(256);
        Ok(Arc::new(Self {
            store,
            revocations,
            file_tokens: Mutex::new(HashMap::new()),
        }))
    }

    pub fn store(&self) -> &TeamStore {
        &self.store
    }

    pub fn audit(&self, input: TeamAuditInput<'_>) {
        if let Err(error) = self.store.record_audit(input) {
            tracing::warn!(%error, action = input.action, "failed to record team audit entry");
        }
    }

    pub fn subscribe_revocations(&self) -> broadcast::Receiver<TeamRevocationEvent> {
        self.revocations.subscribe()
    }

    pub fn notify_revocation(&self, event: TeamRevocationEvent) {
        if let Ok(mut map) = self.file_tokens.lock() {
            map.retain(|_, v| {
                v.membership_id != event.membership_id
                    || event
                        .workspace_id
                        .as_deref()
                        .is_some_and(|ws| v.workspace_id != ws)
            });
        }
        let _ = self.revocations.send(event);
    }

    pub fn resolve_named_user(
        state: &AppState,
        identity: Option<&AuthIdentity>,
    ) -> Result<(User, i64), RpcError> {
        let Some(AuthIdentity::User {
            id,
            account_created_at: Some(created_at),
            ..
        }) = identity
        else {
            return Err(
                RpcError::permission_denied("verified named account required")
                    .with_data(json!({ "kind": "named_account_required" })),
            );
        };
        let store = state
            .user_store
            .as_ref()
            .ok_or_else(|| RpcError::internal_error("user store unavailable"))?;
        let Some(user) = store
            .get(id)
            .map_err(|_| RpcError::internal_error("failed to read user store"))?
        else {
            return Err(RpcError::permission_denied("account is no longer active")
                .with_data(json!({ "kind": "team_access_revoked" })));
        };
        let created_ms = created_at.timestamp_millis();
        if user.created_at.timestamp_millis() != created_ms {
            return Err(RpcError::permission_denied("account lifecycle mismatch")
                .with_data(json!({ "kind": "team_access_revoked" })));
        }
        Ok((user, created_ms))
    }

    pub fn authorize_workspace(
        &self,
        state: &AppState,
        identity: Option<&AuthIdentity>,
        workspace_id: &str,
        action: TeamAction,
    ) -> Result<EffectiveGrant, RpcError> {
        let (user, created_ms) = Self::resolve_named_user(state, identity)?;
        let Some(grant) = self
            .store
            .resolve_grant(&user.id, created_ms, workspace_id)
            .map_err(team_err_to_rpc)?
        else {
            self.audit(TeamAuditInput::denied(
                &user.id,
                None,
                Some(workspace_id),
                action.audit_name(),
                Some(workspace_id),
                "team_access_revoked",
            ));
            return Err(
                RpcError::permission_denied("no active team workspace grant")
                    .with_data(json!({ "kind": "team_access_revoked" })),
            );
        };
        if action.requires_write() && !grant.seat.can_write() {
            self.audit(TeamAuditInput::denied(
                &user.id,
                Some(&grant.membership_id),
                Some(workspace_id),
                action.audit_name(),
                Some(workspace_id),
                "team_seat_read_only",
            ));
            return Err(RpcError::permission_denied(
                "read-only reviewer seat cannot run, write, approve, or schedule",
            )
            .with_data(json!({ "kind": "team_seat_read_only", "seat": grant.seat.as_str() })));
        }
        if matches!(
            action,
            TeamAction::Run | TeamAction::Approve | TeamAction::Schedule
        ) {
            self.audit(TeamAuditInput::allowed(
                &user.id,
                Some(&grant.membership_id),
                Some(workspace_id),
                action.audit_name(),
                Some(workspace_id),
            ));
        }
        Ok(grant)
    }

    pub fn require_deployment_admin(
        state: &AppState,
        identity: Option<&AuthIdentity>,
    ) -> Result<(), RpcError> {
        match identity {
            Some(AuthIdentity::Admin) => Ok(()),
            Some(AuthIdentity::User { .. }) => {
                let (user, _) = Self::resolve_named_user(state, identity)?;
                if user.role != UserRole::Admin {
                    return Err(RpcError::permission_denied(
                        "deployment admin authority required",
                    ));
                }
                Ok(())
            }
            None => Err(RpcError::permission_denied(
                "deployment admin authority required",
            )),
        }
    }

    pub fn revoke_deleted_user(&self, user_id: &str) -> Result<(), TeamAuthError> {
        let removed = self.store.revoke_user_account(user_id)?;
        for item in removed {
            self.notify_revocation(TeamRevocationEvent {
                membership_id: item.membership_id,
                user_id: item.user_id,
                workspace_id: None,
                new_seat: None,
                member_revision: item.member_revision,
                grant_revision: 0,
                reason: "account_deleted".into(),
            });
        }
        Ok(())
    }
}

/// Revoke team memberships, grants, and open invitations for `user_id`.
/// When team workspaces are currently disabled (`state.team_workspaces` is
/// `None`), opens any ALREADY-EXISTING `{data_dir}/team-workspaces/team.sqlite`
/// without creating files or mounting RPCs and revokes inside its `IMMEDIATE`
/// transaction (fail-closed on any I/O or DB error).
pub fn revoke_team_for_user(state: &AppState, user_id: &str) -> Result<(), axum::http::StatusCode> {
    if let Some(ref team) = state.team_workspaces {
        team.revoke_deleted_user(user_id).map_err(|error| {
            tracing::error!(user_id = %user_id, %error, "failed to revoke team access for deleted user");
            axum::http::StatusCode::INTERNAL_SERVER_ERROR
        })?;
    } else if let Some(data_dir) = state.admin_token_store.path().parent() {
        let team_dir = data_dir.join("team-workspaces");
        let store = TeamStore::open_existing(&team_dir, "default").map_err(|error| {
            tracing::error!(user_id = %user_id, %error, "failed to open existing team store for user deletion");
            axum::http::StatusCode::INTERNAL_SERVER_ERROR
        })?;
        if let Some(store) = store {
            store.revoke_user_account(user_id).map_err(|error| {
                tracing::error!(user_id = %user_id, %error, "failed to revoke persisted team access for deleted user");
                axum::http::StatusCode::INTERNAL_SERVER_ERROR
            })?;
        }
    }
    Ok(())
}

/// Authoritative login-user deletion boundary: revokes team memberships,
/// grants, open invitations, and tokens (fail-closed, including against any
/// existing persisted team DB while team workspaces are disabled), revokes
/// auth sessions, and deletes the user record from `UserStore`.
pub async fn delete_user_and_revoke(
    state: &AppState,
    user_id: &str,
) -> Result<(usize, bool), axum::http::StatusCode> {
    revoke_team_for_user(state, user_id)?;
    state.preview_tokens.revoke_for_user(user_id).await;
    super::team_revocation::enforce_revocation(
        state,
        &TeamRevocationEvent {
            membership_id: String::new(),
            user_id: user_id.to_owned(),
            workspace_id: None,
            new_seat: None,
            member_revision: 0,
            grant_revision: 0,
            reason: "account_deleted".into(),
        },
    )
    .await;
    let sessions_revoked = if let Some(ref auth) = state.auth_manager {
        auth.revoke_sessions_for_user(user_id).await
    } else {
        0
    };
    let deleted = if let Some(ref us) = state.user_store {
        us.delete(user_id).map_err(|error| {
            tracing::error!(user_id = %user_id, %error, "failed to delete user from UserStore");
            axum::http::StatusCode::INTERNAL_SERVER_ERROR
        })?
    } else {
        false
    };
    Ok((sessions_revoked, deleted))
}

pub fn team_err_to_rpc(err: TeamAuthError) -> RpcError {
    let kind = match &err {
        TeamAuthError::NotOwner => Some("team_owner_required"),
        TeamAuthError::OwnerAlreadySet => Some("team_owner_already_set"),
        TeamAuthError::CannotRemoveOwner => Some("team_cannot_remove_owner"),
        TeamAuthError::WrongAccount => Some("team_wrong_account"),
        TeamAuthError::Expired => Some("team_invitation_expired"),
        TeamAuthError::Revoked => Some("team_invitation_revoked"),
        TeamAuthError::AlreadyAccepted => Some("team_invitation_already_accepted"),
        TeamAuthError::Conflict(_) => Some("team_revision_conflict"),
        TeamAuthError::NotFound(_) => Some("not_found"),
        _ => None,
    };
    let rpc = match err {
        TeamAuthError::NotOwner
        | TeamAuthError::CannotRemoveOwner
        | TeamAuthError::WrongAccount
        | TeamAuthError::Expired
        | TeamAuthError::Revoked => RpcError::permission_denied(err.to_string()),
        TeamAuthError::InvalidInput(m) => RpcError::invalid_params(m),
        TeamAuthError::Internal(m) => RpcError::internal_error(m),
        other => RpcError::invalid_request(other.to_string()),
    };
    kind.map_or(rpc.clone(), |k| rpc.with_data(json!({ "kind": k })))
}

fn audit_rpc_err(
    team: &TeamRuntime,
    actor: TeamActor<'_>,
    workspace_id: Option<&str>,
    action: &str,
    target_id: Option<&str>,
    err: TeamAuthError,
    is_transfer: bool,
) -> RpcError {
    let reason = match &err {
        TeamAuthError::NotOwner => Some("team_owner_required"),
        TeamAuthError::OwnerAlreadySet => Some("team_owner_already_set"),
        TeamAuthError::CannotRemoveOwner => Some("team_cannot_remove_owner"),
        TeamAuthError::WrongAccount => Some("team_wrong_account"),
        TeamAuthError::Expired => Some(if is_transfer {
            "team_transfer_expired"
        } else {
            "team_invitation_expired"
        }),
        TeamAuthError::Revoked => Some(if is_transfer {
            "team_transfer_cancelled"
        } else {
            "team_invitation_revoked"
        }),
        TeamAuthError::AlreadyAccepted => Some(if is_transfer {
            "team_transfer_already_accepted"
        } else {
            "team_invitation_already_accepted"
        }),
        TeamAuthError::Conflict(_) => Some("team_revision_conflict"),
        _ => None,
    };
    if let Some(kind) = reason {
        if let Err(error) =
            team.store
                .record_denied_for_actor(actor, workspace_id, action, target_id, kind)
        {
            tracing::warn!(%error, action, "failed to record denied team audit entry");
        }
    }
    let rpc = team_err_to_rpc(err);
    match (is_transfer, reason) {
        (true, Some(k)) => rpc.with_data(json!({ "kind": k })),
        _ => rpc,
    }
}

fn parse_ts_ms(raw: &str, end_of_day: bool) -> Result<i64, RpcError> {
    let s = raw.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Ok(dt.timestamp_millis());
    }
    if let Ok(date) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        let dt = if end_of_day {
            date.and_hms_milli_opt(23, 59, 59, 999)
        } else {
            date.and_hms_milli_opt(0, 0, 0, 0)
        }
        .ok_or_else(|| RpcError::invalid_params("invalid date"))?;
        return Ok(dt.and_utc().timestamp_millis());
    }
    Err(RpcError::invalid_params(
        "timestamp must be RFC 3339 or YYYY-MM-DD",
    ))
}

fn to_json<T: Serialize>(value: T) -> Result<Value, RpcError> {
    serde_json::to_value(value).map_err(|e| RpcError::internal_error(e.to_string()))
}

#[derive(Default, Deserialize)]
struct TeamRpcParams {
    #[serde(default)]
    user_id: Option<String>,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    workspace_id: Option<String>,
    #[serde(default)]
    seat: Option<TeamSeat>,
    #[serde(default)]
    expires_in_secs: Option<i64>,
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    invitation_id: Option<String>,
    #[serde(default)]
    membership_id: Option<String>,
    /// Roster revisions the client last read; conditional writes conflict
    /// (`team_revision_conflict`) when the server state moved on.
    #[serde(default)]
    member_revision: Option<i64>,
    #[serde(default)]
    grant_revision: Option<i64>,
    #[serde(default)]
    target_membership_id: Option<String>,
    #[serde(default)]
    owner_member_revision: Option<i64>,
    #[serde(default)]
    transfer_id: Option<String>,
    #[serde(default)]
    actor: Option<String>,
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    outcome: Option<String>,
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    to: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    offset: Option<usize>,
}

fn req_field<T>(opt: Option<T>, name: &str) -> Result<T, RpcError> {
    opt.ok_or_else(|| RpcError::invalid_params(format!("{name} is required")))
}

pub async fn rpc(
    state: &Arc<AppState>,
    enabled_on_conn: bool,
    identity: Option<&AuthIdentity>,
    request: &RpcRequest<Value>,
) -> Result<Value, RpcError> {
    let Some(team) = state.team_workspaces.as_ref().filter(|_| enabled_on_conn) else {
        return Err(
            RpcError::permission_denied("team workspaces are not enabled")
                .with_data(json!({ "kind": "team_disabled" })),
        );
    };
    let p: TeamRpcParams = if request.params.is_null() {
        TeamRpcParams::default()
    } else {
        serde_json::from_value(request.params.clone())
            .map_err(|e| RpcError::invalid_params(e.to_string()))?
    };
    match request.method.as_str() {
        "team/owner/set" => {
            if let Err(err) = TeamRuntime::require_deployment_admin(state, identity) {
                if let Some(AuthIdentity::User { id, .. }) = identity {
                    team.audit(TeamAuditInput::denied(
                        id,
                        None,
                        None,
                        "owner.set",
                        p.user_id.as_deref(),
                        "admin_required",
                    ));
                }
                return Err(err);
            }
            let uid = req_field(p.user_id, "user_id")?;
            let us = state
                .user_store
                .as_ref()
                .ok_or_else(|| RpcError::internal_error("user store unavailable"))?;
            let user = us
                .get(&uid)
                .map_err(|e| RpcError::invalid_params(e.to_string()))?
                .ok_or_else(|| RpcError::invalid_request("target user not found"))?;
            let caller = match identity {
                Some(AuthIdentity::User {
                    id,
                    account_created_at: Some(ts),
                    ..
                }) => TeamActor {
                    user_id: id.as_str(),
                    created_ms: ts.timestamp_millis(),
                },
                _ => TeamActor {
                    user_id: "admin",
                    created_ms: 0,
                },
            };
            let (mid, rev) = team
                .store
                .designate_owner(&user.id, user.created_at.timestamp_millis(), &user.email)
                .map_err(|e| {
                    audit_rpc_err(team, caller, None, "owner.set", Some(&uid), e, false)
                })?;
            Ok(
                json!({ "membership_id": mid, "user_id": user.id, "email": user.email, "revision": rev }),
            )
        }
        "team/owner/transfer/create" => {
            let (u, ms) = TeamRuntime::resolve_named_user(state, identity)?;
            let actor = TeamActor {
                user_id: &u.id,
                created_ms: ms,
            };
            let target = req_field(p.target_membership_id, "target_membership_id")?;
            let tr = team
                .store
                .create_ownership_transfer(
                    actor,
                    &target,
                    p.owner_member_revision,
                    p.expires_in_secs,
                )
                .map_err(|e| {
                    audit_rpc_err(
                        team,
                        actor,
                        None,
                        "ownership.transfer.create",
                        Some(&target),
                        e,
                        true,
                    )
                })?;
            to_json(tr)
        }
        "team/owner/transfer/get" => {
            let (u, ms) = TeamRuntime::resolve_named_user(state, identity)?;
            let tr = team
                .store
                .get_pending_transfer(TeamActor {
                    user_id: &u.id,
                    created_ms: ms,
                })
                .map_err(team_err_to_rpc)?;
            Ok(json!({ "transfer": tr }))
        }
        "team/owner/transfer/accept" => {
            let (u, ms) = TeamRuntime::resolve_named_user(state, identity)?;
            let actor = TeamActor {
                user_id: &u.id,
                created_ms: ms,
            };
            let tid = req_field(p.transfer_id, "transfer_id")?;
            let out = team
                .store
                .accept_ownership_transfer(actor, &tid)
                .map_err(|e| {
                    audit_rpc_err(
                        team,
                        actor,
                        None,
                        "ownership.transfer.accept",
                        Some(&tid),
                        e,
                        true,
                    )
                })?;
            team.notify_revocation(TeamRevocationEvent {
                membership_id: out.previous_owner_member_id.clone(),
                user_id: out.previous_owner_user_id.clone(),
                workspace_id: None,
                new_seat: Some("editor".into()),
                member_revision: out.previous_owner_revision,
                grant_revision: 0,
                reason: "ownership_transferred".into(),
            });
            to_json(out)
        }
        "team/owner/transfer/cancel" => {
            let (u, ms) = TeamRuntime::resolve_named_user(state, identity)?;
            let actor = TeamActor {
                user_id: &u.id,
                created_ms: ms,
            };
            let tid = req_field(p.transfer_id, "transfer_id")?;
            team.store
                .cancel_ownership_transfer(actor, &tid)
                .map_err(|e| {
                    audit_rpc_err(
                        team,
                        actor,
                        None,
                        "ownership.transfer.cancel",
                        Some(&tid),
                        e,
                        true,
                    )
                })?;
            Ok(json!({ "transfer_id": tid, "state": "cancelled" }))
        }
        "team/audit/list" => {
            let (u, ms) = TeamRuntime::resolve_named_user(state, identity)?;
            let actor = TeamActor {
                user_id: &u.id,
                created_ms: ms,
            };
            let from_ms = p
                .from
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(|s| parse_ts_ms(s, false))
                .transpose()?;
            let to_ms =
                p.to.as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| parse_ts_ms(s, true))
                    .transpose()?;
            let query = TeamAuditQuery {
                actor: p.actor,
                action: p.action,
                workspace_id: p.workspace_id,
                outcome: p.outcome,
                from_ms,
                to_ms,
                limit: p.limit,
                offset: p.offset,
            };
            let page = team
                .store
                .list_audit(actor, &query)
                .map_err(|e| audit_rpc_err(team, actor, None, "audit.list", None, e, false))?;
            to_json(page)
        }
        "team/workspace/create" => {
            let (u, ms) = TeamRuntime::resolve_named_user(state, identity)?;
            let actor = TeamActor {
                user_id: &u.id,
                created_ms: ms,
            };
            let ws = team
                .store
                .create_workspace(&u.id, ms, &req_field(p.label, "label")?)
                .map_err(|e| {
                    audit_rpc_err(team, actor, None, "workspace.create", None, e, false)
                })?;
            to_json(ws)
        }
        "team/workspace/list" => {
            let (u, ms) = TeamRuntime::resolve_named_user(state, identity)?;
            let grants = team
                .store
                .list_grants_for_account(&u.id, ms)
                .map_err(team_err_to_rpc)?;
            let workspaces: Vec<_> = grants
                .into_iter()
                .map(|g| {
                    json!({
                        "workspace_id": g.workspace_id, "label": g.workspace_label,
                        "seat": g.seat, "revision": g.grant_revision, "root": g.workspace_root,
                    })
                })
                .collect();
            Ok(json!({ "workspaces": workspaces }))
        }
        "team/invitation/create" => {
            let (u, ms) = TeamRuntime::resolve_named_user(state, identity)?;
            let actor = TeamActor {
                user_id: &u.id,
                created_ms: ms,
            };
            let ws_id = req_field(p.workspace_id, "workspace_id")?;
            let inv = team
                .store
                .create_invitation(
                    actor,
                    &req_field(p.email, "email")?,
                    &ws_id,
                    req_field(p.seat, "seat")?,
                    p.expires_in_secs,
                )
                .map_err(|e| {
                    audit_rpc_err(
                        team,
                        actor,
                        Some(&ws_id),
                        "invitation.create",
                        None,
                        e,
                        false,
                    )
                })?;
            to_json(inv)
        }
        "team/invitation/preview" => {
            let (u, ms) = TeamRuntime::resolve_named_user(state, identity)?;
            let prev = team
                .store
                .preview_invitation(
                    &req_field(p.token, "token")?,
                    TeamActor {
                        user_id: &u.id,
                        created_ms: ms,
                    },
                    &u.email,
                )
                .map_err(team_err_to_rpc)?;
            to_json(prev)
        }
        "team/invitation/accept" => {
            let (u, ms) = TeamRuntime::resolve_named_user(state, identity)?;
            let actor = TeamActor {
                user_id: &u.id,
                created_ms: ms,
            };
            let acc = team
                .store
                .accept_invitation(&req_field(p.token, "token")?, actor, &u.email)
                .map_err(|e| {
                    audit_rpc_err(team, actor, None, "invitation.accept", None, e, false)
                })?;
            to_json(acc)
        }
        "team/invitation/revoke" => {
            let (u, ms) = TeamRuntime::resolve_named_user(state, identity)?;
            let actor = TeamActor {
                user_id: &u.id,
                created_ms: ms,
            };
            let inv_id = req_field(p.invitation_id, "invitation_id")?;
            team.store.revoke_invitation(actor, &inv_id).map_err(|e| {
                audit_rpc_err(
                    team,
                    actor,
                    None,
                    "invitation.revoke",
                    Some(&inv_id),
                    e,
                    false,
                )
            })?;
            Ok(json!({ "invitation_id": inv_id, "state": "revoked" }))
        }
        "team/invitation/resend" => {
            let (u, ms) = TeamRuntime::resolve_named_user(state, identity)?;
            let actor = TeamActor {
                user_id: &u.id,
                created_ms: ms,
            };
            let inv_id = req_field(p.invitation_id, "invitation_id")?;
            let inv = team
                .store
                .resend_invitation(actor, &inv_id, p.expires_in_secs)
                .map_err(|e| {
                    audit_rpc_err(
                        team,
                        actor,
                        None,
                        "invitation.resend",
                        Some(&inv_id),
                        e,
                        false,
                    )
                })?;
            to_json(inv)
        }
        "team/roster/get" => {
            let (u, ms) = TeamRuntime::resolve_named_user(state, identity)?;
            let actor = TeamActor {
                user_id: &u.id,
                created_ms: ms,
            };
            to_json(
                team.store
                    .roster(actor)
                    .map_err(|e| audit_rpc_err(team, actor, None, "roster.get", None, e, false))?,
            )
        }
        "team/member/seat/set" => {
            let (u, ms) = TeamRuntime::resolve_named_user(state, identity)?;
            let actor = TeamActor {
                user_id: &u.id,
                created_ms: ms,
            };
            let expected = match (p.member_revision, p.grant_revision) {
                (Some(member), Some(grant)) => Some((member, grant)),
                (None, None) => None,
                _ => {
                    return Err(RpcError::invalid_params(
                        "member_revision and grant_revision must be sent together",
                    ));
                }
            };
            let mid = req_field(p.membership_id, "membership_id")?;
            let ws_id = req_field(p.workspace_id, "workspace_id")?;
            let out = team
                .store
                .set_member_seat(actor, &mid, &ws_id, p.seat, expected)
                .map_err(|e| {
                    audit_rpc_err(
                        team,
                        actor,
                        Some(&ws_id),
                        "member.seat.set",
                        Some(&mid),
                        e,
                        false,
                    )
                })?;
            if out.revoked_or_downgraded {
                let event = TeamRevocationEvent {
                    membership_id: out.membership_id.clone(),
                    user_id: out.user_id.clone(),
                    workspace_id: Some(out.workspace_id.clone()),
                    new_seat: out.seat.map(|s| s.as_str().to_owned()),
                    member_revision: out.member_revision,
                    grant_revision: out.grant_revision,
                    reason: if out.seat.is_none() {
                        "grant_revoked"
                    } else {
                        "downgraded"
                    }
                    .into(),
                };
                team.notify_revocation(event.clone());
                super::team_revocation::enforce_revocation(state, &event).await;
            }
            Ok(json!({
                "membership_id": out.membership_id, "workspace_id": out.workspace_id,
                "seat": out.seat, "member_revision": out.member_revision, "grant_revision": out.grant_revision,
            }))
        }
        "team/member/remove" => {
            let (u, ms) = TeamRuntime::resolve_named_user(state, identity)?;
            let actor = TeamActor {
                user_id: &u.id,
                created_ms: ms,
            };
            let mid = req_field(p.membership_id, "membership_id")?;
            let out = team
                .store
                .remove_member(actor, &mid, p.member_revision)
                .map_err(|e| {
                    audit_rpc_err(team, actor, None, "member.remove", Some(&mid), e, false)
                })?;
            let event = TeamRevocationEvent {
                membership_id: out.membership_id.clone(),
                user_id: out.user_id.clone(),
                workspace_id: None,
                new_seat: None,
                member_revision: out.member_revision,
                grant_revision: 0,
                reason: "removed".into(),
            };
            team.notify_revocation(event.clone());
            super::team_revocation::enforce_revocation(state, &event).await;
            Ok(
                json!({ "membership_id": out.membership_id, "removed": true, "member_revision": out.member_revision }),
            )
        }
        _ => Err(RpcError::method_not_found(request.method.clone())),
    }
}

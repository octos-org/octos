//! Sign-in without email (T-1287): one-time login links and team
//! invitation links. See `POST /api/auth/link` and `POST /api/auth/invite`.

use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use serde::Deserialize;

use super::AppState;
use super::auth_handlers::VerifyResponse;
use crate::user_store::User;

/// Auto-create the profile of a user who has none.
pub(super) fn ensure_user_profile(state: &AppState, user: &User) {
    let Some(ref profile_store) = state.profile_store else {
        return;
    };
    if profile_store.get(&user.id).unwrap_or(None).is_some() {
        return;
    }
    let profile = crate::profiles::UserProfile {
        id: user.id.clone(),
        name: user.name.clone(),
        public_subdomain: None,
        enabled: false,
        data_dir: None,
        parent_id: None,
        config: crate::profiles::ProfileConfig::default(),
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    };
    if let Err(e) = profile_store.save(&profile) {
        tracing::warn!(user_id = %user.id, error = %e, "failed to auto-create profile");
    }
}

#[derive(Deserialize)]
pub struct LinkTokenRequest {
    pub token: String,
}

fn link_login_failed(message: &str) -> Json<VerifyResponse> {
    Json(VerifyResponse {
        ok: false,
        token: None,
        user: None,
        message: Some(message.into()),
    })
}

async fn link_login_session(
    state: &AppState,
    auth_mgr: &crate::otp::AuthManager,
    user: User,
) -> Result<Json<VerifyResponse>, StatusCode> {
    let token = auth_mgr
        .create_session_for_user(&user.id, user.role.clone())
        .await
        .map_err(|error| {
            tracing::warn!(user_id = %user.id, %error, "link login session failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    ensure_user_profile(state, &user);
    tracing::info!(user_id = %user.id, "user logged in with a link");
    Ok(Json(VerifyResponse {
        ok: true,
        token: Some(token),
        user: Some(user),
        message: None,
    }))
}

/// POST /api/auth/link — sign in with a one-time login link minted by an
/// admin (`POST /api/admin/users/login-link`) or a team owner
/// (`team/member/login_link`). No email delivery involved.
pub async fn link_login(
    State(state): State<Arc<AppState>>,
    Json(req): Json<LinkTokenRequest>,
) -> Result<Json<VerifyResponse>, StatusCode> {
    let auth_mgr = state
        .auth_manager
        .as_ref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let user = match auth_mgr.consume_login_link(&req.token).await {
        Some(user_id) => state
            .user_store
            .as_ref()
            .and_then(|store| store.get(&user_id).ok().flatten()),
        None => None,
    };
    match user {
        Some(user) => link_login_session(&state, auth_mgr, user).await,
        None => Ok(link_login_failed(
            "This login link is invalid, used, or expired. Ask your administrator for a new one.",
        )),
    }
}

/// Serializes invite-link sign-ups so two concurrent opens of one link
/// cannot both create an account for its email.
static INVITE_LOGIN_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// POST /api/auth/invite — open a team invitation link without an account:
/// creates the invited email's account, accepts the invitation, and signs
/// in. Only for an email with no account yet; an existing account signs in
/// first and accepts the invitation as before (the link holder must never
/// get a session for an account that already exists).
pub async fn invite_login(
    State(state): State<Arc<AppState>>,
    Json(req): Json<LinkTokenRequest>,
) -> Result<Json<VerifyResponse>, StatusCode> {
    let auth_mgr = state
        .auth_manager
        .as_ref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let user_store = state
        .user_store
        .as_ref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let Some(team) = state.team_workspaces.as_ref() else {
        return Ok(link_login_failed(
            "Team workspaces are not enabled on this server.",
        ));
    };
    let invite_failed = |error: octos_store::team_auth::TeamAuthError| {
        use octos_store::team_auth::TeamAuthError as E;
        link_login_failed(match error {
            E::Expired => "This invitation has expired. Ask the team owner to resend it.",
            E::AlreadyAccepted => "This invitation was already used. Sign in to continue.",
            E::Revoked => "This invitation was revoked.",
            _ => "This invitation link is not valid.",
        })
    };
    let _guard = INVITE_LOGIN_LOCK.lock().await;
    let email = match team.store().open_invitation_email(&req.token) {
        Ok(email) => email,
        Err(error) => return Ok(invite_failed(error)),
    };
    if user_store
        .get_by_email(&email)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .is_some()
    {
        return Ok(link_login_failed(
            "This email already has an account. Sign in first, then open the invitation link again.",
        ));
    }
    let user = auth_mgr.register_user(&email, false).map_err(|error| {
        tracing::warn!(%error, "invite login registration failed");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    let actor = octos_store::team_auth_ops::TeamActor {
        user_id: &user.id,
        created_ms: user.created_at.timestamp_millis(),
    };
    if let Err(error) = team.store().accept_invitation(&req.token, actor, &email) {
        if let Err(delete_error) = user_store.delete(&user.id) {
            tracing::warn!(user_id = %user.id, %delete_error, "failed to roll back invite sign-up");
        }
        return Ok(invite_failed(error));
    }
    link_login_session(&state, auth_mgr, user).await
}

//! Minimal admin REST routes: user management, one-time login links, profiles, and admin token rotation.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use octos_ui_protocol::{
    AdminTokenRotateResponse, AdminTokenStatusResponse, LoginLinkResponse, ProfileSummary,
    UserRecord, UserRole,
};
use serde::{Deserialize, Serialize};

use crate::AppState;
use crate::auth::{AuthIdentity, LOGIN_LINK_TTL_SECS};

fn require_admin(identity: &AuthIdentity) -> Result<(), StatusCode> {
    if identity.is_admin() {
        Ok(())
    } else {
        Err(StatusCode::FORBIDDEN)
    }
}

#[derive(Debug, Serialize)]
pub struct UsersListResponse {
    pub users: Vec<UserRecord>,
}

/// `GET /api/admin/users`
pub async fn list_users(
    State(state): State<Arc<AppState>>,
    axum::Extension(identity): axum::Extension<AuthIdentity>,
) -> Result<Json<UsersListResponse>, StatusCode> {
    require_admin(&identity)?;
    let users = state
        .store
        .list_users()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(UsersListResponse { users }))
}

#[derive(Debug, Deserialize)]
pub struct CreateUserRequest {
    pub email: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub role: Option<UserRole>,
}

/// `POST /api/admin/users` (convenience endpoint to create a user before minting a login link)
pub async fn create_user(
    State(state): State<Arc<AppState>>,
    axum::Extension(identity): axum::Extension<AuthIdentity>,
    Json(req): Json<CreateUserRequest>,
) -> Result<(StatusCode, Json<UserRecord>), StatusCode> {
    require_admin(&identity)?;
    let user = state
        .store
        .create_user(
            &req.email,
            req.name.as_deref().unwrap_or(""),
            req.role.unwrap_or(UserRole::User),
        )
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    let _ = state.store.upsert_profile(&user.id, &user.name, None);
    Ok((StatusCode::CREATED, Json(user)))
}

#[derive(Debug, Deserialize)]
pub struct PatchUserRequest {
    pub role: UserRole,
}

/// `PATCH /api/admin/users/{id}`
pub async fn patch_user(
    State(state): State<Arc<AppState>>,
    axum::Extension(identity): axum::Extension<AuthIdentity>,
    Path(id): Path<String>,
    Json(req): Json<PatchUserRequest>,
) -> Result<Json<UserRecord>, StatusCode> {
    require_admin(&identity)?;
    let user = state
        .store
        .update_user_role(&id, req.role)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::NOT_FOUND)?;
    if req.role != UserRole::Admin {
        state.hub.revoke_user(&id, None, "user role updated").await;
    }
    Ok(Json(user))
}

/// `DELETE /api/admin/users/{id}`
pub async fn delete_user(
    State(state): State<Arc<AppState>>,
    axum::Extension(identity): axum::Extension<AuthIdentity>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    require_admin(&identity)?;
    if identity.user.id == id {
        return Err(StatusCode::BAD_REQUEST);
    }
    let deleted = state
        .store
        .delete_user(&id)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    if !deleted {
        return Err(StatusCode::NOT_FOUND);
    }
    state
        .hub
        .revoke_user(&id, None, "user account deleted")
        .await;
    Ok(Json(serde_json::json!({ "ok": true, "id": id })))
}

#[derive(Debug, Deserialize)]
pub struct CreateLoginLinkRequest {
    pub user_id: String,
}

/// `POST /api/admin/users/login-link` — mint a single-use 24h login token (no SMTP needed).
pub async fn create_login_link(
    State(state): State<Arc<AppState>>,
    axum::Extension(identity): axum::Extension<AuthIdentity>,
    Json(req): Json<CreateLoginLinkRequest>,
) -> Result<Json<LoginLinkResponse>, StatusCode> {
    require_admin(&identity)?;
    let exists = state
        .store
        .get_user(&req.user_id)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .is_some();
    if !exists {
        return Err(StatusCode::NOT_FOUND);
    }
    let (token, expires_at) = state
        .store
        .create_login_link(&req.user_id, LOGIN_LINK_TTL_SECS)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(LoginLinkResponse { token, expires_at }))
}

#[derive(Debug, Serialize)]
pub struct ProfilesListResponse {
    pub profiles: Vec<ProfileSummary>,
}

/// `GET /api/admin/profiles`
pub async fn list_profiles(
    State(state): State<Arc<AppState>>,
    axum::Extension(identity): axum::Extension<AuthIdentity>,
) -> Result<Json<ProfilesListResponse>, StatusCode> {
    require_admin(&identity)?;
    let profiles = state
        .store
        .list_profiles()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(ProfilesListResponse { profiles }))
}

#[derive(Debug, Deserialize)]
pub struct CreateProfileRequest {
    #[serde(default)]
    pub id: Option<String>,
    pub name: String,
    #[serde(default)]
    pub workspace_root: Option<String>,
}

/// `POST /api/admin/profiles`
pub async fn create_profile(
    State(state): State<Arc<AppState>>,
    axum::Extension(identity): axum::Extension<AuthIdentity>,
    Json(req): Json<CreateProfileRequest>,
) -> Result<(StatusCode, Json<ProfileSummary>), StatusCode> {
    require_admin(&identity)?;
    let name = req.name.trim();
    if name.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let id = req
        .id
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("prf_{}", uuid::Uuid::now_v7().simple()));
    let (profile, _) = state
        .store
        .upsert_profile(&id, name, req.workspace_root.as_deref())
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok((StatusCode::CREATED, Json(profile)))
}

/// `GET /api/admin/token/status`
pub async fn admin_token_status(
    State(state): State<Arc<AppState>>,
    axum::Extension(identity): axum::Extension<AuthIdentity>,
) -> Result<Json<AdminTokenStatusResponse>, StatusCode> {
    require_admin(&identity)?;
    let db_has = state
        .store
        .has_admin_token()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let (configured, source) = if db_has {
        (true, "store".to_string())
    } else if state.config.admin_token.is_some() {
        (true, "cli_or_env".to_string())
    } else {
        (false, "none".to_string())
    };
    Ok(Json(AdminTokenStatusResponse { configured, source }))
}

/// `POST /api/admin/token/rotate`
pub async fn admin_token_rotate(
    State(state): State<Arc<AppState>>,
    axum::Extension(identity): axum::Extension<AuthIdentity>,
) -> Result<Json<AdminTokenRotateResponse>, StatusCode> {
    require_admin(&identity)?;
    let token = state
        .store
        .rotate_admin_token()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    state
        .hub
        .revoke_user(crate::auth::ADMIN_USER_ID, None, "admin_token_rotated")
        .await;
    Ok(Json(AdminTokenRotateResponse { token }))
}

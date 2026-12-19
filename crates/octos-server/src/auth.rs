//! Authentication middleware & minimal multi-user + solo REST endpoints.
//!
//! Modes:
//! - `--solo`: fail-closed local single-user mode (requires explicit opt-in, loopback peer,
//!   and NO reverse-proxy headers such as `X-Forwarded-*` / `X-Real-IP` / `Forwarded`).
//! - Multi-user: bearer tokens (`Authorization: Bearer <token>`, `Sec-WebSocket-Protocol: octos.bearer, <token>`,
//!   or `octos_session` cookie), admin bootstrap token, one-time login links (`POST /api/auth/link`),
//!   and team invitation auto-signup (`POST /api/auth/invite`). Zero SMTP required.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

use axum::Json;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::header::{AUTHORIZATION, COOKIE, ORIGIN, SEC_WEBSOCKET_PROTOCOL};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use octos_store::TeamActor;
use octos_ui_protocol::{
    AuthStatusResponse, MeResponse, ProfileLocalCreateParams, ProfileLocalCreateResult,
    SoloCreateResponse, SoloLoginResponse, UserRecord, UserRole, VerifyResponse,
};
use serde::Deserialize;

use crate::AppState;

pub const ADMIN_USER_ID: &str = "admin";
pub const ADMIN_PLACEHOLDER_EMAIL: &str = "admin@octos.local";
pub const SOLO_USER_ID: &str = "local";
pub const SOLO_USER_EMAIL: &str = "local@octos.local";
pub const SESSION_TTL_SECS: i64 = 30 * 24 * 3600; // 30 days
pub const LOGIN_LINK_TTL_SECS: i64 = 24 * 3600; // 24 hours

const PROXY_HEADERS: &[&str] = &[
    "x-forwarded-for",
    "x-forwarded-host",
    "x-forwarded-proto",
    "x-real-ip",
    "forwarded",
];

static INVITE_LOGIN_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Authenticated caller identity attached to request extensions.
#[derive(Debug, Clone)]
pub struct AuthIdentity {
    pub user: UserRecord,
    pub is_admin_token: bool,
    pub raw_token: Option<String>,
}

impl AuthIdentity {
    pub fn is_admin(&self) -> bool {
        self.is_admin_token || self.user.role == UserRole::Admin
    }

    pub fn team_actor(&self) -> TeamActor<'_> {
        TeamActor {
            user_id: &self.user.id,
            created_ms: self.user.created_at.timestamp_millis(),
        }
    }
}

pub fn is_proxied(headers: &HeaderMap) -> bool {
    PROXY_HEADERS.iter().any(|h| headers.contains_key(*h))
}

fn parse_browser_origin(raw: &str, allow_trailing_slash: bool) -> Option<url::Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("null") {
        return None;
    }
    if !allow_trailing_slash && trimmed.ends_with('/') {
        return None;
    }
    let parsed = url::Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || parsed.path() != "/"
    {
        return None;
    }
    parsed.host()?;
    Some(parsed)
}

fn is_loopback_origin(parsed: &url::Url) -> bool {
    match parsed.host() {
        Some(url::Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip == Ipv4Addr::LOCALHOST,
        Some(url::Host::Ipv6(ip)) => ip == Ipv6Addr::LOCALHOST,
        None => false,
    }
}

/// Check whether a browser `Origin` header value is permitted by loopback rules or `extra_csv`.
pub fn is_allowed_browser_origin_with_extra(raw: &str, extra_csv: Option<&str>) -> bool {
    let Some(parsed) = parse_browser_origin(raw, false) else {
        return false;
    };
    if is_loopback_origin(&parsed) {
        return true;
    }
    let canonical = parsed.origin().ascii_serialization();
    extra_csv.is_some_and(|csv| {
        csv.split(',')
            .filter_map(|entry| parse_browser_origin(entry, true))
            .any(|allowed| allowed.origin().ascii_serialization() == canonical)
    })
}

/// Check whether a browser `Origin` header value is permitted by loopback rules or `OCTOS_CORS_ORIGINS`.
pub fn is_allowed_browser_origin(raw: &str) -> bool {
    let extra = std::env::var("OCTOS_CORS_ORIGINS").ok();
    is_allowed_browser_origin_with_extra(raw, extra.as_deref())
}

/// Reject requests carrying a non-allowed browser `Origin` header with `403 Forbidden`.
/// Requests without an `Origin` header (native/CLI clients) are allowed.
pub fn require_allowed_origin_if_present(headers: &HeaderMap) -> Result<(), StatusCode> {
    if let Some(raw) = headers.get(ORIGIN) {
        let Ok(origin) = raw.to_str() else {
            return Err(StatusCode::FORBIDDEN);
        };
        if !is_allowed_browser_origin(origin) {
            return Err(StatusCode::FORBIDDEN);
        }
    }
    Ok(())
}

/// Fail-closed check for `--solo` passwordless login.
pub fn solo_login_allowed(
    state: &AppState,
    remote_ip: Option<IpAddr>,
    headers: &HeaderMap,
) -> Result<(), StatusCode> {
    if !state.config.solo_mode {
        return Err(StatusCode::FORBIDDEN);
    }
    require_allowed_origin_if_present(headers)?;
    if is_proxied(headers) {
        return Err(StatusCode::FORBIDDEN);
    }
    let is_loopback = match remote_ip {
        Some(ip) => ip.is_loopback(),
        // Allow in-process tower::ServiceExt::oneshot tests only when explicitly enabled in config.
        None => state.config.allow_missing_connect_info_for_tests,
    };
    if !is_loopback {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(())
}

fn extract_bearer_token_with_source(headers: &HeaderMap) -> Option<(String, bool)> {
    if let Some(raw) = headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok())
        && let Some(tok) = raw
            .strip_prefix("Bearer ")
            .or_else(|| raw.strip_prefix("bearer "))
    {
        let tok = tok.trim();
        if !tok.is_empty() {
            return Some((tok.to_string(), false));
        }
    }

    if let Some(raw) = headers
        .get(SEC_WEBSOCKET_PROTOCOL)
        .and_then(|v| v.to_str().ok())
    {
        let parts: Vec<&str> = raw.split(',').map(str::trim).collect();
        if let Some(idx) = parts.iter().position(|p| *p == "octos.bearer")
            && let Some(tok) = parts.get(idx + 1).filter(|s| !s.is_empty())
        {
            return Some(((*tok).to_string(), false));
        }
    }

    if let Some(cookie_hdr) = headers.get(COOKIE).and_then(|v| v.to_str().ok()) {
        for pair in cookie_hdr.split(';') {
            if let Some((k, v)) = pair.trim().split_once('=')
                && k.trim() == "octos_session"
                && !v.trim().is_empty()
            {
                return Some((v.trim().to_string(), true));
            }
        }
    }

    None
}

/// Extract bearer token from `Authorization`, `Sec-WebSocket-Protocol`, or `Cookie`.
pub fn extract_bearer_token(headers: &HeaderMap) -> Option<String> {
    extract_bearer_token_with_source(headers).map(|(tok, _)| tok)
}

/// Resolve a raw token against admin bootstrap token or persisted auth sessions.
pub fn resolve_identity(state: &AppState, token: &str) -> Result<Option<AuthIdentity>, StatusCode> {
    // 1. Check admin token. Once a rotated admin token hash exists in the store,
    //    check it exclusively so rotation immediately invalidates any static CLI/env token.
    let db_has_admin = state
        .store
        .has_admin_token()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let matches_admin = if db_has_admin {
        state
            .store
            .verify_admin_token(token)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    } else {
        state
            .config
            .admin_token
            .as_deref()
            .is_some_and(|t| octos_store::ct_eq(t.trim(), token.trim()))
    };

    if matches_admin {
        let user = state
            .store
            .ensure_user_with_id(
                ADMIN_USER_ID,
                ADMIN_PLACEHOLDER_EMAIL,
                "Admin",
                UserRole::Admin,
            )
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let _ = state.store.upsert_profile(&user.id, &user.name, None);
        return Ok(Some(AuthIdentity {
            user,
            is_admin_token: true,
            raw_token: Some(token.to_string()),
        }));
    }

    // 2. Check persisted auth session token
    let Some(sess) = state
        .store
        .get_auth_session(token)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    else {
        return Ok(None);
    };
    let Some(user) = state
        .store
        .get_user(&sess.user_id)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    else {
        return Ok(None);
    };

    Ok(Some(AuthIdentity {
        user,
        is_admin_token: sess.is_admin_token,
        raw_token: Some(token.to_string()),
    }))
}

/// Axum middleware enforcing authentication on protected HTTP & WS routes.
pub async fn require_auth(
    State(state): State<Arc<AppState>>,
    mut req: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let remote_ip = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0.ip());

    if let Some((token, from_cookie)) = extract_bearer_token_with_source(req.headers()) {
        if from_cookie {
            require_allowed_origin_if_present(req.headers())?;
        }
        if let Some(identity) = resolve_identity(&state, &token)? {
            req.extensions_mut().insert(identity);
            return Ok(next.run(req).await);
        }
        return Err(StatusCode::UNAUTHORIZED);
    }

    // In explicit --solo mode on direct loopback (not proxied), allow seamless local access,
    // while explicitly rejecting disallowed cross-origin browser requests with 403 Forbidden.
    if state.config.solo_mode {
        require_allowed_origin_if_present(req.headers())?;
        if solo_login_allowed(&state, remote_ip, req.headers()).is_ok() {
            let user = ensure_solo_user(&state, None, None)
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
                .user;
            req.extensions_mut().insert(AuthIdentity {
                user,
                is_admin_token: false,
                raw_token: None,
            });
            return Ok(next.run(req).await);
        }
    }

    Err(StatusCode::UNAUTHORIZED)
}

/// Ensure the local solo user + profile exist.
pub fn ensure_solo_user(
    state: &AppState,
    name: Option<&str>,
    workspace_root: Option<&str>,
) -> eyre::Result<ProfileLocalCreateResult> {
    let display_name = name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Local Owner");
    let user = state.store.ensure_user_with_id(
        SOLO_USER_ID,
        SOLO_USER_EMAIL,
        display_name,
        UserRole::Admin,
    )?;
    let ws = workspace_root
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| state.config.default_workspace.to_string_lossy().to_string());
    let (profile, created) = state
        .store
        .upsert_profile(&user.id, display_name, Some(&ws))?;
    Ok(ProfileLocalCreateResult {
        profile,
        user,
        created,
    })
}

// ---------------------------------------------------------------------------
// Public Auth HTTP Handlers
// ---------------------------------------------------------------------------

/// `GET /api/auth/status`
pub async fn auth_status(
    State(state): State<Arc<AppState>>,
) -> Result<Json<AuthStatusResponse>, StatusCode> {
    let users = state
        .store
        .list_users()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let has_admin_token = state.config.admin_token.is_some()
        || state
            .store
            .has_admin_token()
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let solo = state.config.solo_mode;
    let solo_exists = if solo {
        Some(
            state
                .store
                .get_user(SOLO_USER_ID)
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
                .is_some(),
        )
    } else {
        None
    };

    Ok(Json(AuthStatusResponse {
        bootstrap_mode: users.is_empty(),
        email_login_enabled: false, // v3-slim: no SMTP dependency; use one-time login links
        admin_token_login_enabled: has_admin_token,
        allow_self_registration: false,
        local_solo: solo,
        local_solo_enabled: solo,
        solo_profile_exists: solo_exists,
    }))
}

/// `GET /api/auth/me`
pub async fn auth_me(
    State(state): State<Arc<AppState>>,
    axum::Extension(identity): axum::Extension<AuthIdentity>,
) -> Result<Json<MeResponse>, StatusCode> {
    let is_team_owner =
        state.store.get_team_owner().ok().flatten().as_deref() == Some(identity.user.id.as_str());

    Ok(Json(MeResponse {
        user_id: identity.user.id.clone(),
        email: identity.user.email.clone(),
        name: identity.user.name.clone(),
        role: identity.user.role,
        is_admin: identity.is_admin(),
        is_admin_token: identity.is_admin_token,
        is_team_owner,
    }))
}

/// `POST /api/auth/solo`
pub async fn solo_login(
    State(state): State<Arc<AppState>>,
    extensions: axum::http::Extensions,
    headers: HeaderMap,
) -> Result<Json<SoloLoginResponse>, StatusCode> {
    let remote_ip = extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0.ip());
    solo_login_allowed(&state, remote_ip, &headers)?;
    let ensured =
        ensure_solo_user(&state, None, None).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let token = state
        .store
        .create_auth_session(&ensured.user.id, ensured.user.role, false, SESSION_TTL_SECS)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(SoloLoginResponse {
        token,
        user: ensured.user,
    }))
}

/// `POST /api/auth/solo/create`
pub async fn solo_create(
    State(state): State<Arc<AppState>>,
    extensions: axum::http::Extensions,
    headers: HeaderMap,
    payload: Option<Json<ProfileLocalCreateParams>>,
) -> Result<Json<SoloCreateResponse>, StatusCode> {
    let remote_ip = extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0.ip());
    solo_login_allowed(&state, remote_ip, &headers)?;
    let params = payload.map(|p| p.0).unwrap_or_default();
    let result = ensure_solo_user(
        &state,
        params.name.as_deref(),
        params.workspace_root.as_deref(),
    )
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let token = state
        .store
        .create_auth_session(&result.user.id, result.user.role, false, SESSION_TTL_SECS)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(SoloCreateResponse { result, token }))
}

#[derive(Debug, Deserialize)]
pub struct LinkTokenRequest {
    pub token: String,
}

fn verify_err(msg: &str) -> Json<VerifyResponse> {
    Json(VerifyResponse {
        ok: false,
        token: None,
        user: None,
        message: Some(msg.to_string()),
    })
}

/// `POST /api/auth/link` — consume a one-time login link minted by admin or team owner.
pub async fn link_login(
    State(state): State<Arc<AppState>>,
    Json(req): Json<LinkTokenRequest>,
) -> Result<Json<VerifyResponse>, StatusCode> {
    let user_id = state
        .store
        .consume_login_link(&req.token)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let Some(user_id) = user_id else {
        return Ok(verify_err(
            "This login link is invalid, already used, or expired.",
        ));
    };
    let Some(user) = state
        .store
        .get_user(&user_id)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    else {
        return Ok(verify_err("Account no longer exists."));
    };
    let _ = state.store.upsert_profile(&user.id, &user.name, None);
    let token = state
        .store
        .create_auth_session(&user.id, user.role, false, SESSION_TTL_SECS)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(VerifyResponse {
        ok: true,
        token: Some(token),
        user: Some(user),
        message: None,
    }))
}

/// `POST /api/auth/invite` — consume a team invite link, auto-create user account, accept grant, and sign in.
pub async fn invite_login(
    State(state): State<Arc<AppState>>,
    Json(req): Json<LinkTokenRequest>,
) -> Result<Json<VerifyResponse>, StatusCode> {
    if state.config.solo_mode {
        return Ok(verify_err("Team invitations are disabled in solo mode."));
    }
    let _guard = INVITE_LOGIN_LOCK.lock().await;
    let email = match state.store.open_invitation_email(&req.token) {
        Ok(email) => email,
        Err(err) => return Ok(verify_err(&err.to_string())),
    };

    if state
        .store
        .get_user_by_email(&email)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .is_some()
    {
        return Ok(verify_err(
            "This email already has an account. Sign in first, then accept the invitation.",
        ));
    }

    let display_name = email.split('@').next().unwrap_or("Member");
    let user = state
        .store
        .create_user(&email, display_name, UserRole::User)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    let actor = TeamActor {
        user_id: &user.id,
        created_ms: user.created_at.timestamp_millis(),
    };
    if let Err(err) = state.store.accept_invitation(&req.token, actor, &email) {
        let _ = state.store.delete_user(&user.id);
        return Ok(verify_err(&err.to_string()));
    }

    let _ = state.store.upsert_profile(&user.id, &user.name, None);
    let token = state
        .store
        .create_auth_session(&user.id, user.role, false, SESSION_TTL_SECS)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(VerifyResponse {
        ok: true,
        token: Some(token),
        user: Some(user),
        message: None,
    }))
}

/// `POST /api/auth/logout`
pub async fn logout(
    State(state): State<Arc<AppState>>,
    axum::Extension(identity): axum::Extension<AuthIdentity>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    if let Some(tok) = identity.raw_token.as_deref() {
        let _ = state.store.revoke_auth_session(tok);
    }
    Ok(Json(serde_json::json!({ "ok": true })))
}

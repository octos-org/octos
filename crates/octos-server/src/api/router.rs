//! API router construction.

use std::collections::HashSet;
use std::sync::Arc;

use axum::Router;
use axum::extract::{DefaultBodyLimit, MatchedPath};
use axum::http::{HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::routing::{delete, get, post, put};
use tower_http::cors::CorsLayer;
use tower_http::trace::TraceLayer;
use url::Url;

use super::AppState;
use super::admin;
use super::admin_audit;
use super::admin_setup;
use super::auth_handlers;
use super::events_harness;
use super::frps_plugin;
use super::handlers;
use super::host_managed;
use super::metrics;
use super::pairing;
use super::private_asr;
use super::purge;
use super::session_ingress;
use super::solo_auth;
use super::static_files;
use super::ui_protocol_transport;
use super::usage;
use super::user_admin;
use super::webhook_proxy;
use crate::user_store::UserRole;

/// Original bearer for a browser watch that must survive repeated authorization.
#[derive(Clone)]
pub struct BrowserCredential(pub(crate) String);

/// Authentication identity extracted by the auth middleware.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthIdentity {
    /// Admin token — full access to all endpoints.
    Admin,
    /// Authenticated user session.
    User {
        id: String,
        role: UserRole,
        /// Captured at authentication. Profile-only credentials have no account generation.
        account_created_at: Option<chrono::DateTime<chrono::Utc>>,
    },
}

/// Backward-compatible default when the operator has not configured a
/// base domain via `config.base_domain` or `OCTOS_BASE_DOMAIN`.
pub const DEFAULT_BASE_DOMAIN: &str = "crew.ominix.io";

/// Return the matched route template for logging, never the raw request path.
///
/// Besides query credentials, some public endpoints carry credentials in path
/// parameters. A route template preserves useful request context while
/// replacing those values with placeholders. Unmatched paths use a fixed
/// marker rather than falling back to attacker-controlled input.
fn request_log_path<B>(request: &axum::http::Request<B>) -> &str {
    request
        .extensions()
        .get::<MatchedPath>()
        .map(MatchedPath::as_str)
        .unwrap_or("<unmatched>")
}

/// Build the HTTP request span without recording URI query parameters.
///
/// Some browser transports authenticate through query parameters (notably
/// WebSocket `?token=...`). `TraceLayer::new_for_http()` records the complete
/// URI by default, which would disclose those credentials whenever debug
/// request tracing is enabled.
fn make_http_trace_span(request: &axum::http::Request<axum::body::Body>) -> tracing::Span {
    tracing::debug_span!(
        "request",
        method = %request.method(),
        path = %request_log_path(request),
        version = ?request.version(),
    )
}

fn env_flag_enabled(name: &str) -> bool {
    std::env::var(name).is_ok_and(|raw| {
        matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// Compose the CORS allowlist for a given base domain.
///
/// Only emits origins for an explicitly configured `base` domain; localhost
/// Vite dev servers require explicit `OCTOS_DEV_CORS=1` opt-in so production
/// daemons never expose cross-origin access to arbitrary local web apps.
pub fn cors_allowlist_for_base_domain(base: Option<&str>) -> Vec<String> {
    let mut origins = Vec::new();
    if let Some(base) = base.map(str::trim).filter(|b| !b.is_empty()) {
        origins.push(format!("https://app.{base}"));
        origins.push(format!("https://admin.{base}"));
        origins.push(format!("https://api.{base}"));
    }
    if env_flag_enabled("OCTOS_DEV_CORS") {
        origins.push("http://localhost:3000".to_string());
        origins.push("http://localhost:5173".to_string());
        origins.push("http://localhost:5174".to_string());
    }
    origins
}

/// Compose the exact browser-origin allowlist shared by CORS and both
/// UI Protocol WebSocket upgrade gates.
///
/// Legacy OminiX/base-domain and Vite development entries remain first for
/// backward compatibility. Operator-provided, startup-normalized origins are
/// appended in declaration order, with the first occurrence winning.
pub(crate) fn browser_origin_allowlist(
    base: Option<&str>,
    appui_allowed_origins: &[String],
) -> Vec<String> {
    let mut seen = HashSet::new();
    cors_allowlist_for_base_domain(base)
        .into_iter()
        .chain(appui_allowed_origins.iter().cloned())
        .filter(|origin| seen.insert(origin.clone()))
        .collect()
}

/// The browser-origin allowlist for this server. A host-managed server
/// trusts ONLY the origins its host configured: no legacy/base-domain
/// entries, no Vite development origins and no per-tenant subdomains.
pub(crate) fn state_browser_origin_allowlist(state: &AppState) -> Vec<String> {
    if state.host_managed.is_some() {
        return state.appui_allowed_origins.clone();
    }
    browser_origin_allowlist(state.base_domain.as_deref(), &state.appui_allowed_origins)
}

/// Validate and normalize one exact browser origin.
///
/// Paths other than `/`, queries, fragments, credentials, opaque origins,
/// wildcards, and non-HTTP(S) schemes are deliberately rejected. Returning
/// `Url::origin()`'s ASCII serialization makes equivalent spellings (scheme
/// or host case, default ports, IDNs) compare exactly after startup.
fn normalize_appui_origin(raw: &str) -> eyre::Result<String> {
    eyre::ensure!(
        !raw.chars().any(char::is_control),
        "control characters are not valid in an exact browser origin"
    );
    let candidate = raw.trim();
    eyre::ensure!(!candidate.is_empty(), "origin is empty");
    eyre::ensure!(
        !candidate.eq_ignore_ascii_case("null"),
        "`null` is not a trusted browser origin"
    );
    eyre::ensure!(
        !candidate.contains('*'),
        "wildcards are not allowed; configure each exact origin"
    );
    eyre::ensure!(
        !candidate.contains('\\'),
        "backslashes are not valid in an exact browser origin"
    );

    let parsed =
        Url::parse(candidate).map_err(|error| eyre::eyre!("invalid origin URL: {error}"))?;
    eyre::ensure!(
        matches!(parsed.scheme(), "http" | "https"),
        "scheme must be http or https"
    );
    eyre::ensure!(parsed.host().is_some(), "origin must include a host");

    // `Url::username()` cannot distinguish no userinfo from an explicitly
    // empty username (`https://@host`), so also inspect the raw authority.
    let authority_and_suffix = candidate
        .find("://")
        .map(|scheme_end| &candidate[scheme_end + 3..])
        .ok_or_else(|| eyre::eyre!("origin must use `scheme://host` syntax"))?;
    let authority_end = authority_and_suffix
        .find(['/', '?', '#'])
        .unwrap_or(authority_and_suffix.len());
    let authority = &authority_and_suffix[..authority_end];
    let raw_suffix = &authority_and_suffix[authority_end..];
    eyre::ensure!(
        !authority.contains('@') && parsed.username().is_empty() && parsed.password().is_none(),
        "userinfo is not allowed in an origin"
    );
    eyre::ensure!(
        parsed.path() == "/",
        "origin must not include a non-root path"
    );
    eyre::ensure!(parsed.query().is_none(), "origin must not include a query");
    eyre::ensure!(
        parsed.fragment().is_none(),
        "origin must not include a fragment"
    );
    eyre::ensure!(
        raw_suffix.is_empty() || raw_suffix == "/",
        "origin must contain only scheme, authority, and an optional root slash"
    );

    Ok(parsed.origin().ascii_serialization())
}

/// Resolve the effective operator/loopback origin list at serve startup.
///
/// A non-empty `OCTOS_APPUI_ALLOWED_ORIGINS` value replaces the config list;
/// an absent or whitespace-only value leaves config authoritative. The
/// bound HTTP port's three loopback spellings are appended automatically.
/// HTTP serve resolves an ephemeral `--port 0` before calling this helper;
/// a literal `0` is only meaningful to non-HTTP callers and adds no origin.
pub fn resolve_appui_allowed_origins(
    configured: &[String],
    env_value: Option<&str>,
    serve_port: u16,
) -> eyre::Result<Vec<String>> {
    let env_override = env_value.filter(|value| !value.trim().is_empty());
    let selected: Vec<&str> = match env_override {
        Some(value) => value.split(',').collect(),
        None => configured.iter().map(String::as_str).collect(),
    };

    let source = if env_override.is_some() {
        "OCTOS_APPUI_ALLOWED_ORIGINS"
    } else {
        "appui.allowed_origins"
    };
    let mut normalized = Vec::new();
    let mut seen = HashSet::new();
    for (index, raw) in selected.into_iter().enumerate() {
        let origin = normalize_appui_origin(raw)
            .map_err(|error| eyre::eyre!("{source}[{index}] is invalid: {error}"))?;
        if seen.insert(origin.clone()) {
            normalized.push(origin);
        }
    }

    if serve_port != 0 {
        for raw in [
            format!("http://127.0.0.1:{serve_port}"),
            format!("http://localhost:{serve_port}"),
            format!("http://[::1]:{serve_port}"),
        ] {
            let origin = normalize_appui_origin(&raw)
                .expect("generated loopback origins are valid exact HTTP origins");
            if seen.insert(origin.clone()) {
                normalized.push(origin);
            }
        }
    }

    Ok(normalized)
}

/// Build the axum router with all API routes.
pub fn build_router(state: Arc<AppState>) -> Router {
    // Restrict CORS to an explicit allowlist of known origins.
    // Do NOT use suffix matching (e.g. ends_with(".ominix.io")) — a hijacked
    // subdomain would pass the check and enable cross-origin requests.
    //
    // The allowlist combines `state.base_domain` compatibility entries with
    // the startup-normalized AppUI deployment/loopback origins. The same
    // composition is used by both WebSocket gates. CORS intentionally does
    // not call `allow_credentials`: bearer/work-secret auth is an independent
    // layer and must not become ambient browser authority.
    let allowed_origins: Arc<Vec<String>> = Arc::new(state_browser_origin_allowlist(&state));
    let cors = {
        let allowed = allowed_origins.clone();
        CorsLayer::new()
            .allow_origin(tower_http::cors::AllowOrigin::predicate(
                move |origin, _| {
                    let o = origin.to_str().unwrap_or("");
                    allowed.iter().any(|s| s == o)
                },
            ))
            .allow_methods(tower_http::cors::Any)
            // `Authorization` is a Fetch non-wildcard request header, so
            // `Access-Control-Allow-Headers: *` does not authorize the bearer
            // preflight used by AppUI. Mirror the browser's requested header
            // names after the exact Origin predicate has accepted the request.
            .allow_headers(tower_http::cors::AllowHeaders::mirror_request())
    };

    // Public auth endpoints (no auth required)
    //
    // `/api/auth/solo*` are the no-password solo login routes. They are
    // public by design — no credential exists yet on a fresh local install
    // — and fail closed inside the handlers (`solo_auth::solo_login_allowed`)
    // unless the host is Local-solo AND the peer is loopback.
    let auth_api = Router::new()
        .route("/api/auth/status", get(auth_handlers::auth_status))
        .route("/api/auth/send-code", post(auth_handlers::send_code))
        .route("/api/auth/verify", post(auth_handlers::verify))
        .route("/api/auth/solo", post(solo_auth::solo_login))
        .route("/api/auth/solo/create", post(solo_auth::solo_create))
        .route("/api/auth/logout", post(auth_handlers::logout));

    // Chat + status API (existing)
    //
    // Transport history:
    // - M9-α-5/α-6 (ADR PR #830 / audit issue #845): the chat SSE
    //   transport (`POST /api/chat?stream=true`, `GET /api/chat/stream`,
    //   `GET /api/sessions/:id/events/stream`) was deleted.
    // - Cleanup PR #908: the legacy text-frame `/api/ws` was retired
    //   (no live clients and it never carried the UI Protocol v1 wire
    //   format).
    // - Cleanup follow-up to #908: the surviving sync REST endpoint
    //   `POST /api/chat` was retired once the last callers
    //   (coding_multi_session integration test, three e2e specs,
    //   and the former M4.1A live-validation helper) migrated to the
    //   canonical WS path.
    //
    // The sole chat transport is `/api/ui-protocol/ws`. The
    // harness/admin `/api/events/harness` SSE endpoint is unrelated to
    // chat and remains.
    //
    // M12 Phase D-5 (ADR PR #910 / audit PR #911): the auxiliary
    // session/status REST surface has been retired and replaced by the
    // WS UI Protocol v1 RPC methods on `/api/ui-protocol/ws`:
    //
    //   GET    /api/sessions                          → session/list
    //   GET    /api/sessions/{id}/messages            → session/messages_page
    //   GET    /api/sessions/{id}/status              → session/status.get
    //   GET    /api/sessions/{id}/files               → session/files.list
    //   GET    /api/sessions/{id}/tasks               → session/tasks.list
    //   GET    /api/sessions/{id}/workspace-contract  → session/workspace.get
    //   PATCH  /api/sessions/{id}/title               → session/title.set
    //   DELETE /api/sessions/{id}                     → session/delete
    //   GET    /api/status                            → system/status.get
    //
    // The handler functions are retained as private helpers because the
    // WS dispatcher in `ui_protocol.rs` still reuses them to back the
    // RPC methods above; only the REST route registrations are dropped.
    // Auth (`/api/auth/*`), blob (`/api/files/*`), task-control
    // (`/api/tasks/*`), chat ingress (`/api/ui-protocol/ws`), uploads,
    // and site-preview remain REST per the ADR.
    let chat_api = Router::new()
        .route("/api/events/harness", get(events_harness::events_harness))
        .route(
            "/api/ui-protocol/ws",
            get(ui_protocol_transport::ws_handler),
        )
        .route(
            "/api/upload",
            post(handlers::upload).layer(DefaultBodyLimit::max(100 * 1024 * 1024)),
        )
        .route(
            "/api/site-files/upload",
            post(handlers::upload_site_files).layer(DefaultBodyLimit::max(100 * 1024 * 1024)),
        )
        .route(
            "/api/site-preview/{session_id}/{site_slug}",
            get(handlers::serve_site_preview_root),
        )
        .route(
            "/api/site-preview/{session_id}/{site_slug}/",
            get(handlers::serve_site_preview_root),
        )
        .route(
            "/api/site-preview/{session_id}/{site_slug}/{*path}",
            get(handlers::serve_site_preview_path),
        )
        // Issue #994 (P0 sev2 cross-tenant data read): these routes
        // used to live on the unauthenticated `public` branch below
        // and resolved profile + session purely from the URL tuple.
        // They now require user auth and the handler asserts that
        // the authenticated identity owns the route's `profile_id`
        // AND the route's `session_id` resolves to a workspace under
        // that profile's data directory — see
        // [`handlers::serve_owned_site_preview_root`].
        .route(
            "/api/preview/{profile_id}/{session_id}/{site_slug}",
            get(handlers::serve_owned_site_preview_root),
        )
        .route(
            "/api/preview/{profile_id}/{session_id}/{site_slug}/",
            get(handlers::serve_owned_site_preview_root),
        )
        .route(
            "/api/preview/{profile_id}/{session_id}/{site_slug}/{*path}",
            get(handlers::serve_owned_site_preview_path),
        )
        .route("/api/files/list", get(handlers::list_content_files))
        .route("/api/files/mutate", post(handlers::mutate_file))
        .route(
            "/api/slides/edits",
            get(handlers::get_slide_edits).put(handlers::save_slide_edits),
        )
        .route("/api/files/{filename}", get(handlers::serve_file))
        .route("/api/files", get(handlers::serve_file_by_query))
        // M7.9 / W2 — task supervisor exposure (kept REST). NOT an AppUI
        // duplicate of the WS `task/cancel` method: this is the channel/CLI
        // task-cancel path, also backed by the octos-bus API channel
        // (crates/octos-bus/src/api_channel.rs). See octos#1371 + spec §11.
        .route("/api/tasks/{task_id}/cancel", post(handlers::cancel_task))
        .route(
            "/api/tasks/{task_id}/restart-from-node",
            post(handlers::restart_task_from_node),
        );

    // User self-service endpoints (user or admin auth)
    let my_api = Router::new()
        .route("/api/my/profile", get(auth_handlers::my_profile))
        .route("/api/my/profile", put(auth_handlers::update_my_profile))
        .route("/api/my/profile/qr", get(auth_handlers::my_profile_qr))
        // Reply-voice selection: list synthesizable voices + set this user's
        // sticky default. Both need the caller's identity, so they live in the
        // authenticated `my_api` group.
        .route("/api/voices", get(auth_handlers::list_voices))
        .route("/api/my/voice", put(auth_handlers::set_my_voice))
        // Per-tenant voice-assistant pre-flight: ASR + LLM + (route-aware) TTS.
        .route("/api/voice/readiness", get(auth_handlers::voice_readiness))
        .route("/api/private-asr/grant", post(private_asr::browser_grant))
        // Generic profile-scoped text-to-speech synthesis.
        .route(
            "/api/voice/synthesize",
            post(auth_handlers::synthesize_speech),
        )
        // Memory + Cron panel REST routes retired in favor of the UI Protocol
        // methods (`memory/overview`, `memory/entity`, `cron/list`,
        // `cron/toggle`, gated by `auxiliary.rest_to_ws.v1`), which wrap the
        // SAME `memory_panel::*` / `cron_panel::*` handlers over the WS
        // transport. `cron/list` is now byte-budget-bounded (row + serialized
        // caps with a `truncated` signal), matching `memory/overview`, so it is
        // safe as the sole transport. Mirrors the earlier `/api/my/content` →
        // `content/*` retirement (M12 Phase D-5): one implementation, one
        // transport.
        .route("/api/my/soul", get(auth_handlers::my_soul))
        .route("/api/my/soul", put(auth_handlers::update_my_soul))
        .route("/api/my/soul", delete(auth_handlers::delete_my_soul))
        // M12 Phase D-5: `/api/my/content` (list), `/api/my/content/{id}`
        // (delete), and `/api/my/content/bulk-delete` retired in favor of
        // WS RPC methods `content/list`, `content/delete`, and
        // `content/bulk_delete` on `/api/ui-protocol/ws`. The blob read
        // endpoints (`/{id}/thumbnail`, `/{id}/body`) remain REST per ADR.
        .route(
            "/api/my/content/{id}/thumbnail",
            get(auth_handlers::my_content_thumbnail),
        )
        .route(
            "/api/my/content/{id}/body",
            get(auth_handlers::my_content_body),
        )
        .route(
            "/api/my/profile/start",
            post(auth_handlers::start_my_gateway),
        )
        .route("/api/my/profile/stop", post(auth_handlers::stop_my_gateway))
        .route(
            "/api/my/profile/restart",
            post(auth_handlers::restart_my_gateway),
        )
        .route(
            "/api/my/profile/status",
            get(auth_handlers::my_gateway_status),
        )
        .route(
            "/api/my/profile/matrix/invites",
            get(auth_handlers::my_matrix_invites),
        )
        .route(
            "/api/my/profile/matrix/test",
            post(auth_handlers::test_my_matrix_connection),
        )
        .route(
            "/api/my/profile/matrix/invites/{room_id}/accept",
            post(auth_handlers::accept_my_matrix_invite),
        )
        .route(
            "/api/my/profile/matrix/invites/{room_id}/reject",
            post(auth_handlers::reject_my_matrix_invite),
        )
        .route(
            "/api/my/profile/matrix/invites/{room_id}/dismiss",
            post(auth_handlers::dismiss_my_matrix_invite),
        )
        .route("/api/my/profile/logs", get(auth_handlers::my_gateway_logs))
        .route(
            "/api/my/profile/metrics",
            get(auth_handlers::my_provider_metrics),
        )
        .route("/api/my/usage", get(usage::my_usage))
        .route(
            "/api/my/usage/sessions/{session_id}",
            get(usage::my_session_usage),
        )
        .route(
            "/api/my/profile/skills",
            get(auth_handlers::my_profile_skills),
        )
        .route(
            "/api/my/profile/skills/registry",
            get(auth_handlers::my_profile_skill_registry),
        )
        .route(
            "/api/my/profile/skills",
            post(auth_handlers::install_my_profile_skill),
        )
        .route(
            "/api/my/profile/skills/{name}",
            delete(auth_handlers::remove_my_profile_skill),
        )
        .route("/api/auth/me", get(auth_handlers::me))
        // Admin/config plane (kept REST): the web administration settings
        // use these endpoints. They functionally
        // overlap `profile/llm/*` but serve the REST-based admin surface, which
        // is intentionally outside the M12 WS migration scope. See octos#1371.
        .route("/api/my/test-provider", post(admin::test_provider))
        .route("/api/my/provider-models", post(admin::provider_models))
        .route("/api/my/test-search", post(admin::test_search))
        .route("/api/my/model-limits", get(admin::model_limits))
        .route(
            "/api/my/profile/accounts",
            get(auth_handlers::my_sub_accounts),
        )
        .route(
            "/api/my/profile/accounts",
            post(auth_handlers::create_my_sub_account),
        )
        .route(
            "/api/my/profile/accounts/{id}",
            get(auth_handlers::my_sub_account),
        )
        .route(
            "/api/my/profile/accounts/{id}",
            put(auth_handlers::update_my_sub_account),
        )
        .route(
            "/api/my/profile/accounts/{id}/start",
            post(auth_handlers::start_my_sub_gateway),
        )
        .route(
            "/api/my/profile/accounts/{id}/stop",
            post(auth_handlers::stop_my_sub_gateway),
        )
        // Self-service tenant registration (user-auth level)
        .route("/api/register", post(admin::register_tenant))
        .route(
            "/api/register/setup-script",
            get(admin::register_setup_script),
        )
        // Issue #1001 follow-up: signed-preview minting. Sits on the
        // authenticated `my_api` branch — the SPA dashboard already
        // has the user's bearer when it renders the iframe, so we
        // require auth at the mint step. The actual preview content
        // is served via the PUBLIC `/api/preview-signed/{token}/...`
        // route registered below (no auth middleware — the token IS
        // the credential). See
        // [`handlers::sign_preview`] for the auth/authorisation flow.
        .route("/api/my/preview/sign", post(handlers::sign_preview));

    // Admin API routes (admin auth only, 1MB body limit)
    let admin_api = Router::new()
        .layer(DefaultBodyLimit::max(1024 * 1024))
        .route("/api/admin/overview", get(admin::overview))
        .route("/api/admin/audit", get(admin_audit::list_audit))
        .route("/api/admin/profiles", get(admin::list_profiles))
        .route("/api/admin/profiles", post(admin::create_profile))
        .route("/api/admin/profiles/{id}", get(admin::get_profile))
        .route("/api/admin/profiles/{id}", put(admin::update_profile))
        .route("/api/admin/profiles/{id}", delete(admin::delete_profile))
        .route(
            "/api/admin/profiles/{id}/purge",
            post(purge::purge_profile_handler),
        )
        .route(
            "/api/admin/profiles/by-node/{node_name}/purge",
            post(purge::purge_by_node_handler),
        )
        .route("/api/admin/profiles/{id}/start", post(admin::start_gateway))
        .route("/api/admin/profiles/{id}/stop", post(admin::stop_gateway))
        .route(
            "/api/admin/profiles/{id}/restart",
            post(admin::restart_gateway),
        )
        .route(
            "/api/admin/profiles/{id}/status",
            get(admin::gateway_status),
        )
        .route("/api/admin/profiles/{id}/logs", get(admin::gateway_logs))
        .route(
            "/api/admin/profiles/{id}/metrics",
            get(admin::provider_metrics),
        )
        .route("/api/admin/usage", get(usage::admin_usage))
        .route(
            "/api/admin/profiles/{id}/usage",
            get(usage::admin_profile_usage),
        )
        .route(
            "/api/admin/profiles/{id}/usage/sessions/{session_id}",
            get(usage::admin_profile_session_usage),
        )
        .route("/api/admin/test-provider", post(admin::test_provider))
        // `octos serve --host-managed`: the host enables a one-time pairing
        // code for the EXTERNAL token while its pairing UI is open.
        .route(
            "/api/admin/host/pairing",
            post(host_managed::enable_pairing).delete(host_managed::disable_pairing),
        )
        .route("/api/admin/start-all", post(admin::start_all))
        .route("/api/admin/stop-all", post(admin::stop_all))
        // First-run setup wizard
        .route("/api/admin/token/status", get(admin_setup::token_status))
        .route("/api/admin/token/rotate", post(admin_setup::rotate_token))
        .route(
            "/api/admin/token/email",
            post(admin_setup::post_token_email),
        )
        .route("/api/admin/setup/state", get(admin_setup::get_setup_state))
        .route("/api/admin/setup/step", post(admin_setup::post_setup_step))
        .route(
            "/api/admin/setup/complete",
            post(admin_setup::post_setup_complete),
        )
        .route("/api/admin/setup/skip", post(admin_setup::post_setup_skip))
        // SMTP configuration
        .route("/api/admin/smtp", get(admin_setup::get_smtp))
        .route("/api/admin/smtp", post(admin_setup::post_smtp))
        .route("/api/admin/smtp/test", post(admin_setup::post_smtp_test))
        // Deployment mode
        .route(
            "/api/admin/deployment-mode",
            get(admin_setup::get_deployment_mode),
        )
        .route(
            "/api/admin/deployment-mode",
            post(admin_setup::post_deployment_mode),
        )
        .route(
            "/api/admin/deployment-mode/detect",
            get(admin_setup::get_deployment_mode_detect),
        )
        // Sub-account management
        .route(
            "/api/admin/profiles/{id}/accounts",
            get(admin::list_sub_accounts),
        )
        .route(
            "/api/admin/profiles/{id}/accounts",
            post(admin::create_sub_account),
        )
        // Skill management
        .route(
            "/api/admin/profiles/{id}/skills",
            get(admin::list_profile_skills),
        )
        .route(
            "/api/admin/profiles/{id}/skills",
            post(admin::install_profile_skill),
        )
        .route(
            "/api/admin/profiles/{id}/skills/{name}",
            delete(admin::remove_profile_skill),
        )
        // User management
        .route("/api/admin/users", get(user_admin::list_users))
        .route(
            "/api/admin/users/{id}",
            delete(user_admin::delete_user).patch(user_admin::update_user),
        )
        .route(
            "/api/admin/allowed-emails",
            get(user_admin::list_allowed_emails),
        )
        .route(
            "/api/admin/allowed-emails",
            post(user_admin::add_allowed_email),
        )
        .route(
            "/api/admin/allowed-emails/{email}",
            delete(user_admin::delete_allowed_email),
        )
        // Session & cron diagnostics
        .route(
            "/api/admin/profiles/{id}/sessions",
            get(admin::list_sessions),
        )
        .route(
            "/api/admin/profiles/{id}/sessions/read",
            get(admin::read_session),
        )
        .route("/api/admin/profiles/{id}/cron", get(admin::list_cron_jobs))
        .route(
            "/api/admin/profiles/{id}/config-check",
            get(admin::config_check),
        )
        // System metrics
        .route("/api/admin/system/metrics", get(admin::system_metrics))
        .route("/api/admin/serve/logs", get(admin::serve_logs))
        .route("/api/admin/operator/summary", get(admin::operator_summary))
        .route("/api/admin/operator/tasks", get(admin::operator_tasks))
        // Monitor control
        .route("/api/admin/monitor/status", get(admin::monitor_status))
        .route("/api/admin/monitor/watchdog", post(admin::toggle_watchdog))
        .route("/api/admin/monitor/alerts", post(admin::toggle_alerts))
        .route(
            "/api/admin/monitor/profiles/{id}",
            post(admin::update_profile_monitor),
        )
        // OMiniX runtime installer/repair aliases. Kept outside the
        // platform-skills dynamic segment so the repair UI has a stable
        // orchestration endpoint.
        .route(
            "/api/admin/ominix/runtime",
            get(admin::platform_runtime_status),
        )
        .route(
            "/api/admin/ominix/repair",
            post(admin::platform_runtime_repair),
        )
        .route(
            "/api/admin/ominix/install",
            post(admin::platform_runtime_install),
        )
        .route(
            "/api/admin/ominix/bootstrap",
            post(admin::platform_runtime_bootstrap),
        )
        // Platform skills management
        .route(
            "/api/admin/platform-skills",
            get(admin::list_platform_skills),
        )
        .route(
            "/api/admin/platform-skills/{name}/install",
            post(admin::install_platform_skill),
        )
        .route(
            "/api/admin/platform-skills/{name}",
            delete(admin::remove_platform_skill),
        )
        .route(
            "/api/admin/platform-skills/{name}/health",
            get(admin::platform_skill_health),
        )
        // ominix-api service management
        .route(
            "/api/admin/platform-skills/ominix-api/start",
            post(admin::platform_service_start),
        )
        .route(
            "/api/admin/platform-skills/ominix-api/stop",
            post(admin::platform_service_stop),
        )
        .route(
            "/api/admin/platform-skills/ominix-api/restart",
            post(admin::platform_service_restart),
        )
        .route(
            "/api/admin/platform-skills/ominix-api/logs",
            get(admin::platform_service_logs),
        )
        .route(
            "/api/admin/platform-skills/ominix-api/runtime",
            get(admin::platform_runtime_status),
        )
        .route(
            "/api/admin/platform-skills/ominix-api/repair",
            post(admin::platform_runtime_repair),
        )
        .route(
            "/api/admin/platform-skills/ominix-api/install",
            post(admin::platform_runtime_install),
        )
        .route(
            "/api/admin/platform-skills/ominix-api/bootstrap",
            post(admin::platform_runtime_bootstrap),
        )
        // Model management (proxy to ominix-api)
        .route(
            "/api/admin/platform-skills/ominix-api/models",
            get(admin::platform_models_catalog),
        )
        .route(
            "/api/admin/platform-skills/ominix-api/models/download",
            post(admin::platform_models_download),
        )
        .route(
            "/api/admin/platform-skills/ominix-api/models/remove",
            post(admin::platform_models_remove),
        )
        .route(
            "/api/admin/platform-skills/ominix-api/models/available",
            get(admin::platform_models_available),
        )
        .route(
            "/api/admin/platform-skills/ominix-api/models/enable",
            post(admin::platform_models_enable),
        )
        .route(
            "/api/admin/platform-skills/ominix-api/models/disable",
            post(admin::platform_models_disable),
        )
        // System update
        .route("/api/admin/system/version", post(admin::system_version))
        .route("/api/admin/system/update", post(admin::system_update))
        // Model limits (from model_limits.json)
        .route("/api/admin/model-limits", get(admin::model_limits))
        // Tunnel tenant management
        .route("/api/admin/tenants", get(admin::list_tenants))
        .route("/api/admin/tenants", post(admin::create_tenant))
        .route("/api/admin/tenants/{id}", get(admin::get_tenant))
        .route("/api/admin/tenants/{id}", delete(admin::delete_tenant))
        .route(
            "/api/admin/tenants/{id}/setup-script",
            get(admin::tenant_setup_script),
        );

    // Conditionally enable admin shell endpoint (disabled by default).
    let admin_api = if state.allow_admin_shell {
        tracing::warn!(
            "admin shell endpoint enabled (POST /api/admin/shell). \
             Disable with allow_admin_shell = false in config for production."
        );
        admin_api.route("/api/admin/shell", post(admin::admin_shell))
    } else {
        admin_api
    };

    // Determine whether auth middleware is needed (include rotated admin_token.json).
    let has_auth = state.auth_token.is_some()
        || state.auth_manager.is_some()
        || state.admin_token_store.exists();

    // Build the authenticated routes
    let protected = if has_auth {
        // Routes requiring user-level auth (user session OR admin token)
        let user_routes = my_api.merge(chat_api).layer(middleware::from_fn_with_state(
            state.clone(),
            user_auth_middleware,
        ));

        // Routes requiring admin-level auth (admin token only)
        let admin_routes = admin_api.layer(middleware::from_fn_with_state(
            state.clone(),
            admin_auth_middleware,
        ));

        user_routes.merge(admin_routes)
    } else {
        // No auth configured — all routes accessible
        my_api.merge(chat_api).merge(admin_api)
    };

    // Webhook proxy routes (unauthenticated — Feishu servers can't authenticate)
    let webhook_routes = Router::new()
        .route(
            "/webhook/feishu/{profile_id}",
            post(webhook_proxy::feishu_webhook_proxy),
        )
        .route(
            "/webhook/automation/{profile_id}/{job_id}",
            post(super::automation_webhook_auth::receive).layer(
                axum::extract::DefaultBodyLimit::max(super::automation_webhook_auth::MAX_BYTES),
            ),
        );

    // Metrics route — protected when auth is configured, public otherwise
    let metrics_route = Router::new().route("/metrics", get(metrics::metrics_handler));
    let metrics_route = if has_auth {
        metrics_route.layer(middleware::from_fn_with_state(
            state.clone(),
            user_auth_middleware,
        ))
    } else {
        metrics_route
    };

    // Public version/health endpoints (no auth required)
    let version_routes = Router::new()
        .route("/api/version", get(handlers::version))
        .route("/health", get(handlers::health));

    // One-time pairing (WEB-PAIRING-CONTRACT-5100) — unauthenticated and
    // LOOPBACK ONLY. These sit beside `/health` in the public group on
    // purpose: they are how a local web client OBTAINS the bearer token, not
    // a second way to bypass it — every authenticated route above keeps its
    // middleware untouched. Both handlers answer 404 (never 403) to a
    // non-loopback or proxied peer, and 404 when this deployment minted no
    // code, which a client reads as "pairing not supported".
    let pairing_routes = Router::new()
        .route("/pair/info", get(pairing::pair_info))
        .route("/pair/claim", post(pairing::pair_claim));

    // Internal endpoint for frps server plugin (no auth — called by frps on localhost)
    let internal_routes =
        Router::new().route("/api/internal/frps-auth", post(frps_plugin::frps_auth));

    // Unauthenticated routes (static files + auth endpoints + webhook proxy + internal)
    //
    // Issue #994 (P0 sev2 cross-tenant data read): `/api/preview/...`
    // used to live here. It now sits on the authenticated `chat_api`
    // group above — the handler asserts identity-owns-profile +
    // session-belongs-to-profile, so the URL tuple is no longer
    // sufficient to read another tenant's built site.
    //
    // Issue #1001 follow-up: the signed-URL preview route
    // `/api/preview-signed/{token}/{*path}` lives here so the SPA
    // iframe can GET it without `Authorization: Bearer ...`. The
    // token itself is the credential — `handlers::serve_signed_preview`
    // looks the token up in `AppState.preview_tokens`, re-validates the
    // issuer bearer, and re-checks identity ↔ profile authorisation
    // before serving content. Daemon restart drops the token cache and
    // every outstanding preview link invalidates with it.
    let public = Router::new()
        .merge(metrics_route)
        .merge(auth_api)
        .route(
            "/api/preview-signed/{token}",
            get(handlers::serve_signed_preview_root),
        )
        .route(
            "/api/preview-signed/{token}/",
            get(handlers::serve_signed_preview_root),
        )
        .route(
            "/api/preview-signed/{token}/{*path}",
            get(handlers::serve_signed_preview),
        )
        .route(
            "/v1/session_ingress/ws/{session_id}",
            get(session_ingress::ws_handler),
        )
        .merge(webhook_routes)
        .merge(version_routes)
        .merge(pairing_routes)
        .merge(internal_routes);

    // Layer 1 defence for issue #995 — the strip middleware runs OUTSIDE
    // every other route layer so an unauthenticated request can never
    // see an attacker-supplied `X-Profile-Id` on its way to a handler
    // (handler-level Layer 2 in `handlers::decide_resolved_profile_id`
    // is the second line of defence). Loopback / private connections are
    // considered trusted; everything else has the header stripped before
    // any handler / auth middleware runs.
    public
        .merge(protected)
        .fallback(static_files::static_handler)
        .layer(middleware::from_fn(strip_untrusted_profile_id_middleware))
        .layer(TraceLayer::new_for_http().make_span_with(make_http_trace_span))
        .layer(cors)
        // Outermost: a host-managed server answers only requests that name
        // its loopback listener in `Host` (DNS rebinding). No-op otherwise.
        .layer(middleware::from_fn_with_state(
            state.clone(),
            host_managed::host_header_guard,
        ))
        .with_state(state)
}

/// Cached parsed list of trusted-proxy CIDRs from `OCTOS_TRUSTED_PROXY_CIDRS`.
///
/// Initialised once on first call. Empty if the env var is unset or no
/// entries parse. Each entry is `(network address as 16-byte big-endian, prefix bits)`,
/// with IPv4 mapped into the IPv4-in-IPv6 prefix (`::ffff:0:0/96`) so the
/// matcher can run a single big-endian bit comparison regardless of family.
fn trusted_proxy_cidrs() -> &'static [TrustedProxyCidr] {
    use std::sync::OnceLock;
    static CACHE: OnceLock<Vec<TrustedProxyCidr>> = OnceLock::new();
    CACHE
        .get_or_init(|| {
            let raw = std::env::var("OCTOS_TRUSTED_PROXY_CIDRS").unwrap_or_default();
            let mut out = Vec::new();
            for entry in raw.split(',') {
                let entry = entry.trim();
                if entry.is_empty() {
                    continue;
                }
                match parse_cidr(entry) {
                    Some(cidr) => out.push(cidr),
                    None => tracing::warn!(
                        target: "octos::api::auth",
                        cidr = %entry,
                        "OCTOS_TRUSTED_PROXY_CIDRS entry could not be parsed; ignoring"
                    ),
                }
            }
            out
        })
        .as_slice()
}

/// Parsed trusted-proxy CIDR — IPv4 entries are normalised into the
/// IPv4-mapped-IPv6 space so a single 128-bit big-endian comparison
/// handles both families.
#[derive(Clone, Copy, Debug)]
struct TrustedProxyCidr {
    network: [u8; 16],
    prefix_bits: u8,
}

fn parse_cidr(entry: &str) -> Option<TrustedProxyCidr> {
    let (addr, prefix) = entry.split_once('/')?;
    let addr: std::net::IpAddr = addr.trim().parse().ok()?;
    let prefix: u8 = prefix.trim().parse().ok()?;

    let (octets, max_prefix) = match addr {
        std::net::IpAddr::V4(v4) => {
            // Map IPv4 into ::ffff:V4 (16 bytes, big-endian).
            let mut buf = [0u8; 16];
            buf[10] = 0xff;
            buf[11] = 0xff;
            buf[12..16].copy_from_slice(&v4.octets());
            (buf, 32u8)
        }
        std::net::IpAddr::V6(v6) => (v6.octets(), 128u8),
    };

    if prefix > max_prefix {
        return None;
    }

    // For IPv4 entries the prefix is on the last 32 bits, so add the
    // 96-bit IPv4-mapped prefix.
    let effective_prefix = match addr {
        std::net::IpAddr::V4(_) => 96 + prefix,
        std::net::IpAddr::V6(_) => prefix,
    };

    Some(TrustedProxyCidr {
        network: mask_to_prefix(octets, effective_prefix),
        prefix_bits: effective_prefix,
    })
}

fn mask_to_prefix(octets: [u8; 16], prefix_bits: u8) -> [u8; 16] {
    let mut out = octets;
    let full_bytes = (prefix_bits / 8) as usize;
    let remaining_bits = prefix_bits % 8;
    for byte in out.iter_mut().skip(full_bytes) {
        *byte = 0;
    }
    if full_bytes < 16 && remaining_bits > 0 {
        let mask = 0xffu8 << (8 - remaining_bits);
        out[full_bytes] = octets[full_bytes] & mask;
    }
    out
}

fn ip_matches_cidr(ip: std::net::IpAddr, cidr: &TrustedProxyCidr) -> bool {
    let octets = match ip {
        std::net::IpAddr::V4(v4) => {
            let mut buf = [0u8; 16];
            buf[10] = 0xff;
            buf[11] = 0xff;
            buf[12..16].copy_from_slice(&v4.octets());
            buf
        }
        std::net::IpAddr::V6(v6) => v6.octets(),
    };
    mask_to_prefix(octets, cidr.prefix_bits) == cidr.network
}

/// Decide whether a remote address is a trusted reverse-proxy.
///
/// The wildcard Caddy ingress in `scripts/install.sh` runs on the same
/// host as the daemon and `reverse_proxy localhost:NN`, so the
/// `X-Profile-Id` it sets always arrives over loopback. The fleet's
/// trust model is therefore: loopback ⇒ trusted, anything else ⇒ untrusted
/// unless the operator explicitly opts in via `OCTOS_TRUSTED_PROXY_CIDRS`
/// (a comma-separated list of CIDRs).
///
/// `None` for the remote addr means we couldn't read `ConnectInfo` —
/// e.g. axum tests built with `into_make_service()` rather than
/// `into_make_service_with_connect_info()`. In production this never
/// happens (`commands::serve` always uses the connect-info variant); in
/// tests we treat missing connect-info as untrusted so the strip path
/// is exercised. Tests that want to simulate a loopback hop must use
/// `into_make_service_with_connect_info::<SocketAddr>()`.
pub(crate) fn is_trusted_proxy_addr(addr: Option<std::net::IpAddr>) -> bool {
    let Some(addr) = addr else {
        return false;
    };
    if addr.is_loopback() {
        return true;
    }
    let cidrs = trusted_proxy_cidrs();
    cidrs.iter().any(|cidr| ip_matches_cidr(addr, cidr))
}

/// Middleware: strip `X-Profile-Id` from requests that did not originate
/// from a trusted proxy.
///
/// This is the Layer 1 defence for issue #995. The header is meant to be
/// set by the operator's Caddy ingress, which talks to the daemon over
/// loopback — so anything not from loopback / a configured trusted
/// proxy is treated as forged and the header is removed before any
/// handler or downstream middleware can see it.
async fn strip_untrusted_profile_id_middleware(
    mut req: axum::http::Request<axum::body::Body>,
    next: Next,
) -> axum::response::Response {
    let remote_ip = req
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|ci| ci.0.ip());

    if !is_trusted_proxy_addr(remote_ip) && req.headers().contains_key("x-profile-id") {
        let raw = req
            .headers()
            .get("x-profile-id")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        req.headers_mut().remove("x-profile-id");
        tracing::warn!(
            target: "octos::api::auth",
            remote_addr = ?remote_ip,
            stripped_value = %raw,
            path = %request_log_path(&req),
            "X-Profile-Id stripped: request not from a trusted proxy (#995 hardening)"
        );
    }

    next.run(req).await
}

/// Constant-time byte comparison for auth tokens (no length leak) — the
/// canonical helper lives in octos-core (#2736); re-exported here for the
/// router's auth callers.
pub(crate) use octos_core::constant_time_eq;

/// Extract bearer token from request headers or query params.
///
/// Header path: `Authorization: Bearer <token>` — taken byte-for-byte
/// (HTTP header values are NOT percent-encoded).
///
/// Subprotocol path: `Sec-WebSocket-Protocol: octos-ui, octos.bearer.<token>`
/// — how a browser WebSocket sends a bearer without putting it in the URL.
/// Preferred over the query path.
///
/// Query path: `?token=<value>` or `?_token=<value>` — used by SSE,
/// `EventSource`, `<img src>`, and WebSocket clients that cannot set
/// custom headers. Per [issue #1010](https://github.com/octos-org/octos/issues/1010),
/// the raw query value is **percent-decoded** before comparison. The
/// raw URI fragment may contain `%21` for `!`, `%2B` for `+`, `%2F`
/// for `/`, etc. — without decoding, a token like
/// `Octos-E2E-Strong-Token-2026-XYZ-123!` arrives as
/// `…123%21`, never matches the stored token, and the auth middleware
/// silently 401s the upgrade while REST callers (header path) work.
///
/// Decode semantics are RFC 3986 percent-decode-only — `+` stays
/// literal `+`, only `%XX` triples are decoded — so the two auth paths
/// accept the same token format. `application/x-www-form-urlencoded`
/// (`+` → space) would break tokens containing `+`.
fn route_allows_query_token(path: &str) -> bool {
    path.starts_with("/api/ui-protocol")
        || path.starts_with("/api/files")
        || path.starts_with("/api/preview")
        || path.starts_with("/api/upload")
        || path.starts_with("/api/audio")
        || path == "/api/my/profile/logs"
        || path == "/api/events/harness"
        || path
            .strip_prefix("/api/admin/profiles/")
            .and_then(|rest| rest.strip_suffix("/logs"))
            .is_some_and(|id| !id.is_empty() && !id.contains('/'))
        || path.ends_with("/events")
        || path.ends_with("/stream")
}

fn trust_proxy_profile_header_enabled() -> bool {
    env_flag_enabled("OCTOS_TRUST_PROXY_PROFILE_HEADER") || !trusted_proxy_cidrs().is_empty()
}

fn extract_token(req: &axum::http::Request<axum::body::Body>) -> String {
    let query = route_allows_query_token(req.uri().path())
        .then(|| req.uri().query())
        .flatten();
    extract_token_parts(req.headers(), query)
}

pub(super) fn extract_token_parts(headers: &axum::http::HeaderMap, query: Option<&str>) -> String {
    // Try Authorization header first
    let header_token = headers
        .get("authorization")
        .and_then(|v: &HeaderValue| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .unwrap_or("");
    if !header_token.is_empty() {
        return header_token.to_string();
    }

    // Then a browser WebSocket's bearer subprotocol, which keeps the token
    // out of the URL (see [`bearer_subprotocol_token`]).
    if let Some(token) = bearer_subprotocol_token(headers) {
        return token.to_string();
    }

    // Fall back to ?token= or ?_token= query param (for SSE / EventSource / img tags)
    let query_token = query
        .and_then(|q| {
            q.split('&').find_map(|pair| {
                pair.strip_prefix("token=")
                    .or_else(|| pair.strip_prefix("_token="))
            })
        })
        .unwrap_or("");

    // RFC 3986 percent-decode (NOT form-decode — `+` stays literal).
    // `decode_utf8_lossy` substitutes U+FFFD for invalid UTF-8
    // sequences, which keeps the function infallible; downstream
    // constant-time comparison against stored ASCII tokens still
    // fails on garbage input.
    percent_encoding::percent_decode_str(query_token)
        .decode_utf8_lossy()
        .into_owned()
}

/// The UI Protocol WebSocket subprotocol a browser offers beside its bearer
/// entry. The server selects it, so the token entry is never echoed.
pub const UI_WS_SUBPROTOCOL: &str = "octos-ui";

/// Prefix of the bearer entry in `Sec-WebSocket-Protocol`.
pub const BEARER_SUBPROTOCOL_PREFIX: &str = "octos.bearer.";

/// Token from `Sec-WebSocket-Protocol: octos-ui, octos.bearer.<token>`.
///
/// Browsers cannot set `Authorization` on a WebSocket, and `?token=` puts
/// the credential in the URL (history, proxies, logs). A subprotocol entry is
/// a header. The client must also offer [`UI_WS_SUBPROTOCOL`]: the server
/// selects that one, and a browser fails a handshake whose server picks none
/// of the offered protocols.
pub(crate) fn bearer_subprotocol_token(headers: &axum::http::HeaderMap) -> Option<&str> {
    headers
        .get_all(axum::http::header::SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .find_map(|entry| entry.trim().strip_prefix(BEARER_SUBPROTOCOL_PREFIX))
        .filter(|token| !token.is_empty())
}

/// Crate-public wrapper around [`resolve_identity`].
///
/// Exposed for the signed-preview re-validation in
/// [`crate::api::handlers::serve_signed_preview`]: the public
/// `/api/preview-signed/{token}/...` route lives OUTSIDE
/// `user_auth_middleware`, so it must re-resolve the issuer bearer
/// stored in the `PreviewTokens` grant on every request. A revoked
/// session ⇒ `None` ⇒ 403, which is how logout / session-delete
/// invalidates outstanding previews "for free".
pub(crate) async fn resolve_identity_public(state: &AppState, token: &str) -> Option<AuthIdentity> {
    resolve_identity(state, token).await
}

/// Resolve token to an AuthIdentity.
async fn resolve_identity(state: &AppState, token: &str) -> Option<AuthIdentity> {
    // A host-managed server knows exactly two credentials (see
    // `host_managed`): no admin-token store, test token or user sessions.
    if let Some(host_managed) = &state.host_managed {
        return host_managed.resolve(token);
    }
    if token.is_empty() {
        return None;
    }

    // A --shared solo listener is bound to loopback and publishes this
    // process-lifetime credential only in its owner-private discovery file.
    // It is independent of the dashboard's rotated admin credential.
    if state
        .ui_protocol
        .shared_instance_token
        .get()
        .is_some_and(|expected| constant_time_eq(token.as_bytes(), expected.as_bytes()))
    {
        return Some(AuthIdentity::Admin);
    }

    // 1. Check hashed admin-token store. When the file is present, it is
    //    authoritative for admin auth — the bootstrap token no longer works
    //    until an operator runs `octos admin reset-token`. A corrupt file
    //    fails closed (admin branch disabled; fall through to user-session).
    match state.admin_token_store.load() {
        Ok(Some(record)) => {
            if record.verify(token) {
                return Some(AuthIdentity::Admin);
            }
        }
        Ok(None) => {
            // 1a. No rotation yet — fall back to the config/env bootstrap token.
            if let Some(expected) = &state.auth_token {
                if constant_time_eq(token.as_bytes(), expected.as_bytes()) {
                    return Some(AuthIdentity::Admin);
                }
            }
        }
        Err(e) => {
            tracing::error!(error = ?e, "admin_token.json could not be loaded; admin auth disabled until fixed");
        }
    }

    // 1b. Check OCTOS_TEST_TOKEN for test/fixture builds only (never compiled into release prod).
    #[cfg(any(test, feature = "transport-test-fixtures"))]
    if let Ok(test_token) = std::env::var("OCTOS_TEST_TOKEN") {
        if !test_token.is_empty() && constant_time_eq(token.as_bytes(), test_token.as_bytes()) {
            return Some(AuthIdentity::User {
                id: "e2e-test".into(),
                account_created_at: None,
                role: UserRole::User,
            });
        }
    }

    // 2. Check user session
    if let Some(ref auth_mgr) = state.auth_manager {
        if let Some(user) = auth_mgr.validated_session_user(token).await {
            return Some(AuthIdentity::User {
                id: user.id,
                role: user.role,
                account_created_at: Some(user.created_at),
            });
        }
    }

    None
}

/// Record a user-auth rejection without logging URI query parameters or token
/// material. Browser WebSocket clients authenticate through `?token=...`, so
/// logging the complete [`axum::http::Uri`] would disclose the credential.
fn log_user_auth_rejection(method: &Method, path: &str, token: &str) {
    tracing::warn!(
        method = %method,
        path = %path,
        token_present = !token.is_empty(),
        "user auth rejected"
    );
}

/// Admin-level counterpart to [`log_user_auth_rejection`].
fn log_admin_auth_rejection(method: &Method, path: &str, token: &str) {
    tracing::warn!(
        method = %method,
        path = %path,
        token_present = !token.is_empty(),
        "admin auth rejected"
    );
}

/// Auth middleware for user-level access (user session or admin token).
///
/// Also accepts `X-Profile-Id` header as authentication for the chat API
/// routes when accessed through a reverse proxy (e.g. Caddy with per-profile
/// subdomains). The proxy sets this header to identify the profile.
async fn user_auth_middleware(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    mut req: axum::http::Request<axum::body::Body>,
    next: Next,
) -> Result<axum::response::Response, StatusCode> {
    let token = extract_token(&req);
    let method = req.method().clone();
    let uri = req.uri().clone();
    let profile_id = req
        .headers()
        .get("x-profile-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    // 1. Try token-based auth (admin token or OTP session)
    if let Some(identity) = resolve_identity(&state, &token).await {
        // Host-managed: the external token opens the UI Protocol socket and
        // nothing else (no uploads, files, profile or task REST routes).
        if state.host_managed.is_some()
            && host_managed::is_external(&state, Some(&identity))
            && uri.path() != host_managed::EXTERNAL_ROUTE
        {
            log_user_auth_rejection(&method, request_log_path(&req), &token);
            return Err(StatusCode::FORBIDDEN);
        }
        if uri.path() == "/api/ui-protocol/ws" {
            req.extensions_mut().insert(BrowserCredential(token));
        }
        req.extensions_mut().insert(identity);
        return Ok(next.run(req).await);
    }

    // Host-managed: no trusted-proxy profile header. Any local process can
    // reach loopback, so a loopback hop proves nothing here.
    if state.host_managed.is_some() {
        log_user_auth_rejection(&method, request_log_path(&req), &token);
        return Err(StatusCode::UNAUTHORIZED);
    }

    // 2. Accept X-Profile-Id header for chat API routes (proxy auth).
    // The reverse proxy (Caddy) sets this header to identify the profile,
    // so requests through the proxy are implicitly authenticated.
    // SECURITY: Only accept this header from a TRUSTED proxy address —
    // loopback by default, plus any CIDR listed in
    // `OCTOS_TRUSTED_PROXY_CIDRS`. The Layer-1 strip middleware uses
    // the SAME helper (`is_trusted_proxy_addr`), so operators who run
    // an off-host reverse proxy can opt the auth path in via the same
    // env var that controls the strip path — keeping the two layers
    // consistent (#995 follow-up).
    let remote_ip = req
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|ci| ci.0.ip());
    let is_trusted_hop = is_trusted_proxy_addr(remote_ip);

    if !profile_id.is_empty() && is_trusted_hop && trust_proxy_profile_header_enabled() {
        // Validate that the profile actually exists to prevent spoofing.
        if let Some(ref store) = state.profile_store {
            if store.get(&profile_id).ok().flatten().is_none() {
                tracing::warn!(profile_id = %profile_id, "X-Profile-Id references non-existent profile");
                return Err(StatusCode::UNAUTHORIZED);
            }
        }

        let uri_str = uri.path();
        // Allow proxy auth for chat- and session-scoped endpoints, not admin.
        // Task-control verbs (`/api/tasks/{id}/cancel`, `/restart-from-node`)
        // are session-scoped — same trust posture as files/uploads. The
        // legacy `/api/sessions`, `/api/status`, and `/api/chat` prefixes
        // used to live here too; they were dropped together with the
        // routes (M12 Phase D-5 retired sessions/status; the #908
        // follow-up retired chat).
        if uri_str.starts_with("/api/ui-protocol")
            || uri_str.starts_with("/api/upload")
            || uri_str.starts_with("/api/files")
            || uri_str.starts_with("/api/tasks")
        {
            let account_created_at = state
                .user_store
                .as_ref()
                .and_then(|users| users.get(&profile_id).ok().flatten())
                .map(|user| user.created_at);
            req.extensions_mut().insert(AuthIdentity::User {
                id: profile_id,
                account_created_at,
                role: UserRole::User,
            });
            return Ok(next.run(req).await);
        }
    }

    if !profile_id.is_empty() && !is_trusted_hop {
        tracing::warn!(
            profile_id = %profile_id,
            "X-Profile-Id header rejected: request not from a trusted proxy address (#995 follow-up)"
        );
    }

    log_user_auth_rejection(&method, request_log_path(&req), &token);
    Err(StatusCode::UNAUTHORIZED)
}

/// Auth middleware for admin-level access (admin token only, or admin role user).
async fn admin_auth_middleware(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    mut req: axum::http::Request<axum::body::Body>,
    next: Next,
) -> Result<axum::response::Response, StatusCode> {
    let token = extract_token(&req);
    let method = req.method().clone();

    match resolve_identity(&state, &token).await {
        Some(
            identity @ (AuthIdentity::Admin
            | AuthIdentity::User {
                role: UserRole::Admin,
                ..
            }),
        ) => {
            req.extensions_mut().insert(identity);
            Ok(next.run(req).await)
        }
        _ => {
            log_admin_auth_rejection(&method, request_log_path(&req), &token);
            Err(StatusCode::UNAUTHORIZED)
        }
    }
}

#[cfg(test)]
mod t06_router_security_tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    #[test]
    fn should_not_include_dev_localhost_or_ominix_cors_origins_by_default() {
        let origins = cors_allowlist_for_base_domain(None);
        assert!(
            !origins.iter().any(|o| o.contains("localhost:")),
            "dev localhost CORS origins must not be enabled by default: {origins:?}"
        );
        assert!(
            !origins.iter().any(|o| o.contains("ominix.io")),
            "hardcoded ominix.io CORS origins must not be enabled when base_domain is None: {origins:?}"
        );
    }

    #[test]
    fn should_reject_query_token_on_admin_and_my_routes_while_allowing_ws_and_files() {
        let admin_req = Request::builder()
            .uri("/api/admin/profiles?token=secret-admin-tok")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            extract_token(&admin_req),
            "",
            "?token= must not be accepted on /api/admin/* routes"
        );

        let my_req = Request::builder()
            .uri("/api/my/profile?token=secret-user-tok")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            extract_token(&my_req),
            "",
            "?token= must not be accepted on /api/my/* routes"
        );

        let ws_req = Request::builder()
            .uri("/api/ui-protocol?token=ws-tok")
            .body(Body::empty())
            .unwrap();
        assert_eq!(extract_token(&ws_req), "ws-tok");

        let file_req = Request::builder()
            .uri("/api/files/pic.png?token=file-tok")
            .body(Body::empty())
            .unwrap();
        assert_eq!(extract_token(&file_req), "file-tok");

        // M1 Codex fix #1: Dashboard EventSource SSE routes must still accept
        // `?token=` since browsers cannot send Authorization headers on SSE.
        for sse_path in [
            "/api/my/profile/logs?token=sse-tok",
            "/api/admin/profiles/alice/logs?token=sse-tok",
            "/api/events/harness?token=sse-tok",
        ] {
            let req = Request::builder()
                .uri(sse_path)
                .body(Body::empty())
                .unwrap();
            assert_eq!(
                extract_token(&req),
                "sse-tok",
                "SSE route {sse_path} must accept query token"
            );
        }
        // Admin non-log routes remain blocked from query tokens.
        let blocked_admin = Request::builder()
            .uri("/api/admin/profiles/alice/logs/extra?token=bad")
            .body(Body::empty())
            .unwrap();
        assert_eq!(extract_token(&blocked_admin), "");
    }

    #[tokio::test]
    async fn should_require_auth_when_only_admin_token_store_exists() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let admin_store = Arc::new(crate::admin_token_store::AdminTokenStore::new(tmp.path()));
        let rec =
            crate::admin_token_store::AdminTokenRecord::from_plaintext("rotated-admin-secret");
        admin_store.save(&rec).expect("save admin token");

        let state = Arc::new(AppState {
            auth_token: None,
            auth_manager: None,
            admin_token_store: admin_store,
            ..AppState::empty_for_tests()
        });
        let router = build_router(state);
        let resp = router
            .oneshot(
                Request::builder()
                    .uri("/api/admin/profiles")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("response");
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "rotated admin_token.json alone must enforce auth middleware"
        );
    }

    #[tokio::test]
    async fn should_reject_loopback_x_profile_id_without_explicit_proxy_opt_in() {
        let state = Arc::new(AppState {
            auth_token: Some("admin-secret".to_string()),
            ..AppState::empty_for_tests()
        });
        let router = build_router(state);
        let mut req = Request::builder()
            .uri("/api/files/secret.txt")
            .header("x-profile-id", "victim-profile")
            .body(Body::empty())
            .unwrap();
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                [127, 0, 0, 1],
                54321,
            ))));
        let resp = router.oneshot(req).await.expect("response");
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "loopback X-Profile-Id must require explicit proxy opt-in"
        );
    }
}

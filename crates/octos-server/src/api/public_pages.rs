//! Cloud landing page and legacy administration bookmarks.

use std::sync::Arc;

use axum::Router;
use axum::extract::State;
use axum::http::{StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;

use super::AppState;

pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/", get(entry_page))
        .route("/landing.html", get(entry_page))
        .route("/admin", get(entry_page))
        .route("/admin/", get(entry_page))
        .route("/admin/{*bookmark}", get(entry_page))
}

pub(super) async fn not_found(uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    if matches!(path.split('/').next(), Some("api" | "webhook" | "internal")) {
        return (
            StatusCode::NOT_FOUND,
            axum::Json(serde_json::json!({ "error": "not_found", "path": format!("/{path}") })),
        )
            .into_response();
    }
    StatusCode::NOT_FOUND.into_response()
}

async fn entry_page(State(state): State<Arc<AppState>>, uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    if path == "landing.html"
        || (path.is_empty()
            && matches!(state.deployment_mode, crate::config::DeploymentMode::Cloud))
    {
        return (
            [
                (header::CONTENT_TYPE, "text/html; charset=utf-8"),
                (header::CACHE_CONTROL, "no-cache, no-store, must-revalidate"),
            ],
            include_str!("../../../octos-cli/static/landing.html"),
        )
            .into_response();
    }

    let origin = state
        .admin_web_origin
        .as_deref()
        .unwrap_or("http://127.0.0.1:4173");
    let bookmark = if path.starts_with("admin/") {
        path
    } else {
        "admin/"
    };
    // The Web ingress resolves the bookmark. An empty fragment prevents browsers
    // from inheriting an old sign-in fragment across the redirect.
    (
        StatusCode::FOUND,
        [
            (header::LOCATION, format!("{origin}/{bookmark}#")),
            (header::REFERRER_POLICY, "no-referrer".to_owned()),
        ],
    )
        .into_response()
}

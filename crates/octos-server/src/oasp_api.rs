//! Authenticated HTTP routes exposing live OASP v0.3.0 (`oasp.semantic.v1`)
//! semantic KV telemetry and anchor management (`list`, `prefetch`, `drop`, `fork`)
//! for a session in Web / AppUI clients.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use octos_llm::oasp::{
    CtxAnchorDropParams, CtxAnchorPrefetchParams, KvTier, OaspProvider, SemanticAnchor,
};
use octos_llm::{HttpProvider, Protocol};
use octos_ui_protocol::{RpcError, SessionSummary};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::AppState;
use crate::auth::AuthIdentity;
use crate::backend::SessionOaspState;
use crate::mcp::{allow_private_urls, validate_oasp_endpoint};
use crate::rpc::{load_session_for_read, load_session_for_write};

#[derive(Debug)]
pub(crate) struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    fn from_rpc(err: RpcError) -> Self {
        let status = match err.code {
            -32001 | -32003 => StatusCode::FORBIDDEN,
            -32004 => StatusCode::NOT_FOUND,
            -32602 => StatusCode::BAD_REQUEST,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        Self {
            status,
            message: err.message,
        }
    }

    fn bad_request(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message: msg.into(),
        }
    }

    fn unavailable(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::SERVICE_UNAVAILABLE,
            message: msg.into(),
        }
    }

    fn bad_gateway(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_GATEWAY,
            message: msg.into(),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(json!({ "error": self.message }))).into_response()
    }
}

#[derive(Debug, Serialize)]
struct CheckpointSummary {
    #[serde(skip_serializing_if = "Option::is_none")]
    restored_boundary_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    restored_prefix_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    re_prefill_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    anchor_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tok_per_s: Option<f64>,
    cache_read_tokens: u64,
    input_tokens: u64,
}

#[derive(Debug, Serialize)]
struct SessionAnchorsResponse {
    available: bool,
    semantic_v1: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    engine_epoch_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    server_ctx_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    latest_checkpoint: Option<CheckpointSummary>,
    anchors: Vec<SemanticAnchor>,
}

/// Resolve the live [`OaspProvider`] (and any recorded session telemetry) for `sess`.
/// Prefers the active session's cached OASP connection; falls back to the profile's
/// primary OASP LLM route so historical sessions still expose live cluster anchors.
async fn resolve_session_oasp(
    state: &AppState,
    sess: &SessionSummary,
) -> Result<Option<SessionOaspState>, ApiError> {
    if let Some(live) = state.backend.session_oasp_state(&sess.session_id) {
        return Ok(Some(live));
    }
    let routes = state
        .store
        .list_llm_routes(&sess.profile_id)
        .unwrap_or_default();
    let Some(oasp_route) = routes.into_iter().find(|r| {
        let p = r.config.provider.trim();
        let u = r.config.base_url.trim();
        p.eq_ignore_ascii_case("oasp")
            || p.eq_ignore_ascii_case("oasp-ws")
            || u.starts_with("ws://")
            || u.starts_with("wss://")
            || u.starts_with("unix://")
            || u.contains("/v1/oasp/")
    }) else {
        return Ok(None);
    };
    let base_url = oasp_route.config.base_url.trim();
    if base_url.is_empty() {
        return Ok(None);
    }
    let allow_private = allow_private_urls(state.config.solo_mode);
    let safe_url = validate_oasp_endpoint(base_url, allow_private)
        .await
        .map_err(ApiError::unavailable)?;
    let model = sess
        .model
        .clone()
        .or_else(|| oasp_route.config.models.first().cloned())
        .unwrap_or_else(|| "default".into());
    let http = HttpProvider::new(Protocol::Oasp, &safe_url, oasp_route.api_key, model)
        .map_err(|e| ApiError::bad_gateway(e.to_string()))?;
    let Some(provider) = http.oasp().cloned() else {
        return Ok(None);
    };
    Ok(Some(SessionOaspState {
        provider,
        server_ctx_id: None,
        restored_boundary_id: None,
        restored_prefix_tokens: None,
        re_prefill_tokens: None,
        anchor_count: None,
        tok_per_s: None,
        cache_read_tokens: 0,
        input_tokens: 0,
    }))
}

fn build_checkpoint_summary(st: &SessionOaspState) -> Option<CheckpointSummary> {
    if st.restored_boundary_id.is_none()
        && st.restored_prefix_tokens.is_none()
        && st.anchor_count.is_none()
        && st.tok_per_s.is_none()
        && st.cache_read_tokens == 0
    {
        return None;
    }
    Some(CheckpointSummary {
        restored_boundary_id: st.restored_boundary_id.clone(),
        restored_prefix_tokens: st.restored_prefix_tokens,
        re_prefill_tokens: st.re_prefill_tokens,
        anchor_count: st.anchor_count,
        tok_per_s: st.tok_per_s,
        cache_read_tokens: st.cache_read_tokens,
        input_tokens: st.input_tokens,
    })
}

/// `GET /api/sessions/{id}/oasp/anchors`
pub(crate) async fn list_session_anchors(
    State(state): State<Arc<AppState>>,
    identity: axum::Extension<AuthIdentity>,
    AxumPath(session_id): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    let sess = load_session_for_read(&state, &identity, &session_id).map_err(ApiError::from_rpc)?;
    let Some(oasp_state) = resolve_session_oasp(&state, &sess).await? else {
        return Ok(Json(
            serde_json::to_value(SessionAnchorsResponse {
                available: false,
                semantic_v1: false,
                engine_epoch_id: None,
                server_ctx_id: None,
                latest_checkpoint: None,
                anchors: Vec::new(),
            })
            .unwrap_or_else(|_| json!({ "available": false, "anchors": [] })),
        ));
    };

    // Scope to this session's server context first; if empty (e.g. reopened session or
    // freshly restarted server), fall back to engine-wide anchors so users can still
    // inspect and prefetch persisted L2/L3 anchors.
    let scoped = match oasp_state.server_ctx_id.as_deref() {
        Some(ctx_id) => oasp_state
            .provider
            .list_anchors(Some(ctx_id))
            .await
            .map(|r| r.anchors)
            .unwrap_or_default(),
        None => Vec::new(),
    };
    let anchors = if !scoped.is_empty() {
        scoped
    } else {
        oasp_state
            .provider
            .list_anchors(None)
            .await
            .map(|r| r.anchors)
            .map_err(|e| ApiError::bad_gateway(format!("failed to list OASP anchors: {e}")))?
    };

    let latest_checkpoint = build_checkpoint_summary(&oasp_state).or_else(|| {
        state
            .store
            .list_messages_page(&sess.session_id, None, 20)
            .ok()?
            .0
            .into_iter()
            .rev()
            .find_map(|m| m.usage)
            .filter(|u| {
                u.cache_read_tokens > 0
                    || u.semantic_boundary_id.is_some()
                    || u.semantic_restored_tokens.is_some()
                    || u.semantic_anchor_count.is_some()
            })
            .map(|u| CheckpointSummary {
                restored_boundary_id: u.semantic_boundary_id,
                restored_prefix_tokens: u.semantic_restored_tokens,
                re_prefill_tokens: None,
                anchor_count: u.semantic_anchor_count,
                tok_per_s: u.tok_per_s,
                cache_read_tokens: u.cache_read_tokens,
                input_tokens: u.input_tokens,
            })
    });

    let resp = SessionAnchorsResponse {
        available: true,
        semantic_v1: oasp_state.provider.supports_semantic_v1(),
        engine_epoch_id: oasp_state.provider.engine_epoch_id(),
        server_ctx_id: oasp_state.server_ctx_id.clone(),
        latest_checkpoint,
        anchors,
    };
    Ok(Json(
        serde_json::to_value(resp).unwrap_or_else(|_| json!({ "available": true })),
    ))
}

#[derive(Debug, Deserialize)]
pub struct PrefetchAnchorRequest {
    pub boundary_id: Option<String>,
    pub ctx_id: Option<String>,
    pub pin_ttl_ms: Option<u64>,
}

/// `POST /api/sessions/{id}/oasp/anchors/prefetch`
pub(crate) async fn prefetch_session_anchor(
    State(state): State<Arc<AppState>>,
    identity: axum::Extension<AuthIdentity>,
    AxumPath(session_id): AxumPath<String>,
    Json(body): Json<PrefetchAnchorRequest>,
) -> Result<Json<Value>, ApiError> {
    let sess =
        load_session_for_write(&state, &identity, &session_id).map_err(ApiError::from_rpc)?;
    let oasp_state = resolve_session_oasp(&state, &sess)
        .await?
        .ok_or_else(|| ApiError::unavailable("OASP semantic KV route is not active"))?;
    let boundary_id = body
        .boundary_id
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let ctx_id = body
        .ctx_id
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or(oasp_state.server_ctx_id);
    if boundary_id.is_none() && ctx_id.is_none() {
        return Err(ApiError::bad_request(
            "boundary_id or ctx_id is required to prefetch",
        ));
    }
    let result = oasp_state
        .provider
        .prefetch_anchor(CtxAnchorPrefetchParams {
            boundary_id,
            ctx_id,
            target_tier: Some(KvTier::L1),
            pin_ttl_ms: Some(body.pin_ttl_ms.unwrap_or(60_000).clamp(5_000, 600_000)),
        })
        .await
        .map_err(|e| ApiError::bad_gateway(format!("OASP anchor prefetch failed: {e}")))?;
    Ok(Json(
        serde_json::to_value(result).unwrap_or_else(|_| json!({ "ok": true })),
    ))
}

#[derive(Debug, Deserialize)]
pub struct DropAnchorRequest {
    pub boundary_id: String,
    #[serde(default)]
    pub unpin: bool,
}

/// `POST /api/sessions/{id}/oasp/anchors/drop`
pub(crate) async fn drop_session_anchor(
    State(state): State<Arc<AppState>>,
    identity: axum::Extension<AuthIdentity>,
    AxumPath(session_id): AxumPath<String>,
    Json(body): Json<DropAnchorRequest>,
) -> Result<Json<Value>, ApiError> {
    let sess =
        load_session_for_write(&state, &identity, &session_id).map_err(ApiError::from_rpc)?;
    let boundary_id = body.boundary_id.trim().to_string();
    if boundary_id.is_empty() {
        return Err(ApiError::bad_request("boundary_id is required"));
    }
    let oasp_state = resolve_session_oasp(&state, &sess)
        .await?
        .ok_or_else(|| ApiError::unavailable("OASP semantic KV route is not active"))?;
    let result = oasp_state
        .provider
        .drop_anchor(CtxAnchorDropParams {
            boundary_id,
            unpin: body.unpin,
        })
        .await
        .map_err(|e| ApiError::bad_gateway(format!("OASP anchor drop failed: {e}")))?;
    Ok(Json(
        serde_json::to_value(result).unwrap_or_else(|_| json!({ "ok": true })),
    ))
}

#[derive(Debug, Deserialize)]
pub struct ForkFromAnchorRequest {
    pub boundary_id: String,
    pub title: Option<String>,
}

/// `POST /api/sessions/{id}/oasp/anchors/fork`
/// Forks an OASP branch directly from `boundary_id` on the inference engine and creates
/// a matching branched session in the store so the Web client can open it immediately.
pub(crate) async fn fork_session_from_anchor(
    State(state): State<Arc<AppState>>,
    identity: axum::Extension<AuthIdentity>,
    AxumPath(session_id): AxumPath<String>,
    Json(body): Json<ForkFromAnchorRequest>,
) -> Result<Json<Value>, ApiError> {
    let sess =
        load_session_for_write(&state, &identity, &session_id).map_err(ApiError::from_rpc)?;
    let boundary_id = body.boundary_id.trim().to_string();
    if boundary_id.is_empty() {
        return Err(ApiError::bad_request("boundary_id is required"));
    }
    let oasp_state = resolve_session_oasp(&state, &sess)
        .await?
        .ok_or_else(|| ApiError::unavailable("OASP semantic KV route is not active"))?;
    let engine_fork_ctx = fork_anchor_on_engine(&oasp_state.provider, &boundary_id).await?;

    let derived_title = body
        .title
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            let base = if crate::session_title::is_placeholder_title(&sess.title) {
                "Branch"
            } else {
                sess.title.as_str()
            };
            format!("{base} · {boundary_id}")
        });
    let forked = state
        .store
        .fork_session(
            &sess.session_id,
            &identity.user.id,
            &sess.profile_id,
            None,
            Some(&derived_title),
        )
        .map_err(|e| ApiError {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: e.to_string(),
        })?;
    Ok(Json(json!({
        "ok": true,
        "boundary_id": boundary_id,
        "engine_ctx_id": engine_fork_ctx,
        "session": forked,
    })))
}

async fn fork_anchor_on_engine(
    provider: &Arc<OaspProvider>,
    boundary_id: &str,
) -> Result<String, ApiError> {
    provider
        .fork_from_anchor(boundary_id, String::new(), Vec::new(), Vec::new())
        .await
        .map_err(|e| ApiError::bad_gateway(format!("OASP anchor fork failed: {e}")))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use octos_ui_protocol::UserRole;
    use serde_json::Value;
    use tower::ServiceExt;

    use crate::backend::StubTurnBackend;
    use crate::{AppState, ServerConfig, build_router};

    fn test_state() -> (Arc<AppState>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("workspace");
        std::fs::create_dir_all(&ws).unwrap();
        let store = Arc::new(octos_store::Store::open(dir.path()).unwrap());
        let mut cfg = ServerConfig::new("127.0.0.1:0".parse().unwrap(), false, ws);
        cfg.allow_missing_connect_info_for_tests = true;
        let state = AppState::new(cfg, store, Arc::new(StubTurnBackend::new()));
        (state, dir)
    }

    #[tokio::test]
    async fn oasp_anchors_requires_auth_and_reports_unavailable_without_oasp_route() {
        let (state, _dir) = test_state();
        let alice = state
            .store
            .create_user("alice@example.com", "Alice", UserRole::User)
            .unwrap();
        let alice_tok = state
            .store
            .create_auth_session(&alice.id, UserRole::User, false, 3600)
            .unwrap();
        let bob = state
            .store
            .create_user("bob@example.com", "Bob", UserRole::User)
            .unwrap();
        let bob_tok = state
            .store
            .create_auth_session(&bob.id, UserRole::User, false, 3600)
            .unwrap();
        let (sess, _) = state
            .store
            .open_or_create_session(None, &alice.id, &alice.id, "/tmp", None, Some("Test"))
            .unwrap();

        let app = build_router(state.clone());

        // Unauthenticated -> 401
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/sessions/{}/oasp/anchors", sess.session_id))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // Cross-user read -> 403
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/sessions/{}/oasp/anchors", sess.session_id))
                    .header("authorization", format!("Bearer {bob_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // Owner with no OASP route -> 200 { available: false, anchors: [] }
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/sessions/{}/oasp/anchors", sess.session_id))
                    .header("authorization", format!("Bearer {alice_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["available"], false);
        assert_eq!(body["anchors"].as_array().unwrap().len(), 0);

        // Drop with blank boundary_id -> 400
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!(
                        "/api/sessions/{}/oasp/anchors/drop",
                        sess.session_id
                    ))
                    .header("authorization", format!("Bearer {alice_tok}"))
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"boundary_id":"   "}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }
}

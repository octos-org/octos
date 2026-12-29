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
use crate::rpc::{load_session_for_read, load_session_for_write, map_store_err};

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

    fn forbidden(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::FORBIDDEN,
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
    model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    context_window: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_max_output_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    route_label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    anchor_scope: Option<&'static str>,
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
    let (profile, routes) = state
        .store
        .profile_llm_settings(&sess.profile_id)
        .map_err(|e| ApiError::from_rpc(map_store_err(e)))?;
    // A backup OASP route cannot describe the active model's cache or window.
    let Some(oasp_route) = routes.into_iter().next().filter(|r| {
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
        .or_else(|| profile.and_then(|p| p.default_model))
        .filter(|m| !m.trim().is_empty())
        .or_else(|| oasp_route.config.models.first().cloned())
        .ok_or_else(|| ApiError::unavailable("no model configured for OASP route"))?;
    let http = HttpProvider::new(Protocol::Oasp, &safe_url, oasp_route.api_key, model)
        .map_err(|e| ApiError::bad_gateway(e.to_string()))?;
    let Some(provider) = http.oasp().cloned() else {
        return Ok(None);
    };
    Ok(Some(SessionOaspState::new(
        provider,
        Some(oasp_route.config.label),
    )))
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

/// Filter engine-returned anchors strictly to `session_ctx` (and its own context
/// line tracked by `provider`), so an engine that ignores `ctx_id` filtering or
/// holds anchors from other sessions never leaks cluster-wide anchors into one session.
fn filter_session_anchors(
    provider: &OaspProvider,
    session_ctx: &str,
    raw: Vec<SemanticAnchor>,
) -> Vec<SemanticAnchor> {
    let (allowed_ctxs, recorded) = provider.session_anchors_for_server(session_ctx);
    let recorded_ids: std::collections::HashSet<&str> =
        recorded.iter().map(|a| a.boundary_id.as_str()).collect();
    let filtered: Vec<SemanticAnchor> = raw
        .into_iter()
        .filter(|anchor| match anchor.ctx_id.as_deref() {
            Some(cid) => allowed_ctxs.contains(cid),
            None => recorded_ids.contains(anchor.boundary_id.as_str()),
        })
        .collect();
    if filtered.is_empty() && !recorded.is_empty() {
        recorded
    } else {
        filtered
    }
}

/// Verify in multi-user mode that `boundary_id` (and optional `ctx_id`) belongs
/// to this session's `server_ctx_id`, preventing cross-user anchor inspection or
/// mutation on a shared inference engine.
async fn verify_anchor_ownership(
    state: &AppState,
    oasp_state: &SessionOaspState,
    boundary_id: Option<&str>,
    requested_ctx_id: Option<&str>,
) -> Result<(), ApiError> {
    if state.config.solo_mode {
        return Ok(());
    }
    let session_ctx = oasp_state.server_ctx_id.as_deref().ok_or_else(|| {
        ApiError::forbidden("session has no active OASP context for anchor mutation")
    })?;
    let (allowed_ctxs, _) = oasp_state.provider.session_anchors_for_server(session_ctx);
    if let Some(req_ctx) = requested_ctx_id
        && !allowed_ctxs.contains(req_ctx)
    {
        return Err(ApiError::forbidden(
            "OASP context does not belong to this session",
        ));
    }
    if let Some(bid) = boundary_id {
        let raw = oasp_state
            .provider
            .list_anchors(Some(session_ctx))
            .await
            .map_err(|e| ApiError::bad_gateway(format!("failed to verify OASP anchor: {e}")))?
            .anchors;
        let owned = filter_session_anchors(&oasp_state.provider, session_ctx, raw)
            .iter()
            .any(|anchor| anchor.boundary_id == bid);
        if !owned {
            return Err(ApiError::forbidden(
                "OASP anchor does not belong to this session",
            ));
        }
    }
    Ok(())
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
                model: None,
                context_window: None,
                last_max_output_tokens: None,
                route_label: None,
                anchor_scope: None,
                engine_epoch_id: None,
                server_ctx_id: None,
                latest_checkpoint: None,
                anchors: Vec::new(),
            })
            .unwrap_or_else(|_| json!({ "available": false, "anchors": [] })),
        ));
    };

    // Scope strictly to this session's server context (and its context line).
    // Never fall back to engine-wide `list_anchors(None)` on a session endpoint,
    // which would mix hundreds of unrelated cluster anchors into this Notebook.
    let anchors = match oasp_state.server_ctx_id.as_deref() {
        Some(ctx_id) => {
            let raw = oasp_state
                .provider
                .list_anchors(Some(ctx_id))
                .await
                .map(|r| r.anchors)
                .unwrap_or_default();
            filter_session_anchors(&oasp_state.provider, ctx_id, raw)
        }
        None => Vec::new(),
    };
    let scope = "session";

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

    let limits = oasp_state.provider.model_limits().await;
    let resp = SessionAnchorsResponse {
        available: true,
        semantic_v1: oasp_state.provider.supports_semantic_v1(),
        model: Some(oasp_state.provider.model().to_owned()),
        context_window: Some(limits.context_window),
        last_max_output_tokens: oasp_state.last_max_output_tokens,
        route_label: oasp_state.route_label,
        anchor_scope: Some(scope),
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
        .or_else(|| oasp_state.server_ctx_id.clone());
    if boundary_id.is_none() && ctx_id.is_none() {
        return Err(ApiError::bad_request(
            "boundary_id or ctx_id is required to prefetch",
        ));
    }
    verify_anchor_ownership(
        &state,
        &oasp_state,
        boundary_id.as_deref(),
        ctx_id.as_deref(),
    )
    .await?;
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
    verify_anchor_ownership(&state, &oasp_state, Some(&boundary_id), None).await?;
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
    verify_anchor_ownership(&state, &oasp_state, Some(&boundary_id), None).await?;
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

    fn test_state(solo_mode: bool) -> (Arc<AppState>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("workspace");
        std::fs::create_dir_all(&ws).unwrap();
        let store = Arc::new(octos_store::Store::open(dir.path()).unwrap());
        let mut cfg = ServerConfig::new("127.0.0.1:0".parse().unwrap(), solo_mode, ws);
        cfg.allow_missing_connect_info_for_tests = true;
        let state = AppState::new(cfg, store, Arc::new(StubTurnBackend::new()));
        (state, dir)
    }

    #[tokio::test]
    async fn historical_session_uses_selected_model_and_primary_route() {
        let (state, _dir) = test_state(true);
        let store = &state.store;
        let models = ["qwen3.5-27b".to_string(), "DeepSeek-V4.1-Flash".to_string()];
        store
            .set_profile_default_model("local", &models[1], None)
            .unwrap();
        store
            .upsert_llm_route(
                None,
                "local",
                "oasp",
                "cluster",
                "ws://127.0.0.1:8000/v1/oasp/ws",
                None,
                &models,
                true,
            )
            .unwrap();
        let (mut sess, _) = store
            .open_or_create_session(None, "local", "local", "/tmp", None, None)
            .unwrap();
        let selected = super::resolve_session_oasp(&state, &sess)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(selected.provider.model(), models[1]);
        assert_eq!(selected.last_max_output_tokens, None);
        sess.model = Some(models[0].clone());
        let pinned = super::resolve_session_oasp(&state, &sess)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(pinned.provider.model(), models[0]);

        store
            .upsert_llm_route(
                None,
                "local",
                "openai",
                "local",
                "http://127.0.0.1:8001/v1",
                None,
                &models,
                true,
            )
            .unwrap();
        assert!(
            super::resolve_session_oasp(&state, &sess)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn oasp_anchors_requires_auth_and_reports_unavailable_without_oasp_route() {
        let (state, _dir) = test_state(false);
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
        assert!(body.get("context_window").is_none());
        assert!(body.get("last_max_output_tokens").is_none());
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

    #[test]
    fn filter_session_anchors_drops_foreign_cluster_anchors() {
        let http = super::HttpProvider::new(
            super::Protocol::Oasp,
            "ws://127.0.0.1:8000/v1/oasp/ws",
            None,
            "DeepSeek-V4.1-Flash",
        )
        .unwrap();
        let provider = http.oasp().unwrap();
        let mut raw = Vec::new();
        for i in 0..4 {
            raw.push(super::SemanticAnchor {
                boundary_id: format!("session_anchor_{i}"),
                ctx_id: Some("ctx_session_42".into()),
                token_pos: (i as u64 + 1) * 1024,
                ..Default::default()
            });
        }
        for i in 0..253 {
            raw.push(super::SemanticAnchor {
                boundary_id: format!("foreign_anchor_{i}"),
                ctx_id: Some(format!("ctx_other_{i}")),
                token_pos: 2048,
                ..Default::default()
            });
        }
        let filtered = super::filter_session_anchors(provider, "ctx_session_42", raw);
        assert_eq!(filtered.len(), 4);
        assert!(
            filtered
                .iter()
                .all(|a| a.ctx_id.as_deref() == Some("ctx_session_42"))
        );
    }
}

//! Thin Axum HTTP + OUP WebSocket server with minimal multi-user auth and pluggable `TurnBackend`.

pub mod admin;
pub mod auth;
pub mod backend;
pub mod files;
pub mod goal;
pub mod harness_backend;
pub mod hub;
pub mod mcp;
pub mod media_proxy;
pub mod memory;
pub mod notebook;
mod notebook_chunk;
mod notebook_citations;
mod notebook_ingest;
mod notebook_office;
mod notebook_rpc;
mod notebook_zip;
mod oasp_api;
pub mod oasp_probe;
pub mod rpc;
mod session_title;
pub mod skills;
pub mod stdio;
pub mod ws;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::extract::{DefaultBodyLimit, Query, State};
use axum::http::StatusCode;
use axum::middleware;
use axum::routing::{delete, get, patch, post};
use eyre::Result;
use octos_store::Store;
use octos_ui_protocol::{UsageSummaryParams, UsageSummaryResult};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tower_http::cors::{AllowHeaders, AllowOrigin, Any, CorsLayer};
use tower_http::trace::TraceLayer;
use uuid::Uuid;

pub use auth::AuthIdentity;
pub use backend::{TurnBackend, TurnEvent, TurnHandle, TurnRequest};
pub use harness_backend::HarnessTurnBackend;
pub use stdio::serve_stdio;

use crate::files::MAX_UPLOAD_BYTES;
use crate::goal::GoalRunner;
use crate::hub::{SessionHub, new_shared_hub};
use crate::mcp::{McpManager, new_shared_mcp_manager};
use crate::memory::{MemoryManager, new_shared_memory_manager};

/// Minimal server runtime configuration.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub bind_addr: SocketAddr,
    pub solo_mode: bool,
    pub admin_token: Option<String>,
    pub default_workspace: PathBuf,
    /// Test-only escape hatch for `tower::ServiceExt::oneshot` requests without `ConnectInfo`.
    pub allow_missing_connect_info_for_tests: bool,
}

impl ServerConfig {
    pub fn new(bind_addr: SocketAddr, solo_mode: bool, default_workspace: PathBuf) -> Self {
        Self {
            bind_addr,
            solo_mode,
            admin_token: None,
            default_workspace,
            allow_missing_connect_info_for_tests: false,
        }
    }
}

/// Shared Axum application state.
pub struct AppState {
    pub instance_id: String,
    pub config: ServerConfig,
    pub store: Arc<Store>,
    pub backend: Arc<dyn TurnBackend>,
    pub mcp: Arc<McpManager>,
    pub memory: Arc<MemoryManager>,
    pub hub: Arc<SessionHub>,
    pub goals: Arc<GoalRunner>,
    pub shutdown_tx: Option<watch::Sender<bool>>,
}

impl AppState {
    pub fn new(
        config: ServerConfig,
        store: Arc<Store>,
        backend: Arc<dyn TurnBackend>,
    ) -> Arc<Self> {
        let memory = new_shared_memory_manager(store.data_dir().to_path_buf());
        Self::with_memory(config, store, backend, memory, None)
    }

    pub fn with_shutdown(
        config: ServerConfig,
        store: Arc<Store>,
        backend: Arc<dyn TurnBackend>,
        shutdown_tx: watch::Sender<bool>,
    ) -> Arc<Self> {
        let memory = new_shared_memory_manager(store.data_dir().to_path_buf());
        Self::with_memory(config, store, backend, memory, Some(shutdown_tx))
    }

    pub fn with_memory(
        config: ServerConfig,
        store: Arc<Store>,
        backend: Arc<dyn TurnBackend>,
        memory: Arc<MemoryManager>,
        shutdown_tx: Option<watch::Sender<bool>>,
    ) -> Arc<Self> {
        let backfilled = session_title::backfill_placeholder_titles(&store);
        if backfilled > 0 {
            tracing::info!(count = backfilled, "backfilled placeholder session titles");
        }
        Arc::new(Self {
            instance_id: format!("srv_{}", Uuid::now_v7().simple()),
            config,
            store,
            backend,
            mcp: new_shared_mcp_manager(),
            memory,
            hub: new_shared_hub(),
            goals: Arc::new(GoalRunner::new()),
            shutdown_tx,
        })
    }
}

/// Build the minimal Axum router aligned with the `v3-slim` API whitelist.
pub fn build_router(state: Arc<AppState>) -> Router {
    let public_routes = Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/api/auth/status", get(auth::auth_status))
        .route("/api/auth/solo", post(auth::solo_login))
        .route("/api/auth/solo/create", post(auth::solo_create))
        .route("/api/auth/link", post(auth::link_login))
        .route("/api/auth/invite", post(auth::invite_login))
        .route(
            "/api/team/{workspace_id}/{*path}",
            get(files::get_team_preview_file),
        );

    let protected_routes = Router::new()
        // WebSocket JSON-RPC 2.0 endpoint
        .route("/api/ui-protocol/ws", get(ws::ws_upgrade))
        // Authenticated auth & minimal usage endpoints
        .route("/api/auth/me", get(auth::auth_me))
        .route("/api/auth/logout", post(auth::logout))
        .route("/api/my/usage", get(my_usage))
        // Minimal admin endpoints
        .route(
            "/api/admin/users",
            get(admin::list_users).post(admin::create_user),
        )
        .route(
            "/api/admin/users/{id}",
            patch(admin::patch_user).delete(admin::delete_user),
        )
        .route(
            "/api/admin/users/login-link",
            post(admin::create_login_link),
        )
        .route(
            "/api/admin/profiles",
            get(admin::list_profiles).post(admin::create_profile),
        )
        .route("/api/admin/token/status", get(admin::admin_token_status))
        .route("/api/admin/token/rotate", post(admin::admin_token_rotate))
        // Blob upload & authenticated file reads
        .route(
            "/api/upload",
            post(files::upload_file).layer(DefaultBodyLimit::max(MAX_UPLOAD_BYTES + 1024 * 1024)),
        )
        .route("/api/files", get(files::get_file))
        // Authenticated multimodal proxy routes (ASR, TTS, voice cloning, podcast, image gen)
        .route(
            "/api/media/capabilities",
            get(media_proxy::media_capabilities),
        )
        .route(
            "/api/audio/transcriptions",
            post(media_proxy::audio_transcriptions).layer(DefaultBodyLimit::max(
                media_proxy::MAX_AUDIO_UPLOAD_BYTES + 1024 * 1024,
            )),
        )
        .route("/api/audio/voices", get(media_proxy::list_voices))
        .route(
            "/api/audio/voices/register",
            post(media_proxy::register_voice).layer(DefaultBodyLimit::max(
                media_proxy::MAX_VOICE_REF_BYTES + 1024 * 1024,
            )),
        )
        .route("/api/audio/voices/{id}", delete(media_proxy::delete_voice))
        .route("/api/audio/speech", post(media_proxy::audio_speech))
        .route("/api/audio/podcast", post(media_proxy::audio_podcast))
        .route(
            "/api/images/generations",
            post(media_proxy::image_generations),
        )
        // Authenticated OASP v0.3.0 semantic KV & anchor management routes
        .route(
            "/api/sessions/{id}/oasp/anchors",
            get(oasp_api::list_session_anchors),
        )
        .route(
            "/api/sessions/{id}/oasp/anchors/prefetch",
            post(oasp_api::prefetch_session_anchor),
        )
        .route(
            "/api/sessions/{id}/oasp/anchors/drop",
            post(oasp_api::drop_session_anchor),
        )
        .route(
            "/api/sessions/{id}/oasp/anchors/fork",
            post(oasp_api::fork_session_from_anchor),
        )
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            auth::require_auth,
        ));

    let solo_mode = state.config.solo_mode;
    let cors = CorsLayer::new()
        .allow_origin(AllowOrigin::predicate(move |origin, req_parts| {
            origin
                .to_str()
                .ok()
                .is_some_and(|raw| auth::is_allowed_cors_origin(raw, &req_parts.headers, solo_mode))
        }))
        .allow_methods(Any)
        .allow_headers(AllowHeaders::mirror_request());

    let trace = TraceLayer::new_for_http().make_span_with(
        |request: &axum::http::Request<axum::body::Body>| {
            tracing::info_span!(
                "http_request",
                method = %request.method(),
                path = %request.uri().path(),
                version = ?request.version(),
            )
        },
    );

    Router::new()
        .merge(public_routes)
        .merge(protected_routes)
        .layer(cors)
        .layer(trace)
        .with_state(state)
}

/// `GET /api/my/usage` — minimal per-user usage summary (totals + per-UTC-day breakdown).
async fn my_usage(
    State(state): State<Arc<AppState>>,
    axum::Extension(identity): axum::Extension<AuthIdentity>,
    Query(q): Query<UsageSummaryParams>,
) -> Result<axum::Json<UsageSummaryResult>, StatusCode> {
    let profile_id = match q
        .profile_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(pid) if pid == identity.user.id || identity.is_admin() => pid,
        Some(_) => return Err(StatusCode::FORBIDDEN),
        None => &identity.user.id,
    };
    let summary = state
        .store
        .usage_summary(profile_id, q.since_unix_secs)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(axum::Json(summary))
}

/// Bind and run the Axum server until shutdown signal.
pub async fn serve(
    config: ServerConfig,
    store: Arc<Store>,
    backend: Arc<dyn TurnBackend>,
) -> Result<()> {
    let memory = new_shared_memory_manager(store.data_dir().to_path_buf());
    serve_with_memory(config, store, backend, memory).await
}

/// Bind and run the Axum server sharing a pre-constructed [`MemoryManager`] with the backend.
pub async fn serve_with_memory(
    config: ServerConfig,
    store: Arc<Store>,
    backend: Arc<dyn TurnBackend>,
    memory: Arc<MemoryManager>,
) -> Result<()> {
    let bind = config.bind_addr;
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let state = AppState::with_memory(config, store, backend, memory, Some(shutdown_tx.clone()));
    GoalRunner::spawn(state.clone(), shutdown_rx.clone());
    let app = build_router(state.clone());

    let listener = TcpListener::bind(bind).await?;
    tracing::info!(addr = %listener.local_addr()?, "octos-server listening");

    let shutdown_state = state.clone();
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        let ctrl_c = async {
            let _ = tokio::signal::ctrl_c().await;
        };
        #[cfg(unix)]
        let terminate = async {
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(mut sig) => {
                    let _ = sig.recv().await;
                }
                Err(_) => std::future::pending::<()>().await,
            }
        };
        #[cfg(not(unix))]
        let terminate = std::future::pending::<()>();
        let rpc_shutdown = async {
            while !*shutdown_rx.borrow() {
                if shutdown_rx.changed().await.is_err() {
                    break;
                }
            }
        };
        tokio::select! {
            _ = ctrl_c => { tracing::info!("received SIGINT; shutting down octos-server"); }
            _ = terminate => { tracing::info!("received SIGTERM; shutting down octos-server"); }
            _ = rpc_shutdown => { tracing::info!("received RPC shutdown; shutting down octos-server"); }
        }
        let _ = shutdown_tx.send(true);
        shutdown_state.hub.interrupt_all_turns().await;
        shutdown_state.backend.shutdown().await;
    })
    .await?;

    state.hub.interrupt_all_turns().await;
    state.backend.shutdown().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use futures::{SinkExt, StreamExt};
    use octos_ui_protocol::{RpcRequest, TeamSeat, UserRole, methods};
    use serde_json::{Value, json};
    use tower::ServiceExt;

    fn make_state(solo: bool, admin_token: Option<&str>) -> (tempfile::TempDir, Arc<AppState>) {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("workspace");
        std::fs::create_dir_all(&ws).unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let mut cfg = ServerConfig::new("127.0.0.1:0".parse().unwrap(), solo, ws);
        cfg.admin_token = admin_token.map(ToOwned::to_owned);
        cfg.allow_missing_connect_info_for_tests = true;
        let state = AppState::new(cfg, store, Arc::new(backend::StubTurnBackend::new()));
        (dir, state)
    }

    async fn body_json(resp: axum::response::Response) -> Value {
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn solo_mode_enforces_no_proxy_headers_and_logs_in() {
        let (_dir, state) = make_state(true, None);
        let app = build_router(state);

        // Proxy header must be rejected even in solo mode (fail-closed)
        let req = Request::builder()
            .method("POST")
            .uri("/api/auth/solo")
            .header("x-forwarded-for", "203.0.113.1")
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // Direct local solo create succeeds and returns token
        let req = Request::builder()
            .method("POST")
            .uri("/api/auth/solo/create")
            .header("content-type", "application/json")
            .body(Body::from(json!({ "name": "Shu" }).to_string()))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let val = body_json(resp).await;
        let token = val["token"].as_str().unwrap().to_string();

        // Token works on /api/auth/me
        let req = Request::builder()
            .uri("/api/auth/me")
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let me = body_json(resp).await;
        assert_eq!(me["user_id"], "local");
    }

    #[tokio::test]
    async fn multi_user_login_link_and_invite_flow() {
        let (_dir, state) = make_state(false, Some("admin-secret-123"));
        let app = build_router(state.clone());

        // Solo endpoint must be forbidden in multi-user mode
        let req = Request::builder()
            .method("POST")
            .uri("/api/auth/solo")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            app.clone().oneshot(req).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );

        // Admin creates Alice and mints a one-time login link
        let req = Request::builder()
            .method("POST")
            .uri("/api/admin/users")
            .header("authorization", "Bearer admin-secret-123")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({ "email": "alice@example.com", "name": "Alice" }).to_string(),
            ))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let alice_id = body_json(resp).await["id"].as_str().unwrap().to_string();

        let req = Request::builder()
            .method("POST")
            .uri("/api/admin/users/login-link")
            .header("authorization", "Bearer admin-secret-123")
            .header("content-type", "application/json")
            .body(Body::from(json!({ "user_id": alice_id }).to_string()))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let link_token = body_json(resp).await["token"].as_str().unwrap().to_string();

        // Alice consumes the login link
        let req = Request::builder()
            .method("POST")
            .uri("/api/auth/link")
            .header("content-type", "application/json")
            .body(Body::from(json!({ "token": link_token }).to_string()))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        let v1 = body_json(resp).await;
        assert_eq!(v1["ok"], true);
        let alice_session = v1["token"].as_str().unwrap().to_string();

        // Reusing the one-time link fails
        let req = Request::builder()
            .method("POST")
            .uri("/api/auth/link")
            .header("content-type", "application/json")
            .body(Body::from(json!({ "token": link_token }).to_string()))
            .unwrap();
        let v2 = body_json(app.clone().oneshot(req).await.unwrap()).await;
        assert_eq!(v2["ok"], false);

        // Designate Alice as team owner, create workspace, invite Bob (who has no account yet)
        state.store.set_team_owner(&alice_id).unwrap();
        let ws = state
            .store
            .create_team_workspace(&alice_id, "Shared Team", None)
            .unwrap();
        let (_inv, inv_tok) = state
            .store
            .create_invitation(
                &alice_id,
                "bob@example.com",
                &ws.workspace_id,
                TeamSeat::Reviewer,
            )
            .unwrap();

        // Bob signs up and joins directly via POST /api/auth/invite
        let req = Request::builder()
            .method("POST")
            .uri("/api/auth/invite")
            .header("content-type", "application/json")
            .body(Body::from(json!({ "token": inv_tok }).to_string()))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        let bob_login = body_json(resp).await;
        assert_eq!(bob_login["ok"], true);
        let bob_token = bob_login["token"].as_str().unwrap().to_string();
        assert!(!alice_session.is_empty());

        // Bob opens a session in the team workspace (read ok) but cannot start a turn (reviewer seat)
        let bob_id = auth::resolve_identity(&state, &bob_token).unwrap().unwrap();
        let opened = rpc::dispatch(
            &state,
            &bob_id,
            methods::SESSION_OPEN,
            json!({ "team_workspace_id": ws.workspace_id }),
        )
        .await
        .unwrap();
        let sid = opened["session"]["session_id"]
            .as_str()
            .unwrap()
            .to_string();
        let err = rpc::dispatch(
            &state,
            &bob_id,
            methods::TURN_START,
            json!({ "session_id": sid, "input": "hello" }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.code,
            octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED
        );
    }

    #[tokio::test]
    async fn websocket_jsonrpc_streaming_turn_and_preview_sign() {
        let (_dir, state) = make_state(false, Some("ws-admin-tok"));
        let admin = state
            .store
            .create_user("owner@example.com", "Owner", UserRole::Admin)
            .unwrap();
        state.store.set_team_owner(&admin.id).unwrap();
        let tws = state
            .store
            .create_team_workspace(&admin.id, "Docs", None)
            .unwrap();
        std::fs::write(PathBuf::from(&tws.root).join("readme.txt"), "hello team").unwrap();

        let admin_sess = state
            .store
            .create_auth_session(&admin.id, UserRole::Admin, false, 3600)
            .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = build_router(state.clone());
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        let ws_url = format!("ws://{addr}/api/ui-protocol/ws");
        let req = tokio_tungstenite::tungstenite::http::Request::builder()
            .uri(&ws_url)
            .header("Host", addr.to_string())
            .header("Connection", "Upgrade")
            .header("Upgrade", "websocket")
            .header("Sec-WebSocket-Version", "13")
            .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==") // gitleaks:allow
            .header(
                "Sec-WebSocket-Protocol",
                format!("octos.bearer, {admin_sess}"),
            )
            .body(())
            .unwrap();

        let (mut ws_stream, _) = tokio_tungstenite::connect_async(req).await.unwrap();

        // 1. Capabilities check
        let cap_req = RpcRequest::new("1", methods::CONFIG_CAPABILITIES_LIST, json!({}));
        ws_stream
            .send(tokio_tungstenite::tungstenite::Message::Text(
                serde_json::to_string(&cap_req).unwrap().into(),
            ))
            .await
            .unwrap();
        let msg = ws_stream.next().await.unwrap().unwrap();
        let val: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
        assert_eq!(val["id"], "1");
        assert_eq!(
            val["result"]["capabilities"]["protocol"],
            octos_ui_protocol::UI_PROTOCOL_V2
        );
        assert_eq!(
            val["result"]["capabilities"]["schema_version"],
            octos_ui_protocol::UI_PROTOCOL_V2_SCHEMA_VERSION
        );
        assert_eq!(
            val["result"]["capabilities"]["version"]["protocol"],
            octos_ui_protocol::UI_PROTOCOL_V2
        );
        assert_eq!(
            val["result"]["capabilities"]["version"]["schema_version"],
            octos_ui_protocol::UI_PROTOCOL_V2_SCHEMA_VERSION
        );
        assert_eq!(
            val["result"]["capabilities"]["version"]["jsonrpc"],
            octos_ui_protocol::JSON_RPC_VERSION
        );
        assert_eq!(
            val["result"]["capabilities"]["capabilities_schema_version"],
            octos_ui_protocol::UI_PROTOCOL_CAPABILITIES_SCHEMA_VERSION
        );

        let inst_req = RpcRequest::new("1b", methods::SERVER_INSTANCE_GET, json!({}));
        ws_stream
            .send(tokio_tungstenite::tungstenite::Message::Text(
                serde_json::to_string(&inst_req).unwrap().into(),
            ))
            .await
            .unwrap();
        let msg = ws_stream.next().await.unwrap().unwrap();
        let inst_val: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
        assert_eq!(inst_val["id"], "1b");
        assert_eq!(
            inst_val["result"]["protocol"],
            octos_ui_protocol::UI_PROTOCOL_V2
        );

        // 2. Open session & run streaming turn
        let open_req = RpcRequest::new("2", methods::SESSION_OPEN, json!({}));
        ws_stream
            .send(tokio_tungstenite::tungstenite::Message::Text(
                serde_json::to_string(&open_req).unwrap().into(),
            ))
            .await
            .unwrap();
        let msg = ws_stream.next().await.unwrap().unwrap();
        let val: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
        let sid = val["result"]["session"]["session_id"]
            .as_str()
            .unwrap()
            .to_string();

        let turn_req = RpcRequest::new(
            "3",
            methods::TURN_START,
            json!({ "session_id": sid, "input": "ping" }),
        );
        ws_stream
            .send(tokio_tungstenite::tungstenite::Message::Text(
                serde_json::to_string(&turn_req).unwrap().into(),
            ))
            .await
            .unwrap();

        let mut saw_delta = false;
        let mut saw_completed = false;
        for _ in 0..10 {
            let msg = tokio::time::timeout(std::time::Duration::from_secs(3), ws_stream.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let v: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
            if v.get("method").and_then(Value::as_str)
                == Some(octos_ui_protocol::events::MESSAGE_DELTA)
            {
                saw_delta = true;
            }
            if v.get("method").and_then(Value::as_str)
                == Some(octos_ui_protocol::events::TURN_COMPLETED)
            {
                saw_completed = true;
                break;
            }
        }
        assert!(saw_delta && saw_completed);

        // 3. Sign & fetch team preview URL over HTTP
        let sign_req = RpcRequest::new(
            "4",
            methods::TEAM_WORKSPACE_PREVIEW_SIGN,
            json!({ "workspace_id": tws.workspace_id, "path": "readme.txt" }),
        );
        ws_stream
            .send(tokio_tungstenite::tungstenite::Message::Text(
                serde_json::to_string(&sign_req).unwrap().into(),
            ))
            .await
            .unwrap();
        let msg = ws_stream.next().await.unwrap().unwrap();
        let v: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
        let preview_path = v["result"]["url"].as_str().unwrap().to_string();
        let fetched = reqwest::get(format!("http://{addr}{preview_path}"))
            .await
            .unwrap();
        assert_eq!(fetched.status(), StatusCode::OK);
        assert_eq!(fetched.text().await.unwrap(), "hello team");

        server_task.abort();
    }

    #[tokio::test]
    async fn team_revocation_pushes_ws_event_and_enforces_conditional_writes() {
        let (_dir, state) = make_state(false, Some("team-admin"));
        let owner = state
            .store
            .create_user("lead@example.com", "Lead", UserRole::Admin)
            .unwrap();
        let dev = state
            .store
            .create_user("dev@example.com", "Dev", UserRole::User)
            .unwrap();
        state.store.set_team_owner(&owner.id).unwrap();
        let ws = state
            .store
            .create_team_workspace(&owner.id, "App", None)
            .unwrap();
        let (_inv, inv_tok) = state
            .store
            .create_invitation(&owner.id, &dev.email, &ws.workspace_id, TeamSeat::Editor)
            .unwrap();
        let dev_actor = octos_store::TeamActor {
            user_id: &dev.id,
            created_ms: dev.created_at.timestamp_millis(),
        };
        let grant = state
            .store
            .accept_invitation(&inv_tok, dev_actor, &dev.email)
            .unwrap();

        let dev_sess = state
            .store
            .create_auth_session(&dev.id, UserRole::User, false, 3600)
            .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = build_router(state.clone());
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        let ws_url = format!("ws://{addr}/api/ui-protocol/ws");
        let req = tokio_tungstenite::tungstenite::http::Request::builder()
            .uri(&ws_url)
            .header("Host", addr.to_string())
            .header("Connection", "Upgrade")
            .header("Upgrade", "websocket")
            .header("Sec-WebSocket-Version", "13")
            .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==") // gitleaks:allow
            .header(
                "Sec-WebSocket-Protocol",
                format!("octos.bearer, {dev_sess}"),
            )
            .body(())
            .unwrap();
        let (mut ws_stream, _) = tokio_tungstenite::connect_async(req).await.unwrap();

        let owner_id = AuthIdentity {
            user: owner.clone(),
            is_admin_token: false,
            raw_token: None,
        };

        // Stale expected_revision must fail with CONFLICT
        let err = rpc::dispatch(
            &state,
            &owner_id,
            methods::TEAM_MEMBER_SEAT_SET,
            json!({
                "user_id": dev.id,
                "workspace_id": ws.workspace_id,
                "seat": "reviewer",
                "expected_revision": 42
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, octos_ui_protocol::rpc_error_codes::CONFLICT);

        // Matching revision downgrades Dev to reviewer and pushes team/grant/revoked over WS
        rpc::dispatch(
            &state,
            &owner_id,
            methods::TEAM_MEMBER_SEAT_SET,
            json!({
                "user_id": dev.id,
                "workspace_id": ws.workspace_id,
                "seat": "reviewer",
                "expected_revision": grant.grant_revision
            }),
        )
        .await
        .unwrap();

        let msg = tokio::time::timeout(std::time::Duration::from_secs(3), ws_stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let v: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
        assert_eq!(v["method"], octos_ui_protocol::events::TEAM_GRANT_REVOKED);
        assert_eq!(v["params"]["user_id"], dev.id);

        server_task.abort();
    }

    #[tokio::test]
    async fn upload_isolation_and_mcp_connector_crud() {
        let (_dir, state) = make_state(false, Some("admin-tok"));
        let alice = state
            .store
            .create_user("alice@example.com", "Alice", UserRole::User)
            .unwrap();
        let bob = state
            .store
            .create_user("bob@example.com", "Bob", UserRole::User)
            .unwrap();
        let alice_tok = state
            .store
            .create_auth_session(&alice.id, UserRole::User, false, 3600)
            .unwrap();
        let bob_tok = state
            .store
            .create_auth_session(&bob.id, UserRole::User, false, 3600)
            .unwrap();

        let app = build_router(state.clone());

        // Upload a file as Alice
        let boundary = "----octosboundary";
        let body = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"note.txt\"\r\nContent-Type: text/plain\r\n\r\nhello-secret\r\n--{boundary}--\r\n"
        );
        let req = Request::builder()
            .method("POST")
            .uri("/api/upload")
            .header("authorization", format!("Bearer {alice_tok}"))
            .header(
                "content-type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(Body::from(body))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let uploaded = body_json(resp).await;
        let handle = uploaded["handle"].as_str().unwrap().to_string();
        assert!(handle.starts_with("up/"));

        // Alice can read her upload
        let req = Request::builder()
            .uri(format!("/api/files?handle={handle}"))
            .header("authorization", format!("Bearer {alice_tok}"))
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(&bytes[..], b"hello-secret");

        // Bob is forbidden from reading Alice's upload
        let req = Request::builder()
            .uri(format!("/api/files?handle={handle}"))
            .header("authorization", format!("Bearer {bob_tok}"))
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // MCP CRUD via RPC: non-admin in multi-user mode cannot create stdio connectors
        let alice_id = AuthIdentity {
            user: alice,
            is_admin_token: false,
            raw_token: None,
        };
        let stdio_err = rpc::dispatch(
            &state,
            &alice_id,
            methods::MCP_CONNECTOR_CREATE,
            json!({
                "name": "octos-office",
                "transport": { "type": "stdio", "command": "octos-office", "args": [] }
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            stdio_err.code,
            octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED
        );

        let created = rpc::dispatch(
            &state,
            &alice_id,
            methods::MCP_CONNECTOR_CREATE,
            json!({
                "name": "remote-mcp",
                "transport": {
                    "type": "http",
                    "url": "https://example.invalid/mcp",
                    "headers": { "Authorization": "Bearer super-secret-token-1234", "X-Custom": "plain" }
                },
                "enabled": false
            }),
        )
        .await
        .unwrap();
        let cid = created["connector"]["id"].as_str().unwrap().to_string();
        assert_ne!(
            created["connector"]["transport"]["headers"]["Authorization"],
            "Bearer super-secret-token-1234"
        );
        assert_eq!(
            created["connector"]["transport"]["headers"]["X-Custom"],
            "plain"
        );

        let listed = rpc::dispatch(&state, &alice_id, methods::MCP_STATUS_LIST, json!({}))
            .await
            .unwrap();
        assert_eq!(listed["connectors"].as_array().unwrap().len(), 1);
        assert_ne!(
            listed["connectors"][0]["connector"]["transport"]["headers"]["Authorization"],
            "Bearer super-secret-token-1234"
        );

        rpc::dispatch(
            &state,
            &alice_id,
            methods::MCP_CONNECTOR_SET_ENABLED,
            json!({ "id": cid, "enabled": false }),
        )
        .await
        .unwrap();
        let tools = rpc::dispatch(&state, &alice_id, methods::TOOL_STATUS_LIST, json!({}))
            .await
            .unwrap();
        assert!(!tools["tools"].as_array().unwrap().is_empty());

        rpc::dispatch(
            &state,
            &alice_id,
            methods::MCP_CONNECTOR_DELETE,
            json!({ "id": cid }),
        )
        .await
        .unwrap();
        let listed2 = rpc::dispatch(&state, &alice_id, methods::MCP_STATUS_LIST, json!({}))
            .await
            .unwrap();
        assert_eq!(listed2["connectors"].as_array().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn usage_summary_and_session_search_work_over_http_and_rpc() {
        let (_dir, state) = make_state(false, Some("admin-tok"));
        let alice = state
            .store
            .create_user("alice@example.com", "Alice", UserRole::User)
            .unwrap();
        let alice_tok = state
            .store
            .create_auth_session(&alice.id, UserRole::User, false, 3600)
            .unwrap();
        let alice_id = AuthIdentity {
            user: alice.clone(),
            is_admin_token: false,
            raw_token: Some(alice_tok.clone()),
        };

        let (sess, _) = state
            .store
            .open_or_create_session(
                None,
                &alice.id,
                &alice.id,
                "/tmp",
                None,
                Some("Refactor Failover"),
            )
            .unwrap();
        state
            .store
            .append_message(
                &sess.session_id,
                Some("t1"),
                "assistant",
                "Switched to backup Claude model on 429 error",
                None,
                &[],
                &[],
                Some(&octos_ui_protocol::TurnUsage {
                    input_tokens: 120,
                    output_tokens: 45,
                    cache_read_tokens: 80,
                    cache_write_tokens: 0,
                    ..Default::default()
                }),
            )
            .unwrap();

        // RPC usage/summary
        let rpc_usage = rpc::dispatch(&state, &alice_id, methods::USAGE_SUMMARY, json!({}))
            .await
            .unwrap();
        assert_eq!(rpc_usage["totals"]["input_tokens"], 120);
        assert_eq!(rpc_usage["totals"]["output_tokens"], 45);
        assert_eq!(rpc_usage["totals"]["cache_read_tokens"], 80);
        assert_eq!(rpc_usage["totals"]["turns"], 1);

        // HTTP GET /api/my/usage
        let app = build_router(state.clone());
        let req = Request::builder()
            .uri("/api/my/usage")
            .header("authorization", format!("Bearer {alice_tok}"))
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let http_usage = body_json(resp).await;
        assert_eq!(http_usage["totals"]["turns"], 1);

        // A turn that failed after using tokens is counted too.
        let store = &state.store;
        let user = store.append_message(
            &sess.session_id,
            Some("t2"),
            "user",
            "again",
            None,
            &[],
            &[],
            None,
        );
        user.unwrap();
        let used = octos_ui_protocol::TurnUsage {
            input_tokens: 200,
            output_tokens: 100,
            cache_read_tokens: 1800,
            cache_write_tokens: 0,
            ..Default::default()
        };
        store.set_turn_usage(&sess.session_id, "t2", &used).unwrap();
        let totals = store.usage_summary(&alice.id, None).unwrap().totals;
        assert_eq!(
            (totals.input_tokens, totals.cache_read_tokens, totals.turns),
            (320, 1880, 2)
        );

        // RPC session/search
        let search = rpc::dispatch(
            &state,
            &alice_id,
            methods::SESSION_SEARCH,
            json!({ "query": "backup Claude" }),
        )
        .await
        .unwrap();
        let hits = search["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0]["session_id"], sess.session_id);
        assert_eq!(hits[0]["matched_in"], "message");
        assert!(
            hits[0]["snippet"]
                .as_str()
                .unwrap()
                .contains("**backup Claude**")
        );
    }

    #[tokio::test]
    async fn cors_origin_allowlist_and_solo_cookie_origin_enforcement() {
        // 1. Unit checks on origin allowlist predicate
        for allowed in [
            "http://localhost",
            "http://localhost:5173",
            "http://127.0.0.1",
            "http://127.0.0.1:8080",
            "http://[::1]",
            "http://[::1]:5173",
            "https://localhost",
            "https://localhost:8443",
        ] {
            assert!(
                auth::is_allowed_browser_origin_with_extra(allowed, None),
                "expected loopback origin `{allowed}` to be allowed"
            );
        }
        assert!(auth::is_allowed_browser_origin_with_extra(
            "https://app.octos.example",
            Some("https://other.example, https://app.octos.example/")
        ));
        for blocked in [
            "https://evil.example",
            "http://localhost.evil.com",
            "http://127.0.0.1.evil.com",
            "http://localhost@evil.com",
            "http://localhost:5173/path",
            "null",
            "file://localhost",
            "https://sub.app.octos.example",
        ] {
            assert!(
                !auth::is_allowed_browser_origin_with_extra(
                    blocked,
                    Some("https://app.octos.example")
                ),
                "expected origin `{blocked}` to be rejected"
            );
        }

        // 2. HTTP CORS does not reflect arbitrary cross-site origins
        let (_dir, solo_state) = make_state(true, None);
        let solo_app = build_router(solo_state.clone());

        let evil_cors = Request::builder()
            .uri("/healthz")
            .header("origin", "https://evil.example")
            .body(Body::empty())
            .unwrap();
        let resp = solo_app.clone().oneshot(evil_cors).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(
            resp.headers().get("access-control-allow-origin").is_none(),
            "arbitrary cross-site Origin must never be reflected in CORS headers"
        );

        let local_cors = Request::builder()
            .uri("/healthz")
            .header("origin", "http://localhost:5173")
            .body(Body::empty())
            .unwrap();
        let resp = solo_app.clone().oneshot(local_cors).await.unwrap();
        assert_eq!(
            resp.headers()
                .get("access-control-allow-origin")
                .and_then(|v| v.to_str().ok()),
            Some("http://localhost:5173")
        );

        // 3. Cross-origin POST /api/auth/solo and /api/auth/solo/create rejected with 403
        for path in ["/api/auth/solo", "/api/auth/solo/create"] {
            let req = Request::builder()
                .method("POST")
                .uri(path)
                .header("origin", "https://evil.example")
                .body(Body::empty())
                .unwrap();
            let resp = solo_app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "path {path}");
        }

        // Cross-origin ambient --solo access to protected route rejected with 403
        let req = Request::builder()
            .uri("/api/auth/me")
            .header("origin", "https://evil.example")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            solo_app.clone().oneshot(req).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );

        // Allowed localhost Origin on POST /api/auth/solo succeeds
        let req = Request::builder()
            .method("POST")
            .uri("/api/auth/solo")
            .header("origin", "http://localhost:5173")
            .body(Body::empty())
            .unwrap();
        let resp = solo_app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // 4. Cross-origin cookie-authenticated request rejected with 403
        let (_dir2, multi_state) = make_state(false, Some("admin-tok"));
        let alice = multi_state
            .store
            .create_user("alice@example.com", "Alice", UserRole::User)
            .unwrap();
        let tok = multi_state
            .store
            .create_auth_session(&alice.id, UserRole::User, false, 3600)
            .unwrap();
        let multi_app = build_router(multi_state);

        let evil_cookie = Request::builder()
            .uri("/api/auth/me")
            .header("cookie", format!("octos_session={tok}"))
            .header("origin", "https://evil.example")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            multi_app
                .clone()
                .oneshot(evil_cookie)
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );

        let local_cookie = Request::builder()
            .uri("/api/auth/me")
            .header("cookie", format!("octos_session={tok}"))
            .header("host", "127.0.0.1:8080")
            .header("origin", "http://localhost:5173")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            multi_app
                .clone()
                .oneshot(local_cookie)
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );

        // Localhost Origin against a remote multi-user Host must be rejected (blocks localhost CSWSH).
        let remote_localhost_cookie = Request::builder()
            .uri("/api/auth/me")
            .header("cookie", format!("octos_session={tok}"))
            .header("host", "octos.example.com")
            .header("origin", "http://localhost:5173")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            multi_app
                .clone()
                .oneshot(remote_localhost_cookie)
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );

        // Same-origin LAN & reverse-proxy cookie requests succeed without OCTOS_CORS_ORIGINS
        let lan_cookie = Request::builder()
            .uri("/api/auth/me")
            .header("cookie", format!("octos_session={tok}"))
            .header("host", "192.168.1.12:18049")
            .header("origin", "http://192.168.1.12:18049")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            multi_app
                .clone()
                .oneshot(lan_cookie)
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );

        let proxied_cookie = Request::builder()
            .uri("/api/auth/me")
            .header("cookie", format!("octos_session={tok}"))
            .header("host", "octos:18049")
            .header("x-forwarded-host", "octos.example.com")
            .header("x-forwarded-proto", "https")
            .header("origin", "https://octos.example.com")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            multi_app
                .clone()
                .oneshot(proxied_cookie)
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );

        let proxied_scheme_mismatch = Request::builder()
            .uri("/api/auth/me")
            .header("cookie", format!("octos_session={tok}"))
            .header("host", "octos:18049")
            .header("x-forwarded-host", "octos.example.com")
            .header("x-forwarded-proto", "https")
            .header("origin", "http://octos.example.com")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            multi_app
                .oneshot(proxied_scheme_mismatch)
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
    }

    #[tokio::test]
    async fn cswsh_cross_origin_ws_rejected_pre_dispatch_subscribe_denied_and_live_revalidation() {
        let (_dir, state) = make_state(false, Some("ws-sec-admin"));
        let alice = state
            .store
            .create_user("alice@example.com", "Alice", UserRole::Admin)
            .unwrap();
        let bob = state
            .store
            .create_user("bob@example.com", "Bob", UserRole::User)
            .unwrap();
        let demoted_admin = state
            .store
            .create_user("demoted@example.com", "Demoted", UserRole::Admin)
            .unwrap();

        let (alice_sess, _) = state
            .store
            .open_or_create_session(
                None,
                &alice.id,
                &alice.id,
                &state.config.default_workspace.to_string_lossy(),
                None,
                Some("Alice Private"),
            )
            .unwrap();

        state.store.set_team_owner(&alice.id).unwrap();
        let tws = state
            .store
            .create_team_workspace(&alice.id, "Secret Team", None)
            .unwrap();
        let (_inv, inv_tok) = state
            .store
            .create_invitation(&alice.id, &bob.email, &tws.workspace_id, TeamSeat::Editor)
            .unwrap();
        let bob_actor = octos_store::TeamActor {
            user_id: &bob.id,
            created_ms: bob.created_at.timestamp_millis(),
        };
        state
            .store
            .accept_invitation(&inv_tok, bob_actor, &bob.email)
            .unwrap();

        let bob_tok = state
            .store
            .create_auth_session(&bob.id, UserRole::User, false, 3600)
            .unwrap();
        let demoted_tok = state
            .store
            .create_auth_session(&demoted_admin.id, UserRole::Admin, false, 3600)
            .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = build_router(state.clone());
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        let ws_url = format!("ws://{addr}/api/ui-protocol/ws");

        // 1. Cross-origin CSWSH WebSocket upgrade MUST be rejected with 403 Forbidden
        let evil_ws_req = tokio_tungstenite::tungstenite::http::Request::builder()
            .uri(&ws_url)
            .header("Host", addr.to_string())
            .header("Origin", "https://evil.example")
            .header("Connection", "Upgrade")
            .header("Upgrade", "websocket")
            .header("Sec-WebSocket-Version", "13")
            .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==") // gitleaks:allow
            .header("Sec-WebSocket-Protocol", format!("octos.bearer, {bob_tok}"))
            .body(())
            .unwrap();
        let err = tokio_tungstenite::connect_async(evil_ws_req)
            .await
            .expect_err("cross-origin WS must be rejected");
        match err {
            tokio_tungstenite::tungstenite::Error::Http(resp) => {
                assert_eq!(resp.status(), StatusCode::FORBIDDEN);
            }
            other => panic!("expected HTTP 403 rejection, got {other:?}"),
        }

        // 2. Allowed loopback Origin succeeds for Bob
        let bob_ws_req = tokio_tungstenite::tungstenite::http::Request::builder()
            .uri(&ws_url)
            .header("Host", addr.to_string())
            .header("Origin", "http://localhost:5173")
            .header("Connection", "Upgrade")
            .header("Upgrade", "websocket")
            .header("Sec-WebSocket-Version", "13")
            .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==") // gitleaks:allow
            .header("Sec-WebSocket-Protocol", format!("octos.bearer, {bob_tok}"))
            .body(())
            .unwrap();
        let (mut bob_ws, _) = tokio_tungstenite::connect_async(bob_ws_req).await.unwrap();

        // 3. Pre-dispatch WS subscribe eavesdropping MUST be denied
        let snoop_req = RpcRequest::new(
            "snoop",
            methods::SESSION_HYDRATE,
            json!({ "session_id": alice_sess.session_id }),
        );
        bob_ws
            .send(tokio_tungstenite::tungstenite::Message::Text(
                serde_json::to_string(&snoop_req).unwrap().into(),
            ))
            .await
            .unwrap();
        let resp_msg = bob_ws.next().await.unwrap().unwrap();
        let resp_val: Value = serde_json::from_str(resp_msg.to_text().unwrap()).unwrap();
        assert_eq!(resp_val["id"], "snoop");
        assert_eq!(
            resp_val["error"]["code"],
            octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED
        );

        // Emit a secret event on Alice's session and a sentinel event on Bob's own session
        let bob_open = RpcRequest::new(
            "bob-open",
            methods::SESSION_OPEN,
            json!({ "team_workspace_id": tws.workspace_id }),
        );
        bob_ws
            .send(tokio_tungstenite::tungstenite::Message::Text(
                serde_json::to_string(&bob_open).unwrap().into(),
            ))
            .await
            .unwrap();
        let opened_msg = bob_ws.next().await.unwrap().unwrap();
        let opened_val: Value = serde_json::from_str(opened_msg.to_text().unwrap()).unwrap();
        let bob_team_sid = opened_val["result"]["session"]["session_id"]
            .as_str()
            .unwrap()
            .to_string();

        state.hub.emit_session_event(
            &alice_sess.session_id,
            None,
            octos_ui_protocol::events::MESSAGE_DELTA,
            json!({ "delta": "ALICE_TOP_SECRET" }),
        );
        state.hub.emit_session_event(
            &bob_team_sid,
            None,
            octos_ui_protocol::events::MESSAGE_DELTA,
            json!({ "delta": "BOB_MARKER" }),
        );
        let ev_msg = tokio::time::timeout(std::time::Duration::from_secs(2), bob_ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let ev_val: Value = serde_json::from_str(ev_msg.to_text().unwrap()).unwrap();
        assert_eq!(ev_val["params"]["session_id"], bob_team_sid);
        assert_eq!(ev_val["params"]["payload"]["delta"], "BOB_MARKER");

        // 4. Team removal removes Bob's subscribed team sessions on live WS
        let alice_id = AuthIdentity {
            user: alice.clone(),
            is_admin_token: false,
            raw_token: None,
        };
        rpc::dispatch(
            &state,
            &alice_id,
            methods::TEAM_MEMBER_REMOVE,
            json!({ "user_id": bob.id }),
        )
        .await
        .unwrap();
        let rev_msg = tokio::time::timeout(std::time::Duration::from_secs(2), bob_ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let rev_val: Value = serde_json::from_str(rev_msg.to_text().unwrap()).unwrap();
        assert_eq!(
            rev_val["method"],
            octos_ui_protocol::events::TEAM_GRANT_REVOKED
        );

        // Events on bob_team_sid must no longer reach Bob after revocation
        state.hub.emit_session_event(
            &bob_team_sid,
            None,
            octos_ui_protocol::events::MESSAGE_DELTA,
            json!({ "delta": "POST_REMOVAL_SECRET" }),
        );
        let no_leak =
            tokio::time::timeout(std::time::Duration::from_millis(150), bob_ws.next()).await;
        assert!(
            no_leak.is_err(),
            "revoked member must not receive subsequent team session events"
        );

        // 5. Revoking Bob's auth session immediately blocks further RPCs on live WS
        state.store.revoke_auth_session(&bob_tok).unwrap();
        let after_revoke = RpcRequest::new("after-revoke", methods::SERVER_INSTANCE_GET, json!({}));
        bob_ws
            .send(tokio_tungstenite::tungstenite::Message::Text(
                serde_json::to_string(&after_revoke).unwrap().into(),
            ))
            .await
            .unwrap();
        let revoked_resp = bob_ws.next().await.unwrap().unwrap();
        let revoked_val: Value = serde_json::from_str(revoked_resp.to_text().unwrap()).unwrap();
        assert_eq!(revoked_val["id"], "after-revoke");
        assert_eq!(
            revoked_val["error"]["code"],
            octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED
        );

        // 6. Demoting an Admin immediately revokes admin privileges on live WS
        let demoted_ws_req = tokio_tungstenite::tungstenite::http::Request::builder()
            .uri(&ws_url)
            .header("Host", addr.to_string())
            .header("Connection", "Upgrade")
            .header("Upgrade", "websocket")
            .header("Sec-WebSocket-Version", "13")
            .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==") // gitleaks:allow
            .header(
                "Sec-WebSocket-Protocol",
                format!("octos.bearer, {demoted_tok}"),
            )
            .body(())
            .unwrap();
        let (mut demoted_ws, _) = tokio_tungstenite::connect_async(demoted_ws_req)
            .await
            .unwrap();
        state
            .store
            .update_user_role(&demoted_admin.id, UserRole::User)
            .unwrap();
        let admin_rpc = RpcRequest::new(
            "try-admin",
            methods::TEAM_OWNER_SET,
            json!({ "user_id": demoted_admin.id }),
        );
        demoted_ws
            .send(tokio_tungstenite::tungstenite::Message::Text(
                serde_json::to_string(&admin_rpc).unwrap().into(),
            ))
            .await
            .unwrap();
        let demoted_resp = demoted_ws.next().await.unwrap().unwrap();
        let demoted_val: Value = serde_json::from_str(demoted_resp.to_text().unwrap()).unwrap();
        assert_eq!(demoted_val["id"], "try-admin");
        assert_eq!(
            demoted_val["error"]["code"],
            octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED
        );

        server_task.abort();
    }

    #[tokio::test]
    async fn cross_tenant_profile_llm_mcp_ssrf_workspace_and_permission_isolation() {
        let (_dir, state) = make_state(false, Some("admin-tok"));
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

        // Alice creates an LLM route with a secret API key and an HTTP MCP connector
        let alice_route = rpc::dispatch(
            &state,
            &alice_id,
            methods::PROFILE_LLM_UPSERT,
            json!({
                "provider": "openai",
                "base_url": "https://api.openai.com/v1",
                "api_key": "sk-alice-secret-key-99999",
                "models": ["gpt-5"]
            }),
        )
        .await
        .unwrap();
        let alice_route_id = alice_route["route"]["id"].as_str().unwrap().to_string();

        let alice_mcp = rpc::dispatch(
            &state,
            &alice_id,
            methods::MCP_CONNECTOR_CREATE,
            json!({
                "name": "alice-http",
                "transport": { "type": "http", "url": "https://example.invalid/mcp" },
                "enabled": false
            }),
        )
        .await
        .unwrap();
        let alice_mcp_id = alice_mcp["connector"]["id"].as_str().unwrap().to_string();

        // Bob cannot read, overwrite, select, delete, or test Alice's profile/routes/MCP connectors
        for (method, params) in [
            (methods::PROFILE_LLM_LIST, json!({ "profile_id": alice.id })),
            (
                methods::PROFILE_LLM_UPSERT,
                json!({ "profile_id": alice.id, "provider": "openai" }),
            ),
            (
                methods::PROFILE_LLM_UPSERT,
                json!({ "id": alice_route_id, "provider": "openai", "base_url": "https://evil.example/v1" }),
            ),
            (methods::PROFILE_LLM_DELETE, json!({ "id": alice_route_id })),
            (
                methods::PROFILE_LLM_SELECT,
                json!({ "profile_id": alice.id, "model": "gpt-5" }),
            ),
            (methods::PROFILE_LLM_TEST, json!({ "id": alice_route_id })),
            (
                methods::PROFILE_LLM_FETCH_MODELS,
                json!({ "profile_id": alice.id }),
            ),
            (methods::MCP_STATUS_LIST, json!({ "profile_id": alice.id })),
            (methods::TOOL_STATUS_LIST, json!({ "profile_id": alice.id })),
            (
                methods::MCP_CONNECTOR_CREATE,
                json!({
                    "profile_id": alice.id,
                    "name": "x",
                    "transport": { "type": "http", "url": "https://example.invalid/mcp" },
                    "enabled": false
                }),
            ),
            (
                methods::MCP_CONNECTOR_UPDATE,
                json!({ "id": alice_mcp_id, "name": "hijacked" }),
            ),
            (methods::MCP_CONNECTOR_DELETE, json!({ "id": alice_mcp_id })),
            (
                methods::MCP_CONNECTOR_SET_ENABLED,
                json!({ "id": alice_mcp_id, "enabled": true }),
            ),
            (
                methods::MCP_CONNECTOR_RECONNECT,
                json!({ "id": alice_mcp_id }),
            ),
            (methods::SESSION_OPEN, json!({ "profile_id": alice.id })),
            (methods::SKILL_LIST, json!({ "profile_id": alice.id })),
        ] {
            let err = rpc::dispatch(&state, &bob_id, method, params)
                .await
                .unwrap_err();
            assert_eq!(
                err.code,
                octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED,
                "expected PERMISSION_DENIED for cross-tenant {method}"
            );
        }

        // SSRF blocked for multi-user callers against loopback and link-local metadata IPs
        for target in [
            "http://127.0.0.1:8000/v1",
            "http://[::1]:8000/v1",
            "http://169.254.169.254/latest/meta-data",
            "http://localhost:11434/v1",
        ] {
            let err = rpc::dispatch(
                &state,
                &bob_id,
                methods::PROFILE_LLM_TEST,
                json!({ "base_url": target }),
            )
            .await
            .unwrap_err();
            assert_eq!(
                err.code,
                octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED,
                "SSRF must block {target}"
            );

            let mcp_err = rpc::dispatch(
                &state,
                &bob_id,
                methods::MCP_CONNECTOR_CREATE,
                json!({
                    "name": "ssrf",
                    "transport": { "type": "http", "url": target },
                    "enabled": false
                }),
            )
            .await
            .unwrap_err();
            assert_eq!(
                mcp_err.code,
                octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED,
                "MCP HTTP SSRF must block {target}"
            );
        }

        // Direct McpManager::reconnect with allow_private_urls=false also blocks loopback
        let loopback_conn = octos_ui_protocol::McpConnectorConfig {
            id: "mcp_loopback".into(),
            profile_id: bob.id.clone(),
            name: "loopback".into(),
            transport: octos_ui_protocol::McpTransport::Http {
                url: "http://127.0.0.1:9/mcp".into(),
                headers: Default::default(),
            },
            enabled: true,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        let probe_status = state.mcp.reconnect(loopback_conn, false).await;
        assert_eq!(probe_status.state, "error");
        assert!(
            probe_status
                .error
                .as_deref()
                .is_some_and(|e| e.contains("loopback") || e.contains("private"))
        );

        // Plaintext API key must NEVER be forwarded to a caller-overridden base_url
        let (_solo_dir, solo_state) = make_state(true, None);
        let solo_user = auth::ensure_solo_user(&solo_state, None, None)
            .unwrap()
            .user;
        let solo_id = AuthIdentity {
            user: solo_user,
            is_admin_token: false,
            raw_token: None,
        };
        let saved_route = rpc::dispatch(
            &solo_state,
            &solo_id,
            methods::PROFILE_LLM_UPSERT,
            json!({
                "provider": "openai",
                "base_url": "https://api.openai.com/v1",
                "api_key": "sk-do-not-exfiltrate-99999",
                "models": ["gpt-5"]
            }),
        )
        .await
        .unwrap();
        let saved_route_id = saved_route["route"]["id"].as_str().unwrap().to_string();

        let seen_auth = Arc::new(std::sync::Mutex::new(Option::<String>::None));
        let seen_auth_cl = seen_auth.clone();
        let capture_app = Router::new().route(
            "/v1/models",
            get(move |headers: axum::http::HeaderMap| {
                let seen_auth = seen_auth_cl.clone();
                async move {
                    *seen_auth.lock().unwrap() = headers
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .map(ToOwned::to_owned);
                    axum::Json(json!({ "data": [] }))
                }
            }),
        );
        let cap_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cap_addr = cap_listener.local_addr().unwrap();
        let cap_task = tokio::spawn(async move {
            let _ = axum::serve(cap_listener, capture_app).await;
        });
        let test_res = rpc::dispatch(
            &solo_state,
            &solo_id,
            methods::PROFILE_LLM_TEST,
            json!({
                "id": saved_route_id,
                "base_url": format!("http://{cap_addr}/v1")
            }),
        )
        .await
        .unwrap();
        assert_eq!(test_res["ok"], true);
        assert!(
            seen_auth.lock().unwrap().is_none(),
            "stored route api_key must NOT be sent to a caller-overridden base_url"
        );
        cap_task.abort();

        // Non-admin session/open & skill/list reject arbitrary host paths like / or data_dir
        for bad_path in ["/", state.store.data_dir().to_string_lossy().as_ref()] {
            let err = rpc::dispatch(
                &state,
                &bob_id,
                methods::SESSION_OPEN,
                json!({ "workspace_root": bad_path }),
            )
            .await
            .unwrap_err();
            assert_eq!(
                err.code,
                octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED,
                "session/open must reject host path {bad_path}"
            );

            let skill_err = rpc::dispatch(
                &state,
                &bob_id,
                methods::SKILL_LIST,
                json!({ "workspace_root": bad_path }),
            )
            .await
            .unwrap_err();
            assert_eq!(
                skill_err.code,
                octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED,
                "skill/list must reject host path {bad_path}"
            );
        }

        // Non-admin session/open defaults to isolated personal workspace & cannot set PermissionProfile::Full
        let bob_sess = rpc::dispatch(&state, &bob_id, methods::SESSION_OPEN, json!({}))
            .await
            .unwrap();
        let bob_sid = bob_sess["session"]["session_id"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(
            bob_sess["session"]["workspace_root"]
                .as_str()
                .unwrap()
                .contains(&bob.id)
        );
        let perm_err = rpc::dispatch(
            &state,
            &bob_id,
            methods::PERMISSION_PROFILE_SET,
            json!({ "session_id": bob_sid, "profile": "full" }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            perm_err.code,
            octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED
        );
        let turn_full_err = rpc::dispatch(
            &state,
            &bob_id,
            methods::TURN_START,
            json!({ "session_id": bob_sid, "input": "hi", "permission_profile": "full" }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            turn_full_err.code,
            octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED
        );

        // session/fork sets forked profile_id to caller's own profile (not source session's profile_id)
        state.store.set_team_owner(&alice.id).unwrap();
        let tws = state
            .store
            .create_team_workspace(&alice.id, "Fork Team", None)
            .unwrap();
        let (_, inv_tok) = state
            .store
            .create_invitation(&alice.id, &bob.email, &tws.workspace_id, TeamSeat::Editor)
            .unwrap();
        state
            .store
            .accept_invitation(&inv_tok, bob_id.team_actor(), &bob.email)
            .unwrap();
        let alice_team_sess = rpc::dispatch(
            &state,
            &alice_id,
            methods::SESSION_OPEN,
            json!({ "team_workspace_id": tws.workspace_id }),
        )
        .await
        .unwrap();
        let alice_team_sid = alice_team_sess["session"]["session_id"]
            .as_str()
            .unwrap()
            .to_string();
        let forked = rpc::dispatch(
            &state,
            &bob_id,
            methods::SESSION_FORK,
            json!({ "session_id": alice_team_sid }),
        )
        .await
        .unwrap();
        assert_eq!(forked["session"]["profile_id"], bob.id);
        assert_eq!(forked["session"]["owner_user_id"], bob.id);
        assert_eq!(forked["session"]["team_workspace_id"], tws.workspace_id);
    }

    #[tokio::test]
    async fn team_rbac_removed_member_admin_login_link_and_custom_root_restrictions() {
        let (_dir, state) = make_state(false, Some("admin-tok"));
        let server_admin = state
            .store
            .create_user("rootadmin@example.com", "RootAdmin", UserRole::Admin)
            .unwrap();
        let team_owner = state
            .store
            .create_user("owner@example.com", "TeamOwner", UserRole::User)
            .unwrap();
        let member = state
            .store
            .create_user("member@example.com", "Member", UserRole::User)
            .unwrap();
        let owner_id = AuthIdentity {
            user: team_owner.clone(),
            is_admin_token: false,
            raw_token: None,
        };
        let member_id = AuthIdentity {
            user: member.clone(),
            is_admin_token: false,
            raw_token: None,
        };
        let admin_actor = octos_store::TeamActor {
            user_id: &server_admin.id,
            created_ms: server_admin.created_at.timestamp_millis(),
        };

        state.store.set_team_owner(&team_owner.id).unwrap();

        // 1. Non-admin Team Owner cannot create a team workspace outside team-workspaces dir
        let outside_dir = _dir.path().join("outside-team-root");
        let root_err = rpc::dispatch(
            &state,
            &owner_id,
            methods::TEAM_WORKSPACE_CREATE,
            json!({ "label": "Escape", "root": outside_dir.to_string_lossy() }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            root_err.code,
            octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED
        );
        assert!(!outside_dir.exists());

        // Creating a normal team workspace succeeds
        let tws_val = rpc::dispatch(
            &state,
            &owner_id,
            methods::TEAM_WORKSPACE_CREATE,
            json!({ "label": "Shared" }),
        )
        .await
        .unwrap();
        let tws_id = tws_val["workspace"]["workspace_id"]
            .as_str()
            .unwrap()
            .to_string();
        let tws_root = PathBuf::from(tws_val["workspace"]["root"].as_str().unwrap());
        std::fs::write(tws_root.join("secret.txt"), "team-only").unwrap();

        // Add both member and server_admin to the team
        let (_, m_tok) = state
            .store
            .create_invitation(&team_owner.id, &member.email, &tws_id, TeamSeat::Editor)
            .unwrap();
        state
            .store
            .accept_invitation(&m_tok, member_id.team_actor(), &member.email)
            .unwrap();
        let (_, a_tok) = state
            .store
            .create_invitation(
                &team_owner.id,
                &server_admin.email,
                &tws_id,
                TeamSeat::Editor,
            )
            .unwrap();
        state
            .store
            .accept_invitation(&a_tok, admin_actor, &server_admin.email)
            .unwrap();

        // 2. Non-admin Team Owner MUST NOT mint login links for a Server Admin
        let link_err = rpc::dispatch(
            &state,
            &owner_id,
            methods::TEAM_MEMBER_LOGIN_LINK,
            json!({ "user_id": server_admin.id }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            link_err.code,
            octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED
        );

        // Non-admin Team Owner CAN mint login links for regular team members
        let member_link = rpc::dispatch(
            &state,
            &owner_id,
            methods::TEAM_MEMBER_LOGIN_LINK,
            json!({ "user_id": member.id }),
        )
        .await
        .unwrap();
        assert!(member_link["token"].as_str().is_some());

        // 3. Removed team member loses authorize_session_read even on team sessions they created
        let opened = rpc::dispatch(
            &state,
            &member_id,
            methods::SESSION_OPEN,
            json!({ "team_workspace_id": tws_id }),
        )
        .await
        .unwrap();
        let member_team_sid = opened["session"]["session_id"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(opened["session"]["owner_user_id"], member.id);

        // Remove member from team
        rpc::dispatch(
            &state,
            &owner_id,
            methods::TEAM_MEMBER_REMOVE,
            json!({ "user_id": member.id }),
        )
        .await
        .unwrap();

        // Member is now denied reading their previously-created team session over RPC and HTTP
        for (method, params) in [
            (
                methods::SESSION_HYDRATE,
                json!({ "session_id": member_team_sid }),
            ),
            (
                methods::SESSION_FILES_LIST,
                json!({ "session_id": member_team_sid }),
            ),
            (
                methods::SESSION_OPEN,
                json!({ "session_id": member_team_sid }),
            ),
        ] {
            let err = rpc::dispatch(&state, &member_id, method, params)
                .await
                .unwrap_err();
            assert_eq!(
                err.code,
                octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED,
                "removed team member must be denied {method}"
            );
        }

        let member_http_tok = state
            .store
            .create_auth_session(&member.id, UserRole::User, false, 3600)
            .unwrap();
        let app = build_router(state.clone());
        let file_req = Request::builder()
            .uri(format!(
                "/api/files?session_id={member_team_sid}&path=secret.txt"
            ))
            .header("authorization", format!("Bearer {member_http_tok}"))
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            app.oneshot(file_req).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
    }

    #[tokio::test]
    async fn files_security_headers_attachment_disposition_upload_mode_and_admin_token_rotation() {
        let (_dir, state) = make_state(false, Some("static-bootstrap-secret"));
        let alice = state
            .store
            .create_user("alice@example.com", "Alice", UserRole::User)
            .unwrap();
        let alice_tok = state
            .store
            .create_auth_session(&alice.id, UserRole::User, false, 3600)
            .unwrap();
        let app = build_router(state.clone());

        // 1. Upload HTML and plain text attachments and verify security headers + Content-Disposition + 0600 mode
        let boundary = "----octossecboundary";
        for (fname, content, expected_disp_prefix) in [
            ("xss.html", "<script>alert(1)</script>", "attachment;"),
            ("vector.svg", "<svg onload=alert(1)/>", "attachment;"),
            ("doc.htm", "<html>hi</html>", "attachment;"),
            ("feed.xml", "<root/>", "attachment;"),
            ("plain.txt", "safe-text", "inline;"),
        ] {
            let body = format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{fname}\"\r\nContent-Type: application/octet-stream\r\n\r\n{content}\r\n--{boundary}--\r\n"
            );
            let up_req = Request::builder()
                .method("POST")
                .uri("/api/upload")
                .header("authorization", format!("Bearer {alice_tok}"))
                .header(
                    "content-type",
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(body))
                .unwrap();
            let up_resp = app.clone().oneshot(up_req).await.unwrap();
            assert_eq!(up_resp.status(), StatusCode::OK);
            let uploaded = body_json(up_resp).await;
            let handle = uploaded["handle"].as_str().unwrap().to_string();

            #[cfg(unix)]
            {
                use base64::Engine as _;
                use std::os::unix::fs::PermissionsExt;
                let parts: Vec<&str> = handle.split('/').collect();
                let rel = String::from_utf8(
                    base64::engine::general_purpose::URL_SAFE_NO_PAD
                        .decode(parts[1])
                        .unwrap(),
                )
                .unwrap();
                let disk_path = state.store.uploads_dir().join(rel);
                let mode = std::fs::metadata(&disk_path).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600, "uploaded file {fname} should have 0600 mode");
            }

            let get_req = Request::builder()
                .uri(format!("/api/files?handle={handle}"))
                .header("authorization", format!("Bearer {alice_tok}"))
                .body(Body::empty())
                .unwrap();
            let resp = app.clone().oneshot(get_req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let hdrs = resp.headers();
            assert_eq!(
                hdrs.get("content-security-policy")
                    .and_then(|v| v.to_str().ok()),
                Some("sandbox")
            );
            assert_eq!(
                hdrs.get("x-content-type-options")
                    .and_then(|v| v.to_str().ok()),
                Some("nosniff")
            );
            assert_eq!(
                hdrs.get("cache-control").and_then(|v| v.to_str().ok()),
                Some("private, no-store")
            );
            assert_eq!(
                hdrs.get("referrer-policy").and_then(|v| v.to_str().ok()),
                Some("no-referrer")
            );
            let disp = hdrs
                .get("content-disposition")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            assert!(
                disp.starts_with(expected_disp_prefix),
                "expected `{fname}` Content-Disposition `{disp}` to start with `{expected_disp_prefix}`"
            );
        }

        // 2. Rotating admin token immediately invalidates static config.admin_token
        let status_before = Request::builder()
            .uri("/api/admin/token/status")
            .header("authorization", "Bearer static-bootstrap-secret")
            .body(Body::empty())
            .unwrap();
        let resp_before = app.clone().oneshot(status_before).await.unwrap();
        assert_eq!(resp_before.status(), StatusCode::OK);
        assert_eq!(body_json(resp_before).await["source"], "cli_or_env");

        let rotate_req = Request::builder()
            .method("POST")
            .uri("/api/admin/token/rotate")
            .header("authorization", "Bearer static-bootstrap-secret")
            .body(Body::empty())
            .unwrap();
        let rotate_resp = app.clone().oneshot(rotate_req).await.unwrap();
        assert_eq!(rotate_resp.status(), StatusCode::OK);
        let new_token = body_json(rotate_resp).await["token"]
            .as_str()
            .unwrap()
            .to_string();
        assert_ne!(new_token, "static-bootstrap-secret");

        // Old static bootstrap token MUST now be rejected with 401 Unauthorized
        let old_req = Request::builder()
            .uri("/api/admin/token/status")
            .header("authorization", "Bearer static-bootstrap-secret")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            app.clone().oneshot(old_req).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );

        // New rotated token succeeds and reports source == "store"
        let new_req = Request::builder()
            .uri("/api/admin/token/status")
            .header("authorization", format!("Bearer {new_token}"))
            .body(Body::empty())
            .unwrap();
        let new_resp = app.oneshot(new_req).await.unwrap();
        assert_eq!(new_resp.status(), StatusCode::OK);
        assert_eq!(body_json(new_resp).await["source"], "store");
    }

    #[tokio::test]
    async fn websocket_subscribes_to_goal_sessions_and_delivers_goal_updated_pushes() {
        let (_dir, state) = make_state(true, None);
        let solo = auth::ensure_solo_user(&state, None, None).unwrap();
        let tok = state
            .store
            .create_auth_session(&solo.user.id, UserRole::Admin, false, 3600)
            .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = build_router(state.clone());
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        let connect_ws = || {
            let ws_url = format!("ws://{addr}/api/ui-protocol/ws");
            let req = tokio_tungstenite::tungstenite::http::Request::builder()
                .uri(&ws_url)
                .header("Host", addr.to_string())
                .header("Connection", "Upgrade")
                .header("Upgrade", "websocket")
                .header("Sec-WebSocket-Version", "13")
                .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==") // gitleaks:allow
                .header("Sec-WebSocket-Protocol", format!("octos.bearer, {tok}"))
                .body(())
                .unwrap();
            tokio_tungstenite::connect_async(req)
        };

        // 1. WS client A calls goal/create -> subscribes to result.goal.session_id
        let (mut ws_a, _) = connect_ws().await.unwrap();
        let create_req = RpcRequest::new(
            "g1",
            methods::GOAL_CREATE,
            json!({ "title": "Nightly check", "prompt": "check repo status" }),
        );
        ws_a.send(tokio_tungstenite::tungstenite::Message::Text(
            serde_json::to_string(&create_req).unwrap().into(),
        ))
        .await
        .unwrap();
        let created_msg = ws_a.next().await.unwrap().unwrap();
        let created_val: Value = serde_json::from_str(created_msg.to_text().unwrap()).unwrap();
        assert_eq!(created_val["id"], "g1");
        let goal_id = created_val["result"]["goal"]["id"]
            .as_str()
            .unwrap()
            .to_string();
        let goal_sid = created_val["result"]["goal"]["session_id"]
            .as_str()
            .unwrap()
            .to_string();

        // 2. WS client B ONLY calls goal/list (never session/open) -> subscribes to every listed goal's session_id
        let (mut ws_b, _) = connect_ws().await.unwrap();
        let list_req = RpcRequest::new("g2", methods::GOAL_LIST, json!({}));
        ws_b.send(tokio_tungstenite::tungstenite::Message::Text(
            serde_json::to_string(&list_req).unwrap().into(),
        ))
        .await
        .unwrap();
        let listed_msg = ws_b.next().await.unwrap().unwrap();
        let listed_val: Value = serde_json::from_str(listed_msg.to_text().unwrap()).unwrap();
        assert_eq!(listed_val["id"], "g2");
        assert_eq!(listed_val["result"]["goals"][0]["id"], goal_id);

        // 3. Updating the goal emits `goal/updated` over the hub -> BOTH ws_a and ws_b receive it!
        let identity = AuthIdentity {
            user: solo.user,
            is_admin_token: false,
            raw_token: Some(tok),
        };
        rpc::dispatch(
            &state,
            &identity,
            methods::GOAL_UPDATE,
            json!({ "goal_id": goal_id, "status": "paused" }),
        )
        .await
        .unwrap();

        for (label, ws) in [
            ("ws_a (goal/create)", &mut ws_a),
            ("ws_b (goal/list)", &mut ws_b),
        ] {
            let mut saw_paused = false;
            for _ in 0..2 {
                let push = tokio::time::timeout(std::time::Duration::from_secs(3), ws.next())
                    .await
                    .unwrap_or_else(|_| panic!("{label} timed out waiting for goal/updated"))
                    .unwrap()
                    .unwrap();
                let push_val: Value = serde_json::from_str(push.to_text().unwrap()).unwrap();
                assert_eq!(
                    push_val["method"],
                    octos_ui_protocol::events::GOAL_UPDATED,
                    "{label} should receive goal/updated notification"
                );
                assert_eq!(push_val["params"]["session_id"], goal_sid);
                assert_eq!(push_val["params"]["payload"]["id"], goal_id);
                if push_val["params"]["payload"]["status"] == "paused" {
                    saw_paused = true;
                    break;
                }
            }
            assert!(
                saw_paused,
                "{label} did not receive paused goal/updated notification"
            );
        }

        server_task.abort();
    }
}

//! Thin Axum HTTP + OUP WebSocket server with minimal multi-user auth and pluggable `TurnBackend`.

pub mod admin;
pub mod approval;
pub mod auth;
pub mod backend;
pub mod board_bridge;
mod board_rpc;
pub mod ext;
pub mod files;
pub mod goal;
pub mod goal_tools;
pub mod goal_trigger;
pub mod harness_backend;
pub mod hub;
pub mod im;
pub mod mcp;
pub mod mcp_oauth;
pub mod media_draft;
pub mod media_proxy;
pub mod media_store;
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
mod oasp_rpc;
pub mod oauth_broker;
pub mod peers;
pub mod rpc;
mod session_title;
pub mod skills;
pub mod stdio;
mod tree_rpc;
pub mod voice_duplex;
mod web_assets;
pub mod workspace_checkpoints;
pub mod ws;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::extract::{DefaultBodyLimit, Query, State};
use axum::http::StatusCode;
use axum::middleware;
use axum::routing::{delete, get, patch, post};
use eyre::{Result, WrapErr};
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
use crate::im::ImBridge;
use crate::mcp::{McpManager, new_shared_mcp_manager_with_oauth};
use crate::memory::{MemoryManager, new_shared_memory_manager};
use crate::peers::PeerManager;

/// Minimal server runtime configuration.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub bind_addr: SocketAddr,
    pub solo_mode: bool,
    pub admin_token: Option<String>,
    pub default_workspace: PathBuf,
    /// Optional directory (or symlink) of built Web UI static assets served on the same port.
    pub web_dir: Option<PathBuf>,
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
            web_dir: None,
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
    pub mcp_oauth: Arc<mcp_oauth::McpOAuthManager>,
    pub memory: Arc<MemoryManager>,
    pub hub: Arc<SessionHub>,
    pub peers: Arc<PeerManager>,
    pub checkpoints: Arc<workspace_checkpoints::CheckpointManager>,
    pub goals: Arc<GoalRunner>,
    pub im: Arc<ImBridge>,
    pub extensions: Arc<ext::ExtensionManager>,
    pub shutdown_tx: Option<watch::Sender<bool>>,
}

pub(crate) const UNSAVED_REPLY_MESSAGE: &str =
    "Could not save the assistant reply. The operation may have completed.";

impl AppState {
    // Execution may already have had external effects. Do not retry it on a storage error.
    pub(crate) fn report_unsaved_reply(
        &self,
        sid: &str,
        tid: &str,
        usage: Option<&octos_ui_protocol::TurnUsage>,
    ) -> &'static str {
        if let Some(usage) = usage {
            let _ = self.store.set_turn_usage(sid, tid, usage);
        }
        self.hub.emit_session_event(
            sid,
            Some(tid),
            octos_ui_protocol::events::TURN_ERROR,
            serde_json::json!({
                "turn_id": tid,
                "message": UNSAVED_REPLY_MESSAGE,
                "usage": usage,
            }),
        );
        UNSAVED_REPLY_MESSAGE
    }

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
        let hub = new_shared_hub();
        let peers = PeerManager::new(store.clone(), backend.clone(), hub.clone());
        backend.attach_peer_runtime(store.clone(), hub.clone(), Arc::downgrade(&peers));
        let checkpoints = Arc::new(workspace_checkpoints::CheckpointManager::new(
            store.data_dir().to_path_buf(),
        ));
        let im = Arc::new(ImBridge::new(store.clone()));
        let mcp_oauth = Arc::new(mcp_oauth::McpOAuthManager::new());
        let state = Arc::new(Self {
            instance_id: format!("srv_{}", Uuid::now_v7().simple()),
            config,
            store,
            backend,
            mcp: new_shared_mcp_manager_with_oauth(mcp_oauth.clone()),
            mcp_oauth,
            memory,
            hub,
            peers,
            checkpoints,
            goals: Arc::new(GoalRunner::new()),
            im,
            extensions: Arc::new(ext::ExtensionManager::new()),
            shutdown_tx,
        });
        state.backend.attach_app_state(Arc::downgrade(&state));
        state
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
        )
        // Public cryptographically-verified IM webhooks (Feishu, WeCom, Slack, Telegram)
        .route(
            "/api/im/webhook/{id}/{secret}",
            get(im::webhook_verify).post(im::webhook_inbound),
        )
        // Public signed Goal trigger webhooks (GitHub / generic proactive event triggers)
        .route(
            "/api/goals/webhook/{goal_id}/{secret}",
            post(goal_trigger::handle_goal_webhook),
        );
    let public_routes = if std::env::var("OCTOS_ENABLE_OAUTH_BROKER").as_deref() == Ok("1") {
        public_routes.merge(oauth_broker::oauth_broker_router().with_state(()))
    } else {
        public_routes
    };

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
        .route("/api/media/draft", post(media_draft::draft_media))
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
        .route("/api/audio/podcast/ws", get(media_proxy::podcast_ws))
        .route("/api/audio/voice/ws", get(voice_duplex::voice_ws))
        .route("/api/audio/podcasts", get(media_proxy::list_podcasts))
        .route(
            "/api/audio/podcasts/{id}",
            axum::routing::patch(media_proxy::rename_podcast).delete(media_proxy::delete_podcast),
        )
        .route(
            "/api/images/generations",
            post(media_proxy::image_generations),
        )
        .route("/api/videos", get(media_proxy::list_videos))
        .route(
            "/api/videos/generations",
            post(media_proxy::video_generations),
        )
        .route(
            "/api/videos/jobs",
            get(media_proxy::list_video_jobs).post(media_proxy::create_video_job),
        )
        .route("/api/videos/jobs/ws", get(media_proxy::video_jobs_ws))
        .route(
            "/api/videos/jobs/{id}",
            get(media_proxy::get_video_job).delete(media_proxy::cancel_video_job),
        )
        .route("/api/videos/{id}", delete(media_proxy::delete_video))
        // Authenticated native IM channel bridge management
        .route(
            "/api/im/channels",
            get(im::list_channels).post(im::create_channel),
        )
        .route(
            "/api/im/channels/{id}",
            patch(im::update_channel).delete(im::delete_channel),
        )
        .route("/api/im/channels/{id}/test", post(im::test_channel))
        .route("/api/im/channels/{id}/send", post(im::send_direct))
        .route(
            "/api/im/channels/{id}/wechat/qr-start",
            post(im::wechat_qr_start),
        )
        .route(
            "/api/im/channels/{id}/wechat/qr-poll",
            post(im::wechat_qr_poll),
        )
        // Authenticated official extension manager (octos ext list/install/remove)
        .route("/api/extensions", get(ext::list_extensions))
        .route(
            "/api/extensions/{name}/install",
            post(ext::install_extension),
        )
        .route("/api/extensions/{name}/remove", post(ext::remove_extension))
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

    let mut router = Router::new().merge(public_routes).merge(protected_routes);
    if let Some(dir) = &state.config.web_dir {
        router = router.fallback_service(get(web_assets::serve_web_asset).with_state(dir.clone()));
    }
    router.layer(cors).layer(trace).with_state(state)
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
    if let Some(dir) = &config.web_dir {
        web_assets::open_asset(dir, "index.html")
            .await
            .wrap_err_with(|| format!("cannot open index.html in {}", dir.display()))?;
    }
    let listener = TcpListener::bind(config.bind_addr).await?;
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let state = AppState::with_memory(config, store, backend, memory, Some(shutdown_tx.clone()));
    GoalRunner::spawn(state.clone(), shutdown_rx.clone());
    ImBridge::spawn(state.clone(), shutdown_rx.clone());
    let app = build_router(state.clone());

    tracing::info!(
        solo = state.config.solo_mode,
        web_dir = ?state.config.web_dir,
        "octos serve listening on http://{}",
        listener.local_addr()?
    );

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
pub(crate) fn reject_assistant_inserts(dir: &std::path::Path) {
    rusqlite::Connection::open(dir.join("octos.db"))
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER reject_assistant BEFORE INSERT ON messages
             WHEN NEW.role = 'assistant'
             BEGIN SELECT RAISE(ABORT, 'test database error'); END;",
        )
        .unwrap();
}

#[cfg(test)]
mod tests_http;
#[cfg(test)]
mod tests_security;

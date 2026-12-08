//! REST + WebSocket API surface for octos.
//!
//! Feature-gated behind `api`. Start with `octos serve [--port 50080]`.
//!
//! M9-α-5/α-6 (ADR PR #830 / audit issue #845): the chat SSE transport
//! has been deleted — every chat client now talks to `/api/ui-protocol/ws`
//! exclusively. The harness/admin and swarm event surfaces still use a
//! process-wide [`EventBroadcaster`] over SSE (admin-only).

pub mod activity_audit;
pub mod admin;
pub mod admin_audit;
pub mod admin_setup;
pub mod auth_handlers;
pub(crate) mod automation_mailbox;
mod automation_webhook_auth;
pub(crate) mod coding_tool_contract;
mod cron_panel;
mod delivered_media;
mod events;
mod events_harness;
mod file_mutations;
pub(crate) mod folder_jobs;
mod frps_plugin;
pub mod handlers;
pub mod host_managed;
mod link_login;
mod local_model_inventory;
pub(crate) mod mcp_connectors;
pub mod member_export;
mod memory_panel;
pub mod metrics;
pub mod notification_events;
pub(crate) mod ominix_runtime;
pub mod pairing;
pub mod preview;
pub mod preview_tokens;
mod private_asr;
mod public_pages;
pub mod purge;
mod router;
pub(crate) mod session_ingress;
mod session_mutation_proxy;
pub(crate) mod session_pending;
mod session_side_metadata;
pub(crate) mod skill_action_jobs;
mod slide_edits;
mod smart_home_bridge;
mod smart_home_panel;
pub mod snapshot_sharing;
pub(crate) mod solo_auth;
pub mod storage_accounting;
pub mod team_auth;
pub mod team_revocation;
pub mod team_scope;
pub mod team_spend;
mod ui_protocol_lifecycle_emitters;
mod ui_protocol_progress_mirror;
pub(crate) mod workspace_protocol;
pub mod workspace_registry;
// Relocated to crate::ui_stores (Phase 3 of goal-in-chat) so `octos chat
// --peers` can share the SAME process-global pending-prompt registry the WS
// path uses without the `api` feature; re-exported here so api-internal paths
// keep working unchanged.
pub(crate) use crate::ui_stores::approvals as ui_protocol_approvals;
pub mod ui_protocol_transport;
// Relocated to crate::approvals_audit (Phase 4, ROBRIX-PHASE4 ADR) so the
// gateway approval path can write the same audit log without the `api`
// feature; re-exported here so api-internal paths keep working.
pub(crate) use crate::approvals_audit as ui_protocol_audit;
pub(crate) mod ledger_pending_prompts;
pub(crate) mod ui_protocol_ledger;
pub(crate) mod ui_protocol_progress;
mod ui_protocol_reasoning_effort;
pub(crate) use crate::ui_stores::sanitize as ui_protocol_sanitize;
pub(crate) use crate::ui_stores::scope as ui_protocol_scope;
mod ui_protocol_task_output;
pub mod usage;
pub mod user_admin;
pub(crate) use octos_ext_voice::voice_turn;
pub use octos_ext_voice::voices;
pub(crate) use octos_ext_voice::volcano_ws;
pub mod webhook_proxy;
pub mod ws_slash;

pub use events::EventBroadcaster;
pub use metrics::init_metrics;
pub use preview_tokens::{
    DEFAULT_PREVIEW_SWEEP_INTERVAL, IssueError as PreviewTokenIssueError, PreviewSweeperHandle,
    PreviewTokens, SharedPreviewTokens, SignedPreviewResponse,
};
pub use router::resolve_appui_allowed_origins;
pub use router::{DEFAULT_BASE_DOMAIN, build_router, cors_allowlist_for_base_domain};

/// Test-only re-exports for the build_output_dir validation suite.
/// Not part of the public API — used by
/// `crates/octos-cli/tests/build_output_dir_validation.rs` to assert
/// the handler-layer HTTP status mapping without spinning up the
/// full Axum router. Codex round-2 follow-up to issue #996.
#[doc(hidden)]
pub mod testing {
    pub use super::handlers::{SiteBuildError, preview_build_error_response};
}

// #995 follow-up round 3 — Integration tests in
// `crates/octos-cli/tests/x_profile_id_strip.rs` need to drive
// `handlers::session_messages` directly: the REST route
// `GET /api/sessions/{id}/messages` was retired in M12 Phase D-5, so
// there's no `build_router` path to hit the bypass shape codex flagged.
// The function (already `pub`) and its query params type are exposed
// here for that purpose, plus `AuthIdentity` so tests can construct
// non-admin and admin identities directly without booting a real auth
// middleware stack.
//
// Issue #999 — `session_files` and `session_workspace_contract` are
// exposed via the same harness for the same reason: the legacy REST
// routes `GET /api/sessions/{id}/files` and
// `GET /api/sessions/{id}/workspace-contract` were retired, so the
// only way to exercise the gateway-mode tenant-leak bypass shape end
// -to-end is to call the WS handlers directly.
#[doc(hidden)]
pub use handlers::{
    PaginationParams as TestSessionMessagesPaginationParams, session_files as test_session_files,
    session_messages as test_session_messages,
    session_workspace_contract as test_session_workspace_contract,
};
#[doc(hidden)]
pub use router::AuthIdentity as TestAuthIdentity;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

use crate::admin_audit_store::AdminAuditStore;
use crate::admin_token_store::AdminTokenStore;
use crate::content_catalog::ContentCatalogManager;
use crate::login_allowlist::LoginAllowlistStore;
use crate::otp::AuthManager;
use crate::process_manager::ProcessManager;
use crate::profiles::ProfileStore;
use crate::runtime::SessionRuntimeCache;
use crate::setup_state_store::SetupStateStore;
use crate::tenant::TenantStore;
use crate::user_store::UserStore;

/// Serializes skill filesystem mutation and runtime publication per profile.
///
/// Entries are removed when the final holder exits, so profiles that are no
/// longer mutated do not accumulate lock records for the life of the server.
pub struct ProfileSkillMutationLocks {
    entries: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl ProfileSkillMutationLocks {
    pub fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }

    pub async fn lock(self: &Arc<Self>, profile_id: &str) -> ProfileSkillMutationGuard {
        let lock = {
            let mut entries = self.entries.lock().unwrap();
            entries
                .entry(profile_id.to_owned())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        let guard = lock.clone().lock_owned().await;
        ProfileSkillMutationGuard {
            locks: Arc::clone(self),
            profile_id: profile_id.to_owned(),
            lock,
            guard: Some(guard),
        }
    }
}

impl Default for ProfileSkillMutationLocks {
    fn default() -> Self {
        Self::new()
    }
}

/// Owned async guard that prunes its profile lock once no waiter remains.
pub struct ProfileSkillMutationGuard {
    locks: Arc<ProfileSkillMutationLocks>,
    profile_id: String,
    lock: Arc<tokio::sync::Mutex<()>>,
    guard: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl Drop for ProfileSkillMutationGuard {
    fn drop(&mut self) {
        drop(self.guard.take());
        let mut entries = self.locks.entries.lock().unwrap();
        if Arc::strong_count(&self.lock) == 2
            && entries
                .get(&self.profile_id)
                .is_some_and(|entry| Arc::ptr_eq(entry, &self.lock))
        {
            entries.remove(&self.profile_id);
        }
    }
}

/// Cached mapping from frps `run_id` to the authenticated tenant ID.
///
/// Retained for diagnostics after Login verification. NewProxy authorization
/// revalidates the control session metadata token and never trusts this cache.
#[derive(Default)]
pub struct RunIdCache {
    entries: RwLock<HashMap<String, RunIdEntry>>,
}

struct RunIdEntry {
    tenant_id: String,
    expires_at: Instant,
}

impl RunIdCache {
    pub fn new() -> Self {
        Self {
            entries: RwLock::new(HashMap::new()),
        }
    }

    pub fn insert(&self, run_id: String, tenant_id: String, ttl: std::time::Duration) {
        let mut map = self.entries.write().unwrap();
        map.insert(
            run_id,
            RunIdEntry {
                tenant_id,
                expires_at: Instant::now() + ttl,
            },
        );
    }

    pub fn get_tenant(&self, run_id: &str) -> Option<String> {
        let map = self.entries.read().unwrap();
        map.get(run_id).and_then(|entry| {
            if Instant::now() < entry.expires_at {
                Some(entry.tenant_id.clone())
            } else {
                None
            }
        })
    }
}

pub(crate) const MAX_PERMISSION_PROFILE_SET_TASKS: usize = 64;

/// Bounded, application-owned permission commits. Once admitted, each worker
/// owns the complete write→anchor→invalidate operation even if its RPC caller
/// disconnects. Dropping the application aborts workers still in flight.
#[derive(Default)]
pub(crate) struct PermissionProfileSetTasks {
    tasks: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

impl PermissionProfileSetTasks {
    fn try_spawn<F, T>(&self, operation: F) -> Option<tokio::sync::oneshot::Receiver<T>>
    where
        F: std::future::Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        let mut tasks = self.tasks.lock().unwrap_or_else(|error| error.into_inner());
        tasks.retain(|task| !task.is_finished());
        if tasks.len() >= MAX_PERMISSION_PROFILE_SET_TASKS {
            return None;
        }
        let (result_tx, result_rx) = tokio::sync::oneshot::channel();
        tasks.push(tokio::spawn(async move {
            let result = operation.await;
            let _ = result_tx.send(result);
        }));
        Some(result_rx)
    }
}

impl Drop for PermissionProfileSetTasks {
    fn drop(&mut self) {
        for task in self
            .tasks
            .get_mut()
            .unwrap_or_else(|error| error.into_inner())
            .drain(..)
        {
            task.abort();
        }
    }
}

/// Opaque, per-application OUP persistence resources. Connections share them;
/// independent in-process applications do not.
#[derive(Default)]
pub struct UiProtocolRuntimeResources {
    pub(crate) workspace_teams: Arc<crate::peers::workspace_team::WorkspaceTeams>,
    pub shared_instance: std::sync::OnceLock<serde_json::Value>,
    pub shared_instance_token: std::sync::OnceLock<String>,
    ledger: std::sync::OnceLock<Arc<ui_protocol_ledger::UiProtocolLedger>>,
    commit_observer: std::sync::OnceLock<octos_bus::MessageCommitObserver>,
    pub(crate) permission_profile_set_tasks: PermissionProfileSetTasks,
    pub(crate) server_runtime: Arc<ui_protocol_transport::ServerRuntime>,
    pub(crate) snapshot_sharing: std::sync::OnceLock<Arc<snapshot_sharing::Sharing>>,
    background_runs: octos_store::background_runs::RunStores,
}

/// Shared application state for API handlers.
pub struct AppState {
    pub ui_protocol: UiProtocolRuntimeResources,
    /// Per-profile runtime registry owned by this `AppState`. Built at startup
    /// from `ProfileStore::list()` — one [`ProfileRuntime`] per enabled profile
    /// with an active primary LLM — and updated/invalidated atomically on both
    /// REST and WS profile mutations via [`Self::invalidate_profile_runtime`].
    ///
    /// An unregistered profile is a configuration bug (M11-F deleted
    /// the legacy server-wide `agent` fallback); handlers fail closed
    /// with 503 when a request routes to a missing profile.
    pub profiles: crate::runtime::ProfileRuntimeRegistry,
    /// TTL/LRU cache of per-session runtimes keyed by
    /// `(profile_id, session_key)`. Built once at startup;
    /// `/api/chat` and other dispatchers call `get_or_init` to
    /// materialize an `Arc<SessionRuntime>` per turn.
    pub session_cache: Arc<SessionRuntimeCache>,
    /// Per-profile guard for AppUI skill install/remove plus runtime reload.
    pub profile_skill_mutation_locks: Arc<ProfileSkillMutationLocks>,
    /// Process-wide [`octos_bus::SessionManager`] backed by
    /// `<data_dir>/sessions/`. Used by REST endpoints that browse and
    /// edit on-disk session history (`/api/sessions`, `/api/sessions/:id/messages`,
    /// `/api/sessions/:id/title`, …) and by the UI Protocol audit
    /// writer to resolve the canonical data_dir. `/api/chat` and the
    /// WS turn dispatcher route through the per-session
    /// `SessionRuntime.sessions` instead — the field stays here so
    /// the listing / metadata endpoints have a single shared handle.
    /// `None` in tests / setup-wizard deployments that haven't opened
    /// a SessionManager yet.
    pub sessions: Option<Arc<tokio::sync::Mutex<octos_bus::SessionManager>>>,
    /// Process-wide event broadcaster for harness/admin + swarm SSE
    /// surfaces. Chat traffic uses `/api/ui-protocol/ws` exclusively as
    /// of M9-α-5/α-6.
    pub broadcaster: Arc<EventBroadcaster>,
    /// UPCR-2026-R0181A057: the in-memory IM status registry `start_serve_im`
    /// feeds and `im/status/get` reads.
    pub im_status: ui_protocol_transport::im_status::ImStatusRegistry,
    /// Server start time.
    pub started_at: chrono::DateTime<chrono::Utc>,
    /// Bootstrap admin auth token from config/env (used only until the
    /// hashed admin-token file is created via dashboard rotation).
    pub auth_token: Option<String>,
    /// Hashed admin token store at `{data_dir}/admin_token.json`.
    /// When present, authoritative for admin auth — the bootstrap token is
    /// ignored until the file is cleared via `octos admin reset-token`.
    pub admin_token_store: Arc<AdminTokenStore>,
    /// Setup-wizard state store at `{data_dir}/setup_state.json`.
    /// Tracks wizard completion, skip status, and last step reached so the
    /// dashboard can gate and resume the first-run flow.
    pub setup_state_store: Arc<SetupStateStore>,
    /// Prometheus metrics handle.
    pub metrics_handle: Option<metrics_exporter_prometheus::PrometheusHandle>,
    /// Profile store for admin dashboard.
    pub profile_store: Option<Arc<ProfileStore>>,
    /// Process manager for gateway lifecycle.
    pub process_manager: Option<Arc<ProcessManager>>,
    /// User store for multi-user management.
    pub user_store: Option<Arc<UserStore>>,
    /// Allowlist for pre-authorized email-based signup.
    pub allowlist_store: Option<Arc<LoginAllowlistStore>>,
    /// Persistent audit log for state-changing admin actions.
    pub admin_audit_store: Option<Arc<AdminAuditStore>>,
    pub storage_cleanup_plans: std::sync::Mutex<storage_accounting::StorageCleanupPlans>,
    /// Auth manager for email OTP and sessions.
    pub auth_manager: Option<Arc<AuthManager>>,
    /// Shared HTTP client for webhook proxying.
    pub http_client: reqwest::Client,
    /// Path to the global config.json file (for admin bot config editing).
    pub config_path: Option<PathBuf>,
    /// Monitor watchdog flag (shared with Monitor task).
    pub watchdog_enabled: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// Monitor alerts flag (shared with Monitor task).
    pub alerts_enabled: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// Persistent sysinfo instance for accurate CPU metrics across polls.
    pub sysinfo: tokio::sync::Mutex<sysinfo::System>,
    /// Tenant store for tunnel management.
    pub tenant_store: Option<Arc<TenantStore>>,
    /// Cache of frps run_id → tenant_id from Login verification.
    pub run_id_cache: Arc<RunIdCache>,
    /// Tunnel domain (e.g. "octos-cloud.org").
    pub tunnel_domain: Option<String>,
    /// Public-facing base domain each mini serves profiles under
    /// (e.g. `"crew.ominix.io"`, `"bot.ominix.io"`, `"ocean.ominix.io"`).
    /// `None` is treated as `"crew.ominix.io"` by callers for backward
    /// compatibility. See `crate::config::Config::base_domain` for the
    /// config / env-var wiring.
    pub base_domain: Option<String>,
    /// Startup-normalized exact origins from `appui.allowed_origins` (or its
    /// non-empty environment override), plus loopback origins for the active
    /// serve port. CORS and both browser WebSocket gates consume this same
    /// list; authentication and work-secret validation remain separate.
    pub appui_allowed_origins: Vec<String>,
    /// frps server address for tunnel config generation.
    pub frps_server: Option<String>,
    /// frps control port.
    pub frps_port: Option<u16>,
    /// Deployment mode (local, tenant, or cloud).
    pub deployment_mode: crate::config::DeploymentMode,
    /// Web origin for legacy administration bookmarks on the Core listener.
    pub admin_web_origin: Option<String>,
    /// One-time pairing state (WEB-PAIRING-CONTRACT-5100): the single
    /// per-process pairing code, the API token it can be exchanged for, and
    /// the loopback origin to hand back. `Some` only for an HTTP `octos
    /// serve`; `None` in tests, stdio serves and embedded transports, where
    /// `/pair/info` and `/pair/claim` answer 404 ("pairing not supported")
    /// and the client falls back to the manual origin+token form.
    pub pairing: Option<Arc<pairing::PairingState>>,
    /// Opt-in for the no-password "solo" REST login (`/api/auth/solo*`).
    /// OFF by default; set by `octos serve --solo` / `OCTOS_SOLO_LOGIN=1`.
    ///
    /// SECURITY: `deployment_mode == Local` is NOT sufficient to enable solo
    /// login. A hosted fleet daemon runs Local mode behind a Caddy reverse
    /// proxy, so every request reaches the daemon over loopback and would
    /// otherwise pass the loopback guard. This explicit opt-in (which fleet
    /// configs never set) is the primary defence; the handlers additionally
    /// reject any request carrying proxy-forwarding headers.
    pub solo_login_enabled: bool,
    /// Opt-in deployment team workspace runtime (`OCTOS_TEAM_WORKSPACES=1`, disabled in solo mode).
    pub team_workspaces: Option<Arc<team_auth::TeamRuntime>>,
    /// `octos serve --host-managed`: the embedding host's two credentials,
    /// the loopback `Host` allowlist and the host-enabled pairing code. `None`
    /// on every other server. See [`host_managed`].
    pub host_managed: Option<Arc<host_managed::HostManaged>>,
    /// The HTTP serve's stop switch — the same `watch` channel the SIGINT /
    /// SIGTERM watcher flips, so the `server/shutdown` UI Protocol method ends
    /// the process through exactly the path Ctrl+C takes: stop accepting,
    /// drain, stop every gateway child. `None` everywhere but HTTP `serve`: a
    /// `--stdio` server is owned by the client that spawned it, and tests and
    /// the gateway build no serve loop to stop.
    pub serve_shutdown: Option<Arc<tokio::sync::watch::Sender<bool>>>,
    /// `--danger-full-access`: sessions with NO explicit `/permissions`
    /// selection default to the dangerous full-access profile (sandbox off,
    /// network allowed, approvals never) instead of the gated
    /// workspace-write default — octos' analogue of Claude Code's
    /// `--dangerously-skip-permissions`. Solo-gated at serve startup (the
    /// same keystone that gates selecting the profile from the menu); an
    /// explicit per-session `/permissions` choice always overrides it.
    pub dangerous_default_permissions: bool,
    /// `--no-network` opt-OUT of the network-on default. By default a fresh
    /// solo/Local session with NO explicit `/permissions` selection resolves to
    /// Workspace-Write **with network ALLOWED** (filesystem still sandboxed) so
    /// the common dev workflow — `npm install`, git, fetch — works out of the
    /// box. Setting this (via `--no-network` / `OCTOS_NO_NETWORK=1`) reverts the
    /// default to Workspace-Write with network DENIED. Cloud/tenant deployments
    /// are unaffected (they always default to network-denied). An explicit
    /// per-session `/permissions` choice always overrides either default.
    pub default_network_denied: bool,
    /// `--llm-compaction`: AppUI context compaction asks an LLM for a
    /// higher-quality handoff summary (a real model call — slower, seconds)
    /// instead of the instant deterministic heuristic. Always falls back to the
    /// heuristic on any error/timeout/unsupported-runtime, so it can never
    /// break a turn. Default off.
    pub llm_compaction: bool,
    /// Resolved HOST-level memory policy (top-level config). Threaded into
    /// lazily-bootstrapped profile runtimes so a host opt-out of memory
    /// refresh (DEFAULT-ON) also binds profiles created after startup.
    pub host_memory: Option<crate::config::MemoryConfig>,
    /// Deployment-owned stdio MCP commands that profiles may reference by id.
    pub mcp_stdio_allowlist: Vec<crate::config::McpStdioAllowlistEntry>,
    /// Whether the admin shell endpoint is enabled (default: false).
    pub allow_admin_shell: bool,
    /// Content catalog manager for per-profile file indexing.
    pub content_catalog_mgr: Option<Arc<ContentCatalogManager>>,
    /// Optional path to the JSONL harness-event sink. When `Some`,
    /// typed harness events (e.g. `SwarmReviewDecision`) are appended
    /// to the file in addition to being broadcast live to harness
    /// SSE subscribers. When `None`, events are broadcast-only — so a
    /// decision made while no subscriber is connected is lost. Wired
    /// by `octos serve` from the `OCTOS_HARNESS_EVENT_SINK` env var.
    pub harness_event_sink_path: Option<String>,
    /// PRIMARY-RUNTIME-ONLY mirror of its credential pool (M6.5, F-005).
    /// This is NOT a global/default pool and must never be attached to another
    /// profile's router: each `ProfileRuntime` owns the pool built from its own
    /// config and data dir, and that router is the actual routing consumer.
    /// `None` means the primary itself is unconfigured, not that other profiles
    /// should inherit or fall back to any pool (T-0553).
    pub credential_pool: Option<Arc<octos_llm::PersistentCredentialPool>>,
    /// PRIMARY-RUNTIME-ONLY mirror of its content classifier (M6.6, F-005).
    /// As with the pool, per-profile routers use their own runtime fields;
    /// this handle is not a cross-profile routing fallback.
    pub content_classifier: Option<Arc<octos_llm::ContentClassifier>>,
    /// M7.9 / W2: shared session-task supervisor lookup. Used by the
    /// `POST /api/tasks/{task_id}/cancel` and
    /// `POST /api/tasks/{task_id}/restart-from-node` endpoints to
    /// forward to the matching `TaskSupervisor`. `None` keeps the
    /// pre-W2 behaviour — both endpoints return `503 Service
    /// Unavailable` so they fail closed instead of pretending a task
    /// was cancelled.
    pub task_query_store: Option<crate::session_actor::SessionTaskQueryStore>,
    /// Operator-configured default session cwd (`config.appui.default_session_cwd`).
    /// Mirrored into `AppState` so the per-session tool registry can tell
    /// the difference between "operator approved this directory as the
    /// session cwd" (Tier-2: respect it for plugin work_dirs too) and the
    /// boot-time `with_builtins_and_sandbox(serve_cwd)` fallback (Tier-3:
    /// route plugin output to `<data_dir>/skill-output` instead, since the
    /// serve cwd under launchd is `~`, outside the profile root, and
    /// `/api/files` would 403 anything written there).
    pub appui_default_session_cwd: Option<PathBuf>,
    /// Operator-approved roots for UPCR-2026-060 Workspace registration.
    /// Seeded from the actual `serve --cwd` plus explicit configuration;
    /// never implicitly widened to the whole home directory or `/`.
    pub workspace_allowed_roots: Vec<PathBuf>,
    /// In-memory signed-preview token cache (issue #1001 follow-up).
    ///
    /// The SPA mints a token via `POST /api/my/preview/sign` and serves
    /// the iframe at `GET /api/preview-signed/{token}/{*path}` — that
    /// public route consumes the token as its auth credential, so the
    /// iframe can drop the missing `Authorization: Bearer ...` header
    /// that the post-PR-#1001 `/api/preview/...` route requires.
    ///
    /// Cache is process-local (no disk persistence) so a daemon restart
    /// invalidates every outstanding grant. See
    /// [`crate::api::preview_tokens`] for full design rationale.
    pub preview_tokens: SharedPreviewTokens,
    /// Persistent session-ingress grant store for external CLI agents.
    ///
    /// `octos auth issue-work-secret` writes short-lived grants here and
    /// `/v1/session_ingress/ws/{session_id}` revalidates the token on
    /// every frame, so revocation applies to already-open sockets without
    /// requiring a daemon restart.
    pub work_secret_store: Arc<octos_agent::bridge::work_secret::WorkSecretGrantStore>,
    /// Owning handle to the background sweeper task spawned for
    /// `preview_tokens` (issue #1009). Storing it here ties the
    /// task's lifetime to `AppState`: when the last `Arc<AppState>` is
    /// dropped (clean shutdown OR any abnormal exit path), the inner
    /// `PreviewSweeperHandle::drop` aborts the task instead of leaking
    /// it. `None` in tests and code paths that don't spawn the
    /// sweeper.
    pub preview_sweeper: Option<PreviewSweeperHandle>,
}

impl AppState {
    /// Empty `AppState` for unit and integration tests — every
    /// store/service is `None`.
    ///
    /// Override individual fields with struct-update syntax:
    ///
    /// ```ignore
    /// let state = AppState {
    ///     profile_store: Some(profile_store),
    ///     ..AppState::empty_for_tests()
    /// };
    /// ```
    pub fn empty_for_tests() -> Self {
        let tmp =
            std::env::temp_dir().join(format!("octos-test-admin-token-{}", uuid::Uuid::new_v4()));
        // Do NOT create the directory eagerly: it used to leak one empty
        // dir per call into /tmp. Every store fed by this path
        // (AdminTokenStore, SetupStateStore, WorkSecretGrantStore) tolerates
        // a missing dir on read and `create_dir_all`s the parent on write,
        // so the dir only appears if a test actually persists something.
        Self::without_services(&tmp)
    }

    /// Return the per-`AppState` OUP [`ui_protocol_transport::ServerRuntime`]
    /// owning active turns, session workspaces/open-profile bindings, context
    /// registries, contracts, and admission locks.
    #[inline]
    pub fn server_runtime(&self) -> &Arc<ui_protocol_transport::ServerRuntime> {
        &self.ui_protocol.server_runtime
    }

    /// Invalidate cached session and profile runtimes for `profile_id` across
    /// both REST and WS mutation paths. Bumps the per-profile and global
    /// generations under the profile's bootstrap lock so concurrent cold
    /// bootstraps cannot re-insert a pre-mutation runtime.
    pub async fn invalidate_profile_runtime(
        &self,
        profile_id: &str,
        permanently_deleted: bool,
    ) -> u64 {
        self.session_cache.invalidate_profile(profile_id).await;
        let bootstrap_lock = self.profiles.bootstrap_lock(profile_id);
        let _guard = bootstrap_lock.lock().await;
        let generation = self.profiles.invalidate(profile_id);
        crate::autonomy::agent_orchestrator::default_agent_orchestrator()
            .unregister_fleet_pool(profile_id);
        if permanently_deleted {
            self.profiles.drop_retired(profile_id);
        }
        // Cover any session initialized while we waited for the bootstrap lock.
        self.session_cache.invalidate_profile(profile_id).await;
        generation
    }

    /// State for an embedded local OUP transport. No HTTP listener, account
    /// services, login routes or gateway processes are started. Callers must
    /// install a profile runtime before accepting session/open.
    pub(crate) fn without_services(data_dir: &std::path::Path) -> Self {
        Self {
            ui_protocol: UiProtocolRuntimeResources::default(),
            profiles: crate::runtime::ProfileRuntimeRegistry::new(),
            session_cache: Arc::new(SessionRuntimeCache::new(
                64,
                std::time::Duration::from_secs(1800),
            )),
            profile_skill_mutation_locks: Arc::new(ProfileSkillMutationLocks::new()),
            sessions: None,
            broadcaster: Arc::new(EventBroadcaster::new(16)),
            im_status: ui_protocol_transport::im_status::ImStatusRegistry::default(),
            started_at: chrono::Utc::now(),
            auth_token: None,
            admin_token_store: Arc::new(AdminTokenStore::new(data_dir)),
            setup_state_store: Arc::new(SetupStateStore::new(data_dir)),
            metrics_handle: None,
            profile_store: None,
            process_manager: None,
            user_store: None,
            allowlist_store: None,
            admin_audit_store: None,
            storage_cleanup_plans: std::sync::Mutex::new(
                storage_accounting::StorageCleanupPlans::new(),
            ),
            auth_manager: None,
            http_client: reqwest::Client::new(),
            config_path: None,
            watchdog_enabled: None,
            alerts_enabled: None,
            sysinfo: tokio::sync::Mutex::new(crate::sysinfo_budget::new_metrics_system()),
            tenant_store: None,
            run_id_cache: Arc::new(RunIdCache::new()),
            tunnel_domain: None,
            base_domain: None,
            appui_allowed_origins: Vec::new(),
            frps_server: None,
            frps_port: None,
            deployment_mode: crate::config::DeploymentMode::Local,
            admin_web_origin: None,
            pairing: None,
            solo_login_enabled: false,
            team_workspaces: None,
            host_managed: None,
            serve_shutdown: None,
            dangerous_default_permissions: false,
            default_network_denied: false,
            llm_compaction: false,
            host_memory: None,
            mcp_stdio_allowlist: Vec::new(),
            allow_admin_shell: false,
            content_catalog_mgr: None,
            harness_event_sink_path: None,
            credential_pool: None,
            content_classifier: None,
            task_query_store: None,
            appui_default_session_cwd: None,
            workspace_allowed_roots: Vec::new(),
            preview_tokens: Arc::new(PreviewTokens::new()),
            work_secret_store: Arc::new(
                octos_agent::bridge::work_secret::WorkSecretGrantStore::new(data_dir),
            ),
            // Tests don't spawn the sweeper. Tests that exercise the
            // sweeper either drive `sweep_expired_all` directly or
            // build their own `PreviewSweeperHandle::spawn(...)`.
            preview_sweeper: None,
        }
    }
}

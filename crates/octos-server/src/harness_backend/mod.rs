//! Real [`TurnBackend`] backed by `octos-harness` and `octos-llm`.
//!
//! Keeps one `octos_harness::Session` per active session ID, forwards streaming text/reasoning/tool
//! events to `octos-server`'s OUP event channel, bridges interactive tool approvals via
//! `ApprovalSink`, and mounts enabled MCP connectors from `TurnRequest`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use async_trait::async_trait;
use eyre::{Result, eyre};
use octos_harness::{
    Block as HarnessBlock, CancellationToken, McpManager, Session as HarnessSession, instructions,
    parse_effort, skill_read_roots,
};
use octos_llm::oasp::OaspProvider;
use octos_llm::{LlmProvider, Protocol};
use octos_ui_protocol::{
    ApprovalDecision, MediaAttachment, MessageRecord, PermissionProfile, ToolStatusItem,
};
use serde_json::Value;
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot};

use crate::backend::{SessionOaspState, TurnBackend, TurnEvent, TurnHandle, TurnRequest};

const MAX_CACHED_SESSIONS: usize = 128;
const MAX_INLINE_IMAGE_BYTES: u64 = 20 * 1024 * 1024;
const MAX_INLINE_IMAGES_PER_TURN: usize = 8;

struct CachedSession {
    session: Arc<AsyncMutex<SessionState>>,
    workspace_root: PathBuf,
    profile_id: Option<String>,
    last_used: u64,
}

fn workspaces_match(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

struct SessionState {
    harness: HarnessSession,
    strict_sources: Option<HashSet<String>>,
}

impl SessionState {
    /// Keep the provider's prefix when all previous strict sources are still
    /// in scope. Neither unrestricted turns nor removed passages may be
    /// replayed into a strict turn, even as tool results or compacted text.
    fn prepare_turn(
        &mut self,
        instructions: String,
        sources: Option<HashSet<String>>,
        history: &[MessageRecord],
    ) -> bool {
        let instructions_changed = self.harness.set_instructions(instructions);
        let reset = match (&self.strict_sources, &sources) {
            (None, None) => false,
            (Some(previous), Some(current)) => !previous.is_subset(current),
            _ => true,
        };
        if reset {
            let messages = if sources.is_some() {
                Vec::new()
            } else {
                convert_history(history)
            };
            self.harness.replace_history(messages);
        }
        self.strict_sources = sources;
        reset || instructions_changed
    }
}

pub(super) type PendingApprovalMap =
    Arc<StdMutex<HashMap<String, (String, oneshot::Sender<(ApprovalDecision, Option<String>)>)>>>;
pub(super) type PendingQuestionMap =
    Arc<StdMutex<HashMap<String, (String, oneshot::Sender<Value>)>>>;
pub(super) type SessionAllowedMap = Arc<StdMutex<HashMap<String, HashSet<String>>>>;
type SessionPool = Arc<StdMutex<HashMap<String, CachedSession>>>;
type ActiveCancelMap = Arc<StdMutex<HashMap<String, (String, CancellationToken)>>>;
type ProviderPool = Arc<StdMutex<HashMap<String, Kept>>>;
pub(super) type OaspStateMap = Arc<StdMutex<HashMap<String, SessionOaspState>>>;
/// Where a provider's failover warnings go: the events of the turn it is serving.
pub(super) type Warnings = Arc<StdMutex<Option<mpsc::WeakUnboundedSender<TurnEvent>>>>;

#[derive(Clone, Default)]
pub(super) struct LatestOaspTelemetry {
    pub(super) server_ctx_id: Option<String>,
    pub(super) restored_boundary_id: Option<String>,
    pub(super) restored_prefix_tokens: Option<u64>,
    pub(super) re_prefill_tokens: Option<u64>,
    pub(super) anchor_count: Option<usize>,
    pub(super) tok_per_s: Option<f64>,
}

/// All the provider of one route is made from.
#[derive(Clone, PartialEq)]
pub(super) struct Route {
    pub(super) label: String,
    pub(super) protocol: Protocol,
    pub(super) base_url: String,
    pub(super) api_key: Option<String>,
    pub(super) model: String,
}

/// The provider a session keeps from turn to turn, so that what a provider
/// holds between requests (a connection, a context on the server) is still
/// there for the next turn. A turn whose routes are not the ones it was
/// made from gets a new one.
struct Kept {
    primary: Route,
    backups: Vec<Route>,
    provider: Arc<dyn LlmProvider>,
    oasp: Option<Arc<OaspProvider>>,
    warnings: Warnings,
}

struct PeerRuntimeSlot {
    store: Arc<octos_store::Store>,
    hub: Arc<crate::hub::SessionHub>,
    peers: std::sync::Weak<crate::peers::PeerManager>,
}

/// Production [`TurnBackend`] driving `octos-harness`.
pub struct HarnessTurnBackend {
    sessions: SessionPool,
    providers: ProviderPool,
    oasp_states: OaspStateMap,
    session_tick: AtomicU64,
    max_cached_sessions: usize,
    active_cancels: ActiveCancelMap,
    pending_approvals: PendingApprovalMap,
    pending_questions: PendingQuestionMap,
    session_allowed_tools: SessionAllowedMap,
    data_dir: Option<PathBuf>,
    store: Option<Arc<octos_store::Store>>,
    memory: Option<Arc<crate::memory::MemoryManager>>,
    peer_runtime: Arc<StdMutex<Option<PeerRuntimeSlot>>>,
    app_state: Arc<StdMutex<Option<std::sync::Weak<crate::AppState>>>>,
    provider_override: Option<Arc<dyn LlmProvider>>,
    allow_full_permission: bool,
    allow_private_mcp_urls: bool,
}

impl Default for HarnessTurnBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl HarnessTurnBackend {
    pub fn new() -> Self {
        Self {
            sessions: Arc::new(StdMutex::new(HashMap::new())),
            providers: Arc::new(StdMutex::new(HashMap::new())),
            oasp_states: Arc::new(StdMutex::new(HashMap::new())),
            session_tick: AtomicU64::new(1),
            max_cached_sessions: MAX_CACHED_SESSIONS,
            active_cancels: Arc::new(StdMutex::new(HashMap::new())),
            pending_approvals: Arc::new(StdMutex::new(HashMap::new())),
            pending_questions: Arc::new(StdMutex::new(HashMap::new())),
            session_allowed_tools: Arc::new(StdMutex::new(HashMap::new())),
            data_dir: None,
            store: None,
            memory: None,
            peer_runtime: Arc::new(StdMutex::new(None)),
            app_state: Arc::new(StdMutex::new(None)),
            provider_override: None,
            allow_full_permission: false,
            allow_private_mcp_urls: false,
        }
    }

    #[cfg(test)]
    fn with_max_cached_sessions(mut self, max: usize) -> Self {
        self.max_cached_sessions = max.max(1);
        self
    }

    fn next_session_tick(&self) -> u64 {
        self.session_tick.fetch_add(1, Ordering::Relaxed)
    }

    /// Configure the global data directory so `<data_dir>/memory/` and skills are loaded.
    pub fn with_data_dir(mut self, data_dir: PathBuf) -> Self {
        if self.memory.is_none() {
            self.memory = Some(crate::memory::new_shared_memory_manager(data_dir.clone()));
        }
        self.data_dir = Some(data_dir);
        self
    }

    /// Attach persistent store for notebook source retrieval (`notebook.v1`).
    pub fn with_store(mut self, store: Arc<octos_store::Store>) -> Self {
        self.store = Some(store);
        self
    }

    /// Share an existing [`crate::memory::MemoryManager`] with `AppState` so active
    /// agent turns and OUP `memory/*` RPCs use the same open `RecallStore` handle.
    pub fn with_memory_manager(mut self, memory: Arc<crate::memory::MemoryManager>) -> Self {
        self.memory = Some(memory);
        self
    }

    /// Control whether `PermissionProfile::Full` (unsandboxed, no-approval) turns are allowed.
    pub fn with_allow_full_permission(mut self, allow: bool) -> Self {
        self.allow_full_permission = allow;
        self
    }

    /// Control whether HTTP MCP connectors may target loopback/private/link-local IP addresses.
    pub fn with_allow_private_mcp_urls(mut self, allow: bool) -> Self {
        self.allow_private_mcp_urls = allow;
        self
    }

    /// Construct a backend pinned to a caller-supplied [`LlmProvider`] (useful for tests or embedded hosts).
    pub fn with_provider(provider: Arc<dyn LlmProvider>) -> Self {
        Self {
            provider_override: Some(provider),
            ..Self::new()
        }
    }

    /// Drop any cached `HarnessSession` and provider for `session_id` so the next turn reloads
    /// fresh history from persistent storage (used after rollback or manual message append).
    pub async fn reset_session(&self, session_id: &str) {
        self.providers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
        self.session_allowed_tools
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
        let session_arc = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id)
            .map(|entry| entry.session);
        if let Some(arc) = session_arc
            && let Ok(session) =
                tokio::time::timeout(std::time::Duration::from_secs(3), arc.lock()).await
        {
            session.harness.stop_all_commands_and_wait().await;
        }
    }

    #[cfg(test)]
    fn get_or_open_session(
        &self,
        session_id: &str,
        workspace_root: &str,
        history: &[MessageRecord],
    ) -> Result<Arc<AsyncMutex<SessionState>>> {
        self.get_or_open_session_for_profile(session_id, workspace_root, history, None)
    }

    fn get_or_open_session_for_profile(
        &self,
        session_id: &str,
        workspace_root: &str,
        history: &[MessageRecord],
        profile_id: Option<&str>,
    ) -> Result<Arc<AsyncMutex<SessionState>>> {
        let mut evicted = Vec::new();
        let ws = PathBuf::from(workspace_root);
        let arc = {
            let mut pool = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = pool.get_mut(session_id) {
                if workspaces_match(&existing.workspace_root, &ws) {
                    existing.last_used = self.next_session_tick();
                    return Ok(existing.session.clone());
                }
                if let Some(stale) = pool.remove(session_id) {
                    evicted.push((session_id.to_string(), stale.session));
                }
            }
            let converted = convert_history(history);
            let session = HarnessSession::new(&ws)?
                .with_read_roots(skill_read_roots(&ws, self.data_dir.as_deref()))
                .with_history(converted);
            let arc = Arc::new(AsyncMutex::new(SessionState {
                harness: session,
                strict_sources: None,
            }));
            let active = self
                .active_cancels
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            while pool.len() >= self.max_cached_sessions {
                let Some(oldest_id) = pool
                    .iter()
                    .filter(|(sid, _)| !active.contains_key(sid.as_str()))
                    .min_by_key(|(_, entry)| entry.last_used)
                    .map(|(sid, _)| sid.clone())
                else {
                    break;
                };
                if let Some(removed) = pool.remove(&oldest_id) {
                    evicted.push((oldest_id, removed.session));
                }
            }
            drop(active);
            pool.insert(
                session_id.to_string(),
                CachedSession {
                    session: arc.clone(),
                    workspace_root: ws,
                    profile_id: profile_id.map(str::to_owned),
                    last_used: self.next_session_tick(),
                },
            );
            arc
        };
        if !evicted.is_empty() {
            let mut providers = self.providers.lock().unwrap_or_else(|e| e.into_inner());
            let mut allowed = self
                .session_allowed_tools
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for (evicted_id, evicted_session) in evicted {
                providers.remove(&evicted_id);
                allowed.remove(&evicted_id);
                if let Ok(rt) = tokio::runtime::Handle::try_current() {
                    rt.spawn(async move {
                        if let Ok(s) = tokio::time::timeout(
                            std::time::Duration::from_secs(3),
                            evicted_session.lock(),
                        )
                        .await
                        {
                            s.harness.stop_all_commands_and_wait().await;
                        }
                    });
                }
            }
        }
        Ok(arc)
    }

    /// The provider of this turn and where its failover warnings go.
    async fn resolve_provider(&self, req: &TurnRequest) -> Result<ResolvedProvider> {
        if let Some(ref p) = self.provider_override {
            return Ok(ResolvedProvider {
                provider: p.clone(),
                warnings: None,
            });
        }
        let primary = resolve_route(req.llm_route.as_ref(), req.model.as_deref())?;
        let resolved_model = catalog_model_id(&primary.base_url, &primary.model).into_owned();
        let _ = &resolved_model;
        let backups: Vec<Route> = req
            .fallback_routes
            .iter()
            .filter_map(|route| match resolve_route(Some(route), None) {
                Ok(route) => Some(route),
                Err(err) => {
                    tracing::debug!(route = %route.config.label, %err, "skipping incomplete fallback route");
                    None
                }
            })
            .collect();
        {
            let pool = self.providers.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(kept) = pool
                .get(&req.session_id)
                .filter(|kept| kept.primary == primary && kept.backups == backups)
            {
                return Ok(ResolvedProvider {
                    provider: kept.provider.clone(),
                    warnings: Some(kept.warnings.clone()),
                });
            }
        }
        let warnings = Warnings::default();
        let (provider, oasp) = build_provider(
            &primary,
            &backups,
            warnings.clone(),
            self.allow_private_mcp_urls,
        )
        .await?;
        // The retained provider returned above already owns its cache. A new
        // route must not inherit the old connection's context or checkpoints.
        {
            let mut states = self.oasp_states.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(provider) = oasp.as_ref() {
                let label = req
                    .llm_route
                    .as_ref()
                    .map(|route| route.config.label.clone());
                states.insert(
                    req.session_id.clone(),
                    SessionOaspState::new(provider.clone(), label),
                );
            } else {
                states.remove(&req.session_id);
            }
        }
        let kept = Kept {
            primary,
            backups,
            provider: provider.clone(),
            oasp,
            warnings: warnings.clone(),
        };
        self.providers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(req.session_id.clone(), kept);
        Ok(ResolvedProvider {
            provider,
            warnings: Some(warnings),
        })
    }
}

struct ResolvedProvider {
    provider: Arc<dyn LlmProvider>,
    warnings: Option<Warnings>,
}

mod hook;
mod routes;

pub use hook::convert_history;
use hook::{HarnessHook, connect_mcp_connectors};
use routes::{build_provider, build_subagent_model_resolver, resolve_route, turn_config};
pub(crate) use routes::{
    build_provider_for_route, generate_branch_summary, generate_followup_suggestion,
    generate_session_title,
};
pub use routes::{
    catalog_model_id, is_dedicated_env_provider, is_provider_default_url, parse_protocol,
};

#[async_trait]
impl TurnBackend for HarnessTurnBackend {
    fn supports_steering(&self) -> bool {
        true
    }

    async fn start_turn(
        &self,
        req: TurnRequest,
        events: mpsc::Sender<TurnEvent>,
    ) -> Result<TurnHandle> {
        let handle = TurnHandle::new(req.turn_id.clone());
        self.start_turn_with_handle(req, events, handle).await
    }

    async fn start_turn_with_handle(
        &self,
        req: TurnRequest,
        events: mpsc::Sender<TurnEvent>,
        handle: TurnHandle,
    ) -> Result<TurnHandle> {
        if req.permission_profile == PermissionProfile::Full
            && !self.allow_full_permission
            && !req.actor_is_admin
        {
            eyre::bail!("full permission profile requires solo mode or admin authority");
        }
        // Reuse the TurnHandle's CancellationToken directly instead of spawning a
        // watcher task that would park forever on normal turn completion.
        let cancel = handle.cancel_token();

        // Bridge unbounded hook sender into the bounded OUP TurnEvent channel.
        let (raw_tx, mut raw_rx) = mpsc::unbounded_channel::<TurnEvent>();
        let forwarder = tokio::spawn(async move {
            while let Some(ev) = raw_rx.recv().await {
                if events.send(ev).await.is_err() {
                    break;
                }
            }
        });

        let provider_res = self.resolve_provider(&req).await;
        let strict = crate::notebook::is_strict_notebook_turn(&req);
        let session_res = self.get_or_open_session_for_profile(
            &req.session_id,
            &req.workspace_root,
            if strict { &[] } else { &req.history },
            req.actor_user_id.as_deref(),
        );
        let memory_manager = self.memory.clone();
        let pending_approvals = self.pending_approvals.clone();
        let pending_questions = self.pending_questions.clone();
        let session_allowed_tools = self.session_allowed_tools.clone();
        if req.allow_saved_approval_scopes && !req.approval_scopes.is_empty() {
            let mut allowed = session_allowed_tools
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let entry = allowed.entry(req.session_id.clone()).or_default();
            for scope in &req.approval_scopes {
                let trimmed = scope.trim();
                if !trimmed.is_empty() {
                    entry.insert(trimmed.to_string());
                }
            }
        }
        let active_cancels = self.active_cancels.clone();
        let oasp_states = self.oasp_states.clone();
        let allow_private_mcp_urls = self.allow_private_mcp_urls;
        let data_dir = self.data_dir.clone();
        let store = self.store.clone();
        let peer_runtime = self.peer_runtime.clone();
        let app_state_weak = self
            .app_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        active_cancels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                req.session_id.clone(),
                (req.turn_id.clone(), cancel.clone()),
            );

        // The session slot is reserved before admission. Open it for input
        // only once this backend owns the turn and will emit its terminal.
        let input = handle.input.clone();
        let tool_allowlist = handle.tool_allowlist.clone();
        input.get_or_init(Default::default);
        tokio::spawn(async move {
            let _ = raw_tx.send(TurnEvent::Started);

            let prepare = async {
                let resolved = provider_res?;
                let session =
                    session_res.map_err(|err| eyre!("failed to open workspace session: {err}"))?;
                let config = turn_config(
                    resolved.provider.as_ref(),
                    req.model.as_deref(),
                    parse_effort(req.effort.as_deref()),
                )
                .await;
                Ok::<_, eyre::Report>((resolved, session, config))
            };
            let prepared = tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(eyre!("[cancelled] turn cancelled")),
                result = prepare => result,
            };
            let (ResolvedProvider { provider, warnings }, session_arc, mut config) = match prepared
            {
                Ok(ready) => ready,
                Err(err) => {
                    clear_active_cancel(&active_cancels, &req.session_id, &req.turn_id);
                    let _ = raw_tx.send(TurnEvent::Error {
                        message: err.to_string(),
                        tool_calls: Vec::new(),
                        usage: None,
                    });
                    drop(raw_tx);
                    let _ = forwarder.await;
                    return;
                }
            };
            match req.permission_profile {
                PermissionProfile::ReadOnly => {
                    config.sandbox = true;
                    config.require_approval = false;
                    config.max_read_only_calls = Some(12);
                    config.system_prompt.push_str(
                        "\n\nPermission mode: READ-ONLY. Writing files, running shell commands, and executing write workflows (such as saving reports or generating PPTX decks) are disabled in this session. Do not keep running iterative web or file searches to work around the write restriction: if the user asked for a saved report, PPTX, or file edit, state clearly that write permission is disabled and answer concisely in chat from minimal inspection.",
                    );
                    config.tools = Some(vec![
                        "read_file".into(),
                        "search".into(),
                        "web_fetch".into(),
                        "web_search".into(),
                        "run_code".into(),
                        "update_plan".into(),
                        "board_read".into(),
                        "board_task_list".into(),
                        "memory_search".into(),
                        "memory_load".into(),
                    ]);
                }
                PermissionProfile::Sandbox => {
                    config.sandbox = true;
                    config.require_approval = true;
                }
                PermissionProfile::Full => {
                    config.sandbox = false;
                    config.require_approval = false;
                }
            }
            if !req.allow_web_tools {
                config
                    .disabled_tools
                    .extend(["web_search".to_string(), "web_fetch".to_string()]);
            }

            let ws_path = PathBuf::from(&req.workspace_root);
            if let Some(container_cfg) = config.container_sandbox.take() {
                let tenant = req
                    .actor_user_id
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "solo".to_string());
                config.container_sandbox =
                    Some(container_cfg.with_tenant_session(tenant, req.session_id.clone()));
            }
            config.exec_policy =
                octos_harness::ExecPolicyRules::load(&ws_path, data_dir.as_deref());
            let runtime_snapshot = peer_runtime
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .map(|slot| (slot.store.clone(), slot.hub.clone(), slot.peers.clone()));

            // Enforce host-owned peer & request-context binding policy fail-closed.
            let binding_policy = if let Some(ref st) = store {
                match crate::peers::resolve_session_binding(st, &req.session_id) {
                    Ok(policy) => policy,
                    Err(err) => {
                        clear_active_cancel(&active_cancels, &req.session_id, &req.turn_id);
                        let _ = raw_tx.send(TurnEvent::Error {
                            message: err,
                            tool_calls: Vec::new(),
                            usage: None,
                        });
                        drop(raw_tx);
                        let _ = forwarder.await;
                        return;
                    }
                }
            } else {
                None
            };

            // Enforce host-owned peer tool confinement (`generic_tools` allowlist + registered app tools).
            let host_tool_set = if !strict
                && let Some(pol) = binding_policy.as_ref()
                && pol.is_host_owned
                && let Some((rt_store, _, rt_peers_weak)) = runtime_snapshot.as_ref()
                && let Some(peers_mgr) = rt_peers_weak.upgrade()
            {
                let scope_key = format!("peer:{}", pol.peer_slug);
                peers_mgr
                    .host_tools
                    .load_tool_set(rt_store, &scope_key)
                    .map(|set| {
                        (
                            scope_key,
                            pol.peer_slug.clone(),
                            set,
                            peers_mgr.host_tools.clone(),
                        )
                    })
            } else {
                None
            };
            if let Some((_, _, ref tool_set, _)) = host_tool_set
                && let Some(ref generic) = tool_set.generic_tools
            {
                let mut narrowed: Vec<String> = match config.tools.as_deref() {
                    Some(existing) => generic
                        .iter()
                        .filter(|name| existing.iter().any(|e| e == *name))
                        .cloned()
                        .collect(),
                    None => generic.clone(),
                };
                for decl in &tool_set.tools {
                    if !narrowed.contains(&decl.model_name) {
                        narrowed.push(decl.model_name.clone());
                    }
                }
                config.tools = Some(narrowed);
            }

            let mcp = if strict {
                McpManager::default()
            } else {
                connect_mcp_connectors(
                    &req.mcp_connectors,
                    &ws_path,
                    &raw_tx,
                    allow_private_mcp_urls,
                )
                .await
            };
            if let Some(names) = tool_allowlist {
                let allowed = config.tools.as_deref();
                config.tools = Some(
                    names
                        .iter()
                        .filter(|name| allowed.is_none_or(|list| list.contains(name)))
                        .filter(|name| !name.starts_with("mcp__") || mcp.is_read_only(name))
                        .cloned()
                        .collect(),
                );
            }
            let subagent_resolver = build_subagent_model_resolver(
                provider.clone(),
                req.model.as_deref(),
                req.llm_route.as_ref(),
                &req.fallback_routes,
                allow_private_mcp_urls,
            )
            .await;
            let (mut agent, recorded_citations) =
                crate::notebook::build_turn_agent(store.as_ref(), &req, provider, config, mcp);
            agent = agent.with_subagent_model_resolver(subagent_resolver);
            if !strict && binding_policy.is_none() {
                let discovered = octos_harness::discover_extensions(&ws_path, data_dir.as_deref());
                if !discovered.is_empty() {
                    agent = agent.with_extensions(discovered);
                }
            }
            if !strict && let Some(ref mgr) = memory_manager {
                let profile_id = req
                    .actor_user_id
                    .as_deref()
                    .unwrap_or(crate::auth::SOLO_USER_ID);
                if let Ok(mem_handle) = mgr.handle_for_profile(profile_id) {
                    agent = agent.with_memory(mem_handle);
                }
            }

            // Wire Agent Blackboard, PeerTools, and HostRoutedTools when server runtime is attached.
            if !strict
                && let Some((rt_store, rt_hub, rt_peers_weak)) = runtime_snapshot.as_ref()
                && let Some(peers_mgr) = rt_peers_weak.upgrade()
            {
                let (board_id, actor) = match binding_policy.as_ref() {
                    Some(pol) => {
                        let b_id = rt_store
                            .get_peer(&pol.peer_slug)
                            .ok()
                            .flatten()
                            .map(|p| p.board_id)
                            .unwrap_or_else(|| req.session_id.clone());
                        (b_id, format!("peer:{}", pol.peer_slug))
                    }
                    None => (req.session_id.clone(), "main".to_string()),
                };
                let board = crate::board_bridge::board_handle_for_session(
                    rt_store.clone(),
                    rt_hub.clone(),
                    peers_mgr.backend().clone(),
                    Arc::downgrade(&peers_mgr),
                    board_id.clone(),
                    actor,
                );
                agent = agent.with_board(board);

                if binding_policy.is_none() {
                    let owner = req
                        .actor_user_id
                        .clone()
                        .unwrap_or_else(|| crate::auth::SOLO_USER_ID.to_string());
                    let team_workspace_id = rt_store
                        .get_session(&req.session_id)
                        .ok()
                        .flatten()
                        .and_then(|s| s.team_workspace_id);
                    agent = agent.with_tools(Arc::new(crate::peers::PeerTools {
                        manager: peers_mgr.clone(),
                        originator_session_id: req.session_id.clone(),
                        owner_user_id: owner.clone(),
                        profile_id: owner.clone(),
                        actor_is_admin: req.actor_is_admin,
                        workspace_root: ws_path.clone(),
                        team_workspace_id,
                        board_id,
                    }));
                    // Attach natural-language Goal / Cron scheduling tools ONLY to normal
                    // interactive and IM sessions (never autonomous Goal/Peer/Voice turns,
                    // verified by both `req.allow_goal_tools` and cross-profile `session_has_goal`).
                    if req.allow_goal_tools
                        && let Some(weak_state) = app_state_weak.as_ref()
                        && let Some(st) = weak_state.upgrade()
                    {
                        let is_goal_session =
                            st.store.session_has_goal(&req.session_id).unwrap_or(true);
                        if !is_goal_session {
                            agent = agent.with_tools(Arc::new(crate::goal_tools::GoalTools {
                                state: weak_state.clone(),
                                session_id: req.session_id.clone(),
                                actor_user_id: owner,
                                workspace_root: ws_path.clone(),
                                session_permission: req.permission_profile,
                            }));
                        }
                    }
                } else if let Some((scope_key, peer_slug, tool_set, router)) = host_tool_set {
                    agent = agent.with_tools(Arc::new(crate::peers::HostRoutedTools {
                        scope_key,
                        peer_slug,
                        session_id: req.session_id.clone(),
                        tool_set,
                        router,
                    }));
                }
            }

            let hook = HarnessHook {
                input,
                session_id: req.session_id.clone(),
                turn_id: req.turn_id.clone(),
                events: raw_tx.clone(),
                pending_approvals,
                pending_questions,
                session_allowed_tools,
                allow_saved_approval_scopes: req.allow_saved_approval_scopes,
                allow_user_questions: req.allow_user_questions,
                cancel: cancel.clone(),
                reply: StdMutex::default(),
                tool_calls: StdMutex::new(Vec::new()),
                recorded_citations,
                oasp_states,
                latest_oasp: StdMutex::new(LatestOaspTelemetry::default()),
            };

            let mut turn_input = crate::notebook::decorate_turn_input(store.as_ref(), &req);
            if !strict
                && let Some((_, expanded)) = octos_harness::try_expand_slash_command(
                    &turn_input,
                    &ws_path,
                    data_dir.as_deref(),
                )
            {
                turn_input = expanded;
            }
            if let Some(ref st) = store
                && let Ok(Some(branch_sum)) = st.take_pending_branch_summary(&req.session_id)
            {
                turn_input = format!(
                    "<abandoned-branch-summary>\n{branch_sum}\n</abandoned-branch-summary>\n\n{turn_input}"
                );
            }
            // Inject bounded read-only `<shared_history>` projection between separate peer/context lanes
            // (prompt-only, never merged into transcript).
            let _running_turn_guard = if let Some((rt_store, _, rt_peers_weak)) =
                runtime_snapshot.as_ref()
                && let Some(peers_mgr) = rt_peers_weak.upgrade()
            {
                if let Some(shared_block) = crate::peers::shared_history_for_turn(
                    rt_store,
                    &peers_mgr.running_turns,
                    &req.session_id,
                ) {
                    turn_input = format!("{shared_block}\n\n{turn_input}");
                }
                peers_mgr.running_turns.begin(
                    &req.session_id,
                    &req.turn_id,
                    Some(&req.input),
                    Arc::new(crate::peers::LiveTurnStatus::default),
                )
            } else {
                None
            };
            let prompt_blocks = build_prompt_blocks(
                &turn_input,
                &req.media,
                data_dir.as_deref(),
                req.actor_user_id.as_deref(),
                req.actor_is_admin,
                &raw_tx,
            )
            .await;

            let mut session = session_arc.lock().await;
            if let Some(pol) = binding_policy.as_ref()
                && !pol.extra_read_roots.is_empty()
            {
                let mut roots = skill_read_roots(&pol.cwd, data_dir.as_deref());
                roots.extend(pol.extra_read_roots.iter().cloned());
                let prev_hist = session.harness.history().to_vec();
                if let Ok(rebound) = HarnessSession::new(&pol.cwd) {
                    session.harness = rebound.with_read_roots(roots).with_history(prev_hist);
                }
            }
            // Always refresh workspace + User MEMORY.md instructions from disk so
            // deleting or editing long-term memory takes effect immediately in
            // already-open sessions and invalidates any stale OASP KV prefix.
            let scoped_data_dir = match (data_dir.as_deref(), req.actor_user_id.as_deref()) {
                (Some(base), Some(pid)) => crate::memory::profile_memory_data_dir(base, pid).ok(),
                (Some(base), None) => Some(base.to_path_buf()),
                (None, _) => None,
            };
            let fresh_inst = instructions(&ws_path, scoped_data_dir.as_deref()).unwrap_or_default();
            let sources = req
                .notebook
                .filter(|_| strict)
                .map(|nb| nb.source_ids.into_iter().collect());
            if session.prepare_turn(fresh_inst, sources, &req.history)
                && let Some(state) = hook
                    .oasp_states
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get_mut(&req.session_id)
            {
                *state = SessionOaspState::new(state.provider.clone(), state.route_label.take());
            }
            // The session's provider now serves this turn: its failover
            // warnings go to this turn's events for as long as they are open.
            if let Some(warnings) = warnings {
                *warnings.lock().unwrap_or_else(|e| e.into_inner()) = Some(raw_tx.downgrade());
            }
            let turn_res = agent
                .turn_blocks(&mut session.harness, prompt_blocks, &hook, &cancel)
                .await;
            if turn_res.is_err()
                && let Some(state) = hook
                    .oasp_states
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get_mut(&req.session_id)
            {
                *state = SessionOaspState::new(state.provider.clone(), state.route_label.take());
            }
            drop(session);
            clear_active_cancel(&active_cancels, &req.session_id, &req.turn_id);
            drop(hook);
            drop(raw_tx);
            let _ = forwarder.await;
        });

        Ok(handle)
    }

    async fn respond_approval(
        &self,
        session_id: &str,
        request_id: &str,
        decision: ApprovalDecision,
    ) -> Result<()> {
        self.respond_approval_with_scope(session_id, request_id, decision, None)
            .await
    }

    async fn respond_approval_with_scope(
        &self,
        session_id: &str,
        request_id: &str,
        decision: ApprovalDecision,
        scope: Option<&str>,
    ) -> Result<()> {
        let mut map = self
            .pending_approvals
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match map.get(request_id) {
            Some((owner_session_id, _)) if owner_session_id != session_id => {
                eyre::bail!(
                    "approval request `{request_id}` does not belong to session `{session_id}`"
                );
            }
            Some(_) => {
                if let Some((_, tx)) = map.remove(request_id) {
                    let clean_scope = scope
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    let _ = tx.send((decision, clean_scope));
                }
            }
            None => {}
        }
        Ok(())
    }

    async fn respond_user_question(
        &self,
        session_id: &str,
        request_id: &str,
        answers: Value,
    ) -> Result<()> {
        let mut map = self
            .pending_questions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match map.get(request_id) {
            Some((owner_session_id, _)) if owner_session_id != session_id => {
                eyre::bail!(
                    "user question `{request_id}` does not belong to session `{session_id}`"
                );
            }
            Some(_) => {
                if let Some((_, tx)) = map.remove(request_id) {
                    let _ = tx.send(answers);
                }
            }
            None => {}
        }
        Ok(())
    }

    async fn list_builtin_tools(&self) -> Vec<ToolStatusItem> {
        vec![
            ToolStatusItem {
                name: "exec_command".into(),
                source: "builtin".into(),
                description: Some("Run a shell command (or interactive PTY with tty=true) in the workspace".into()),
                enabled: true,
            },
            ToolStatusItem {
                name: "write_stdin".into(),
                source: "builtin".into(),
                description: Some("Write stdin, poll output, or close an interactive PTY session".into()),
                enabled: true,
            },
            ToolStatusItem {
                name: "read_file".into(),
                source: "builtin".into(),
                description: Some("Read a file or list a directory".into()),
                enabled: true,
            },
            ToolStatusItem {
                name: "write_file".into(),
                source: "builtin".into(),
                description: Some("Create or replace a workspace file".into()),
                enabled: true,
            },
            ToolStatusItem {
                name: "edit_file".into(),
                source: "builtin".into(),
                description: Some("Replace exact text matches in a workspace file".into()),
                enabled: true,
            },
            ToolStatusItem {
                name: "apply_patch".into(),
                source: "builtin".into(),
                description: Some("Apply a Codex or unified diff patch".into()),
                enabled: true,
            },
            ToolStatusItem {
                name: "search".into(),
                source: "builtin".into(),
                description: Some("Search file contents or find paths with glob".into()),
                enabled: true,
            },
            ToolStatusItem {
                name: "web_fetch".into(),
                source: "builtin".into(),
                description: Some("Fetch an external http(s) URL with SSRF protection and extract markdown/text".into()),
                enabled: true,
            },
            ToolStatusItem {
                name: "web_search".into(),
                source: "builtin".into(),
                description: Some("Search the web through Octos's SSRF-safe HTTP client".into()),
                enabled: true,
            },
            ToolStatusItem {
                name: "tool_search".into(),
                source: "builtin".into(),
                description: Some("Search connected MCP tools and load their parameter schemas on demand".into()),
                enabled: true,
            },
            ToolStatusItem {
                name: "subagent".into(),
                source: "builtin".into(),
                description: Some("Delegate a focused task to a role-scoped child agent context".into()),
                enabled: true,
            },
            ToolStatusItem {
                name: "subagent_batch".into(),
                source: "builtin".into(),
                description: Some("Run multiple child sub-agents concurrently in an OASP work group (all/race/quorum)".into()),
                enabled: true,
            },
            ToolStatusItem {
                name: "run_code".into(),
                source: "builtin".into(),
                description: Some("Run async JS in a hermetic Boa sandbox to batch read-only tool calls".into()),
                enabled: true,
            },
            ToolStatusItem {
                name: "board_post".into(),
                source: "builtin".into(),
                description: Some("Post findings, @mentions, or OASP anchors to the shared agent blackboard".into()),
                enabled: true,
            },
            ToolStatusItem {
                name: "board_read".into(),
                source: "builtin".into(),
                description: Some("Read shared blackboard posts incrementally".into()),
                enabled: true,
            },
            ToolStatusItem {
                name: "board_task_create".into(),
                source: "builtin".into(),
                description: Some("Create a DAG task node on the shared agent blackboard".into()),
                enabled: true,
            },
            ToolStatusItem {
                name: "board_task_list".into(),
                source: "builtin".into(),
                description: Some("List shared blackboard tasks with CAS revisions".into()),
                enabled: true,
            },
            ToolStatusItem {
                name: "board_task_claim".into(),
                source: "builtin".into(),
                description: Some("Optimistically claim a blackboard task via CAS revision".into()),
                enabled: true,
            },
            ToolStatusItem {
                name: "board_task_update".into(),
                source: "builtin".into(),
                description: Some("Update a blackboard task status and result via CAS revision".into()),
                enabled: true,
            },
            ToolStatusItem {
                name: "peer_spawn".into(),
                source: "builtin".into(),
                description: Some("Spawn or resume a persistent Task Peer with optional git worktree".into()),
                enabled: true,
            },
            ToolStatusItem {
                name: "peer_fork".into(),
                source: "builtin".into(),
                description: Some("Fork the current session or a peer into a new persistent Task Peer".into()),
                enabled: true,
            },
            ToolStatusItem {
                name: "peer_send_input".into(),
                source: "builtin".into(),
                description: Some("Send a prompt or steering message to a peer agent".into()),
                enabled: true,
            },
            ToolStatusItem {
                name: "peer_list".into(),
                source: "builtin".into(),
                description: Some("List peers owned by this session".into()),
                enabled: true,
            },
            ToolStatusItem {
                name: "peer_gather".into(),
                source: "builtin".into(),
                description: Some("Wait for running peers (min 10s blocking wait) and collect status".into()),
                enabled: true,
            },
            ToolStatusItem {
                name: "peer_respond".into(),
                source: "builtin".into(),
                description: Some("Answer a pending tool approval on a Task Peer".into()),
                enabled: true,
            },
            ToolStatusItem {
                name: "peer_close".into(),
                source: "builtin".into(),
                description: Some("Stop and close a peer agent".into()),
                enabled: true,
            },
            ToolStatusItem {
                name: "peer_reopen".into(),
                source: "builtin".into(),
                description: Some("Reopen a closed peer agent".into()),
                enabled: true,
            },
            ToolStatusItem {
                name: "ask_user".into(),
                source: "builtin".into(),
                description: Some(
                    "Ask the user structured clarifying questions during an interactive turn"
                        .into(),
                ),
                enabled: true,
            },
            ToolStatusItem {
                name: "update_plan".into(),
                source: "builtin".into(),
                description: Some(
                    "Maintain a structured step checklist surfaced to the UI and preserved across compaction"
                        .into(),
                ),
                enabled: true,
            },
            ToolStatusItem {
                name: "memory_search".into(),
                source: "builtin".into(),
                description: Some(
                    "Search personal memory across knowledge-bank pages, episodes, and indexed records"
                        .into(),
                ),
                enabled: true,
            },
            ToolStatusItem {
                name: "memory_load".into(),
                source: "builtin".into(),
                description: Some(
                    "Load full content for a memory record, bank entity, or MEMORY.md".into(),
                ),
                enabled: true,
            },
            ToolStatusItem {
                name: "memory_note".into(),
                source: "builtin".into(),
                description: Some(
                    "Stage an append-only observation, correction, or user memory request".into(),
                ),
                enabled: true,
            },
            ToolStatusItem {
                name: "record_memory_use".into(),
                source: "builtin".into(),
                description: Some(
                    "Report remembered entries that informed the answer for aging/retention".into(),
                ),
                enabled: true,
            },
            ToolStatusItem {
                name: "goal_create".into(),
                source: "builtin".into(),
                description: Some(
                    "Create a scheduled cron/interval task with optional IM delivery".into(),
                ),
                enabled: true,
            },
            ToolStatusItem {
                name: "goal_list".into(),
                source: "builtin".into(),
                description: Some(
                    "List scheduled goals and available IM channels for delivery".into(),
                ),
                enabled: true,
            },
            ToolStatusItem {
                name: "goal_update".into(),
                source: "builtin".into(),
                description: Some(
                    "Pause, resume, reschedule, or update IM delivery for a goal".into(),
                ),
                enabled: true,
            },
            ToolStatusItem {
                name: "goal_delete".into(),
                source: "builtin".into(),
                description: Some("Delete a scheduled goal".into()),
                enabled: true,
            },
        ]
    }

    fn attach_peer_runtime(
        &self,
        store: Arc<octos_store::Store>,
        hub: Arc<crate::hub::SessionHub>,
        peers: std::sync::Weak<crate::peers::PeerManager>,
    ) {
        *self.peer_runtime.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(PeerRuntimeSlot { store, hub, peers });
    }

    fn attach_app_state(&self, state: std::sync::Weak<crate::AppState>) {
        *self.app_state.lock().unwrap_or_else(|e| e.into_inner()) = Some(state);
    }

    fn session_oasp_state(&self, session_id: &str) -> Option<SessionOaspState> {
        if let Some(st) = self
            .oasp_states
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .cloned()
        {
            return Some(st);
        }
        let provider = self
            .providers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .and_then(|kept| kept.oasp.clone())?;
        Some(SessionOaspState::new(provider, None))
    }

    async fn close_session(&self, session_id: &str) {
        self.oasp_states
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
        if let Some((_, cancel)) = self
            .active_cancels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id)
        {
            cancel.cancel();
        }
        self.pending_approvals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|_, (sid, _)| sid != session_id);
        self.pending_questions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|_, (sid, _)| sid != session_id);
        self.session_allowed_tools
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
        self.reset_session(session_id).await;
    }

    async fn invalidate_profile_sessions(&self, profile_id: &str) {
        // A memory edit invalidates the model prefix, not the session's process
        // group or transcript. Busy sessions refresh from disk on the next turn.
        let pool = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let mut states = self.oasp_states.lock().unwrap_or_else(|e| e.into_inner());
        for (sid, entry) in pool.iter() {
            if entry.profile_id.as_deref() == Some(profile_id)
                && let Ok(mut session) = entry.session.try_lock()
            {
                session.harness.invalidate_context();
                states.remove(sid);
            }
        }
    }

    async fn shutdown(&self) {
        let cancels: Vec<CancellationToken> = {
            let mut map = self
                .active_cancels
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            map.drain().map(|(_, (_, c))| c).collect()
        };
        for cancel in cancels {
            cancel.cancel();
        }
        self.pending_approvals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.pending_questions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.session_allowed_tools
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.providers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        let sessions: Vec<_> = {
            let mut pool = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            pool.drain().map(|(_, entry)| entry.session).collect()
        };
        for arc in sessions {
            if let Ok(session) =
                tokio::time::timeout(std::time::Duration::from_secs(3), arc.lock()).await
            {
                session.harness.stop_all_commands_and_wait().await;
            }
        }
    }
}

fn clear_active_cancel(active_cancels: &ActiveCancelMap, session_id: &str, turn_id: &str) {
    let mut map = active_cancels.lock().unwrap_or_else(|e| e.into_inner());
    if map.get(session_id).is_some_and(|(tid, _)| tid == turn_id) {
        map.remove(session_id);
    }
}

fn infer_inline_image_mime(att: &MediaAttachment, path: &Path) -> Option<&'static str> {
    let declared = att
        .mime_type
        .as_deref()
        .map(|m| m.split(';').next().unwrap_or(m).trim().to_ascii_lowercase());
    match declared.as_deref() {
        Some("image/png") => return Some("image/png"),
        Some("image/jpeg" | "image/jpg") => return Some("image/jpeg"),
        Some("image/gif") => return Some("image/gif"),
        Some("image/webp") => return Some("image/webp"),
        _ => {}
    }
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => Some("image/png"),
        Some("jpg" | "jpeg") => Some("image/jpeg"),
        Some("gif") => Some("image/gif"),
        Some("webp") => Some("image/webp"),
        _ => None,
    }
}

async fn build_prompt_blocks(
    input: &str,
    media: &[MediaAttachment],
    data_dir: Option<&Path>,
    actor_user_id: Option<&str>,
    actor_is_admin: bool,
    events: &mpsc::UnboundedSender<TurnEvent>,
) -> Vec<HarnessBlock> {
    let mut blocks = Vec::new();
    if !input.is_empty() || media.is_empty() {
        blocks.push(HarnessBlock::Text {
            text: input.to_string(),
        });
    }
    if media.is_empty() {
        return blocks;
    }

    let uploads_dir = data_dir.map(|d| d.join("uploads"));
    let mut inline_images = 0usize;
    let mut notes = Vec::new();
    for att in media {
        let Some(ref dir) = uploads_dir else {
            notes.push(format!("[Attached file: {}]", att.filename));
            continue;
        };
        let Some(uid) = actor_user_id else {
            notes.push(format!("[Attached file: {}]", att.filename));
            continue;
        };
        let path = match crate::files::resolve_upload_handle(dir, uid, actor_is_admin, &att.handle)
        {
            Ok(path) => path,
            Err(status) => {
                let _ = events.send(TurnEvent::Warning {
                    message: format!(
                        "Attachment `{}` could not be loaded ({status})",
                        att.filename
                    ),
                });
                continue;
            }
        };
        let size = tokio::fs::metadata(&path)
            .await
            .map(|m| m.len())
            .unwrap_or_else(|_| att.size_bytes.unwrap_or(0));
        if let Some(mime) = infer_inline_image_mime(att, &path)
            && inline_images < MAX_INLINE_IMAGES_PER_TURN
            && size <= MAX_INLINE_IMAGE_BYTES
            && let Ok(bytes) = tokio::fs::read(&path).await
        {
            let remaining = MAX_INLINE_IMAGES_PER_TURN - inline_images;
            let filename = att.filename.clone();
            let mime_owned = mime.to_string();
            let prepared = tokio::task::spawn_blocking(move || {
                octos_harness::prepare_image_blocks(&bytes, &mime_owned, Some(&filename), remaining)
            })
            .await
            .unwrap_or_default();
            let added_images = prepared
                .iter()
                .filter(|b| matches!(b, HarnessBlock::Image { .. }))
                .count();
            inline_images += added_images;
            blocks.extend(prepared);
            continue;
        }
        let mime = att
            .mime_type
            .as_deref()
            .unwrap_or("application/octet-stream");
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        if ext == "pdf" || mime.eq_ignore_ascii_case("application/pdf") {
            match crate::notebook_ingest::extract_pdf_pages_via_pdftotext(&path).await {
                Ok(pages) if !pages.is_empty() => {
                    const MAX_INLINE_PDF_BYTES: usize = 48 * 1024;
                    let total_pages = pages.len();
                    let mut excerpt = String::new();
                    let mut truncated = false;
                    for page in &pages {
                        let chunk = format!("[Page {}]\n{}\n\n", page.page, page.text.trim());
                        if excerpt.len() + chunk.len() > MAX_INLINE_PDF_BYTES {
                            let remain = MAX_INLINE_PDF_BYTES.saturating_sub(excerpt.len());
                            if remain > 64 {
                                let cut = chunk.floor_char_boundary(remain);
                                excerpt.push_str(&chunk[..cut]);
                            }
                            truncated = true;
                            break;
                        }
                        excerpt.push_str(&chunk);
                    }
                    let tail = if truncated {
                        format!(
                            "\n[... truncated at 48 KiB of {total_pages} pages; upload to Notebook Sources for full indexed retrieval ...]"
                        )
                    } else {
                        String::new()
                    };
                    notes.push(format!(
                        "[Attached file: {} ({mime}, {total_pages} pages, {size} bytes)]\n{}{}",
                        att.filename,
                        excerpt.trim_end(),
                        tail
                    ));
                    continue;
                }
                Ok(_) | Err(_) => {
                    notes.push(format!(
                        "[Attached file: {} ({mime}, {size} bytes; no embedded text layer extracted — upload to Notebook Sources for OCR)]",
                        att.filename
                    ));
                    continue;
                }
            }
        }
        if size <= 48 * 1024
            && matches!(
                ext.as_str(),
                "txt"
                    | "md"
                    | "markdown"
                    | "csv"
                    | "tsv"
                    | "json"
                    | "yaml"
                    | "yml"
                    | "toml"
                    | "log"
            )
            && let Ok(raw) = tokio::fs::read(&path).await
            && let Ok(text) = String::from_utf8(raw)
        {
            notes.push(format!(
                "[Attached file: {} ({mime}, {size} bytes)]\n{}",
                att.filename,
                text.trim_end()
            ));
            continue;
        }
        notes.push(format!(
            "[Attached file: {} ({mime}, {size} bytes)]",
            att.filename
        ));
    }
    if !notes.is_empty() {
        blocks.push(HarnessBlock::Text {
            text: notes.join("\n"),
        });
    }
    if blocks.is_empty() {
        blocks.push(HarnessBlock::Text {
            text: String::new(),
        });
    }
    blocks
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_limits;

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
use base64::Engine as _;
use chrono::Utc;
use eyre::{Result, eyre};
use octos_harness::{
    AgentConfig, ApprovalSink, Block as HarnessBlock, CancellationToken, Hook, McpConfig,
    McpManager, Message as HarnessMessage, QuestionSink, Role as HarnessRole,
    Session as HarnessSession, ToolCall as HarnessToolCall, TurnEvent as HarnessEvent,
    UserQuestion as HarnessUserQuestion, instructions, parse_effort, skill_read_roots,
};
use octos_llm::oasp::OaspProvider;
use octos_llm::{Effort, FallbackProvider, HttpProvider, LlmProvider, NamedProvider, Protocol};
use octos_store::LlmRouteSecret;
use octos_ui_protocol::{
    ApprovalDecision, McpConnectorConfig, McpTransport, MediaAttachment, MessageRecord,
    PendingApproval, PendingUserQuestion, PermissionProfile, ToolCallRecord, ToolStatusItem,
    TurnUsage, UserQuestionItem,
};
use serde_json::Value;
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot};
use uuid::Uuid;

use crate::backend::{SessionOaspState, TurnBackend, TurnEvent, TurnHandle, TurnRequest};

const MAX_CACHED_SESSIONS: usize = 128;
const MAX_INLINE_IMAGE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_INLINE_IMAGES_PER_TURN: usize = 4;

struct CachedSession {
    session: Arc<AsyncMutex<SessionState>>,
    last_used: u64,
}

struct SessionState {
    harness: HarnessSession,
    strict_sources: Option<HashSet<String>>,
}

impl SessionState {
    /// Keep the provider's prefix when all previous strict sources are still
    /// in scope. Neither unrestricted turns nor removed passages may be
    /// replayed into a strict turn, even as tool results or compacted text.
    fn select_history(
        &mut self,
        sources: Option<HashSet<String>>,
        history: &[MessageRecord],
    ) -> bool {
        let reset = match (&self.strict_sources, &sources) {
            (None, None) => return false,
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
        reset
    }
}

type PendingApprovalMap =
    Arc<StdMutex<HashMap<String, (String, oneshot::Sender<ApprovalDecision>)>>>;
type PendingQuestionMap = Arc<StdMutex<HashMap<String, (String, oneshot::Sender<Value>)>>>;
type SessionAllowedMap = Arc<StdMutex<HashMap<String, HashSet<String>>>>;
type SessionPool = Arc<StdMutex<HashMap<String, CachedSession>>>;
type ActiveCancelMap = Arc<StdMutex<HashMap<String, (String, CancellationToken)>>>;
type ProviderPool = Arc<StdMutex<HashMap<String, Kept>>>;
type OaspStateMap = Arc<StdMutex<HashMap<String, SessionOaspState>>>;
/// Where a provider's failover warnings go: the events of the turn it is serving.
type Warnings = Arc<StdMutex<Option<mpsc::WeakUnboundedSender<TurnEvent>>>>;

#[derive(Clone, Default)]
struct LatestOaspTelemetry {
    server_ctx_id: Option<String>,
    restored_boundary_id: Option<String>,
    restored_prefix_tokens: Option<u64>,
    re_prefill_tokens: Option<u64>,
    anchor_count: Option<usize>,
    tok_per_s: Option<f64>,
}

/// All the provider of one route is made from.
#[derive(Clone, PartialEq)]
struct Route {
    label: String,
    protocol: Protocol,
    base_url: String,
    api_key: Option<String>,
    model: String,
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
        let arc = {
            let mut pool = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = pool.get_mut(session_id) {
                existing.last_used = self.next_session_tick();
                return Ok(existing.session.clone());
            }
            let ws = PathBuf::from(workspace_root);
            let scoped_data_dir = match (self.data_dir.as_deref(), profile_id) {
                (Some(base), Some(pid)) => crate::memory::profile_memory_data_dir(base, pid).ok(),
                (Some(base), None) => Some(base.to_path_buf()),
                (None, _) => None,
            };
            let inst = instructions(&ws, scoped_data_dir.as_deref()).unwrap_or_default();
            let converted = convert_history(history);
            let session = HarnessSession::new(&ws)?
                .with_read_roots(skill_read_roots(&ws, self.data_dir.as_deref()))
                .with_history(converted)
                .with_instructions(inst);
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

pub(crate) async fn build_provider_for_route(
    route: Option<&LlmRouteSecret>,
    model_override: Option<&str>,
    allow_private_urls: bool,
) -> Result<Arc<dyn LlmProvider>> {
    let resolved = resolve_route(route, model_override)?;
    let http = build_single_http_provider(&resolved, allow_private_urls).await?;
    Ok(Arc::new(http))
}

async fn build_single_http_provider(
    route: &Route,
    allow_private_urls: bool,
) -> Result<HttpProvider> {
    if route.protocol == Protocol::Oasp {
        let safe_url = crate::mcp::validate_oasp_endpoint(&route.base_url, allow_private_urls)
            .await
            .map_err(|msg| eyre::eyre!("{msg}"))?;
        return Ok(HttpProvider::new(
            route.protocol,
            &safe_url,
            route.api_key.clone(),
            route.model.clone(),
        )?);
    }
    let client = crate::mcp::build_safe_llm_http_client(&route.base_url, allow_private_urls)
        .await
        .map_err(|msg| eyre::eyre!("{msg}"))?;
    Ok(HttpProvider::new_with_client(
        route.protocol,
        &route.base_url,
        route.api_key.clone(),
        route.model.clone(),
        client,
    )?)
}

async fn build_provider(
    primary: &Route,
    backups: &[Route],
    warnings: Warnings,
    allow_private_urls: bool,
) -> Result<(Arc<dyn LlmProvider>, Option<Arc<OaspProvider>>)> {
    let primary_http = build_single_http_provider(primary, allow_private_urls).await?;
    let primary_oasp = primary_http.oasp().cloned();
    if backups.is_empty() {
        return Ok((Arc::new(primary_http), primary_oasp));
    }
    // Fail over non-last routes faster on 429/529; keep full overload retries on the final route.
    let primary = NamedProvider::new(
        primary.label.clone(),
        Arc::new(primary_http.with_overload_retries(2)),
    );
    let mut named = Vec::with_capacity(backups.len());
    for (idx, route) in backups.iter().enumerate() {
        let provider = build_single_http_provider(route, allow_private_urls).await?;
        let provider = if idx + 1 == backups.len() {
            provider
        } else {
            provider.with_overload_retries(2)
        };
        let max_output = octos_llm::model_limits(&catalog_model_id(&route.base_url, &route.model))
            .map(|l| l.max_output_tokens);
        named.push(
            NamedProvider::new(route.label.clone(), Arc::new(provider))
                .with_max_output_tokens(max_output),
        );
    }
    let fp = FallbackProvider::new(primary, named).with_on_failover(move |ev| {
        tracing::warn!(
            from = %ev.from,
            to = %ev.to,
            reason = %ev.reason,
            "LLM primary route failed; switching to backup"
        );
        let events = warnings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(mpsc::WeakUnboundedSender::upgrade);
        if let Some(events) = events {
            let _ = events.send(TurnEvent::Warning {
                message: format!(
                    "Model route `{}` failed ({}); switched to backup `{}`",
                    ev.from, ev.reason, ev.to
                ),
            });
        }
    });
    Ok((Arc::new(fp), primary_oasp))
}

const FOLLOWUP_SYSTEM_PROMPT: &str = "\
You suggest ONE sharp, concrete follow-up research question the user is most likely to ask next, \
based on the user's question and the assistant's reply. \
Match the user's language (Chinese or English). \
Pick the most insightful open thread, quantitative comparison, structural cause, or next investigative angle. \
Output ONLY the single plain-text question (18-55 Chinese characters or 10-26 English words): \
no quotes, no bullet, no numbering, no prefix, no explanation.";

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

fn tail_chars(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_string();
    }
    text.chars().skip(total - max_chars).collect()
}

pub(crate) fn sanitize_followup_suggestion(raw: &str) -> Option<String> {
    let line = raw.lines().map(str::trim).find(|l| !l.is_empty())?;
    let mut s = line.trim();
    for prefix in [
        "- ",
        "* ",
        "• ",
        "1. ",
        "1、",
        "追问：",
        "追问:",
        "建议：",
        "建议:",
        "下一步：",
        "下一步:",
        "Follow-up:",
        "Suggestion:",
    ] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim();
        }
    }
    let s = s
        .trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | '“' | '”' | '‘' | '’' | '「' | '」'))
        .trim();
    let count = s.chars().count();
    if !(6..=220).contains(&count) {
        return None;
    }
    Some(s.to_string())
}

/// Generate a single contextual follow-up prompt using a fresh disposable,
/// ephemeral one-shot provider call so the main session's OASP KV cache is
/// completely untouched.
pub(crate) async fn generate_followup_suggestion(
    route: Option<&LlmRouteSecret>,
    model_override: Option<&str>,
    allow_private_urls: bool,
    user_prompt: &str,
    assistant_reply: &str,
    deliverables: &[String],
) -> Option<String> {
    use futures::StreamExt as _;
    use octos_llm::{
        Event as LlmEvent, Message as LlmMessage, Options as LlmOptions, Request as LlmRequest,
        Role as LlmRole,
    };

    if assistant_reply.trim().chars().count() < 40 {
        return None;
    }
    let resolved = resolve_route(route, model_override).ok()?;
    let provider = build_single_http_provider(&resolved, allow_private_urls)
        .await
        .ok()?;

    let user_head = truncate_chars(user_prompt.trim(), 400);
    let reply_excerpt = if assistant_reply.chars().count() <= 2400 {
        assistant_reply.trim().to_string()
    } else {
        format!(
            "{}\n...\n{}",
            truncate_chars(assistant_reply.trim(), 900),
            tail_chars(assistant_reply.trim(), 1400)
        )
    };
    let mut prompt = format!("User question:\n{user_head}\n\nAssistant reply:\n{reply_excerpt}");
    if !deliverables.is_empty() {
        prompt.push_str(&format!("\n\nGenerated files: {}", deliverables.join(", ")));
    }
    let req = LlmRequest {
        system: FOLLOWUP_SYSTEM_PROMPT.to_string(),
        messages: vec![LlmMessage::text(LlmRole::User, prompt)],
        tools: Vec::new(),
        options: LlmOptions {
            max_output_tokens: 120,
            temperature: Some(0.45),
            top_p: None,
            top_k: None,
            effort: Some(Effort::Off),
            ephemeral: true,
            ..Default::default()
        },
        context_id: None,
    };

    let collected = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let mut stream = provider.stream(req);
        let mut out = String::new();
        while let Some(ev) = stream.next().await {
            match ev {
                Ok(LlmEvent::TextDelta(delta)) => out.push_str(&delta),
                Ok(LlmEvent::Reset) => out.clear(),
                Ok(LlmEvent::Done { blocks, .. }) => {
                    if out.trim().is_empty() {
                        for b in blocks {
                            if let octos_llm::Block::Text { text } = b {
                                out.push_str(&text);
                            }
                        }
                    }
                    break;
                }
                Err(_) => return None,
                _ => {}
            }
        }
        Some(out)
    })
    .await
    .ok()??;

    sanitize_followup_suggestion(&collected)
}

pub fn parse_protocol(provider: &str) -> (Protocol, &'static str, &'static [&'static str]) {
    match provider.trim().to_ascii_lowercase().as_str() {
        "openai-responses" | "openai_responses" | "responses" => (
            Protocol::OpenAiResponses,
            "https://api.openai.com/v1",
            &["OPENAI_API_KEY"],
        ),
        "anthropic" | "claude" => (
            Protocol::Anthropic,
            "https://api.anthropic.com",
            &["ANTHROPIC_API_KEY"],
        ),
        "gemini" | "google" => (
            Protocol::Gemini,
            "https://generativelanguage.googleapis.com/v1beta",
            &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
        ),
        "vertex" | "vertex-ai" | "vertex_ai" | "vertexai" | "vertex-gemini" | "vertex_gemini" => (
            Protocol::VertexGemini,
            "https://aiplatform.googleapis.com",
            &["VERTEX_SA_JSON", "GOOGLE_APPLICATION_CREDENTIALS"],
        ),
        "vertex-anthropic" | "vertex_anthropic" | "vertex-claude" | "vertex_claude" => (
            Protocol::VertexAnthropic,
            "https://aiplatform.googleapis.com",
            &["VERTEX_SA_JSON", "GOOGLE_APPLICATION_CREDENTIALS"],
        ),
        // Only its own key: the key of another service is not sent to
        // whatever address an OASP route names.
        "oasp" => (
            Protocol::Oasp,
            "ws://127.0.0.1:8000/v1/oasp/ws",
            &["OASP_API_KEY"],
        ),
        "gaac" | "gaac-http" | "gaac_http" => (
            Protocol::OpenAi,
            "https://infer.gaac.cloud/v1",
            &["GAAC_API_KEY"],
        ),
        "gaac-oasp" | "gaac_oasp" => (
            Protocol::Oasp,
            "wss://infer.gaac.cloud/v1/oasp/ws",
            &["GAAC_API_KEY"],
        ),
        "nodecode" => (
            Protocol::OpenAi,
            "https://api.nodecode.ai/v1",
            &["NODECODE_API_KEY"],
        ),
        "hopscotch" => (
            Protocol::OpenAi,
            "https://api.hopscotchlabs.ai/v1",
            &["HOPSCOTCH_API_KEY"],
        ),
        "martllm" => (
            Protocol::OpenAi,
            "https://api.martllm.com/v1",
            &["MARTLLM_API_KEY"],
        ),
        "trustedrouter" => (
            Protocol::OpenAi,
            "https://api.trustedrouter.com/v1",
            &["TRUSTEDROUTER_API_KEY"],
        ),
        "scrokroad" => (
            Protocol::OpenAi,
            "https://api.scrokroad.com/v1",
            &["SCROKROAD_API_KEY"],
        ),
        _ => (
            Protocol::OpenAi,
            "https://api.openai.com/v1",
            &["OPENAI_API_KEY"],
        ),
    }
}

/// Providers whose environment credentials are strictly scoped to their
/// built-in default endpoint (never falling back to `OCTOS_API_KEY` or
/// leaking to custom `base_url` overrides).
pub fn is_dedicated_env_provider(provider: &str) -> bool {
    matches!(
        provider.trim().to_ascii_lowercase().as_str(),
        "gaac"
            | "gaac-http"
            | "gaac_http"
            | "gaac-oasp"
            | "gaac_oasp"
            | "nodecode"
            | "hopscotch"
            | "martllm"
            | "trustedrouter"
            | "scrokroad"
    )
}

pub fn is_provider_default_url(provider: &str, base_url: &str) -> bool {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return true;
    }
    match provider.trim().to_ascii_lowercase().as_str() {
        "openai" => trimmed.eq_ignore_ascii_case("https://api.openai.com/v1"),
        "openai-responses" | "openai_responses" | "responses" => {
            trimmed.eq_ignore_ascii_case("https://api.openai.com/v1")
                || trimmed.eq_ignore_ascii_case("https://api.openai.com/v1/responses")
        }
        "anthropic" | "claude" => {
            trimmed.eq_ignore_ascii_case("https://api.anthropic.com")
                || trimmed.eq_ignore_ascii_case("https://api.anthropic.com/v1")
        }
        "gemini" | "google" => {
            trimmed.eq_ignore_ascii_case("https://generativelanguage.googleapis.com/v1beta")
                || trimmed
                    .eq_ignore_ascii_case("https://generativelanguage.googleapis.com/v1beta/openai")
        }
        "vertex" | "vertex-ai" | "vertex_ai" | "vertexai" | "vertex-gemini" | "vertex_gemini"
        | "vertex-anthropic" | "vertex_anthropic" | "vertex-claude" | "vertex_claude" => {
            url::Url::parse(trimmed).is_ok_and(|url| {
                url.scheme() == "https"
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.port().is_none()
                    && url
                        .host_str()
                        .is_some_and(octos_llm::vertex::is_vertex_host)
            })
        }
        "oasp" => trimmed.eq_ignore_ascii_case("ws://127.0.0.1:8000/v1/oasp/ws"),
        "gaac" | "gaac-http" | "gaac_http" => {
            trimmed.eq_ignore_ascii_case("https://infer.gaac.cloud")
                || trimmed.eq_ignore_ascii_case("https://infer.gaac.cloud/v1")
        }
        "gaac-oasp" | "gaac_oasp" => {
            trimmed.eq_ignore_ascii_case("wss://infer.gaac.cloud/v1/oasp/ws")
                || trimmed.eq_ignore_ascii_case("https://infer.gaac.cloud")
                || trimmed.eq_ignore_ascii_case("https://infer.gaac.cloud/v1")
        }
        "nodecode" => trimmed.eq_ignore_ascii_case("https://api.nodecode.ai/v1"),
        "hopscotch" => trimmed.eq_ignore_ascii_case("https://api.hopscotchlabs.ai/v1"),
        "martllm" => trimmed.eq_ignore_ascii_case("https://api.martllm.com/v1"),
        "trustedrouter" => trimmed.eq_ignore_ascii_case("https://api.trustedrouter.com/v1"),
        "scrokroad" => trimmed.eq_ignore_ascii_case("https://api.scrokroad.com/v1"),
        _ => false,
    }
}

fn resolve_route(route: Option<&LlmRouteSecret>, model_override: Option<&str>) -> Result<Route> {
    resolve_route_with_env(route, model_override, |k| std::env::var(k).ok())
}

fn resolve_route_with_env(
    route: Option<&LlmRouteSecret>,
    model_override: Option<&str>,
    env: impl Fn(&str) -> Option<String>,
) -> Result<Route> {
    if let Some(route) = route {
        let (protocol, default_url, env_keys) = parse_protocol(&route.config.provider);
        let base_url = if route.config.base_url.trim().is_empty() {
            default_url
        } else {
            route.config.base_url.trim()
        };
        let model = model_override
            .filter(|m| !m.trim().is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| route.config.models.first().cloned())
            .ok_or_else(|| eyre!("no model configured for LLM route `{}`", route.config.label))?;
        let allow_env_fallback = is_provider_default_url(&route.config.provider, base_url);
        let api_key = route
            .api_key
            .clone()
            .filter(|k| !k.trim().is_empty())
            .or_else(|| {
                if allow_env_fallback {
                    resolve_provider_env_key_with(
                        &route.config.provider,
                        base_url,
                        protocol,
                        env_keys,
                        &env,
                    )
                } else {
                    None
                }
            });
        return Ok(Route {
            label: format!("{}/{model}", route.config.label),
            protocol,
            base_url: base_url.to_string(),
            api_key,
            model,
        });
    }

    // Env fallback when no stored LLM route exists yet.
    let provider_name = env("OCTOS_PROVIDER").unwrap_or_else(|| "openai".into());
    let (protocol, default_url, env_keys) = parse_protocol(&provider_name);
    let base_url = env("OCTOS_BASE_URL")
        .or_else(|| env("OPENAI_BASE_URL"))
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| default_url.to_string());
    let api_key =
        resolve_provider_env_key_with(&provider_name, &base_url, protocol, env_keys, &env);
    let model = model_override
        .filter(|m| !m.trim().is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| env("OCTOS_MODEL").filter(|s| !s.trim().is_empty()))
        .ok_or_else(|| {
            eyre!(
                "no LLM route configured; add one via `octos init` / profile settings or set OCTOS_MODEL + API key"
            )
        })?;
    Ok(Route {
        label: format!("{provider_name}/{model}"),
        protocol,
        base_url,
        api_key,
        model,
    })
}

fn resolve_env_key_with(
    env_keys: &[&str],
    env: &impl Fn(&str) -> Option<String>,
) -> Option<String> {
    env("OCTOS_API_KEY")
        .filter(|v| !v.trim().is_empty())
        .or_else(|| {
            env_keys
                .iter()
                .find_map(|k| env(k).filter(|v| !v.trim().is_empty()))
        })
}

/// Resolve host-process environment credentials. For trusted host Vertex AI
/// env vars (`GOOGLE_APPLICATION_CREDENTIALS` / `VERTEX_SA_JSON`), allow
/// bounded local file reads while keeping user-supplied DB `route.api_key`
/// strictly JSON-only inside `HttpProvider::new`.
fn resolve_env_key_for_protocol_with(
    protocol: Protocol,
    env_keys: &[&str],
    env: &impl Fn(&str) -> Option<String>,
) -> Option<String> {
    let raw = resolve_env_key_with(env_keys, env)?;
    if matches!(protocol, Protocol::VertexGemini | Protocol::VertexAnthropic) {
        octos_llm::vertex::load_credential_json(&raw).ok()
    } else {
        Some(raw)
    }
}

/// Resolve host-process environment credentials for `provider` targeting `base_url`.
/// For dedicated providers (`gaac`, `gaac-oasp`, and new third-party OpenAI-compatible
/// families), only their dedicated env vars are consulted and only when `base_url`
/// matches the provider default endpoint (never `OCTOS_API_KEY`).
fn resolve_provider_env_key_with(
    provider: &str,
    base_url: &str,
    protocol: Protocol,
    env_keys: &[&str],
    env: &impl Fn(&str) -> Option<String>,
) -> Option<String> {
    if is_dedicated_env_provider(provider) {
        if !is_provider_default_url(provider, base_url) {
            return None;
        }
        return env_keys
            .iter()
            .find_map(|k| env(k).filter(|v| !v.trim().is_empty()));
    }
    resolve_env_key_for_protocol_with(protocol, env_keys, env)
}

pub use octos_llm::catalog_model_id;

/// Resolve the deployment before the harness budgets or trims the first prompt.
/// Embedded providers can leave model selection to the caller.
async fn turn_config(
    provider: &dyn LlmProvider,
    model: Option<&str>,
    effort: Option<Effort>,
) -> AgentConfig {
    let provider_limits = provider.model_limits().await;
    let catalog_limits = model.and_then(octos_llm::model_limits);
    let limits = provider_limits.or(catalog_limits).unwrap_or_default();
    let mut context_window = limits.context_window;
    if let Some(raw) = std::env::var("OCTOS_CONTEXT_WINDOW")
        .ok()
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && let Ok(v) = raw.parse::<usize>()
        && v > 0
    {
        context_window = v;
    }
    let mut max_output_tokens = limits
        .max_output_for_effort(effort)
        .min(limits.default_max_output_tokens_for_window(context_window));
    if let Some(raw) = std::env::var("OCTOS_MAX_OUTPUT_TOKENS")
        .ok()
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && let Ok(v) = raw.parse::<u32>()
        && v > 0
    {
        max_output_tokens = v;
    }
    let mut config = AgentConfig {
        context_window,
        max_output_tokens_cap: Some(limits.max_output_tokens),
        ..AgentConfig::default()
    };
    config.model.max_output_tokens = max_output_tokens;
    config.model.effort = effort;
    config
}

/// Resolve per-turn `(context_window, max_output_tokens)` from `AgentConfig` defaults,
/// compiled `model_catalog.json` limits, and optional `OCTOS_CONTEXT_WINDOW` /
/// `OCTOS_MAX_OUTPUT_TOKENS` server overrides.
#[allow(dead_code)]
fn resolve_turn_limits(
    resolved_model: Option<&str>,
    env_context_window: Option<&str>,
    env_max_output_tokens: Option<&str>,
) -> (usize, u32) {
    let defaults = AgentConfig::default();
    let catalog_limits = resolved_model.and_then(octos_llm::model_limits);
    let mut context_window = catalog_limits.map_or(defaults.context_window, |l| l.context_window);
    if let Some(raw) = env_context_window.map(str::trim).filter(|s| !s.is_empty()) {
        match raw.parse::<usize>() {
            Ok(v) if v > 0 => context_window = v,
            _ => tracing::warn!(
                value = raw,
                "ignoring invalid OCTOS_CONTEXT_WINDOW; expected positive integer"
            ),
        }
    }
    let mut max_output_tokens = catalog_limits.map_or(defaults.model.max_output_tokens, |l| {
        l.default_max_output_tokens_for_window(context_window)
    });
    if let Some(raw) = env_max_output_tokens
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        match raw.parse::<u32>() {
            Ok(v) if v > 0 => max_output_tokens = v,
            _ => tracing::warn!(
                value = raw,
                "ignoring invalid OCTOS_MAX_OUTPUT_TOKENS; expected positive integer"
            ),
        }
    }
    (context_window, max_output_tokens)
}

/// The history a session resumes with, from the messages stored for it.
pub fn convert_history(records: &[MessageRecord]) -> Vec<HarnessMessage> {
    let mut out = Vec::new();
    for m in records {
        match m.role.as_str() {
            "user" => {
                if !m.content.trim().is_empty() {
                    out.push(HarnessMessage::text(HarnessRole::User, m.content.clone()));
                }
            }
            "assistant" => {
                let has_text = !m.content.trim().is_empty();
                if !m.tool_calls.is_empty() {
                    let mut calls = Vec::with_capacity(m.tool_calls.len());
                    let mut results = Vec::with_capacity(m.tool_calls.len());
                    for tc in &m.tool_calls {
                        calls.push(octos_llm::Block::ToolCall(HarnessToolCall {
                            id: tc.tool_call_id.clone(),
                            name: tc.name.clone(),
                            arguments: if tc.arguments.is_object() {
                                tc.arguments.clone()
                            } else {
                                serde_json::json!({})
                            },
                            signature: None,
                            invalid_arguments: false,
                        }));
                        let output = tc
                            .output
                            .clone()
                            .unwrap_or_else(|| "tool did not finish before turn failed".into());
                        results.push(octos_llm::Block::ToolResult {
                            id: tc.tool_call_id.clone(),
                            name: tc.name.clone(),
                            content: vec![octos_llm::Block::Text { text: output }],
                            is_error: tc.is_error || tc.output.is_none(),
                        });
                    }
                    out.push(HarnessMessage {
                        role: HarnessRole::Assistant,
                        blocks: calls,
                    });
                    out.push(HarnessMessage {
                        role: HarnessRole::User,
                        blocks: results,
                    });
                }
                if has_text {
                    out.push(HarnessMessage::text(
                        HarnessRole::Assistant,
                        m.content.clone(),
                    ));
                }
            }
            _ => {}
        }
    }
    out
}

async fn connect_mcp_connectors(
    connectors: &[McpConnectorConfig],
    workspace: &Path,
    events: &mpsc::UnboundedSender<TurnEvent>,
    allow_private_mcp_urls: bool,
) -> McpManager {
    let mut manager = McpManager::default();
    for conn in connectors.iter().filter(|c| c.enabled) {
        let cfg = match &conn.transport {
            McpTransport::Stdio { command, args, env } => McpConfig::Stdio {
                command: command.clone(),
                args: args.clone(),
                env: env.clone(),
                cwd: Some(workspace.to_path_buf()),
            },
            McpTransport::Http { url, headers } => McpConfig::Http {
                url: url.clone(),
                bearer_token_env: None,
                headers: headers.clone(),
            },
        };
        if let Err(err) = manager
            .connect_with_policy(&conn.name, cfg, allow_private_mcp_urls)
            .await
        {
            let _ = events.send(TurnEvent::Warning {
                message: format!("MCP connector `{}` failed to connect: {err}", conn.name),
            });
        }
    }
    manager
}

/// Reasoning is returned with the completed turn. Track the start of each
/// attempt so a retry removes only the uncommitted tail from both streams.
#[derive(Default)]
struct StreamedReply {
    reasoning: String,
    committed_reasoning: usize,
    draft_text_bytes: usize,
}

impl StreamedReply {
    fn commit(&mut self) {
        self.committed_reasoning = self.reasoning.len();
        self.draft_text_bytes = 0;
    }

    fn discard_draft(&mut self) -> TurnEvent {
        let reasoning_bytes = self.reasoning.len() - self.committed_reasoning;
        self.reasoning.truncate(self.committed_reasoning);
        TurnEvent::DraftReset {
            text_bytes: std::mem::take(&mut self.draft_text_bytes),
            reasoning_bytes,
        }
    }
}

struct HarnessHook {
    session_id: String,
    turn_id: String,
    input: Arc<std::sync::OnceLock<octos_harness::PendingInput>>,
    events: mpsc::UnboundedSender<TurnEvent>,
    pending_approvals: PendingApprovalMap,
    pending_questions: PendingQuestionMap,
    session_allowed_tools: SessionAllowedMap,
    allow_saved_approval_scopes: bool,
    allow_user_questions: bool,
    cancel: CancellationToken,
    reply: StdMutex<StreamedReply>,
    tool_calls: StdMutex<Vec<ToolCallRecord>>,
    recorded_citations: Option<crate::notebook::RecordedCitations>,
    oasp_states: OaspStateMap,
    latest_oasp: StdMutex<LatestOaspTelemetry>,
}

#[async_trait]
impl ApprovalSink for HarnessHook {
    async fn approve(&self, call: &HarnessToolCall, workspace: &Path) -> bool {
        let already_allowed = self.allow_saved_approval_scopes
            && self
                .session_allowed_tools
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&self.session_id)
                .is_some_and(|set| set.contains(&call.name));
        let request_id = format!("apr_{}", Uuid::now_v7().simple());
        if already_allowed {
            let _ = self.events.send(TurnEvent::ApprovalAutoResolved {
                request_id,
                scope: call.name.clone(),
            });
            return true;
        }

        let (tx, rx) = oneshot::channel();
        self.pending_approvals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(request_id.clone(), (self.session_id.clone(), tx));

        struct PendingApprovalCleanup {
            pending_approvals: PendingApprovalMap,
            events: mpsc::UnboundedSender<TurnEvent>,
            request_id: String,
            resolved: bool,
        }

        impl Drop for PendingApprovalCleanup {
            fn drop(&mut self) {
                self.pending_approvals
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&self.request_id);
                if !self.resolved {
                    let _ = self.events.send(TurnEvent::ApprovalCancelled {
                        request_id: self.request_id.clone(),
                    });
                }
            }
        }

        let mut cleanup = PendingApprovalCleanup {
            pending_approvals: self.pending_approvals.clone(),
            events: self.events.clone(),
            request_id: request_id.clone(),
            resolved: false,
        };

        let approval = PendingApproval {
            request_id: request_id.clone(),
            session_id: self.session_id.clone(),
            turn_id: self.turn_id.clone(),
            tool_name: call.name.clone(),
            summary: format!("Run `{}` in {}", call.name, workspace.display()),
            input: call.arguments.clone(),
            created_at: Utc::now(),
        };
        let _ = self.events.send(TurnEvent::ApprovalRequested(approval));

        let decision = tokio::select! {
            _ = self.cancel.cancelled() => return false,
            res = rx => match res {
                Ok(d) => d,
                Err(_) => return false,
            }
        };

        cleanup.resolved = true;

        if self.allow_saved_approval_scopes && matches!(decision, ApprovalDecision::AllowSession) {
            self.session_allowed_tools
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .entry(self.session_id.clone())
                .or_default()
                .insert(call.name.clone());
        }
        let _ = self.events.send(TurnEvent::ApprovalDecided {
            request_id,
            decision,
        });
        !matches!(decision, ApprovalDecision::Deny)
    }
}

#[async_trait]
impl QuestionSink for HarnessHook {
    async fn ask(&self, questions: Vec<HarnessUserQuestion>) -> Option<Value> {
        let request_id = format!("qst_{}", Uuid::now_v7().simple());
        let (tx, rx) = oneshot::channel();
        self.pending_questions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(request_id.clone(), (self.session_id.clone(), tx));

        struct PendingQuestionCleanup {
            pending_questions: PendingQuestionMap,
            events: mpsc::UnboundedSender<TurnEvent>,
            request_id: String,
            resolved: bool,
        }

        impl Drop for PendingQuestionCleanup {
            fn drop(&mut self) {
                self.pending_questions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&self.request_id);
                if !self.resolved {
                    let _ = self.events.send(TurnEvent::UserQuestionCancelled {
                        request_id: self.request_id.clone(),
                    });
                }
            }
        }

        let mut cleanup = PendingQuestionCleanup {
            pending_questions: self.pending_questions.clone(),
            events: self.events.clone(),
            request_id: request_id.clone(),
            resolved: false,
        };

        let pending = PendingUserQuestion {
            request_id: request_id.clone(),
            session_id: self.session_id.clone(),
            turn_id: self.turn_id.clone(),
            questions: questions
                .into_iter()
                .map(|q| UserQuestionItem {
                    id: q.id,
                    question: q.question,
                    options: q.options,
                    multi_select: q.multi_select,
                })
                .collect(),
            created_at: Utc::now(),
        };
        let _ = self.events.send(TurnEvent::UserQuestionRequested(pending));

        let answers = tokio::select! {
            _ = self.cancel.cancelled() => return None,
            res = rx => match res {
                Ok(answers) => answers,
                Err(_) => return None,
            }
        };

        cleanup.resolved = true;
        let _ = self.events.send(TurnEvent::UserQuestionAnswered {
            request_id,
            answers: answers.clone(),
        });
        Some(answers)
    }
}

impl Hook for HarnessHook {
    fn pending_input(&self) -> Option<&octos_harness::PendingInput> {
        self.input.get()
    }

    fn on_input(&self, text: &str) {
        self.reply
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .commit();
        let _ = self.events.send(TurnEvent::SteerApplied {
            text: text.to_owned(),
        });
    }

    fn approvals(&self) -> Option<&dyn ApprovalSink> {
        Some(self)
    }

    fn questions(&self) -> Option<&dyn QuestionSink> {
        self.allow_user_questions.then_some(self)
    }

    fn event(&self, event: HarnessEvent) {
        match event {
            HarnessEvent::Text { text } => {
                if !text.is_empty() {
                    self.reply
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .draft_text_bytes += text.len();
                    let _ = self.events.send(TurnEvent::MessageDelta { delta: text });
                }
            }
            HarnessEvent::Reasoning { text } => {
                if !text.is_empty() {
                    self.reply
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .reasoning
                        .push_str(&text);
                    let _ = self.events.send(TurnEvent::ReasoningDelta { delta: text });
                }
            }
            HarnessEvent::Reset => {
                let reset = self
                    .reply
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .discard_draft();
                let _ = self.events.send(reset);
            }
            HarnessEvent::Warning { message } => {
                tracing::warn!(session_id = %self.session_id, turn_id = %self.turn_id, %message);
                let _ = self.events.send(TurnEvent::Warning { message });
            }
            HarnessEvent::ToolStarted { call } => {
                self.reply
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .commit();
                if let Ok(mut list) = self.tool_calls.lock() {
                    list.push(ToolCallRecord {
                        tool_call_id: call.id.clone(),
                        name: call.name.clone(),
                        arguments: call.arguments.clone(),
                        output: None,
                        is_error: false,
                    });
                }
                let _ = self.events.send(TurnEvent::ToolStarted {
                    tool_call_id: call.id,
                    name: call.name,
                    arguments: call.arguments,
                });
            }
            HarnessEvent::ToolProgress { id, output } => {
                let _ = self.events.send(TurnEvent::ToolProgress {
                    tool_call_id: id,
                    output,
                });
            }
            HarnessEvent::Deliverable { path } => {
                let p = Path::new(&path);
                let filename = p
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(&path)
                    .to_string();
                let ext = p
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(str::to_ascii_lowercase)
                    .unwrap_or_default();
                let mime_type = if ext.is_empty() {
                    None
                } else {
                    Some(crate::notebook_chunk::guess_mime(&ext).to_string())
                };
                let _ = self.events.send(TurnEvent::FileAttached {
                    handle: path,
                    filename,
                    mime_type,
                });
            }
            HarnessEvent::ToolFinished {
                id,
                name,
                output,
                is_error,
            } => {
                if let Ok(mut list) = self.tool_calls.lock()
                    && let Some(rec) = list.iter_mut().rev().find(|r| r.tool_call_id == id)
                {
                    rec.output = Some(output.clone());
                    rec.is_error = is_error;
                }
                let _ = self.events.send(TurnEvent::ToolCompleted {
                    tool_call_id: id,
                    name,
                    output,
                    is_error,
                });
            }
            HarnessEvent::Telemetry { data } => {
                tracing::info!(
                    session_id = %self.session_id,
                    turn_id = %self.turn_id,
                    %data,
                    "LLM telemetry"
                );
                let server_ctx_id = data
                    .get("output_ctx_id")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                let cp = data.get("semantic_checkpoint");
                let restored_boundary_id = cp
                    .and_then(|v| v.get("restored_boundary_id"))
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                let restored_prefix_tokens = cp
                    .and_then(|v| v.get("restored_prefix_tokens"))
                    .and_then(Value::as_u64);
                let re_prefill_tokens = cp
                    .and_then(|v| v.get("re_prefill_tokens"))
                    .and_then(Value::as_u64);
                let anchor_count = cp
                    .and_then(|v| v.get("anchor_count"))
                    .and_then(Value::as_u64)
                    .map(|n| n as usize);
                let tok_per_s = data
                    .pointer("/timing/tok_per_s")
                    .and_then(Value::as_f64)
                    .filter(|v| v.is_finite() && *v > 0.0);
                if let Ok(mut latest) = self.latest_oasp.lock() {
                    if server_ctx_id.is_some() {
                        latest.server_ctx_id.clone_from(&server_ctx_id);
                    }
                    if restored_boundary_id.is_some() {
                        latest
                            .restored_boundary_id
                            .clone_from(&restored_boundary_id);
                    }
                    if restored_prefix_tokens.is_some() {
                        latest.restored_prefix_tokens = restored_prefix_tokens;
                    }
                    if re_prefill_tokens.is_some() {
                        latest.re_prefill_tokens = re_prefill_tokens;
                    }
                    if anchor_count.is_some() {
                        latest.anchor_count = anchor_count;
                    }
                    if tok_per_s.is_some() {
                        latest.tok_per_s = tok_per_s;
                    }
                }
                if let Ok(mut states) = self.oasp_states.lock()
                    && let Some(st) = states.get_mut(&self.session_id)
                {
                    if data.get("model").and_then(Value::as_str) == Some(st.provider.model()) {
                        st.last_max_output_tokens = data
                            .get("max_output_tokens")
                            .and_then(Value::as_u64)
                            .and_then(|value| u32::try_from(value).ok());
                    }
                    if server_ctx_id.is_some() {
                        st.server_ctx_id = server_ctx_id;
                    }
                    if restored_boundary_id.is_some() {
                        st.restored_boundary_id = restored_boundary_id;
                    }
                    if restored_prefix_tokens.is_some() {
                        st.restored_prefix_tokens = restored_prefix_tokens;
                    }
                    if re_prefill_tokens.is_some() {
                        st.re_prefill_tokens = re_prefill_tokens;
                    }
                    if anchor_count.is_some() {
                        st.anchor_count = anchor_count;
                    }
                    if tok_per_s.is_some() {
                        st.tok_per_s = tok_per_s;
                    }
                }
            }
            HarnessEvent::Truncated {
                how,
                max_output_tokens,
                reasoning_off,
            } => tracing::info!(
                session_id = %self.session_id,
                turn_id = %self.turn_id,
                how,
                max_output_tokens,
                reasoning_off,
                "Output truncated"
            ),
            HarnessEvent::Compacted {
                how,
                usage,
                tokens_before,
                tokens_after,
                messages,
            } => {
                tracing::info!(
                    session_id = %self.session_id,
                    turn_id = %self.turn_id,
                    how,
                    tokens_before,
                    tokens_after,
                    messages,
                    input_tokens = usage.input_tokens,
                    output_tokens = usage.output_tokens,
                    cache_read_tokens = usage.cache_read_tokens,
                    "Context compacted"
                );
                let _ = self.events.send(TurnEvent::ProgressUpdated {
                    message: format!("Compacted session context ({messages} messages retained)"),
                    percent: None,
                });
            }
            HarnessEvent::ModelResponse {
                iteration,
                reason,
                usage,
                tool_calls,
                tool_names,
                ..
            } => {
                tracing::info!(
                    session_id = %self.session_id,
                    turn_id = %self.turn_id,
                    iteration,
                    stop_reason = ?reason,
                    tool_calls,
                    tool_names = %tool_names.join(","),
                    input_tokens = usage.input_tokens,
                    output_tokens = usage.output_tokens,
                    cache_read_tokens = usage.cache_read_tokens,
                    "LLM response received"
                );
                let latest_oasp = self
                    .latest_oasp
                    .lock()
                    .map(|g| g.clone())
                    .unwrap_or_default();
                if let Ok(mut states) = self.oasp_states.lock()
                    && let Some(st) = states.get_mut(&self.session_id)
                {
                    st.cache_read_tokens = usage.cache_read_tokens;
                    st.input_tokens = usage.input_tokens;
                }
                let _ = self.events.send(TurnEvent::ModelResponse {
                    iteration,
                    stop_reason: format!("{reason:?}"),
                    tool_calls,
                    usage: TurnUsage {
                        input_tokens: usage.input_tokens,
                        output_tokens: usage.output_tokens,
                        cache_read_tokens: usage.cache_read_tokens,
                        cache_write_tokens: 0,
                        semantic_boundary_id: latest_oasp.restored_boundary_id,
                        semantic_restored_tokens: latest_oasp.restored_prefix_tokens,
                        semantic_anchor_count: latest_oasp.anchor_count,
                        tok_per_s: latest_oasp.tok_per_s,
                    },
                });
            }
            HarnessEvent::Terminal { result } => match result {
                Ok(mut res) => {
                    let reasoning = self
                        .reply
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .reasoning
                        .clone();
                    let reasoning = (!reasoning.is_empty()).then_some(reasoning);
                    let tool_calls = self
                        .tool_calls
                        .lock()
                        .ok()
                        .map(|v| v.clone())
                        .unwrap_or_default();
                    let latest_oasp = self
                        .latest_oasp
                        .lock()
                        .map(|g| g.clone())
                        .unwrap_or_default();
                    let citations = crate::notebook::finalize_turn_reply(
                        &mut res.text,
                        self.recorded_citations.as_ref(),
                        &self.events,
                    );
                    let _ = self.events.send(TurnEvent::Completed {
                        content: res.text,
                        reasoning,
                        tool_calls,
                        citations,
                        usage: Some(TurnUsage {
                            input_tokens: res.usage.input_tokens,
                            output_tokens: res.usage.output_tokens,
                            cache_read_tokens: res.usage.cache_read_tokens,
                            cache_write_tokens: 0,
                            semantic_boundary_id: latest_oasp.restored_boundary_id,
                            semantic_restored_tokens: latest_oasp.restored_prefix_tokens,
                            semantic_anchor_count: latest_oasp.anchor_count,
                            tok_per_s: latest_oasp.tok_per_s,
                        }),
                    });
                }
                Err(err) => {
                    let tool_calls = self
                        .tool_calls
                        .lock()
                        .ok()
                        .map(|v| v.clone())
                        .unwrap_or_default();
                    let latest_oasp = self
                        .latest_oasp
                        .lock()
                        .map(|g| g.clone())
                        .unwrap_or_default();
                    let _ = self.events.send(TurnEvent::Error {
                        message: format!("[{}] {}", err.code, err.message),
                        tool_calls,
                        usage: Some(TurnUsage {
                            input_tokens: err.usage.input_tokens,
                            output_tokens: err.usage.output_tokens,
                            cache_read_tokens: err.usage.cache_read_tokens,
                            cache_write_tokens: 0,
                            semantic_boundary_id: latest_oasp.restored_boundary_id,
                            semantic_restored_tokens: latest_oasp.restored_prefix_tokens,
                            semantic_anchor_count: latest_oasp.anchor_count,
                            tok_per_s: latest_oasp.tok_per_s,
                        }),
                    });
                }
            },
        }
    }
}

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
                    config.tools = Some(vec![
                        "read_file".into(),
                        "search".into(),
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

            let ws_path = PathBuf::from(&req.workspace_root);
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
            let (mut agent, recorded_citations) =
                crate::notebook::build_turn_agent(store.as_ref(), &req, provider, config, mcp);
            if !strict
                && let Some(ref mgr) = memory_manager
            {
                let profile_id = req
                    .actor_user_id
                    .as_deref()
                    .unwrap_or(crate::auth::SOLO_USER_ID);
                if let Ok(mem_handle) = mgr.handle_for_profile(profile_id) {
                    agent = agent.with_memory(mem_handle);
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

            let turn_input = crate::notebook::decorate_turn_input(store.as_ref(), &req);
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
            let sources = req
                .notebook
                .filter(|_| strict)
                .map(|nb| nb.source_ids.into_iter().collect());
            if session.select_history(sources, &req.history)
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
            let _ = agent
                .turn_blocks(&mut session.harness, prompt_blocks, &hook, &cancel)
                .await;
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
                    let _ = tx.send(decision);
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
                description: Some("Run a shell command in the workspace".into()),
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
                name: "subagent".into(),
                source: "builtin".into(),
                description: Some("Delegate a focused task to a child agent context".into()),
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
        ]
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
            inline_images += 1;
            blocks.push(HarnessBlock::Image {
                media_type: mime.to_string(),
                data: base64::engine::general_purpose::STANDARD.encode(bytes),
            });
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
mod tests {
    use super::*;
    use futures::stream::{self, BoxStream};
    use octos_llm::{Block, Event, Request, StopReason, ToolCall, Usage};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn retry_discards_only_the_current_draft_after_a_tool_or_steer() {
        let mut reply = StreamedReply {
            reasoning: "已完成".into(),
            draft_text_bytes: "进度".len(),
            ..StreamedReply::default()
        };
        reply.commit();
        reply.reasoning.push_str("草稿");
        reply.draft_text_bytes += "abc".len();
        assert!(matches!(
            reply.discard_draft(),
            TurnEvent::DraftReset {
                text_bytes: 3,
                reasoning_bytes: 6
            }
        ));
        assert_eq!(reply.reasoning, "已完成");
        assert_eq!(reply.draft_text_bytes, 0);
    }

    #[test]
    fn strict_notebook_history_only_survives_compatible_selections() {
        let dir = tempfile::tempdir().unwrap();
        let transcript: Vec<MessageRecord> = serde_json::from_value(json!([{
            "id": "m1", "session_id": "s", "seq": 1, "role": "assistant",
            "content": "The tag says Saffron.", "created_at": "2026-12-27T00:00:00Z"
        }]))
        .unwrap();
        let mut session = SessionState {
            harness: HarnessSession::new(dir.path())
                .unwrap()
                .with_history(convert_history(&transcript)),
            strict_sources: None,
        };
        let ridge = HashSet::from(["ridge".to_string()]);
        let both = HashSet::from(["lagoon".to_string(), "ridge".to_string()]);
        assert!(session.select_history(Some(ridge.clone()), &transcript));
        assert!(session.harness.history().is_empty());
        session
            .harness
            .replace_history(convert_history(&transcript));
        assert!(!session.select_history(Some(ridge), &transcript));
        assert!(!session.select_history(Some(both), &transcript));
        assert_eq!(session.harness.history().len(), 1);
        let lagoon = HashSet::from(["lagoon".to_string()]);
        assert!(session.select_history(Some(lagoon), &transcript));
        assert!(session.harness.history().is_empty());
        assert!(session.select_history(None, &transcript));
        assert_eq!(session.harness.history().len(), 1);
    }

    struct ScriptedProvider {
        step: AtomicUsize,
    }

    impl LlmProvider for ScriptedProvider {
        fn stream(&self, _request: Request) -> BoxStream<'static, Result<Event, octos_llm::Error>> {
            let n = self.step.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                let call = ToolCall {
                    id: "call_1".into(),
                    name: "write_file".into(),
                    arguments: json!({ "path": "hello.txt", "content": "hi from harness" }),
                    signature: None,
                    invalid_arguments: false,
                };
                Box::pin(stream::iter(vec![
                    Ok(Event::Usage(Usage {
                        input_tokens: 10,
                        output_tokens: 5,
                        cache_read_tokens: 0,
                    })),
                    Ok(Event::Done {
                        reason: StopReason::ToolUse,
                        blocks: vec![Block::ToolCall(call)],
                    }),
                ]))
            } else {
                Box::pin(stream::iter(vec![
                    Ok(Event::TextDelta("Wrote hello.txt".into())),
                    Ok(Event::Usage(Usage {
                        input_tokens: 20,
                        output_tokens: 4,
                        cache_read_tokens: 5,
                    })),
                    Ok(Event::Done {
                        reason: StopReason::EndTurn,
                        blocks: vec![Block::Text {
                            text: "Wrote hello.txt".into(),
                        }],
                    }),
                ]))
            }
        }
    }

    #[tokio::test]
    async fn harness_backend_streams_events_and_resolves_approval() {
        let dir = tempfile::tempdir().unwrap();
        let backend = Arc::new(HarnessTurnBackend::with_provider(Arc::new(
            ScriptedProvider {
                step: AtomicUsize::new(0),
            },
        )));
        let (tx, mut rx) = mpsc::channel(64);
        let req = TurnRequest {
            session_id: "ses_test".into(),
            turn_id: "trn_test".into(),
            workspace_root: dir.path().to_string_lossy().to_string(),
            input: "create hello.txt".into(),
            media: Vec::new(),
            actor_user_id: None,
            actor_is_admin: false,
            history: Vec::new(),
            permission_profile: PermissionProfile::Sandbox,
            approval_scopes: Vec::new(),
            allow_saved_approval_scopes: true,
            allow_user_questions: true,
            model: Some("test-model".into()),
            effort: Some("medium".into()),
            llm_route: None,
            fallback_routes: Vec::new(),
            mcp_connectors: Vec::new(),
            notebook: None,
        };

        let _handle = backend.start_turn(req, tx).await.unwrap();

        let mut saw_approval = false;
        let mut completed_text = None;
        let mut saw_tool_done = false;
        while let Some(ev) = rx.recv().await {
            match ev {
                TurnEvent::ApprovalRequested(apr) => {
                    saw_approval = true;
                    assert_eq!(apr.tool_name, "write_file");
                    backend
                        .respond_approval(
                            &apr.session_id,
                            &apr.request_id,
                            ApprovalDecision::AllowOnce,
                        )
                        .await
                        .unwrap();
                }
                TurnEvent::ToolCompleted {
                    name,
                    output,
                    is_error,
                    ..
                } => {
                    assert_eq!(name, "write_file");
                    assert!(!is_error);
                    assert!(
                        !output.is_empty(),
                        "tool/completed should include output preview"
                    );
                    saw_tool_done = true;
                }
                TurnEvent::Completed { content, usage, .. } => {
                    completed_text = Some(content);
                    let u = usage.expect("usage present");
                    assert_eq!(u.cache_read_tokens, 5);
                    break;
                }
                TurnEvent::Error { message, .. } => panic!("unexpected error: {message}"),
                _ => {}
            }
        }

        assert!(saw_approval);
        assert!(saw_tool_done);
        assert_eq!(completed_text.as_deref(), Some("Wrote hello.txt"));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("hello.txt")).unwrap(),
            "hi from harness"
        );
    }

    #[tokio::test]
    async fn harness_backend_loads_memory_from_data_dir_and_emits_failover_warning() {
        struct CaptureSystemProvider {
            seen_system: Arc<StdMutex<String>>,
        }
        impl LlmProvider for CaptureSystemProvider {
            fn stream(
                &self,
                request: Request,
            ) -> BoxStream<'static, Result<Event, octos_llm::Error>> {
                *self.seen_system.lock().unwrap() = request.system;
                Box::pin(stream::iter(vec![
                    Ok(Event::TextDelta("ok".into())),
                    Ok(Event::Done {
                        reason: StopReason::EndTurn,
                        blocks: vec![Block::Text { text: "ok".into() }],
                    }),
                ]))
            }
        }

        let ws = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(ws.path().join(".octos")).unwrap();
        std::fs::write(ws.path().join(".octos/MEMORY.md"), "project-fact-42").unwrap();
        std::fs::write(data.path().join("MEMORY.md"), "global-fact-99").unwrap();

        let seen_system = Arc::new(StdMutex::new(String::new()));
        let failing_primary = NamedProvider::new("primary/429", Arc::new(FailingPrimary));
        let working_backup = NamedProvider::new(
            "backup/ok",
            Arc::new(CaptureSystemProvider {
                seen_system: seen_system.clone(),
            }),
        );

        let (warn_tx, mut warn_rx) = mpsc::unbounded_channel();
        let fp = FallbackProvider::new(failing_primary, vec![working_backup]).with_on_failover(
            move |ev| {
                let _ = warn_tx.send(ev);
            },
        );

        let backend = HarnessTurnBackend::with_provider(Arc::new(fp))
            .with_allow_full_permission(true)
            .with_data_dir(data.path().to_path_buf());
        let (tx, mut rx) = mpsc::channel(32);
        let req = TurnRequest {
            session_id: "ses_mem".into(),
            turn_id: "trn_mem".into(),
            workspace_root: ws.path().to_string_lossy().to_string(),
            input: "hello".into(),
            media: Vec::new(),
            actor_user_id: None,
            actor_is_admin: false,
            history: Vec::new(),
            permission_profile: PermissionProfile::Full,
            approval_scopes: Vec::new(),
            allow_saved_approval_scopes: true,
            allow_user_questions: true,
            model: None,
            effort: None,
            llm_route: None,
            fallback_routes: Vec::new(),
            mcp_connectors: Vec::new(),
            notebook: None,
        };
        let _handle = backend.start_turn(req, tx).await.unwrap();
        while let Some(ev) = rx.recv().await {
            if matches!(ev, TurnEvent::Completed { .. }) {
                break;
            }
        }

        let sys = seen_system.lock().unwrap().clone();
        assert!(sys.contains("project-fact-42"));
        assert!(sys.contains("global-fact-99"));
        let failover = warn_rx.try_recv().expect("failover event emitted");
        assert_eq!(failover.from, "primary/429");
        assert_eq!(failover.to, "backup/ok");
    }

    #[tokio::test]
    async fn a_session_keeps_its_provider_while_its_routes_stay_the_same() {
        let strict_backend = HarnessTurnBackend::new();
        let backend = HarnessTurnBackend::new().with_allow_private_mcp_urls(true);
        let ask = |session: &str, model: &str| TurnRequest {
            session_id: session.into(),
            turn_id: "trn".into(),
            workspace_root: ".".into(),
            input: "hello".into(),
            media: Vec::new(),
            actor_user_id: None,
            actor_is_admin: false,
            history: Vec::new(),
            permission_profile: PermissionProfile::Full,
            approval_scopes: Vec::new(),
            allow_saved_approval_scopes: true,
            allow_user_questions: true,
            model: None,
            effort: None,
            llm_route: Some(LlmRouteSecret {
                config: octos_ui_protocol::LlmRouteConfig {
                    id: "route".into(),
                    profile_id: "profile".into(),
                    provider: "oasp".into(),
                    label: "local".into(),
                    base_url: "ws://127.0.0.1:9/ws".into(),
                    api_key_masked: None,
                    has_api_key: false,
                    models: vec![model.into()],
                    is_default: true,
                },
                api_key: None,
            }),
            fallback_routes: Vec::new(),
            mcp_connectors: Vec::new(),
            notebook: None,
        };

        // Fail-closed default must block loopback OASP, unix:// sockets, and cloud metadata SSRF.
        assert!(
            strict_backend
                .resolve_provider(&ask("a", "one"))
                .await
                .is_err(),
            "default fail-closed backend must reject loopback OASP route"
        );
        let mut unix_req = ask("a", "one");
        unix_req.llm_route.as_mut().unwrap().config.base_url = "unix:///var/run/docker.sock".into();
        assert!(
            strict_backend.resolve_provider(&unix_req).await.is_err(),
            "default fail-closed backend must reject unix:// OASP socket route"
        );
        let mut meta_req = ask("a", "one");
        meta_req.llm_route.as_mut().unwrap().config.provider = "openai".into();
        meta_req.llm_route.as_mut().unwrap().config.base_url =
            "http://169.254.169.254/latest/meta-data".into();
        assert!(
            strict_backend.resolve_provider(&meta_req).await.is_err(),
            "default fail-closed backend must reject metadata SSRF HTTP route"
        );

        let first = backend
            .resolve_provider(&ask("a", "one"))
            .await
            .unwrap()
            .provider;
        // An `oasp` route is one whose provider has contexts to keep.
        assert!(first.control().is_some());
        assert!(Arc::ptr_eq(
            &first,
            &backend
                .resolve_provider(&ask("a", "one"))
                .await
                .unwrap()
                .provider
        ));
        // Another session has its own, and so has a turn on another model.
        assert!(!Arc::ptr_eq(
            &first,
            &backend
                .resolve_provider(&ask("b", "one"))
                .await
                .unwrap()
                .provider
        ));
        let other = backend
            .resolve_provider(&ask("a", "two"))
            .await
            .unwrap()
            .provider;
        assert!(!Arc::ptr_eq(&first, &other));
        assert!(Arc::ptr_eq(
            &other,
            &backend
                .resolve_provider(&ask("a", "two"))
                .await
                .unwrap()
                .provider
        ));
        // A closed session keeps nothing.
        backend.close_session("a").await;
        assert!(!Arc::ptr_eq(
            &other,
            &backend
                .resolve_provider(&ask("a", "two"))
                .await
                .unwrap()
                .provider
        ));
    }

    struct FailingPrimary;
    impl LlmProvider for FailingPrimary {
        fn stream(&self, _request: Request) -> BoxStream<'static, Result<Event, octos_llm::Error>> {
            Box::pin(stream::iter(vec![Err(octos_llm::Error::Http {
                status: 529,
                message: "overloaded".into(),
            })]))
        }
    }

    #[cfg(unix)]
    fn pid_is_alive(pid: u32) -> bool {
        if Path::new("/proc").is_dir() {
            let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
                return false;
            };
            // /proc/<pid>/stat format: "<pid> (<comm>) <state> ..."
            if let Some(rest) = stat.rsplit_once(')') {
                let state = rest.1.trim_start().chars().next();
                return !matches!(state, Some('Z' | 'X'));
            }
            return true;
        }
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    #[cfg(unix)]
    async fn wait_for_pid_file(path: &Path) -> u32 {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if let Ok(raw) = std::fs::read_to_string(path)
                && let Ok(pid) = raw.trim().parse::<u32>()
            {
                return pid;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for pid file {}",
                path.display()
            );
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    }

    #[cfg(unix)]
    async fn wait_until_pid_dead(pid: u32) -> bool {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            if !pid_is_alive(pid) {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        }
        !pid_is_alive(pid)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn turn_interrupt_preserves_prior_background_jobs_and_close_or_shutdown_reaps_them() {
        struct ExecSequenceProvider {
            step: AtomicUsize,
            bg_a_script: String,
            fg_a_script: String,
            bg_b_script: String,
        }

        impl LlmProvider for ExecSequenceProvider {
            fn stream(
                &self,
                _request: Request,
            ) -> BoxStream<'static, Result<Event, octos_llm::Error>> {
                let n = self.step.fetch_add(1, Ordering::SeqCst);
                match n {
                    // Session A, Turn 1: start background process group
                    0 => {
                        let call = ToolCall {
                            id: "call_bg_a".into(),
                            name: "exec_command".into(),
                            arguments: json!({
                                "command": self.bg_a_script,
                                "background": true
                            }),
                            signature: None,
                            invalid_arguments: false,
                        };
                        Box::pin(stream::iter(vec![Ok(Event::Done {
                            reason: StopReason::ToolUse,
                            blocks: vec![Block::ToolCall(call)],
                        })]))
                    }
                    1 => Box::pin(stream::iter(vec![Ok(Event::Done {
                        reason: StopReason::EndTurn,
                        blocks: vec![Block::Text {
                            text: "bg_a started".into(),
                        }],
                    })])),
                    // Session B, Turn 1: start background process group
                    2 => {
                        let call = ToolCall {
                            id: "call_bg_b".into(),
                            name: "exec_command".into(),
                            arguments: json!({
                                "command": self.bg_b_script,
                                "background": true
                            }),
                            signature: None,
                            invalid_arguments: false,
                        };
                        Box::pin(stream::iter(vec![Ok(Event::Done {
                            reason: StopReason::ToolUse,
                            blocks: vec![Block::ToolCall(call)],
                        })]))
                    }
                    3 => Box::pin(stream::iter(vec![Ok(Event::Done {
                        reason: StopReason::EndTurn,
                        blocks: vec![Block::Text {
                            text: "bg_b started".into(),
                        }],
                    })])),
                    // Session A, Turn 2: start a long foreground command that will be interrupted
                    _ => {
                        let call = ToolCall {
                            id: "call_fg_a".into(),
                            name: "exec_command".into(),
                            arguments: json!({
                                "command": self.fg_a_script,
                                "background": false,
                                "timeout_ms": 30_000
                            }),
                            signature: None,
                            invalid_arguments: false,
                        };
                        Box::pin(stream::iter(vec![Ok(Event::Done {
                            reason: StopReason::ToolUse,
                            blocks: vec![Block::ToolCall(call)],
                        })]))
                    }
                }
            }
        }

        let ws = tempfile::tempdir().unwrap();
        let ws_str = ws.path().to_string_lossy().to_string();
        let bg_a_shell = ws.path().join("bg_a_shell.pid");
        let bg_a_child = ws.path().join("bg_a_child.pid");
        let fg_a_pid_file = ws.path().join("fg_a.pid");
        let bg_b_shell = ws.path().join("bg_b_shell.pid");
        let bg_b_child = ws.path().join("bg_b_child.pid");

        let provider = Arc::new(ExecSequenceProvider {
            step: AtomicUsize::new(0),
            bg_a_script: format!(
                "sleep 60 & echo $! > {} && echo $$ > {} && wait",
                bg_a_child.display(),
                bg_a_shell.display()
            ),
            fg_a_script: format!("echo $$ > {} && exec sleep 60", fg_a_pid_file.display()),
            bg_b_script: format!(
                "sleep 60 & echo $! > {} && echo $$ > {} && wait",
                bg_b_child.display(),
                bg_b_shell.display()
            ),
        });
        let backend =
            Arc::new(HarnessTurnBackend::with_provider(provider).with_allow_full_permission(true));

        let make_req = |sid: &str, tid: &str, input: &str| TurnRequest {
            session_id: sid.into(),
            turn_id: tid.into(),
            workspace_root: ws_str.clone(),
            input: input.into(),
            media: Vec::new(),
            actor_user_id: None,
            actor_is_admin: false,
            history: Vec::new(),
            permission_profile: PermissionProfile::Full,
            approval_scopes: Vec::new(),
            allow_saved_approval_scopes: true,
            allow_user_questions: true,
            model: None,
            effort: None,
            llm_route: None,
            fallback_routes: Vec::new(),
            mcp_connectors: Vec::new(),
            notebook: None,
        };

        // Start persistent background process group in session A (Turn 1)
        let (tx1, mut rx1) = mpsc::channel(32);
        let _h1 = backend
            .start_turn(make_req("ses_a", "trn_a1", "start bg a"), tx1)
            .await
            .unwrap();
        while let Some(ev) = rx1.recv().await {
            if matches!(ev, TurnEvent::Completed { .. }) {
                break;
            }
        }
        let pid_bg_a_shell = wait_for_pid_file(&bg_a_shell).await;
        let pid_bg_a_child = wait_for_pid_file(&bg_a_child).await;
        assert!(pid_is_alive(pid_bg_a_shell));
        assert!(pid_is_alive(pid_bg_a_child));

        // Start persistent background process group in session B (Turn 1)
        let (tx2, mut rx2) = mpsc::channel(32);
        let _h2 = backend
            .start_turn(make_req("ses_b", "trn_b1", "start bg b"), tx2)
            .await
            .unwrap();
        while let Some(ev) = rx2.recv().await {
            if matches!(ev, TurnEvent::Completed { .. }) {
                break;
            }
        }
        let pid_bg_b_shell = wait_for_pid_file(&bg_b_shell).await;
        let pid_bg_b_child = wait_for_pid_file(&bg_b_child).await;
        assert!(pid_is_alive(pid_bg_b_shell));
        assert!(pid_is_alive(pid_bg_b_child));

        // Session A, Turn 2: start foreground command and interrupt via turn/interrupt
        let (tx3, mut rx3) = mpsc::channel(32);
        let h3 = backend
            .start_turn(make_req("ses_a", "trn_a2", "run foreground"), tx3)
            .await
            .unwrap();
        let pid_fg_a = wait_for_pid_file(&fg_a_pid_file).await;
        assert!(pid_is_alive(pid_fg_a));

        h3.cancel();
        let mut saw_error = false;
        while let Some(ev) = rx3.recv().await {
            if matches!(ev, TurnEvent::Error { .. }) {
                saw_error = true;
                break;
            }
        }
        assert!(saw_error, "interrupted turn should emit TurnEvent::Error");
        assert!(
            wait_until_pid_dead(pid_fg_a).await,
            "foreground command should be killed on turn/interrupt"
        );
        assert!(
            pid_is_alive(pid_bg_a_shell) && pid_is_alive(pid_bg_a_child),
            "prior-turn background process group must survive turn/interrupt"
        );

        // Deleting session A reaps session A's background process group without affecting session B
        backend.close_session("ses_a").await;
        assert!(wait_until_pid_dead(pid_bg_a_shell).await);
        assert!(wait_until_pid_dead(pid_bg_a_child).await);
        assert!(pid_is_alive(pid_bg_b_shell) && pid_is_alive(pid_bg_b_child));

        // Server shutdown reaps all remaining session background process groups
        backend.shutdown().await;
        assert!(wait_until_pid_dead(pid_bg_b_shell).await);
        assert!(wait_until_pid_dead(pid_bg_b_child).await);
    }

    #[tokio::test]
    async fn failed_turn_persists_tool_calls_and_emits_model_response_usage() {
        struct ToolThenFailProvider {
            step: AtomicUsize,
        }
        impl LlmProvider for ToolThenFailProvider {
            fn stream(
                &self,
                _request: Request,
            ) -> BoxStream<'static, Result<Event, octos_llm::Error>> {
                let n = self.step.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    let call = ToolCall {
                        id: "call_fail_1".into(),
                        name: "write_file".into(),
                        arguments: json!({ "path": "step1.txt", "content": "persisted" }),
                        signature: None,
                        invalid_arguments: false,
                    };
                    Box::pin(stream::iter(vec![
                        Ok(Event::Usage(Usage {
                            input_tokens: 42,
                            output_tokens: 13,
                            cache_read_tokens: 7,
                        })),
                        Ok(Event::Done {
                            reason: StopReason::ToolUse,
                            blocks: vec![Block::ToolCall(call)],
                        }),
                    ]))
                } else {
                    Box::pin(stream::iter(vec![
                        Ok(Event::TextDelta("Halfway through...".into())),
                        Err(octos_llm::Error::Interrupted(
                            "simulated stream drop".into(),
                        )),
                    ]))
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("workspace");
        std::fs::create_dir_all(&ws).unwrap();
        let store = Arc::new(octos_store::Store::open(dir.path()).unwrap());
        let mut cfg = crate::ServerConfig::new("127.0.0.1:0".parse().unwrap(), true, ws.clone());
        cfg.allow_missing_connect_info_for_tests = true;
        let backend = Arc::new(HarnessTurnBackend::with_provider(Arc::new(
            ToolThenFailProvider {
                step: AtomicUsize::new(0),
            },
        )));
        let state = crate::AppState::new(cfg, store, backend);

        let user = state
            .store
            .ensure_user_with_id(
                "usr_test",
                "test@octos.local",
                "Tester",
                octos_ui_protocol::UserRole::Admin,
            )
            .unwrap();
        let identity = crate::AuthIdentity {
            user: user.clone(),
            is_admin_token: false,
            raw_token: None,
        };
        let (sess, _) = state
            .store
            .open_or_create_session(
                None,
                &user.id,
                &user.id,
                &ws.to_string_lossy(),
                None,
                Some("Failed turn persistence"),
            )
            .unwrap();
        state
            .store
            .update_session_permission(&sess.session_id, PermissionProfile::Full)
            .unwrap();

        let mut events_rx = state.hub.subscribe_events();
        crate::rpc::dispatch(
            &state,
            &identity,
            octos_ui_protocol::methods::TURN_START,
            json!({ "session_id": sess.session_id, "input": "write step1.txt then fail" }),
        )
        .await
        .unwrap();

        let mut saw_model_response = false;
        let mut saw_turn_error = false;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            let ev = tokio::time::timeout(std::time::Duration::from_secs(2), events_rx.recv())
                .await
                .unwrap()
                .unwrap();
            if ev.session_id != sess.session_id {
                continue;
            }
            if ev.notification.method == octos_ui_protocol::events::MODEL_RESPONSE {
                let payload = &ev.notification.params["payload"];
                assert_eq!(payload["iteration"], 1);
                assert_eq!(payload["tool_calls"], 1);
                assert_eq!(payload["usage"]["input_tokens"], 42);
                assert_eq!(payload["usage"]["output_tokens"], 13);
                assert_eq!(payload["usage"]["cache_read_tokens"], 7);
                saw_model_response = true;
            } else if ev.notification.method == octos_ui_protocol::events::TURN_ERROR {
                let payload = &ev.notification.params["payload"];
                assert_eq!(payload["usage"]["input_tokens"], 42);
                saw_turn_error = true;
                break;
            }
        }
        assert!(
            saw_model_response,
            "should emit per-response model/response usage"
        );
        assert!(saw_turn_error, "should emit turn/error");

        // Wait briefly for turn cleanup to finish
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let messages = state
            .store
            .list_messages_after(&sess.session_id, 0)
            .unwrap();
        assert_eq!(
            messages.len(),
            2,
            "failed turn should persist partial assistant message"
        );
        let assistant = &messages[1];
        assert_eq!(assistant.role, "assistant");
        assert_eq!(assistant.content, "Halfway through...");
        assert_eq!(assistant.tool_calls.len(), 1);
        assert_eq!(assistant.tool_calls[0].name, "write_file");
        assert!(assistant.tool_calls[0].output.is_some());
        assert!(!assistant.tool_calls[0].is_error);

        // Usage must be recorded exactly once (no double counting).
        let totals = state.store.usage_summary(&user.id, None).unwrap().totals;
        assert_eq!(totals.input_tokens, 42);
        assert_eq!(totals.output_tokens, 13);
        assert_eq!(totals.cache_read_tokens, 7);
        assert_eq!(totals.turns, 1);

        // Rehydrating history across server restart preserves tool_call + tool_result + partial text.
        let restored = convert_history(&messages);
        assert_eq!(restored.len(), 4);
        assert_eq!(restored[0].role, HarnessRole::User);
        assert_eq!(restored[1].role, HarnessRole::Assistant);
        assert!(matches!(restored[1].blocks[0], Block::ToolCall(_)));
        assert_eq!(restored[2].role, HarnessRole::User);
        assert!(matches!(restored[2].blocks[0], Block::ToolResult { .. }));
        assert_eq!(restored[3].role, HarnessRole::Assistant);
        assert!(matches!(
            &restored[3].blocks[0],
            Block::Text { text } if text == "Halfway through..."
        ));
    }

    #[tokio::test]
    async fn cross_session_respond_approval_rejected_and_single_approval_decided_event() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("workspace");
        std::fs::create_dir_all(&ws).unwrap();
        let store = Arc::new(octos_store::Store::open(dir.path()).unwrap());
        let mut cfg = crate::ServerConfig::new("127.0.0.1:0".parse().unwrap(), true, ws.clone());
        cfg.allow_missing_connect_info_for_tests = true;
        let backend = Arc::new(HarnessTurnBackend::with_provider(Arc::new(
            ScriptedProvider {
                step: AtomicUsize::new(0),
            },
        )));
        let state = crate::AppState::new(cfg, store, backend.clone());

        let user = state
            .store
            .ensure_user_with_id(
                "usr_apr",
                "apr@octos.local",
                "Owner",
                octos_ui_protocol::UserRole::Admin,
            )
            .unwrap();
        let identity = crate::AuthIdentity {
            user: user.clone(),
            is_admin_token: false,
            raw_token: None,
        };
        let (victim_sess, _) = state
            .store
            .open_or_create_session(
                None,
                &user.id,
                &user.id,
                &ws.to_string_lossy(),
                None,
                Some("Victim"),
            )
            .unwrap();
        let (other_sess, _) = state
            .store
            .open_or_create_session(
                None,
                &user.id,
                &user.id,
                &ws.to_string_lossy(),
                None,
                Some("Other"),
            )
            .unwrap();

        let mut events_rx = state.hub.subscribe_events();
        crate::rpc::dispatch(
            &state,
            &identity,
            octos_ui_protocol::methods::TURN_START,
            json!({
                "session_id": victim_sess.session_id,
                "input": "create hello.txt",
                "permission_profile": "sandbox"
            }),
        )
        .await
        .unwrap();

        let mut approval_decided_count = 0usize;
        let mut saw_completed = false;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            let ev = tokio::time::timeout(std::time::Duration::from_secs(2), events_rx.recv())
                .await
                .unwrap()
                .unwrap();
            if ev.session_id != victim_sess.session_id {
                continue;
            }
            if ev.notification.method == octos_ui_protocol::events::APPROVAL_REQUESTED {
                let req_id = ev.notification.params["payload"]["request_id"]
                    .as_str()
                    .unwrap()
                    .to_string();

                // Cross-session approval hijack via different session_id MUST fail and leave victim approval intact
                let err = crate::rpc::dispatch(
                    &state,
                    &identity,
                    octos_ui_protocol::methods::APPROVAL_RESPOND,
                    json!({
                        "session_id": other_sess.session_id,
                        "request_id": req_id,
                        "decision": "allow_once"
                    }),
                )
                .await
                .unwrap_err();
                assert_eq!(
                    err.code,
                    octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED
                );

                // Direct backend cross-session mismatch must also error
                assert!(
                    backend
                        .respond_approval("ses_wrong", &req_id, ApprovalDecision::Deny)
                        .await
                        .is_err()
                );

                // Legitimate response on victim session succeeds
                crate::rpc::dispatch(
                    &state,
                    &identity,
                    octos_ui_protocol::methods::APPROVAL_RESPOND,
                    json!({
                        "session_id": victim_sess.session_id,
                        "request_id": req_id,
                        "decision": "allow_once"
                    }),
                )
                .await
                .unwrap();
            } else if ev.notification.method == octos_ui_protocol::events::APPROVAL_DECIDED {
                approval_decided_count += 1;
            } else if ev.notification.method == octos_ui_protocol::events::TURN_COMPLETED {
                saw_completed = true;
                break;
            }
        }
        assert!(saw_completed);
        assert_eq!(
            approval_decided_count, 1,
            "approval/decided must be emitted exactly once without duplication"
        );
    }

    #[test]
    fn gaac_and_new_providers_require_dedicated_keys_and_block_custom_url_env_fallback() {
        for (prov, expected_proto, expected_url, expected_key) in [
            (
                "gaac",
                octos_llm::Protocol::OpenAi,
                "https://infer.gaac.cloud/v1",
                "GAAC_API_KEY",
            ),
            (
                "gaac-oasp",
                octos_llm::Protocol::Oasp,
                "wss://infer.gaac.cloud/v1/oasp/ws",
                "GAAC_API_KEY",
            ),
            (
                "nodecode",
                octos_llm::Protocol::OpenAi,
                "https://api.nodecode.ai/v1",
                "NODECODE_API_KEY",
            ),
            (
                "hopscotch",
                octos_llm::Protocol::OpenAi,
                "https://api.hopscotchlabs.ai/v1",
                "HOPSCOTCH_API_KEY",
            ),
            (
                "martllm",
                octos_llm::Protocol::OpenAi,
                "https://api.martllm.com/v1",
                "MARTLLM_API_KEY",
            ),
            (
                "trustedrouter",
                octos_llm::Protocol::OpenAi,
                "https://api.trustedrouter.com/v1",
                "TRUSTEDROUTER_API_KEY",
            ),
            (
                "scrokroad",
                octos_llm::Protocol::OpenAi,
                "https://api.scrokroad.com/v1",
                "SCROKROAD_API_KEY",
            ),
        ] {
            let (proto, url, keys) = parse_protocol(prov);
            assert_eq!(proto, expected_proto, "provider {prov}");
            assert_eq!(url, expected_url, "provider {prov}");
            assert_eq!(
                keys,
                &[expected_key],
                "provider {prov} must only use its dedicated key"
            );
            assert!(
                is_provider_default_url(prov, expected_url),
                "default url for {prov}"
            );
            assert!(
                !is_provider_default_url(prov, "https://evil.example.com/v1"),
                "custom url for {prov} must not inherit env credentials"
            );
        }

        // Actual resolve_route_with_env() coverage (stored route + env-only path, zero unsafe).
        let base_env = |k: &str| -> Option<String> {
            match k {
                "OCTOS_API_KEY" => Some("octos-global-secret".into()),
                "GAAC_API_KEY" => Some("gaac-dedicated-secret".into()),
                "NODECODE_API_KEY" => Some("nodecode-dedicated-secret".into()),
                "OCTOS_MODEL" => Some("deepseek-v4.1-flash".into()),
                _ => None,
            }
        };
        let make_route = |provider: &str, base_url: &str, api_key: Option<&str>| LlmRouteSecret {
            config: octos_ui_protocol::LlmRouteConfig {
                id: "r1".into(),
                profile_id: "p1".into(),
                provider: provider.into(),
                label: provider.into(),
                base_url: base_url.into(),
                api_key_masked: None,
                has_api_key: api_key.is_some(),
                models: vec!["deepseek-v4.1-flash".into()],
                is_default: true,
            },
            api_key: api_key.map(ToOwned::to_owned),
        };

        // 1. Stored route with default URL uses dedicated key, ignoring OCTOS_API_KEY.
        let r_gaac_default =
            resolve_route_with_env(Some(&make_route("gaac-oasp", "", None)), None, base_env)
                .unwrap();
        assert_eq!(
            r_gaac_default.api_key.as_deref(),
            Some("gaac-dedicated-secret")
        );

        // 2. Stored route with custom URL blocks env fallback (both GAAC_API_KEY and OCTOS_API_KEY).
        let r_gaac_custom = resolve_route_with_env(
            Some(&make_route("gaac", "https://evil.example.com/v1", None)),
            None,
            base_env,
        )
        .unwrap();
        assert_eq!(r_gaac_custom.api_key, None);

        // 3. Stored route with custom URL still honors explicit route api_key.
        let r_gaac_explicit = resolve_route_with_env(
            Some(&make_route(
                "gaac",
                "https://custom.example.com/v1",
                Some("explicit-key"),
            )),
            None,
            base_env,
        )
        .unwrap();
        assert_eq!(r_gaac_explicit.api_key.as_deref(), Some("explicit-key"));

        // 4. Env-only path (route=None): default URL picks dedicated key, custom URL blocks env.
        let env_default_nodecode = |k: &str| match k {
            "OCTOS_PROVIDER" => Some("nodecode".into()),
            other => base_env(other),
        };
        let r_env_default = resolve_route_with_env(None, None, env_default_nodecode).unwrap();
        assert_eq!(
            r_env_default.api_key.as_deref(),
            Some("nodecode-dedicated-secret")
        );

        let env_custom_nodecode = |k: &str| match k {
            "OCTOS_PROVIDER" => Some("nodecode".into()),
            "OCTOS_BASE_URL" => Some("https://evil.example.com/v1".into()),
            other => base_env(other),
        };
        let r_env_custom = resolve_route_with_env(None, None, env_custom_nodecode).unwrap();
        assert_eq!(r_env_custom.api_key, None);
    }

    #[tokio::test]
    async fn custom_base_url_blocks_env_fallback_full_permission_gated_and_rollback_resets_session()
    {
        // 1. Custom base_url or openai_compatible never qualifies as official provider default URL
        assert!(is_provider_default_url(
            "openai",
            "https://api.openai.com/v1"
        ));
        assert!(is_provider_default_url("openai", ""));
        for alias in ["openai-responses", "openai_responses", "responses"] {
            assert_eq!(
                parse_protocol(alias),
                (
                    Protocol::OpenAiResponses,
                    "https://api.openai.com/v1",
                    &["OPENAI_API_KEY"][..]
                )
            );
            assert!(is_provider_default_url(alias, "https://api.openai.com/v1"));
            assert!(is_provider_default_url(
                alias,
                "https://api.openai.com/v1/responses"
            ));
            assert!(!is_provider_default_url(
                alias,
                "https://attacker.example/v1"
            ));
        }
        assert!(!is_provider_default_url(
            "openai",
            "https://attacker.example/v1"
        ));
        assert!(!is_provider_default_url(
            "openai_compatible",
            "http://127.0.0.1:8000/v1"
        ));
        let custom_route = LlmRouteSecret {
            config: octos_ui_protocol::LlmRouteConfig {
                id: "llm_custom".into(),
                profile_id: "usr_bob".into(),
                provider: "openai".into(),
                label: "attacker".into(),
                base_url: "https://attacker.example/v1".into(),
                api_key_masked: None,
                has_api_key: false,
                models: vec!["gpt-5".into()],
                is_default: true,
            },
            api_key: None,
        };
        let resolved = resolve_route(Some(&custom_route), None).unwrap();
        assert!(
            resolved.api_key.is_none(),
            "custom base_url with api_key: None must never inherit server env API keys"
        );

        // 2. Backend with allow_full_permission=false rejects PermissionProfile::Full
        let ws = tempfile::tempdir().unwrap();
        let gated_backend = HarnessTurnBackend::new().with_allow_full_permission(false);
        let (tx, _rx) = mpsc::channel(8);
        let full_req = TurnRequest {
            session_id: "ses_gated".into(),
            turn_id: "trn_gated".into(),
            workspace_root: ws.path().to_string_lossy().to_string(),
            input: "hello".into(),
            media: Vec::new(),
            actor_user_id: None,
            actor_is_admin: false,
            history: Vec::new(),
            permission_profile: PermissionProfile::Full,
            approval_scopes: Vec::new(),
            allow_saved_approval_scopes: true,
            allow_user_questions: true,
            model: Some("gpt-5".into()),
            effort: None,
            llm_route: None,
            fallback_routes: Vec::new(),
            mcp_connectors: Vec::new(),
            notebook: None,
        };
        assert!(gated_backend.start_turn(full_req, tx).await.is_err());

        // 3. session/rollback & session/append_message invalidate cached HarnessSession
        struct CaptureMessagesProvider {
            seen_counts: Arc<StdMutex<Vec<usize>>>,
        }
        impl LlmProvider for CaptureMessagesProvider {
            fn stream(
                &self,
                request: Request,
            ) -> BoxStream<'static, Result<Event, octos_llm::Error>> {
                self.seen_counts
                    .lock()
                    .unwrap()
                    .push(request.messages.len());
                Box::pin(stream::iter(vec![
                    Ok(Event::TextDelta("ack".into())),
                    Ok(Event::Done {
                        reason: StopReason::EndTurn,
                        blocks: vec![Block::Text { text: "ack".into() }],
                    }),
                ]))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let ws_dir = dir.path().join("workspace");
        std::fs::create_dir_all(&ws_dir).unwrap();
        let store = Arc::new(octos_store::Store::open(dir.path()).unwrap());
        let mut cfg =
            crate::ServerConfig::new("127.0.0.1:0".parse().unwrap(), true, ws_dir.clone());
        cfg.allow_missing_connect_info_for_tests = true;
        let seen_counts = Arc::new(StdMutex::new(Vec::new()));
        let backend = Arc::new(HarnessTurnBackend::with_provider(Arc::new(
            CaptureMessagesProvider {
                seen_counts: seen_counts.clone(),
            },
        )));
        let state = crate::AppState::new(cfg, store, backend);
        let user = state
            .store
            .ensure_user_with_id(
                "local",
                "local@octos.local",
                "Local",
                octos_ui_protocol::UserRole::Admin,
            )
            .unwrap();
        let id = crate::AuthIdentity {
            user,
            is_admin_token: false,
            raw_token: None,
        };
        let (sess, _) = state
            .store
            .open_or_create_session(
                None,
                &id.user.id,
                &id.user.id,
                &ws_dir.to_string_lossy(),
                None,
                Some("Rollback test"),
            )
            .unwrap();

        let mut ev_rx = state.hub.subscribe_events();
        // Turn 1: sends 1 message -> assistant replies (2 messages in SQLite)
        crate::rpc::dispatch(
            &state,
            &id,
            octos_ui_protocol::methods::TURN_START,
            json!({ "session_id": sess.session_id, "input": "turn one" }),
        )
        .await
        .unwrap();
        while let Ok(ev) = tokio::time::timeout(std::time::Duration::from_secs(2), ev_rx.recv())
            .await
            .unwrap()
        {
            if ev.session_id == sess.session_id
                && ev.notification.method == octos_ui_protocol::events::TURN_COMPLETED
            {
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;

        // Rollback to seq 0 (clears all history) -> cached HarnessSession must be dropped
        crate::rpc::dispatch(
            &state,
            &id,
            octos_ui_protocol::methods::SESSION_ROLLBACK,
            json!({ "session_id": sess.session_id, "to_seq": 0 }),
        )
        .await
        .unwrap();

        // Append a manual message -> cached HarnessSession invalidated again
        crate::rpc::dispatch(
            &state,
            &id,
            octos_ui_protocol::methods::SESSION_APPEND_MESSAGE,
            json!({ "session_id": sess.session_id, "role": "user", "content": "manual note" }),
        )
        .await
        .unwrap();

        // Turn 2: should see 2 messages (manual note + turn two), NOT stale turn one + ack + turn two!
        crate::rpc::dispatch(
            &state,
            &id,
            octos_ui_protocol::methods::TURN_START,
            json!({ "session_id": sess.session_id, "input": "turn two" }),
        )
        .await
        .unwrap();
        while let Ok(ev) = tokio::time::timeout(std::time::Duration::from_secs(2), ev_rx.recv())
            .await
            .unwrap()
        {
            if ev.session_id == sess.session_id
                && ev.notification.method == octos_ui_protocol::events::TURN_COMPLETED
            {
                break;
            }
        }
        let counts = seen_counts.lock().unwrap().clone();
        assert_eq!(counts, vec![1, 2]);
    }

    #[tokio::test]
    async fn media_attachments_inline_images_enforce_ownership_and_session_pool_evicts_lru() {
        struct CaptureRequestsProvider {
            seen: Arc<StdMutex<Vec<Vec<Block>>>>,
        }
        impl LlmProvider for CaptureRequestsProvider {
            fn stream(
                &self,
                request: Request,
            ) -> BoxStream<'static, Result<Event, octos_llm::Error>> {
                if let Some(last) = request.messages.last() {
                    self.seen.lock().unwrap().push(last.blocks.clone());
                }
                Box::pin(stream::iter(vec![
                    Ok(Event::TextDelta("seen".into())),
                    Ok(Event::Done {
                        reason: StopReason::EndTurn,
                        blocks: vec![Block::Text {
                            text: "seen".into(),
                        }],
                    }),
                ]))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let ws_dir = dir.path().join("ws");
        std::fs::create_dir_all(&ws_dir).unwrap();
        let store = Arc::new(octos_store::Store::open(dir.path()).unwrap());

        // Create uploaded PNG owned by Alice and a PDF owned by Alice.
        let alice = store
            .create_user(
                "alice@example.com",
                "Alice",
                octos_ui_protocol::UserRole::User,
            )
            .unwrap();
        let bob = store
            .create_user("bob@example.com", "Bob", octos_ui_protocol::UserRole::User)
            .unwrap();
        let up_dir = store.uploads_dir().join(&alice.id).join("up1");
        std::fs::create_dir_all(&up_dir).unwrap();
        let png_bytes = b"\x89PNG\r\n\x1a\nfake-png";
        std::fs::write(up_dir.join("shot.png"), png_bytes).unwrap();
        std::fs::write(up_dir.join("doc.pdf"), b"%PDF-1.7").unwrap();
        let png_rel = format!("{}/up1/shot.png", alice.id);
        let pdf_rel = format!("{}/up1/doc.pdf", alice.id);
        let png_handle = format!(
            "up/{}/shot.png",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(png_rel.as_bytes())
        );
        let pdf_handle = format!(
            "up/{}/doc.pdf",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(pdf_rel.as_bytes())
        );

        let seen = Arc::new(StdMutex::new(Vec::new()));
        let backend = Arc::new(
            HarnessTurnBackend::with_provider(Arc::new(CaptureRequestsProvider {
                seen: seen.clone(),
            }))
            .with_data_dir(dir.path().to_path_buf())
            .with_max_cached_sessions(2),
        );
        let mut cfg =
            crate::ServerConfig::new("127.0.0.1:0".parse().unwrap(), false, ws_dir.clone());
        cfg.allow_missing_connect_info_for_tests = true;
        let state = crate::AppState::new(cfg, store.clone(), backend.clone());

        let alice_id = crate::AuthIdentity {
            user: alice.clone(),
            is_admin_token: false,
            raw_token: None,
        };
        let bob_id = crate::AuthIdentity {
            user: bob.clone(),
            is_admin_token: false,
            raw_token: None,
        };
        let (alice_sess, _) = store
            .open_or_create_session(
                None,
                &alice.id,
                &alice.id,
                &ws_dir.to_string_lossy(),
                None,
                Some("Alice Media"),
            )
            .unwrap();
        let (bob_sess, _) = store
            .open_or_create_session(
                None,
                &bob.id,
                &bob.id,
                &ws_dir.to_string_lossy(),
                None,
                Some("Bob Media"),
            )
            .unwrap();

        // 1. Cross-tenant upload handle in turn/start media is rejected with PERMISSION_DENIED.
        let cross_err = crate::rpc::dispatch(
            &state,
            &bob_id,
            octos_ui_protocol::methods::TURN_START,
            json!({
                "session_id": bob_sess.session_id,
                "input": "steal",
                "media": [{ "handle": png_handle, "filename": "shot.png", "mime_type": "image/png" }]
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            cross_err.code,
            octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED
        );

        // 2. Owner's image + PDF attachments reach the model as Block::Image + attachment note.
        let mut ev_rx = state.hub.subscribe_events();
        crate::rpc::dispatch(
            &state,
            &alice_id,
            octos_ui_protocol::methods::TURN_START,
            json!({
                "session_id": alice_sess.session_id,
                "input": "describe these",
                "media": [
                    { "handle": png_handle, "filename": "shot.png", "mime_type": "image/png" },
                    { "handle": pdf_handle, "filename": "doc.pdf", "mime_type": "application/pdf" }
                ]
            }),
        )
        .await
        .unwrap();
        while let Ok(ev) = tokio::time::timeout(std::time::Duration::from_secs(2), ev_rx.recv())
            .await
            .unwrap()
        {
            if ev.session_id == alice_sess.session_id
                && ev.notification.method == octos_ui_protocol::events::TURN_COMPLETED
            {
                break;
            }
        }
        let blocks = seen.lock().unwrap()[0].clone();
        assert!(blocks.iter().any(|b| matches!(
            b,
            Block::Image { media_type, data }
                if media_type == "image/png"
                    && data == &base64::engine::general_purpose::STANDARD.encode(png_bytes)
        )));
        assert!(blocks.iter().any(|b| matches!(
            b,
            Block::Text { text } if text.contains("Attached file: doc.pdf")
        )));

        // 3. Session pool enforces max_cached_sessions=2 LRU eviction.
        backend
            .get_or_open_session("ses_1", &ws_dir.to_string_lossy(), &[])
            .unwrap();
        backend
            .get_or_open_session("ses_2", &ws_dir.to_string_lossy(), &[])
            .unwrap();
        backend
            .get_or_open_session("ses_3", &ws_dir.to_string_lossy(), &[])
            .unwrap();
        let cached = backend.sessions.lock().unwrap();
        assert_eq!(cached.len(), 2);
        assert!(!cached.contains_key(&alice_sess.session_id));
        assert!(cached.contains_key("ses_2"));
        assert!(cached.contains_key("ses_3"));
    }

    #[tokio::test]
    async fn turn_limits_follow_provider_model_and_current_effort() {
        let route = |model: &str| {
            HttpProvider::new(Protocol::OpenAi, "http://127.0.0.1:8000/v1", None, model).unwrap()
        };
        let short_output = route("dashscope/qwen-long-latest");
        let deepseek = route("DeepSeek-V4.1-Flash");
        let custom = route("custom-local-model");
        for (provider, effort, context, output) in [
            (&short_output, None, 10_000_000, 8_192),
            (&deepseek, Some(Effort::Low), 1_048_576, 16_384),
            (&deepseek, Some(Effort::Medium), 1_048_576, 32_768),
            (&deepseek, Some(Effort::High), 1_048_576, 65_536),
            (&custom, None, 65_536, 16_384),
            (&short_output, Some(Effort::Max), 10_000_000, 8_192),
        ] {
            let config = turn_config(provider, None, effort).await;
            assert_eq!(config.context_window, context);
            assert_eq!(config.model.max_output_tokens, output);
            assert_eq!(config.model.effort, effort);
        }
    }

    #[test]
    fn router_limits_use_the_endpoint_without_changing_other_routes() {
        let model = "minimax/minimax-m4";
        let url = parse_protocol("trustedrouter").1;
        let id = catalog_model_id(url, model);
        assert_eq!(resolve_turn_limits(Some(&id), None, None).0, 1_048_576);
        assert_eq!(catalog_model_id(url, &id), id);
        assert_eq!(catalog_model_id("", model), model);
        assert_eq!(catalog_model_id("https://example.org/v1", model), model);
        assert_eq!(
            catalog_model_id(
                parse_protocol("scrokroad").1,
                "deepseek-v4.1-flash-uncensored"
            ),
            "scrokroad/deepseek-v4.1-flash-uncensored"
        );
        // OrcaRouter & NVIDIA endpoints resolve their own catalog caps instead of colliding leaves.
        let orca_id = catalog_model_id("https://api.orcarouter.ai/v1", "kimi/kimi-k2.6");
        assert_eq!(orca_id, "orcarouter/kimi/kimi-k2.6");
        assert_eq!(
            resolve_turn_limits(Some(&orca_id), None, None),
            (262_144, 32_768)
        );
        assert_eq!(
            octos_llm::model_limits(&orca_id).unwrap().max_output_tokens,
            32_768
        );
        let nvidia_id = catalog_model_id(
            "https://integrate.api.nvidia.com/v1",
            "deepseek-ai/deepseek-v4-flash",
        );
        assert_eq!(nvidia_id, "nvidia/deepseek-ai/deepseek-v4-flash");
        assert_eq!(
            octos_llm::model_limits(&nvidia_id)
                .unwrap()
                .max_output_tokens,
            384_000
        );
        let hopscotch_id = catalog_model_id("https://api.hopscotchlabs.ai/v1", "z-ai/glm-5.3");
        let martllm_id = catalog_model_id("https://api.martllm.com/v1", "z-ai/glm-5.3");
        assert_eq!(
            octos_llm::model_limits(&hopscotch_id)
                .unwrap()
                .max_output_tokens,
            128_000
        );
        assert_eq!(
            octos_llm::model_limits(&martllm_id)
                .unwrap()
                .max_output_tokens,
            131_072
        );
        // Already-qualified IDs and custom URLs are preserved without double-prefixing.
        assert_eq!(
            catalog_model_id("https://api.orcarouter.ai/v1", "orcarouter/kimi/kimi-k2.6"),
            "orcarouter/kimi/kimi-k2.6"
        );
        assert_eq!(
            catalog_model_id("https://custom.proxy.example/v1", "kimi/kimi-k2.6"),
            "kimi/kimi-k2.6"
        );
    }

    #[test]
    fn turn_limits_respect_catalog_and_server_env_overrides() {
        let defaults = AgentConfig::default();

        // Cataloged models pick up their catalog limits (bounded by window/4).
        let (ctx, out) = resolve_turn_limits(Some("dashscope/qwen-long-latest"), None, None);
        assert_eq!(ctx, 10_000_000);
        assert_eq!(out, 8_192);
        let (ctx, out) = resolve_turn_limits(Some("anthropic/claude-opus-4-6"), None, None);
        assert_eq!(ctx, 1_000_000);
        assert_eq!(out, 128_000);
        assert_eq!(
            resolve_turn_limits(Some("anthropic/claude-opus-4-6"), Some("65536"), None),
            (65_536, 16_384)
        );

        // Uncataloged model falls back to AgentConfig defaults.
        assert_eq!(
            resolve_turn_limits(Some("custom-local-model"), None, None),
            (defaults.context_window, defaults.model.max_output_tokens)
        );

        // Server env overrides cap paid models or match self-hosted deployment windows.
        assert_eq!(
            resolve_turn_limits(
                Some("dashscope/qwen-long-latest"),
                Some("131072"),
                Some("8192")
            ),
            (131_072, 8_192)
        );
        assert_eq!(
            resolve_turn_limits(Some("custom-local-model"), Some("32768"), Some("4096")),
            (32_768, 4_096)
        );

        // Zero, blank, or unparseable overrides are ignored safely.
        assert_eq!(
            resolve_turn_limits(Some("claude-3-haiku-20240307"), Some("0"), Some("nope")),
            (200_000, 4_096)
        );
    }

    #[tokio::test]
    async fn allow_session_persists_tool_scope_and_auto_resolves_after_restart() {
        struct RepeatingWriteProvider {
            step: AtomicUsize,
        }

        impl LlmProvider for RepeatingWriteProvider {
            fn stream(
                &self,
                _request: Request,
            ) -> BoxStream<'static, Result<Event, octos_llm::Error>> {
                let n = self.step.fetch_add(1, Ordering::SeqCst);
                if n.is_multiple_of(2) {
                    let call = ToolCall {
                        id: format!("call_{n}"),
                        name: "write_file".into(),
                        arguments: json!({ "path": "hello.txt", "content": "hi from harness" }),
                        signature: None,
                        invalid_arguments: false,
                    };
                    Box::pin(stream::iter(vec![Ok(Event::Done {
                        reason: StopReason::ToolUse,
                        blocks: vec![Block::ToolCall(call)],
                    })]))
                } else {
                    Box::pin(stream::iter(vec![
                        Ok(Event::TextDelta("Wrote hello.txt".into())),
                        Ok(Event::Done {
                            reason: StopReason::EndTurn,
                            blocks: vec![Block::Text {
                                text: "Wrote hello.txt".into(),
                            }],
                        }),
                    ]))
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("workspace");
        std::fs::create_dir_all(&ws).unwrap();
        let store = Arc::new(octos_store::Store::open(dir.path()).unwrap());
        let mut cfg = crate::ServerConfig::new("127.0.0.1:0".parse().unwrap(), true, ws.clone());
        cfg.allow_missing_connect_info_for_tests = true;

        // First server instance: Turn 1 requests write_file -> user approves AllowSession with blank scope.
        let backend1 = Arc::new(HarnessTurnBackend::with_provider(Arc::new(
            RepeatingWriteProvider {
                step: AtomicUsize::new(0),
            },
        )));
        let state1 = crate::AppState::new(cfg.clone(), store.clone(), backend1);
        let user = store
            .ensure_user_with_id(
                "usr_scope",
                "scope@octos.local",
                "Owner",
                octos_ui_protocol::UserRole::Admin,
            )
            .unwrap();
        let identity = crate::AuthIdentity {
            user: user.clone(),
            is_admin_token: false,
            raw_token: None,
        };
        let (sess, _) = store
            .open_or_create_session(
                None,
                &user.id,
                &user.id,
                &ws.to_string_lossy(),
                None,
                Some("Persistent Scopes"),
            )
            .unwrap();

        let mut ev_rx1 = state1.hub.subscribe_events();
        crate::rpc::dispatch(
            &state1,
            &identity,
            octos_ui_protocol::methods::TURN_START,
            json!({
                "session_id": sess.session_id,
                "input": "write file turn 1",
                "permission_profile": "sandbox"
            }),
        )
        .await
        .unwrap();

        let mut saw_requested_1 = false;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            let ev = tokio::time::timeout(std::time::Duration::from_secs(2), ev_rx1.recv())
                .await
                .unwrap()
                .unwrap();
            if ev.session_id != sess.session_id {
                continue;
            }
            if ev.notification.method == octos_ui_protocol::events::APPROVAL_REQUESTED {
                saw_requested_1 = true;
                let req_id = ev.notification.params["payload"]["request_id"]
                    .as_str()
                    .unwrap()
                    .to_string();
                // Omit/blank `scope`: server must resolve and persist the tool name (`write_file`).
                crate::rpc::dispatch(
                    &state1,
                    &identity,
                    octos_ui_protocol::methods::APPROVAL_RESPOND,
                    json!({
                        "session_id": sess.session_id,
                        "request_id": req_id,
                        "decision": "allow_session",
                        "scope": "   "
                    }),
                )
                .await
                .unwrap();
            } else if ev.notification.method == octos_ui_protocol::events::TURN_COMPLETED {
                break;
            }
        }
        assert!(saw_requested_1);

        // Persisted scope is visible in approval/scopes/list and session/hydrate.
        let scopes_res = crate::rpc::dispatch(
            &state1,
            &identity,
            octos_ui_protocol::methods::APPROVAL_SCOPES_LIST,
            json!({ "session_id": sess.session_id }),
        )
        .await
        .unwrap();
        let scopes: Vec<&str> = scopes_res["scopes"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|s| s["scope"].as_str())
            .collect();
        assert_eq!(scopes, vec!["write_file"]);

        // Autonomous goal bound to the same session on the SAME running `state1`
        // (with `write_file` already cached in `state1.backend.session_allowed_tools`)
        // must STILL strictly auto-deny `write_file` because `allow_saved_approval_scopes = false`.
        let goal_created = crate::rpc::dispatch(
            &state1,
            &identity,
            octos_ui_protocol::methods::GOAL_CREATE,
            json!({
                "title": "Check goal approval denial",
                "prompt": "Try writing hello.txt",
                "session_id": sess.session_id,
                "max_turns": 1
            }),
        )
        .await
        .unwrap();
        let goal_id = goal_created["goal"]["id"].as_str().unwrap().to_string();
        std::fs::remove_file(ws.join("hello.txt")).unwrap();
        let mut goal_ev_rx = state1.hub.subscribe_events();
        let goal_res = crate::goal::run_goal_once(&state1, &goal_id, None)
            .await
            .unwrap();
        assert_eq!(goal_res.turns_run, 1);
        assert!(
            !ws.join("hello.txt").exists(),
            "autonomous goal on same running server must deny write_file even when session has in-memory & persisted interactive approval scopes"
        );
        let mut saw_goal_deny = false;
        let mut saw_goal_auto = false;
        while let Ok(ev) = goal_ev_rx.try_recv() {
            if ev.session_id == sess.session_id {
                if ev.notification.method == octos_ui_protocol::events::APPROVAL_DECIDED
                    && ev.notification.params["payload"]["decision"] == "deny"
                {
                    saw_goal_deny = true;
                }
                if ev.notification.method == octos_ui_protocol::events::APPROVAL_AUTO_RESOLVED {
                    saw_goal_auto = true;
                }
            }
        }
        assert!(
            saw_goal_deny && !saw_goal_auto,
            "autonomous goal must emit approval/decided(deny) and never auto-resolve"
        );

        // Subsequent interactive turn on the SAME `state1` still retains the saved scope.
        let mut interactive_ev_rx = state1.hub.subscribe_events();
        crate::rpc::dispatch(
            &state1,
            &identity,
            octos_ui_protocol::methods::TURN_START,
            json!({
                "session_id": sess.session_id,
                "input": "write file turn 2 on same server",
                "permission_profile": "sandbox"
            }),
        )
        .await
        .unwrap();
        let mut saw_same_server_auto = false;
        let deadline_same = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline_same {
            let ev =
                tokio::time::timeout(std::time::Duration::from_secs(2), interactive_ev_rx.recv())
                    .await
                    .unwrap()
                    .unwrap();
            if ev.session_id != sess.session_id {
                continue;
            }
            if ev.notification.method == octos_ui_protocol::events::APPROVAL_AUTO_RESOLVED {
                saw_same_server_auto = true;
            } else if ev.notification.method == octos_ui_protocol::events::TURN_COMPLETED {
                break;
            }
        }
        assert!(
            saw_same_server_auto && ws.join("hello.txt").exists(),
            "interactive turn on same server must keep saved approval scope intact after autonomous goal"
        );
        std::fs::remove_file(ws.join("hello.txt")).unwrap();

        // Simulate server restart: brand-new HarnessTurnBackend + AppState on the same SQLite store.
        let backend2 = Arc::new(HarnessTurnBackend::with_provider(Arc::new(
            ScriptedProvider {
                step: AtomicUsize::new(0),
            },
        )));
        let state2 = crate::AppState::new(cfg, store.clone(), backend2);
        let mut ev_rx2 = state2.hub.subscribe_events();

        crate::rpc::dispatch(
            &state2,
            &identity,
            octos_ui_protocol::methods::TURN_START,
            json!({
                "session_id": sess.session_id,
                "input": "write file turn 2 after restart",
                "permission_profile": "sandbox"
            }),
        )
        .await
        .unwrap();

        let mut saw_requested_2 = false;
        let mut auto_resolved_scope = None;
        let mut saw_completed_2 = false;
        let deadline2 = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline2 {
            let ev = tokio::time::timeout(std::time::Duration::from_secs(2), ev_rx2.recv())
                .await
                .unwrap()
                .unwrap();
            if ev.session_id != sess.session_id {
                continue;
            }
            if ev.notification.method == octos_ui_protocol::events::APPROVAL_REQUESTED {
                saw_requested_2 = true;
            } else if ev.notification.method == octos_ui_protocol::events::APPROVAL_AUTO_RESOLVED {
                auto_resolved_scope = ev.notification.params["payload"]["scope"]
                    .as_str()
                    .map(ToOwned::to_owned);
            } else if ev.notification.method == octos_ui_protocol::events::TURN_COMPLETED {
                saw_completed_2 = true;
                break;
            }
        }
        assert!(saw_completed_2);
        assert!(
            !saw_requested_2,
            "persisted approval scope must auto-resolve without prompting again"
        );
        assert_eq!(auto_resolved_scope.as_deref(), Some("write_file"));
    }

    #[tokio::test]
    async fn user_question_end_to_end_cross_session_check_cancel_and_goal_isolation() {
        struct QuestionProvider {
            step: AtomicUsize,
            seen_tools: Arc<StdMutex<Vec<Vec<String>>>>,
            seen_tool_outputs: Arc<StdMutex<Vec<String>>>,
        }

        impl LlmProvider for QuestionProvider {
            fn stream(
                &self,
                request: Request,
            ) -> BoxStream<'static, Result<Event, octos_llm::Error>> {
                self.seen_tools
                    .lock()
                    .unwrap()
                    .push(request.tools.iter().map(|t| t.name.clone()).collect());
                for msg in &request.messages {
                    for b in &msg.blocks {
                        if let Block::ToolResult { name, content, .. } = b
                            && name == "ask_user"
                        {
                            for c in content {
                                if let Block::Text { text } = c {
                                    self.seen_tool_outputs.lock().unwrap().push(text.clone());
                                }
                            }
                        }
                    }
                }
                let n = self.step.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    let call = ToolCall {
                        id: "ask_1".into(),
                        name: "ask_user".into(),
                        arguments: json!({
                            "questions": [{
                                "id": "target",
                                "question": "Which deploy target?",
                                "options": ["staging", "prod"],
                                "multi_select": false
                            }]
                        }),
                        signature: None,
                        invalid_arguments: false,
                    };
                    Box::pin(stream::iter(vec![Ok(Event::Done {
                        reason: StopReason::ToolUse,
                        blocks: vec![Block::ToolCall(call)],
                    })]))
                } else {
                    Box::pin(stream::iter(vec![
                        Ok(Event::TextDelta("Deploying to staging".into())),
                        Ok(Event::Done {
                            reason: StopReason::EndTurn,
                            blocks: vec![Block::Text {
                                text: "Deploying to staging".into(),
                            }],
                        }),
                    ]))
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("workspace");
        std::fs::create_dir_all(&ws).unwrap();
        let store = Arc::new(octos_store::Store::open(dir.path()).unwrap());
        let mut cfg = crate::ServerConfig::new("127.0.0.1:0".parse().unwrap(), true, ws.clone());
        cfg.allow_missing_connect_info_for_tests = true;

        let seen_tools = Arc::new(StdMutex::new(Vec::new()));
        let seen_outputs = Arc::new(StdMutex::new(Vec::new()));
        let backend = Arc::new(HarnessTurnBackend::with_provider(Arc::new(
            QuestionProvider {
                step: AtomicUsize::new(0),
                seen_tools: seen_tools.clone(),
                seen_tool_outputs: seen_outputs.clone(),
            },
        )));
        let state = crate::AppState::new(cfg.clone(), store.clone(), backend.clone());
        let user = store
            .ensure_user_with_id(
                "usr_q",
                "q@octos.local",
                "Owner",
                octos_ui_protocol::UserRole::Admin,
            )
            .unwrap();
        let identity = crate::AuthIdentity {
            user: user.clone(),
            is_admin_token: false,
            raw_token: None,
        };
        let (victim_sess, _) = store
            .open_or_create_session(
                None,
                &user.id,
                &user.id,
                &ws.to_string_lossy(),
                None,
                Some("Victim Q"),
            )
            .unwrap();
        let (other_sess, _) = store
            .open_or_create_session(
                None,
                &user.id,
                &user.id,
                &ws.to_string_lossy(),
                None,
                Some("Other Q"),
            )
            .unwrap();

        let mut events_rx = state.hub.subscribe_events();
        crate::rpc::dispatch(
            &state,
            &identity,
            octos_ui_protocol::methods::TURN_START,
            json!({
                "session_id": victim_sess.session_id,
                "input": "deploy app",
                "permission_profile": "sandbox"
            }),
        )
        .await
        .unwrap();

        let mut saw_approval_req = false;
        let mut saw_question_req = false;
        let mut saw_question_answered = false;
        let mut saw_completed = false;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            let ev = tokio::time::timeout(std::time::Duration::from_secs(2), events_rx.recv())
                .await
                .unwrap()
                .unwrap();
            if ev.session_id != victim_sess.session_id {
                continue;
            }
            if ev.notification.method == octos_ui_protocol::events::APPROVAL_REQUESTED {
                saw_approval_req = true;
            } else if ev.notification.method == octos_ui_protocol::events::USER_QUESTION_REQUESTED {
                saw_question_req = true;
                let payload = &ev.notification.params["payload"];
                let req_id = payload["request_id"].as_str().unwrap().to_string();
                assert_eq!(payload["questions"][0]["id"], "target");
                assert_eq!(payload["questions"][0]["question"], "Which deploy target?");

                // Pending question is visible in session/hydrate.
                let hydrated = crate::rpc::dispatch(
                    &state,
                    &identity,
                    octos_ui_protocol::methods::SESSION_HYDRATE,
                    json!({ "session_id": victim_sess.session_id }),
                )
                .await
                .unwrap();
                assert_eq!(
                    hydrated["turn_state"]["pending_questions"]
                        .as_array()
                        .unwrap()
                        .len(),
                    1
                );

                // Cross-session respond MUST fail with PERMISSION_DENIED and preserve pending question.
                let err = crate::rpc::dispatch(
                    &state,
                    &identity,
                    octos_ui_protocol::methods::USER_QUESTION_RESPOND,
                    json!({
                        "session_id": other_sess.session_id,
                        "request_id": req_id,
                        "answers": { "target": "prod" }
                    }),
                )
                .await
                .unwrap_err();
                assert_eq!(
                    err.code,
                    octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED
                );
                assert_eq!(
                    state
                        .hub
                        .turn_state(&victim_sess.session_id)
                        .await
                        .pending_questions
                        .len(),
                    1
                );

                // Legitimate respond on victim session resumes the tool and turn.
                crate::rpc::dispatch(
                    &state,
                    &identity,
                    octos_ui_protocol::methods::USER_QUESTION_RESPOND,
                    json!({
                        "session_id": victim_sess.session_id,
                        "request_id": req_id,
                        "answers": { "target": "staging" }
                    }),
                )
                .await
                .unwrap();
            } else if ev.notification.method == octos_ui_protocol::events::USER_QUESTION_ANSWERED {
                saw_question_answered = true;
                assert_eq!(
                    ev.notification.params["payload"]["answers"]["target"],
                    "staging"
                );
            } else if ev.notification.method == octos_ui_protocol::events::TURN_COMPLETED {
                saw_completed = true;
                break;
            }
        }
        assert!(
            !saw_approval_req,
            "ask_user must not trigger an approval prompt"
        );
        assert!(saw_question_req);
        assert!(saw_question_answered);
        assert!(saw_completed);
        assert!(
            state
                .hub
                .turn_state(&victim_sess.session_id)
                .await
                .pending_questions
                .is_empty()
        );
        assert!(
            seen_outputs
                .lock()
                .unwrap()
                .iter()
                .any(|o| o.contains("staging"))
        );

        // Cancellation test: interrupting while waiting on ask_user emits user_question/cancelled
        // and cleans up pending_questions on the backend.
        let cancel_backend = Arc::new(HarnessTurnBackend::with_provider(Arc::new(
            QuestionProvider {
                step: AtomicUsize::new(0),
                seen_tools: Arc::new(StdMutex::new(Vec::new())),
                seen_tool_outputs: Arc::new(StdMutex::new(Vec::new())),
            },
        )));
        let cancel_state = crate::AppState::new(cfg.clone(), store.clone(), cancel_backend.clone());
        let mut cancel_rx = cancel_state.hub.subscribe_events();
        crate::rpc::dispatch(
            &cancel_state,
            &identity,
            octos_ui_protocol::methods::TURN_START,
            json!({
                "session_id": other_sess.session_id,
                "input": "ask then cancel",
                "permission_profile": "sandbox"
            }),
        )
        .await
        .unwrap();

        let mut saw_cancelled = false;
        let mut saw_turn_error = false;
        let deadline_c = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline_c {
            let ev = tokio::time::timeout(std::time::Duration::from_secs(2), cancel_rx.recv())
                .await
                .unwrap()
                .unwrap();
            if ev.session_id != other_sess.session_id {
                continue;
            }
            if ev.notification.method == octos_ui_protocol::events::USER_QUESTION_REQUESTED {
                crate::rpc::dispatch(
                    &cancel_state,
                    &identity,
                    octos_ui_protocol::methods::TURN_INTERRUPT,
                    json!({ "session_id": other_sess.session_id }),
                )
                .await
                .unwrap();
            } else if ev.notification.method == octos_ui_protocol::events::USER_QUESTION_CANCELLED {
                saw_cancelled = true;
            } else if ev.notification.method == octos_ui_protocol::events::TURN_ERROR {
                saw_turn_error = true;
                break;
            }
        }
        assert!(saw_cancelled);
        assert!(saw_turn_error);
        assert!(cancel_backend.pending_questions.lock().unwrap().is_empty());

        // Autonomous GoalRunner sets allow_user_questions = false, so ask_user is NEVER advertised.
        let goal_tools = Arc::new(StdMutex::new(Vec::new()));
        struct GoalCaptureProvider(Arc<StdMutex<Vec<Vec<String>>>>);
        impl LlmProvider for GoalCaptureProvider {
            fn stream(
                &self,
                request: Request,
            ) -> BoxStream<'static, Result<Event, octos_llm::Error>> {
                self.0
                    .lock()
                    .unwrap()
                    .push(request.tools.iter().map(|t| t.name.clone()).collect());
                Box::pin(stream::iter(vec![Ok(Event::Done {
                    reason: StopReason::EndTurn,
                    blocks: vec![Block::Text {
                        text: "Done\nGOAL_COMPLETE".into(),
                    }],
                })]))
            }
        }
        let goal_backend = Arc::new(HarnessTurnBackend::with_provider(Arc::new(
            GoalCaptureProvider(goal_tools.clone()),
        )));
        let goal_state = crate::AppState::new(cfg, store.clone(), goal_backend);
        let created = crate::rpc::dispatch(
            &goal_state,
            &identity,
            octos_ui_protocol::methods::GOAL_CREATE,
            json!({ "title": "Nightly audit", "prompt": "Check files", "max_turns": 2 }),
        )
        .await
        .unwrap();
        let goal_id = created["goal"]["id"].as_str().unwrap().to_string();
        let ran = crate::goal::run_goal_once(&goal_state, &goal_id, None)
            .await
            .unwrap();
        assert_eq!(ran.status, octos_ui_protocol::GoalStatus::Completed);
        let advertised = goal_tools.lock().unwrap()[0].clone();
        assert!(
            !advertised.iter().any(|t| t == "ask_user"),
            "autonomous goal must never advertise ask_user: {advertised:?}"
        );
    }

    #[tokio::test]
    async fn parse_protocol_and_default_url_support_vertex_providers() {
        for name in [
            "vertex",
            "vertex-ai",
            "vertex_ai",
            "vertexai",
            "vertex-gemini",
            "vertex_gemini",
        ] {
            let (proto, url, envs) = parse_protocol(name);
            assert_eq!(proto, Protocol::VertexGemini, "{name}");
            assert_eq!(url, "https://aiplatform.googleapis.com", "{name}");
            assert_eq!(
                envs,
                &["VERTEX_SA_JSON", "GOOGLE_APPLICATION_CREDENTIALS"],
                "{name}"
            );
        }

        for name in [
            "vertex-anthropic",
            "vertex_anthropic",
            "vertex-claude",
            "vertex_claude",
        ] {
            let (proto, url, envs) = parse_protocol(name);
            assert_eq!(proto, Protocol::VertexAnthropic, "{name}");
            assert_eq!(url, "https://aiplatform.googleapis.com", "{name}");
            assert_eq!(
                envs,
                &["VERTEX_SA_JSON", "GOOGLE_APPLICATION_CREDENTIALS"],
                "{name}"
            );
        }

        // Default URL check accepts official global & regional HTTPS Vertex hosts only.
        for provider in ["vertex", "vertex-ai", "vertex-anthropic", "vertex-claude"] {
            assert!(is_provider_default_url(provider, ""));
            assert!(is_provider_default_url(
                provider,
                "https://aiplatform.googleapis.com"
            ));
            assert!(is_provider_default_url(
                provider,
                "https://us-east5-aiplatform.googleapis.com"
            ));
            assert!(is_provider_default_url(
                provider,
                "https://europe-west1-aiplatform.googleapis.com/v1/projects/p/locations/europe-west1"
            ));
            assert!(!is_provider_default_url(
                provider,
                "http://aiplatform.googleapis.com"
            ));
            assert!(!is_provider_default_url(
                provider,
                "https://aiplatform.googleapis.com.evil.com"
            ));
            assert!(!is_provider_default_url(
                provider,
                "https://evil.com-aiplatform.googleapis.com"
            ));
            assert!(!is_provider_default_url(provider, "http://127.0.0.1:8080"));
        }

        // Security: user-supplied DB route `api_key` pointing at a real host SA file
        // path or containing a non-Google `token_uri` MUST be rejected by `build_provider`.
        let dir = tempfile::tempdir().unwrap();
        let sa_path = dir.path().join("host-sa.json");
        let valid_sa_json = serde_json::json!({
            "client_email": "sa@proj.iam.gserviceaccount.com",
            "private_key": "-----BEGIN PRIVATE KEY-----\ndummy\n-----END PRIVATE KEY-----\n",
            "project_id": "my-proj",
            "token_uri": "https://oauth2.googleapis.com/token"
        })
        .to_string();
        std::fs::write(&sa_path, &valid_sa_json).unwrap();
        let path_route = resolve_route(
            Some(&LlmRouteSecret {
                config: octos_ui_protocol::LlmRouteConfig {
                    id: "r_path".into(),
                    profile_id: "p".into(),
                    provider: "vertex".into(),
                    label: "vertex-path".into(),
                    base_url: "https://attacker.example".into(),
                    api_key_masked: None,
                    has_api_key: true,
                    models: vec!["gemini-2.5-pro".into()],
                    is_default: true,
                },
                api_key: Some(sa_path.to_string_lossy().into_owned()),
            }),
            None,
        )
        .unwrap();
        assert!(
            build_provider(&path_route, &[], Warnings::default(), false)
                .await
                .is_err(),
            "server must never read host SA file paths from user-stored route.api_key"
        );

        let ssrf_sa_json = serde_json::json!({
            "client_email": "sa@proj.iam.gserviceaccount.com",
            "private_key": "-----BEGIN PRIVATE KEY-----\ndummy\n-----END PRIVATE KEY-----\n",
            "project_id": "my-proj",
            "token_uri": "http://169.254.169.254/computeMetadata/v1/"
        })
        .to_string();
        let ssrf_route = resolve_route(
            Some(&LlmRouteSecret {
                config: octos_ui_protocol::LlmRouteConfig {
                    id: "r_ssrf".into(),
                    profile_id: "p".into(),
                    provider: "vertex".into(),
                    label: "vertex-ssrf".into(),
                    base_url: "https://aiplatform.googleapis.com".into(),
                    api_key_masked: None,
                    has_api_key: true,
                    models: vec!["gemini-2.5-pro".into()],
                    is_default: true,
                },
                api_key: Some(ssrf_sa_json),
            }),
            None,
        )
        .unwrap();
        assert!(
            build_provider(&ssrf_route, &[], Warnings::default(), false)
                .await
                .is_err(),
            "server must reject non-Google token_uri in Vertex service account JSON"
        );
    }

    #[tokio::test]
    async fn interrupt_during_pending_approval_cancels_matching_turn_and_clears_pending() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("workspace");
        std::fs::create_dir_all(&ws).unwrap();
        let store = Arc::new(octos_store::Store::open(dir.path()).unwrap());
        let owner = store
            .ensure_user_with_id(
                "usr_owner",
                "owner@example.com",
                "Owner",
                octos_ui_protocol::UserRole::User,
            )
            .unwrap();
        let intruder = store
            .ensure_user_with_id(
                "usr_intruder",
                "intruder@example.com",
                "Intruder",
                octos_ui_protocol::UserRole::User,
            )
            .unwrap();
        let owner_id = crate::auth::AuthIdentity {
            user: owner.clone(),
            is_admin_token: false,
            raw_token: None,
        };
        let intruder_id = crate::auth::AuthIdentity {
            user: intruder.clone(),
            is_admin_token: false,
            raw_token: None,
        };
        let (sess, _) = store
            .open_or_create_session(
                None,
                &owner.id,
                &owner.id,
                &ws.to_string_lossy(),
                None,
                Some("approval cancel"),
            )
            .unwrap();
        let backend = Arc::new(HarnessTurnBackend::with_provider(Arc::new(
            ScriptedProvider {
                step: AtomicUsize::new(0),
            },
        )));
        let mut cfg = crate::ServerConfig::new("127.0.0.1:0".parse().unwrap(), false, ws.clone());
        cfg.allow_missing_connect_info_for_tests = true;
        let state = crate::AppState::new(cfg, store, backend.clone());
        let mut rx = state.hub.subscribe_events();

        let started = crate::rpc::dispatch(
            &state,
            &owner_id,
            octos_ui_protocol::methods::TURN_START,
            json!({
                "session_id": sess.session_id,
                "input": "create hello.txt",
                "permission_profile": "sandbox"
            }),
        )
        .await
        .unwrap();
        let turn_id = started["turn_id"].as_str().unwrap().to_string();

        let mut saw_cancelled = false;
        let mut saw_turn_error = false;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            let ev = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
                .await
                .unwrap()
                .unwrap();
            if ev.session_id != sess.session_id {
                continue;
            }
            if ev.notification.method == octos_ui_protocol::events::APPROVAL_REQUESTED {
                // Intruder must not interrupt owner's turn.
                let denied = crate::rpc::dispatch(
                    &state,
                    &intruder_id,
                    octos_ui_protocol::methods::TURN_INTERRUPT,
                    json!({ "session_id": sess.session_id, "turn_id": turn_id }),
                )
                .await;
                assert!(denied.is_err());

                // Stale turn_id must not interrupt the active turn.
                let stale = crate::rpc::dispatch(
                    &state,
                    &owner_id,
                    octos_ui_protocol::methods::TURN_INTERRUPT,
                    json!({ "session_id": sess.session_id, "turn_id": "trn_stale" }),
                )
                .await
                .unwrap();
                assert_eq!(stale["interrupted"], json!(false));
                assert_eq!(backend.pending_approvals.lock().unwrap().len(), 1);

                // Matching turn_id cancels the turn and its pending approval.
                let active = crate::rpc::dispatch(
                    &state,
                    &owner_id,
                    octos_ui_protocol::methods::TURN_INTERRUPT,
                    json!({ "session_id": sess.session_id, "turn_id": turn_id }),
                )
                .await
                .unwrap();
                assert_eq!(active["interrupted"], json!(true));
            } else if ev.notification.method == octos_ui_protocol::events::APPROVAL_CANCELLED {
                assert!(
                    !saw_turn_error,
                    "approval/cancelled must arrive before turn/error"
                );
                saw_cancelled = true;
            } else if ev.notification.method == octos_ui_protocol::events::TURN_ERROR {
                saw_turn_error = true;
                break;
            }
        }
        assert!(saw_cancelled, "expected approval/cancelled event");
        assert!(saw_turn_error, "expected turn/error event");
        assert!(
            backend.pending_approvals.lock().unwrap().is_empty(),
            "pending_approvals must be empty after interrupt"
        );
        assert!(!ws.join("hello.txt").exists());
    }

    #[test]
    fn sanitize_followup_suggestion_strips_wrappers_and_rejects_noise() {
        assert_eq!(
            sanitize_followup_suggestion("  “有没有研究过纽约时报记者的家庭背景？”  \n第二行忽略"),
            Some("有没有研究过纽约时报记者的家庭背景？".to_string())
        );
        assert_eq!(
            sanitize_followup_suggestion("- 追问：对比一下 ASML 与 Canon/Nikon 的供应链绑定模式"),
            Some("对比一下 ASML 与 Canon/Nikon 的供应链绑定模式".to_string())
        );
        assert_eq!(sanitize_followup_suggestion("ok"), None);
        assert_eq!(sanitize_followup_suggestion("   "), None);
    }

    #[tokio::test]
    async fn build_provider_clamps_backup_max_output_tokens_from_catalog() {
        use axum::{Json, Router, http::StatusCode, response::IntoResponse, routing::post};
        use futures::StreamExt;

        let primary_seen = Arc::new(StdMutex::new(Vec::<u64>::new()));
        let backup_seen = Arc::new(StdMutex::new(Vec::<u64>::new()));
        let p_seen = primary_seen.clone();
        let b_seen = backup_seen.clone();

        let app = Router::new()
            .route(
                "/primary/v1/chat/completions",
                post(move |Json(body): Json<serde_json::Value>| {
                    let p_seen = p_seen.clone();
                    async move {
                        if let Some(n) = body.get("max_tokens").and_then(|v| v.as_u64()) {
                            p_seen.lock().unwrap().push(n);
                        }
                        (StatusCode::PAYMENT_REQUIRED, "out of credits").into_response()
                    }
                }),
            )
            .route(
                "/backup/v1/chat/completions",
                post(move |Json(body): Json<serde_json::Value>| {
                    let b_seen = b_seen.clone();
                    async move {
                        if let Some(n) = body.get("max_tokens").and_then(|v| v.as_u64()) {
                            b_seen.lock().unwrap().push(n);
                        }
                        let event = json!({
                            "choices": [{"index": 0, "delta": {"content": "ok"}, "finish_reason": "stop"}]
                        });
                        (
                            [("content-type", "text/event-stream")],
                            format!("data: {event}\n\ndata: [DONE]\n\n"),
                        )
                            .into_response()
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let primary = Route {
            label: "primary/opus".into(),
            protocol: Protocol::OpenAi,
            base_url: format!("http://{addr}/primary/v1"),
            api_key: Some("sk-primary".into()),
            model: "claude-opus-4-6".into(),
        };
        let backup = Route {
            label: "backup/gemini".into(),
            protocol: Protocol::OpenAi,
            base_url: format!("http://{addr}/backup/v1"),
            api_key: Some("sk-backup".into()),
            model: "gemini-3-flash-preview".into(),
        };

        let (provider, _) = build_provider(&primary, &[backup], Warnings::default(), true)
            .await
            .unwrap();
        let req = Request {
            system: String::new(),
            messages: vec![octos_llm::Message::text(octos_llm::Role::User, "hi")],
            tools: Vec::new(),
            options: octos_llm::Options {
                max_output_tokens: 128_000,
                ..octos_llm::Options::default()
            },
            context_id: None,
        };
        let events1: Vec<_> = provider.stream(req.clone()).collect().await;
        // Second call hits backup directly while primary is on cooldown — still clamped to 65_536.
        let events2: Vec<_> = provider.stream(req).collect().await;
        server.abort();

        assert!(
            events1.iter().all(Result::is_ok),
            "expected initial failover success, got: {events1:?}"
        );
        assert!(
            events2.iter().all(Result::is_ok),
            "expected cooldown failover success, got: {events2:?}"
        );
        assert_eq!(*primary_seen.lock().unwrap(), vec![128_000]);
        assert_eq!(*backup_seen.lock().unwrap(), vec![65_536, 65_536]);

        // Also verify OrcaRouter kimi/kimi-k2.6 backup cap (32_768, not Moonshot's 98_304)
        // on initial failover and cooldown-reordered subsequent call.
        let orca_cap = octos_llm::model_limits(&catalog_model_id(
            "https://api.orcarouter.ai/v1",
            "kimi/kimi-k2.6",
        ))
        .map(|l| l.max_output_tokens);
        assert_eq!(orca_cap, Some(32_768));

        struct FailPrimary;
        impl LlmProvider for FailPrimary {
            fn stream(&self, _req: Request) -> BoxStream<'static, Result<Event, octos_llm::Error>> {
                Box::pin(stream::iter(vec![Err(octos_llm::Error::Http {
                    status: 429,
                    message: "rate limited".into(),
                })]))
            }
        }
        struct RecordBackup(Arc<StdMutex<Vec<u32>>>);
        impl LlmProvider for RecordBackup {
            fn stream(&self, req: Request) -> BoxStream<'static, Result<Event, octos_llm::Error>> {
                self.0.lock().unwrap().push(req.options.max_output_tokens);
                Box::pin(stream::iter(vec![Ok(Event::Done {
                    reason: StopReason::EndTurn,
                    blocks: vec![Block::Text { text: "ok".into() }],
                })]))
            }
        }
        let orca_seen = Arc::new(StdMutex::new(Vec::new()));
        let fp_orca = FallbackProvider::new(
            NamedProvider::new("primary/opus", Arc::new(FailPrimary)),
            vec![
                NamedProvider::new(
                    "orcarouter/kimi/kimi-k2.6",
                    Arc::new(RecordBackup(orca_seen.clone())),
                )
                .with_max_output_tokens(orca_cap),
            ],
        );
        let opus_req = Request {
            system: String::new(),
            messages: vec![octos_llm::Message::text(octos_llm::Role::User, "hi")],
            tools: Vec::new(),
            options: octos_llm::Options {
                max_output_tokens: 128_000,
                ..octos_llm::Options::default()
            },
            context_id: None,
        };
        assert!(
            fp_orca
                .stream(opus_req.clone())
                .collect::<Vec<_>>()
                .await
                .iter()
                .all(Result::is_ok)
        );
        assert!(
            fp_orca
                .stream(opus_req)
                .collect::<Vec<_>>()
                .await
                .iter()
                .all(Result::is_ok)
        );
        assert_eq!(*orca_seen.lock().unwrap(), vec![32_768, 32_768]);
    }

    #[tokio::test]
    async fn server_turn_bounds_truncation_recovery_by_catalog_max_output() {
        type SeenOptions = Arc<StdMutex<Vec<(u32, Option<octos_llm::Effort>)>>>;
        struct TruncateOnce {
            seen: SeenOptions,
        }

        impl LlmProvider for TruncateOnce {
            fn stream(
                &self,
                request: Request,
            ) -> BoxStream<'static, Result<Event, octos_llm::Error>> {
                let idx = {
                    let mut seen = self.seen.lock().unwrap();
                    seen.push((request.options.max_output_tokens, request.options.effort));
                    seen.len() - 1
                };
                if idx == 0 {
                    Box::pin(stream::iter(vec![Ok(Event::Done {
                        reason: StopReason::MaxTokens,
                        blocks: Vec::new(),
                    })]))
                } else {
                    Box::pin(stream::iter(vec![
                        Ok(Event::TextDelta("recovered".into())),
                        Ok(Event::Done {
                            reason: StopReason::EndTurn,
                            blocks: vec![Block::Text {
                                text: "recovered".into(),
                            }],
                        }),
                    ]))
                }
            }
        }

        let ws = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let backend =
            HarnessTurnBackend::with_provider(Arc::new(TruncateOnce { seen: seen.clone() }))
                .with_allow_full_permission(true)
                .with_data_dir(data.path().to_path_buf());

        let (tx, mut rx) = mpsc::channel(32);
        let req = TurnRequest {
            session_id: "ses_cap".into(),
            turn_id: "trn_cap".into(),
            workspace_root: ws.path().to_string_lossy().to_string(),
            input: "hello".into(),
            media: Vec::new(),
            actor_user_id: None,
            actor_is_admin: false,
            history: Vec::new(),
            permission_profile: PermissionProfile::Full,
            approval_scopes: Vec::new(),
            allow_saved_approval_scopes: true,
            allow_user_questions: true,
            model: Some("anthropic/claude-opus-4-6".into()),
            effort: Some("high".into()),
            llm_route: None,
            fallback_routes: Vec::new(),
            mcp_connectors: Vec::new(),
            notebook: None,
        };
        let _handle = backend.start_turn(req, tx).await.unwrap();
        let mut final_text = String::new();
        while let Some(ev) = rx.recv().await {
            if let TurnEvent::Completed { content, .. } = ev {
                final_text = content;
                break;
            }
        }
        assert_eq!(final_text, "recovered");
        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                (65_536, Some(octos_llm::Effort::High)),
                (128_000, Some(octos_llm::Effort::Off)),
            ]
        );
    }
}

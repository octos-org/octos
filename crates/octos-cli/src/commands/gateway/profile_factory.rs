//! Profile-based actor factory builder for child bot / sub-account sessions.
//!
//! When the gateway receives a message targeted at a specific profile (e.g. a
//! Matrix child bot), this builder constructs a dedicated [`ActorFactory`] with
//! the profile's own LLM stack, tool registry, skills, and system prompt.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use colored::Colorize;
use eyre::{Result, WrapErr};
use octos_agent::{AgentConfig, HookContext, HookExecutor, ToolRegistry};
use octos_bus::{ActiveSessionStore, CronService};
use octos_core::OutboundMessage;
use octos_llm::{
    AdaptiveConfig, AdaptiveRouter, LlmProvider, ProviderChain, ProviderRouter, RetryProvider,
};
use octos_memory::{EpisodeStore, MemoryStore};
use tokio::sync::{RwLock, mpsc};
use tracing::{info, warn};

use super::build_system_prompt;
use crate::commands::chat::resolve_provider_policy;
use crate::config::{Config, detect_provider};
use crate::runtime::embedder::create_embedder_async;
use crate::runtime::profile_env::plugin_inherited_env_to_remove;
#[cfg(feature = "web")]
pub(crate) use crate::runtime::profile_env::profile_search_provider_keys;
pub(crate) use crate::runtime::profile_env::{build_research_synthesis_config, profile_plugin_env};
use crate::session_actor::{
    ActorFactory, PendingMessages, PipelineToolFactory, SessionTaskQueryStore,
    SnapshotToolRegistryFactory,
};

/// Provider + model name + optional adaptive router, returned by [`build_llm_stack`].
/// (full LLM, provider name, adaptive router, strong-only LLM for slides)
pub(crate) type LlmStack = (
    Arc<dyn LlmProvider>,
    String,
    Option<Arc<AdaptiveRouter>>,
    Arc<dyn LlmProvider>,
);

pub(crate) fn build_llm_stack(
    config: &Config,
    no_retry: bool,
    data_dir: &std::path::Path,
) -> Result<LlmStack> {
    let model = config.model.clone();
    let base_url = config.base_url.clone();
    let provider_name = config
        .provider
        .clone()
        .or_else(|| model.as_deref().and_then(detect_provider).map(String::from))
        .ok_or_else(|| {
            eyre::eyre!("no LLM provider configured. Set provider in config or profile JSON")
        })?;

    use crate::commands::chat::create_provider;
    let base_provider = create_provider(&provider_name, config, model, base_url)?;
    let mut adaptive_router_ref: Option<Arc<AdaptiveRouter>> = None;

    // T-0549: build the credential pool + content classifier from config
    // at the same config→builder point `build_adaptive_provider_chain`
    // uses, so the gateway profile factory's router is wired identically.
    let credential_pool =
        crate::qos_catalog::build_credential_pool(config.credential_pool.as_ref(), data_dir);
    let content_classifier =
        crate::qos_catalog::build_content_classifier(config.content_routing.as_ref());

    // #2142: operator override of the primary's effective context window.
    let base_provider = crate::qos_catalog::apply_context_window_override(
        base_provider,
        config.context_window,
        "primary",
    );

    let llm: Arc<dyn LlmProvider> = if no_retry {
        base_provider
    } else if config.fallback_models.is_empty() {
        Arc::new(RetryProvider::new(base_provider))
    } else {
        let mut providers: Vec<Arc<dyn LlmProvider>> =
            vec![Arc::new(RetryProvider::new(base_provider))];
        let mut costs: Vec<f64> = vec![0.0]; // primary cost unknown
        for fallback in &config.fallback_models {
            let provider =
                crate::qos_catalog::create_fallback_provider(config, &provider_name, fallback)
                    .wrap_err_with(|| {
                        format!(
                            "configured profile fallback construction failed (operation=build_fallback_lane provider={} model={})",
                            fallback.provider,
                            fallback.model.as_deref().unwrap_or("<default>")
                        )
                    })?;
            // #2142: per-fallback context-window override.
            let provider = crate::qos_catalog::apply_context_window_override(
                provider,
                fallback.context_window,
                "fallback",
            );
            providers.push(Arc::new(RetryProvider::new(provider)));
            costs.push(fallback.cost_per_m.unwrap_or(0.0));
        }

        if providers.len() > 1 {
            let routing_config = config.adaptive_routing.as_ref();
            let adaptive_config = routing_config.map(AdaptiveConfig::from).unwrap_or_default();
            let mode = routing_config.map_or(octos_llm::AdaptiveMode::Lane, |v| v.mode.into());
            let qos_ranking = routing_config.map_or(true, |v| v.qos_ranking);
            let slot_count = providers.len();
            let router = Arc::new(
                AdaptiveRouter::new(providers, &costs, adaptive_config)
                    .with_adaptive_config(mode, qos_ranking),
            );
            // T-0549: attach the SAME credential pool to every provider
            // slot and install the content classifier — same wiring as
            // `qos_catalog::build_adaptive_provider_chain`.
            crate::qos_catalog::wire_router_pool_and_classifier(
                &router,
                slot_count,
                credential_pool.as_ref(),
                content_classifier.as_ref(),
            );
            // Wave-4c: surface AutoEscalationConfig from config.json so
            // operators can disable the latency feedback loop on the
            // gateway-side too. `qos_catalog::build_adaptive_provider_chain`
            // does the equivalent for the serve / ProfileRuntime path;
            // this is the same wiring for `commands::gateway`.
            if let Some(ar) = routing_config {
                router.set_auto_escalation_config(octos_llm::AutoEscalationConfig::from(
                    &ar.auto_escalation,
                ));
            }
            adaptive_router_ref = Some(router.clone());
            router
        } else {
            Arc::new(ProviderChain::new(providers))
        }
    };

    let llm_strong = build_strong_chain(config, &provider_name, no_retry)?;

    Ok((llm, provider_name, adaptive_router_ref, llm_strong))
}

/// Build a provider chain using only fallback models marked `strong: true`.
/// Used by slides sessions that need reliable providers for 30+ tool payloads.
pub(crate) fn build_strong_chain(
    config: &Config,
    provider_name: &str,
    no_retry: bool,
) -> Result<Arc<dyn LlmProvider>> {
    use crate::commands::chat::create_provider;
    let primary = create_provider(
        provider_name,
        config,
        config.model.clone(),
        config.base_url.clone(),
    )?;
    let strong_fallbacks: Vec<_> = config
        .fallback_models
        .iter()
        .filter(|fb| fb.strong)
        .collect();
    if no_retry {
        return Ok(primary);
    }
    if strong_fallbacks.is_empty() {
        return Ok(Arc::new(RetryProvider::new(primary)));
    }
    let mut providers: Vec<Arc<dyn LlmProvider>> = vec![Arc::new(RetryProvider::new(primary))];
    for fallback in strong_fallbacks {
        let provider = crate::qos_catalog::create_fallback_provider(config, provider_name, fallback)
        .wrap_err_with(|| {
            format!(
                "configured strong fallback construction failed (operation=build_strong_lane provider={} model={})",
                fallback.provider,
                fallback.model.as_deref().unwrap_or("<default>")
            )
        })?;
        providers.push(Arc::new(RetryProvider::new(provider)));
    }
    Ok(Arc::new(ProviderChain::new(providers)))
}

fn secondary_provider_env_vars(provider_name: &str) -> Option<(&'static str, &'static str)> {
    match provider_name {
        "gemini" | "google" => Some(("GEMINI_API_KEY", "GEMINI_BASE_URL")),
        "dashscope" | "qwen" => Some(("DASHSCOPE_API_KEY", "DASHSCOPE_BASE_URL")),
        _ => None,
    }
}

pub(crate) fn build_plugin_env(
    config: &crate::config::Config,
    provider_name: &str,
) -> Vec<(String, String)> {
    let mut env = Vec::new();
    let push_if_absent = |env: &mut Vec<(String, String)>, var: &str, value: String| {
        if !env.iter().any(|(k, _)| k == var) {
            env.push((var.to_string(), value));
        }
    };

    // Resolve the provider's base URL (config override > registry default)
    let base_url = config.base_url.clone().or_else(|| {
        octos_llm::registry::lookup(provider_name)
            .and_then(|e| e.default_base_url)
            .map(String::from)
    });

    // AI gateway providers (r9s, etc.) support multiple downstream APIs with
    // the same credentials. Inject env vars for ALL downstream APIs so skills
    // like mofa-slides (Gemini), mofa-infographic (Gemini + Dashscope) work.
    let is_gateway = matches!(provider_name, "r9s" | "r9s.ai");

    if let Ok(api_key) = config.get_api_key(provider_name) {
        if is_gateway {
            // Gateway: same API key works for all downstream providers
            env.push(("GEMINI_API_KEY".to_string(), api_key.clone()));
            env.push(("DASHSCOPE_API_KEY".to_string(), api_key.clone()));
            env.push(("OPENAI_API_KEY".to_string(), api_key));
        } else if let Some(key_var) = secondary_provider_env_vars(provider_name)
            .map(|(k, _)| k)
            .or_else(|| {
                // Vertex authenticates with a service-account JSON, not an API
                // key. It is not a usable credential for any plugin, and must
                // never be forwarded under the wrong `OPENAI_API_KEY` name —
                // so inject nothing for it.
                (!matches!(provider_name, "vertex" | "vertex-ai" | "vertexai"))
                    .then_some("OPENAI_API_KEY")
            })
        {
            env.push((key_var.to_string(), api_key));
        }
    }

    if let Some(ref url) = base_url {
        if is_gateway {
            // Gateway: each downstream API has its own path prefix.
            // The registry base_url is the OpenAI-compatible endpoint (e.g. https://api.r9s.ai/v1).
            // Derive the Gemini and Dashscope URLs by replacing the path.
            let origin = url.trim_end_matches('/');
            let origin_base = origin.rfind("/v").map(|i| &origin[..i]).unwrap_or(origin);
            env.push((
                "GEMINI_BASE_URL".to_string(),
                format!("{origin_base}/v1beta"),
            ));
            env.push((
                "DASHSCOPE_BASE_URL".to_string(),
                format!("{origin_base}/compatible-mode/v1"),
            ));
            env.push(("OPENAI_BASE_URL".to_string(), url.clone()));
        } else {
            let url_var =
                secondary_provider_env_vars(provider_name).map_or("OPENAI_BASE_URL", |(_, u)| u);
            env.push((url_var.to_string(), url.clone()));
        }
    }

    // Also inject keys for any secondary providers configured as fallbacks,
    // so skills that call multiple APIs (e.g. Gemini for image + Dashscope for OCR)
    // can access all configured keys.
    for fb in &config.fallback_models {
        let Some((key_var, url_var)) = secondary_provider_env_vars(fb.provider.as_str()) else {
            continue; // don't overwrite primary OPENAI_API_KEY
        };
        let fb_key = if fb.api_key_env.is_some() {
            let mut c = config.clone();
            c.api_key_env = fb.api_key_env.clone();
            c.get_api_key(&fb.provider)
        } else {
            config.get_api_key(&fb.provider)
        };
        if let Ok(key) = fb_key {
            push_if_absent(&mut env, key_var, key);
        }
        if let Some(ref url) = fb.base_url {
            push_if_absent(&mut env, url_var, url.clone());
        }
    }

    if !env.is_empty() {
        info!(
            count = env.len(),
            vars = ?env.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
            "injecting provider env vars into plugin processes"
        );
    }

    env
}

/// Memory bank tools.
pub(super) fn register_memory_bank_tools(
    tools: &mut ToolRegistry,
    memory_store: &Arc<MemoryStore>,
    recall: &Arc<octos_memory::RecallStore>,
    embedder: &Option<Arc<dyn octos_llm::EmbeddingProvider>>,
    refresh_enabled: bool,
) {
    tools.register(
        octos_agent::RecallMemoryTool::new(memory_store.clone())
            .with_recall(recall.clone(), embedder.clone()),
    );
    tools.register(octos_agent::MemorySearchTool::new(
        recall.clone(),
        embedder.clone(),
    ));
    tools.register(octos_agent::MemoryLoadTool::new(
        recall.clone(),
        memory_store.clone(),
    ));
    tools.register(octos_agent::SaveMemoryTool::new(memory_store.clone()));
    tools.register(octos_agent::RecordMemoryUseTool::new(memory_store.clone()));
    if refresh_enabled {
        tools.register(octos_agent::MemoryNoteTool::new(memory_store.clone()));
    }
}

pub(super) async fn start_mcp_servers_into(
    tools: &mut ToolRegistry,
    servers: &[octos_agent::McpServerConfig],
    label: &str,
) {
    if servers.is_empty() {
        return;
    }
    #[cfg(feature = "mcp")]
    match octos_agent::McpClient::start(servers).await {
        Ok(client) => client.register_tools(tools),
        Err(e) => warn!("{label} MCP initialization failed: {e}"),
    }
    #[cfg(not(feature = "mcp"))]
    {
        let _ = tools;
        warn!("{label} MCP servers are configured, but this build has no MCP client");
    }
}

pub(super) fn register_browser_timeout(
    tools: &mut ToolRegistry,
    secs: Option<u64>,
    tool_config: &Arc<octos_agent::ToolConfigStore>,
) {
    #[cfg(feature = "browser")]
    if let Some(secs) = secs {
        tools.register(
            octos_agent::BrowserTool::with_timeout(Duration::from_secs(secs))
                .with_config(tool_config.clone()),
        );
    }
    #[cfg(not(feature = "browser"))]
    let _ = (tools, secs, tool_config);
}

/// Apply `config`'s tool policy, context-based tag filter and provider-specific
/// tool policy to `tools`.
pub(crate) fn apply_config_tool_filters(
    tools: &mut ToolRegistry,
    config: &Config,
    provider_name: &str,
    model_id: &str,
) {
    if let Some(ref policy) = config.tool_policy {
        tools.apply_policy(policy);
    }
    if !config.context_filter.is_empty() {
        tools.set_context_filter(config.context_filter.clone());
    }
    if let Some(policy) = resolve_provider_policy(config, provider_name, model_id) {
        tools.set_provider_policy(policy);
    }
}

/// Register each of `config.fallback_models` on `router`, keyed by model name
/// ("{model}" or "{model}-{n}" for duplicates); returns how many registered.
/// `profile_id` is `Some` for a child bot (no console line, profile-tagged warning).
pub(crate) fn register_fallback_sub_providers(
    router: &ProviderRouter,
    config: &Config,
    provider_name: &str,
    profile_id: Option<&str>,
) -> usize {
    let mut key_counts: HashMap<String, usize> = HashMap::new();
    let mut registered = 0usize;
    for fb in &config.fallback_models {
        match crate::qos_catalog::create_fallback_provider(config, provider_name, fb) {
            Ok(p) => {
                // Build a unique key from model name
                let base_key = fb.model.as_deref().unwrap_or(&fb.provider).to_string();
                let count = key_counts.entry(base_key.clone()).or_insert(0);
                let key = if *count == 0 {
                    base_key.clone()
                } else {
                    format!("{base_key}-{count}")
                };
                *count += 1;

                router.register_with_full_meta(
                    &key,
                    Arc::new(RetryProvider::new(p)),
                    None,
                    None,
                    None,
                );
                if profile_id.is_none() {
                    println!(
                        "  {}: {}/{}",
                        "Auto sub-provider".cyan(),
                        key,
                        fb.model.as_deref().unwrap_or("default")
                    );
                }
                registered += 1;
            }
            Err(e) => match profile_id {
                Some(profile_id) => warn!(
                    profile_id,
                    provider = %fb.provider,
                    error = %e,
                    "skipping child bot fallback as sub-provider"
                ),
                None => {
                    warn!(provider = %fb.provider, error = %e, "skipping fallback as sub-provider");
                }
            },
        }
    }
    registered
}

pub(super) struct ProfileActorFactoryBuilder {
    pub(super) profile_store: Arc<crate::profiles::ProfileStore>,
    pub(super) project_dir: PathBuf,
    /// Resolved host data root for profile isolation and plugin routing.
    pub(super) effective_octos_home: PathBuf,
    pub(super) tool_config: Arc<octos_agent::ToolConfigStore>,
    pub(super) memory: Arc<EpisodeStore>,
    pub(super) memory_store: Arc<MemoryStore>,
    pub(super) recall: Arc<octos_memory::RecallStore>,
    pub(super) agent_config: AgentConfig,
    pub(super) out_tx: mpsc::Sender<OutboundMessage>,
    pub(super) spawn_inbound_tx: mpsc::Sender<octos_core::InboundMessage>,
    pub(super) cron_service: Arc<CronService>,
    pub(super) tool_registry_factory: Arc<SnapshotToolRegistryFactory>,
    pub(super) pipeline_factory: Option<Arc<dyn PipelineToolFactory + Send + Sync>>,
    pub(super) session_timeout_secs: u64,
    pub(super) shutdown: Arc<AtomicBool>,
    pub(super) cwd: PathBuf,
    pub(super) provider_policy: Option<octos_agent::ToolPolicy>,
    pub(super) worker_prompt: Option<String>,
    pub(super) provider_router: Option<Arc<ProviderRouter>>,
    pub(super) active_sessions: Arc<RwLock<ActiveSessionStore>>,
    pub(super) pending_messages: PendingMessages,
    pub(super) queue_mode: crate::config::QueueMode,
    pub(super) plugin_prompt_fragments: Vec<String>,
    pub(super) no_retry: bool,
    /// Sandbox config for child bot tool registries.
    pub(super) sandbox_config: octos_agent::SandboxConfig,
    pub(super) task_query_store: SessionTaskQueryStore,
    /// M8 fix-first item 8 (gap 2): shared SubAgentOutputRouter cloned
    /// into every ActorFactory built by this builder.
    pub(super) subagent_output_router: Arc<octos_agent::SubAgentOutputRouter>,
    /// Section B (codex review round-4): host-level plugin policy, OR'd
    /// with the profile's own `plugins.require_signed` so a host config
    /// can mandate strict signing even when individual profile JSONs omit
    /// the flag. Mirrors `ProfileRuntime::bootstrap_with_host_plugins`.
    pub(super) host_plugins: crate::config::PluginsConfig,
    /// Host-level memory settings from the gateway's resolved config (which
    /// already applied the config-beats-env precedence in
    /// `Config::from_file`). Routed child profiles that omit `memory` fall
    /// back to this, NOT to a re-read of the ambient env var, so they follow
    /// the exact precedence of the main actor.
    pub(super) host_memory: Option<crate::config::MemoryConfig>,
}

impl ProfileActorFactoryBuilder {
    pub(super) async fn build(&self, profile_id: &str) -> Result<ActorFactory> {
        let profile = self
            .profile_store
            .get(profile_id)?
            .ok_or_else(|| eyre::eyre!("target profile '{profile_id}' not found"))?;
        // Resolve through the single shared resolver so routed child bots get
        // BOTH parent/sub-account inheritance AND the store's global
        // `profile-defaults.json` base (hooks / sandbox / plugin signing /
        // memory). `resolve_effective_profile` alone dropped the defaults
        // layer, so a child bot silently missed operator-mandated hooks and
        // sandbox restrictions.
        let effective_profile = self.profile_store.resolve_runtime_profile(&profile);
        let mut profile_config = crate::profiles::config_from_profile(&effective_profile, None);
        // Section B (codex review round-4): OR-merge the host's
        // `plugins.require_signed` onto the profile-derived flag so a
        // child profile that omits the new `plugins` block still honours
        // the host-level strict-signing policy.
        if self.host_plugins.require_signed {
            profile_config.plugins.require_signed = true;
        }
        // Host memory settings apply field-by-field when the child profile
        // doesn't override them (same pattern as bootstrap_with_host_plugins).
        crate::config::merge_host_memory_into_profile(
            &mut profile_config.memory,
            self.host_memory.as_ref(),
        );
        let profile_data_dir = self.profile_store.resolve_data_dir(&effective_profile);
        profile_config.spend_profile = Some((profile_id.to_owned(), profile_data_dir.clone()));
        let (llm, provider_name, adaptive_router, llm_strong) =
            build_llm_stack(&profile_config, self.no_retry, &profile_data_dir)?;
        let llm_for_compaction = llm.clone();
        let model_id = llm.model_id().to_string();

        // Skill layering v1: the child bot inherits the resolved profile's skill
        // selection. `None` ⇒ no skills layer ⇒ every discovered skill loads.
        let skill_filter = effective_profile
            .config
            .skills
            .as_ref()
            .map(|s| s.to_agent_filter());
        let skills_loader = crate::skills_scope::build_account_skills_loader(&profile_data_dir)
            .with_skill_filter(skill_filter.clone());

        let mut child_plugin_prompt_fragments = Vec::new();
        let mut child_plugin_hooks: Vec<octos_agent::HookConfig> = Vec::new();

        let max_inject_tokens = crate::config::MemoryConfig::effective_max_inject_tokens(
            profile_config.memory.as_ref(),
        );
        let memory_refresh_enabled =
            crate::config::MemoryConfig::refresh_enabled(profile_config.memory.as_ref());
        let mut system_prompt = build_system_prompt(
            effective_profile.config.gateway.system_prompt.as_deref(),
            &profile_data_dir,
            &self.project_dir,
            &skills_loader,
            &self.tool_config,
        )
        .await;
        for fragment in &self.plugin_prompt_fragments {
            system_prompt.post_memory.push_str("\n\n");
            system_prompt.post_memory.push_str(fragment);
        }
        let mut pipeline_factory = self.pipeline_factory.clone();
        let mut provider_policy = self.provider_policy.clone();
        let mut worker_prompt = self.worker_prompt.clone();
        let mut provider_router = self.provider_router.clone();
        // Collected for SpawnTool subagents (set inside the else branch below).
        let mut actor_plugin_dirs: Vec<PathBuf> = Vec::new();
        let mut actor_plugin_env: Vec<(String, String)> = Vec::new();

        // Resolve the profile's embedding provider ONCE; the child
        // pipeline factory and the ActorFactory below share this handle
        // (codex P3: duplicate resolves broke the single-handle
        // invariant and doubled keychain lookups).
        let profile_embedder = create_embedder_async(&profile_config)
            .await
            .map(|e| e as Arc<dyn octos_llm::EmbeddingProvider>);
        // The routed profile's OWN recall index (its personal records live
        // under its data dir); the gateway's store is only right when both
        // are the same directory.
        let profile_recall: Arc<octos_memory::RecallStore> = if profile_data_dir
            == self.effective_octos_home
        {
            self.recall.clone()
        } else {
            crate::runtime::profile::open_recall_store(
                &profile_data_dir,
                &profile_config,
                profile_embedder.as_deref(),
            )
            .await
            .wrap_err_with(|| format!("failed to open recall store for profile '{profile_id}'"))?
        };

        // Child bots with admin_mode=true reuse the parent's tool registry snapshot
        // (which already has full tools + admin API). Child bots with admin_mode=false
        // build their own fresh registry (full tools, no admin API).
        let tool_registry_factory: Arc<SnapshotToolRegistryFactory> =
            if effective_profile.config.admin_mode {
                self.tool_registry_factory.clone()
            } else {
                let mut sandbox_config = self.sandbox_config.clone();
                if sandbox_config.read_allow_paths.is_empty() {
                    sandbox_config
                        .read_allow_paths
                        .push(self.project_dir.to_string_lossy().into_owned());
                }
                let sandbox = octos_agent::create_sandbox(&sandbox_config);
                let mut tools = ToolRegistry::with_builtins_and_sandbox(&profile_data_dir, sandbox);
                tools.set_output_dir_hint(
                    profile_data_dir
                        .join("skill-output")
                        .to_string_lossy()
                        .to_string(),
                );
                tools.inject_tool_config(self.tool_config.clone());
                register_browser_timeout(
                    &mut tools,
                    effective_profile.config.gateway.browser_timeout_secs,
                    &self.tool_config,
                );
                start_mcp_servers_into(
                    &mut tools,
                    &profile_config.mcp_servers,
                    &format!("child bot ({profile_id})"),
                )
                .await;

                // Load plugins
                let plugin_work_dir = profile_data_dir.join("skill-output");
                let mut plugin_env = build_plugin_env(&profile_config, &provider_name);
                plugin_env.extend(profile_plugin_env(&effective_profile));
                crate::skills_scope::push_runtime_plugin_env(
                    &mut plugin_env,
                    &profile_data_dir,
                    &self.project_dir,
                    Some(profile_id),
                    crate::skills_scope::discover_ominix_url().as_deref(),
                );
                let plugin_dirs = crate::skills_scope::build_account_plugin_dirs(&profile_data_dir);
                if !plugin_dirs.is_empty() {
                    // S2 plumbing: pass profile-scoped synthesis config so per-tenant
                    // routing of synthesis credentials works.
                    let synthesis_config = build_research_synthesis_config(&profile_config);
                    match octos_agent::PluginLoader::load_into_with_options_and_filter(
                        &mut tools,
                        &plugin_dirs,
                        &plugin_env,
                        octos_agent::PluginLoadOptions {
                            work_dir: Some(&plugin_work_dir),
                            synthesis_config,
                            // Section B: opt-in strict signature enforcement.
                            // Honours `plugins.require_signed` from the
                            // profile-derived config; default is `false`
                            // (backward compatible — unsigned plugins still
                            // load with a warning).
                            require_signed: profile_config.plugins.require_signed,
                            remove_inherited_env: plugin_inherited_env_to_remove(profile_id),
                        },
                        skill_filter.as_ref(),
                    ) {
                        Ok(result) => {
                            child_plugin_prompt_fragments = result.prompt_fragments;
                            child_plugin_hooks = result.hooks;
                            start_mcp_servers_into(
                                &mut tools,
                                &result.mcp_servers,
                                &format!("child bot ({profile_id}) skill"),
                            )
                            .await;
                        }
                        Err(e) => warn!(profile_id, "child bot plugin loading failed: {e}"),
                    }
                    // SPEC-VENDOR-NODE-V1 HTTP tool discovery — hard-fail per
                    // @ymote's Finding 2 contract (see chat.rs).
                    octos_agent::plugins::register_http_skills_on_startup(&mut tools, &plugin_dirs)
                        .await
                        .wrap_err_with(|| {
                            format!("HTTP tool discovery failed for child bot profile {profile_id}")
                        })?;
                }
                actor_plugin_dirs = plugin_dirs.clone();
                actor_plugin_env = plugin_env;
                #[cfg(feature = "web")]
                let search_provider_keys = profile_search_provider_keys(&effective_profile);
                #[cfg(feature = "web")]
                if !search_provider_keys.is_empty() {
                    tools.register(
                        octos_agent::WebSearchTool::new()
                            .with_config(self.tool_config.clone())
                            .with_provider_keys(search_provider_keys.clone()),
                    );
                }

                #[cfg(feature = "web")]
                tools.register(
                    octos_agent::DeepSearchTool::new(profile_data_dir.join("research"))
                        .with_provider_keys(search_provider_keys),
                );
                #[cfg(feature = "web")]
                tools.register(octos_agent::SynthesizeResearchTool::new(
                    llm.clone(),
                    profile_data_dir.clone(),
                ));
                tools.register(octos_agent::ManageSkillsTool::new(
                    profile_data_dir.join("skills"),
                ));
                register_memory_bank_tools(
                    &mut tools,
                    &self.memory_store,
                    &profile_recall,
                    &profile_embedder,
                    memory_refresh_enabled,
                );
                apply_config_tool_filters(&mut tools, &profile_config, &provider_name, &model_id);
                worker_prompt = Some(crate::commands::load_prompt(
                    "worker",
                    octos_agent::DEFAULT_WORKER_PROMPT,
                ));
                provider_policy = tools.provider_policy().cloned();

                let child_router = if self.provider_router.is_some() {
                    self.provider_router.clone()
                } else if profile_config.fallback_models.is_empty() {
                    None
                } else {
                    let router = Arc::new(ProviderRouter::new());
                    router.register_with_full_meta(
                        &model_id,
                        llm.clone(),
                        Some("Primary model".into()),
                        None,
                        None,
                    );
                    let registered = 1 + register_fallback_sub_providers(
                        &router,
                        &profile_config,
                        &provider_name,
                        Some(profile_id),
                    );
                    if registered > 1 { Some(router) } else { None }
                };
                provider_router = child_router.clone();

                // RFC-0 (#1289): LRU tool deferral + the `activate_tools`
                // meta-tool were removed. Every enabled tool is emitted every
                // turn (full schema) — no base-tool pin list or auto-defer pass.

                // PR #688 follow-up — codex finding: re-apply tool_policy
                // AFTER all base-registry tools have been registered. The
                // first pass at line ~648 ran before some late-registered base
                // tools existed, so a `tool_policy.deny` entry targeting them
                // was bypassed at the base level. Per-session re-apply in
                // `ActorFactory::spawn` still covers `run_pipeline`.
                if let Some(ref policy) = profile_config.tool_policy {
                    tools.apply_policy(policy);
                }

                // Child profiles must not bring back retired DOT execution.
                pipeline_factory = None;

                Arc::new(SnapshotToolRegistryFactory::new(tools))
            };

        if !child_plugin_prompt_fragments.is_empty() {
            for fragment in &child_plugin_prompt_fragments {
                system_prompt.post_memory.push_str("\n\n");
                system_prompt.post_memory.push_str(fragment);
            }
        }

        let mut all_hooks = effective_profile.config.hooks.clone();
        all_hooks.extend(child_plugin_hooks);
        let hooks = if all_hooks.is_empty() {
            None
        } else {
            Some(Arc::new(HookExecutor::new(all_hooks)))
        };
        let usage_ledger = Arc::new(
            crate::usage_ledger::PersistentUsageLedger::open_sync(&profile_data_dir)
                .wrap_err("failed to open profile usage ledger")?,
        );
        if let Some(ref router) = adaptive_router {
            router.set_qos_history_recorder(Arc::new(
                crate::qos_history::PersistentQosHistoryRecorder::new(
                    profile_id,
                    usage_ledger.clone(),
                ),
            ));
        }

        Ok(ActorFactory {
            agent_config: self.agent_config.clone(),
            llm: llm.clone(),
            llm_for_compaction,
            memory: self.memory.clone(),
            memory_inject_tokens: max_inject_tokens,
            memory_refresh_enabled,
            system_prompt: Arc::new(std::sync::RwLock::new(system_prompt)),
            hooks,
            hook_context_template: Some(HookContext {
                session_id: None,
                profile_id: Some(profile_id.to_string()),
            }),
            data_dir: profile_data_dir,
            spend: crate::session_actor::GatewaySpend::from_config(
                &profile_config,
                profile_id,
                &usage_ledger,
                self.profile_store.octos_home_dir(),
                self.out_tx.clone(),
            )
            .await?,
            usage_ledger: Some(usage_ledger),
            out_tx: self.out_tx.clone(),
            spawn_inbound_tx: self.spawn_inbound_tx.clone(),
            cron_service: Some(self.cron_service.clone()),
            tool_registry_factory,
            pipeline_factory,
            idle_timeout: Duration::from_secs(crate::session_actor::DEFAULT_IDLE_TIMEOUT_SECS),
            session_timeout: Duration::from_secs(self.session_timeout_secs),
            shutdown: self.shutdown.clone(),
            cwd: self.cwd.clone(),
            sandbox_config: effective_profile.config.sandbox.clone(),
            provider_policy,
            // PR #688 follow-up — MEDIUM #4: thread the profile's
            // `tool_policy` so `ActorFactory::spawn` re-applies it AFTER
            // per-session `run_pipeline` registration. The non-admin
            // branch above already applied it to the base registry, but
            // per-session tools registered later (notably the spawn_only
            // pipeline tool) bypass that initial pass.
            tool_policy: profile_config.tool_policy.clone(),
            worker_prompt,
            provider_router,
            embedder: profile_embedder,
            active_sessions: self.active_sessions.clone(),
            pending_messages: self.pending_messages.clone(),
            queue_mode: self.queue_mode,
            adaptive_router,
            // RFC-3 (#1292): thread per-profile topic→lane overrides
            // through to the ActorFactory so the SessionActor's
            // agent_task spawn can build the lane context off
            // `profile.config.lane_routing`. None = built-in defaults.
            lane_routing: effective_profile.config.lane_routing.clone(),
            memory_store: Some(self.memory_store.clone()),
            recall: Some(profile_recall.clone()),
            // Codex round-2 MAJOR 3 (PR #1327 review): expose the
            // profile_id so `ActorFactory::spawn` can build a per-
            // session SessionScope (multi-tenant) and attach the
            // canonicalised skill_read_zones to gateway-spawned actors.
            profile_id: Some(profile_id.to_string()),
            plugin_dirs: actor_plugin_dirs,
            plugin_extra_env: actor_plugin_env,
            // Section B (codex review P1.1): propagate the profile's
            // strict-signing policy to SpawnTool subagents so unsigned
            // plugins are also rejected under spawn.
            plugin_require_signed: profile_config.plugins.require_signed,
            llm_strong,
            // #1935 — per-profile INDEPENDENT goal-completion verifier lane
            // (`sub_providers` key `goal_verifier`); `None` ⇒ genuinely
            // unconfigured; construction failures stay fail-closed.
            goal_verifier_llm: crate::runtime::profile::build_goal_verifier_provider_or_degraded(
                &profile_config,
            ),
            task_query_store: self.task_query_store.clone(),
            subagent_output_router: self.subagent_output_router.clone(),
            switch_model_config: Some(profile_config.clone()),
        })
    }
}

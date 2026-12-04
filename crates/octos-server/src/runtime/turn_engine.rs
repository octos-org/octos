//! Shared session-scoped [`AgentRuntimeDeps`] factory and transport-agnostic
//! [`TurnEngine`].
//!
//! Unifies agent assembly across [`crate::runtime::SessionRuntime`], the OUP
//! turn dispatcher (`api/oup/turn_service.rs`), the gateway
//! [`crate::session_actor::SessionActor`], and local in-process frontends
//! (`octos chat` without `--features api`) so no transport path can silently
//! drop session subsystems (file state cache, subagent output router/summary
//! generator, sandbox config, workspace root, embedder, recall, hooks,
//! snapshots, session scope, or persistent retry state).

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex as StdMutex};

use eyre::{Result, WrapErr};
use octos_agent::agents::AgentDefinitions;
use octos_agent::compaction::CompactionRunner;
use octos_agent::file_state_cache::FileStateCache;
use octos_agent::profile::ProfileDefinition;
use octos_agent::sandbox::SandboxConfig;
use octos_agent::subagent_output::SubAgentOutputRouter;
use octos_agent::subagent_summary::AgentSummaryGenerator;
use octos_agent::tools::{
    TOOL_APPROVAL_CTX, ToolApprovalRequester, USER_QUESTION_CTX, UserQuestionRequester,
};
use octos_agent::{
    Agent, AgentConfig, AgentVerifierConfig, CancellationToken, ConversationResponse, HookContext,
    HookExecutor, LoopRetryState, ProgressReporter, SharedSessionUsage, SnapshotManager,
    TokenTracker, ToolRegistry, TurnAttachmentContext, WorkspacePolicy,
};
use octos_core::{AgentId, Message, SessionKey};
use octos_llm::{EmbeddingProvider, LlmProvider};
use octos_memory::{EpisodeStore, RecallStore};
use octos_runtime_support::session_scope::SessionScope;
use tracing::warn;

use super::{BootstrapRole, ProfileRuntime, SessionRuntime};
use crate::config::Config;
use crate::profiles::{ProfileConfig, UserProfile};

/// Session-scoped runtime dependencies applied uniformly whenever an [`Agent`]
/// is constructed (at session bootstrap, on every OUP turn, on every gateway
/// `SessionActor` build, and on in-process [`TurnEngine`] turns).
#[derive(Clone)]
pub struct AgentRuntimeDeps {
    pub config: AgentConfig,
    pub sandbox: Option<SandboxConfig>,
    pub workspace_root: Option<PathBuf>,
    pub parent_session_key: Option<String>,
    pub file_state_cache: Option<Arc<FileStateCache>>,
    pub subagent_output_router: Option<Arc<SubAgentOutputRouter>>,
    pub subagent_summary_generator: Option<Arc<AgentSummaryGenerator>>,
    pub embedder: Option<Arc<dyn EmbeddingProvider>>,
    pub recall: Option<Arc<RecallStore>>,
    pub hooks: Option<Arc<HookExecutor>>,
    pub hook_context: Option<HookContext>,
    pub snapshot_manager: Option<Arc<SnapshotManager>>,
    pub session_scope: Option<Arc<SessionScope>>,
    pub profile: Option<Arc<ProfileDefinition>>,
    pub agent_definitions: Option<Arc<AgentDefinitions>>,
    pub persistent_retry_state: Option<Arc<StdMutex<LoopRetryState>>>,
    pub retry_state_path: Option<PathBuf>,
    pub compaction_runner: Option<Arc<CompactionRunner>>,
    pub compaction_workspace: Option<WorkspacePolicy>,
    pub verifier_config: Option<AgentVerifierConfig>,
    pub session_usage_base: Option<SharedSessionUsage>,
    pub shutdown: Option<Arc<AtomicBool>>,
}

impl AgentRuntimeDeps {
    /// Build a fully-wired [`Agent`] carrying every subsystem present in this
    /// [`AgentRuntimeDeps`].
    pub fn build_agent(
        &self,
        agent_id: AgentId,
        llm: Arc<dyn LlmProvider>,
        tools: Arc<ToolRegistry>,
        memory: Arc<EpisodeStore>,
        system_prompt: String,
        reporter: Option<Arc<dyn ProgressReporter>>,
    ) -> Agent {
        let mut agent = Agent::new_shared(agent_id, llm, tools, memory)
            .with_config(self.config.clone())
            .with_system_prompt(system_prompt);

        if let Some(reporter) = reporter {
            agent = agent.with_reporter(reporter);
        }
        if let Some(shutdown) = &self.shutdown {
            agent = agent.with_shutdown(Arc::clone(shutdown));
        }
        if let Some(cache) = &self.file_state_cache {
            agent = agent.with_file_state_cache(Arc::clone(cache));
        }
        if let Some(router) = &self.subagent_output_router {
            agent = agent.with_subagent_output_router(Arc::clone(router));
        }
        if let Some(generator) = &self.subagent_summary_generator {
            agent = agent.with_subagent_summary_generator(Arc::clone(generator));
        }
        if let Some(sandbox) = &self.sandbox {
            agent = agent.with_sandbox_config(sandbox.clone());
        }
        if let Some(parent_session_key) = &self.parent_session_key {
            agent = agent.with_parent_session_key(parent_session_key.clone());
        }
        if let Some(workspace_root) = &self.workspace_root {
            agent = agent.with_workspace_root(workspace_root.clone());
        }
        if let Some(embedder) = &self.embedder {
            agent = agent.with_embedder(Arc::clone(embedder));
        }
        if let Some(recall) = &self.recall {
            agent = agent.with_recall(Arc::clone(recall));
        }
        if let Some(profile) = &self.profile {
            agent = agent.with_profile(Arc::clone(profile));
        }
        if let Some(defs) = &self.agent_definitions {
            agent = agent.with_agent_definitions(Arc::clone(defs));
        }
        if let Some(scope) = &self.session_scope {
            agent = agent.with_session_scope(Arc::clone(scope));
        }
        if let Some(snapshot_manager) = &self.snapshot_manager {
            agent = agent.with_snapshot_manager(Arc::clone(snapshot_manager));
        }
        if let Some(hooks) = &self.hooks {
            agent = agent.with_hooks(Arc::clone(hooks));
        }
        if let Some(hook_context) = &self.hook_context {
            agent = agent.with_hook_context(hook_context.clone());
        }
        if let Some(retry_state) = &self.persistent_retry_state {
            agent = agent.with_persistent_retry_state(Arc::clone(retry_state));
        }
        if let Some(runner) = &self.compaction_runner {
            agent = agent.with_compaction_runner(Arc::clone(runner));
        }
        if let Some(workspace_policy) = &self.compaction_workspace {
            agent = agent.with_compaction_workspace(workspace_policy.clone());
        }
        if let Some(verifier) = &self.verifier_config {
            agent = agent.with_verifier_config(verifier.clone());
        }
        if let Some(usage_base) = &self.session_usage_base {
            agent = agent.with_session_usage_base(usage_base.clone());
        }

        agent.wire_mofa_make_dispatcher();
        agent
    }

    /// Persist the current [`LoopRetryState`] snapshot to its sidecar path when
    /// both handle and path are configured.
    pub fn persist_retry_state(&self) {
        let (Some(path), Some(handle)) = (&self.retry_state_path, &self.persistent_retry_state)
        else {
            return;
        };
        let snapshot = handle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        save_retry_state(path, &snapshot);
    }
}

/// Resolve the JSON sidecar path for a session's persistent retry-bucket state
/// (`{data_dir}/sessions/retry_state_{hash}.json`).
pub(crate) fn retry_state_sidecar_path(data_dir: &Path, session_key: &SessionKey) -> PathBuf {
    hashed_session_sidecar_path(data_dir, session_key, "retry_state", "json")
}

/// Resolve the JSONL sidecar path for a session's verifier turn ledger.
pub(crate) fn turn_ledger_sidecar_path(data_dir: &Path, session_key: &SessionKey) -> PathBuf {
    hashed_session_sidecar_path(data_dir, session_key, "turn_ledger", "jsonl")
}

fn hashed_session_sidecar_path(
    data_dir: &Path,
    session_key: &SessionKey,
    prefix: &str,
    extension: &str,
) -> PathBuf {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(session_key.0.as_bytes());
    let digest = hasher.finalize();
    let hex = digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let short = &hex[..16];
    data_dir
        .join("sessions")
        .join(format!("{prefix}_{short}.{extension}"))
}

pub(crate) fn verifier_flag_enabled() -> bool {
    verifier_flag_value_enabled(std::env::var("OCTOS_AGENT_VERIFIER").ok().as_deref())
}

pub(crate) fn verifier_flag_value_enabled(value: Option<&str>) -> bool {
    value.is_some_and(|value| matches!(value, "1" | "true" | "TRUE" | "on" | "ON"))
}

/// Read a session's persistent `LoopRetryState` from disk, defaulting on
/// missing/malformed files.
pub(crate) fn load_retry_state(path: &Path) -> LoopRetryState {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return LoopRetryState::default();
    };
    match serde_json::from_str::<LoopRetryState>(&raw) {
        Ok(state) => state,
        Err(error) => {
            warn!(
                path = %path.display(),
                error = %error,
                "retry_state sidecar is malformed; starting fresh"
            );
            LoopRetryState::default()
        }
    }
}

/// Atomically persist a session's `LoopRetryState` sidecar (best-effort).
pub(crate) fn save_retry_state(path: &Path, state: &LoopRetryState) {
    if let Some(parent) = path.parent() {
        if let Err(error) = std::fs::create_dir_all(parent) {
            warn!(
                path = %parent.display(),
                error = %error,
                "failed to create retry_state sidecar directory"
            );
            return;
        }
    }
    let serialized = match serde_json::to_string_pretty(state) {
        Ok(value) => value,
        Err(error) => {
            warn!(
                path = %path.display(),
                error = %error,
                "failed to serialize retry_state sidecar"
            );
            return;
        }
    };
    let tmp_path = path.with_extension("json.tmp");
    if let Err(error) = std::fs::write(&tmp_path, serialized) {
        warn!(
            path = %tmp_path.display(),
            error = %error,
            "failed to write retry_state sidecar tmp file"
        );
        return;
    }
    if let Err(error) = std::fs::rename(&tmp_path, path) {
        warn!(
            from = %tmp_path.display(),
            to = %path.display(),
            error = %error,
            "failed to rename retry_state sidecar into place"
        );
        let _ = std::fs::remove_file(&tmp_path);
    }
}

/// Request payload for a direct in-process turn executed through [`TurnEngine`].
pub struct TurnRequest {
    pub prompt: String,
    pub media: Vec<String>,
    pub reporter: Option<Arc<dyn ProgressReporter>>,
    pub approval_requester: Option<Arc<dyn ToolApprovalRequester>>,
    pub user_question_requester: Option<Arc<dyn UserQuestionRequester>>,
    pub turn_cancel: Option<CancellationToken>,
}

/// Result returned by [`TurnEngine::execute_turn`].
pub struct TurnOutcome {
    pub response: ConversationResponse,
    pub model: String,
}

/// Transport-agnostic turn execution engine backed by a [`SessionRuntime`].
///
/// Enables local frontends (`octos chat` without `--features api`, tests,
/// embedded callers) to execute turns directly in-process with the exact same
/// [`AgentRuntimeDeps`] subsystems as `octos serve` and `octos gateway`.
#[derive(Clone)]
pub struct TurnEngine {
    session: Arc<SessionRuntime>,
}

impl TurnEngine {
    pub fn from_session(session: Arc<SessionRuntime>) -> Self {
        Self { session }
    }

    pub fn session(&self) -> &Arc<SessionRuntime> {
        &self.session
    }

    /// Execute one interactive turn in-process against the bound
    /// [`SessionRuntime`], persisting the user prompt and response messages to
    /// the session transcript and saving updated retry state.
    pub async fn execute_turn(&self, request: TurnRequest) -> Result<TurnOutcome> {
        let session_key = self.session.session_key.clone();
        let history = {
            let mut guard = self.session.sessions.lock().await;
            guard.get_or_create(&session_key).await.messages.clone()
        };

        let system_prompt = self.session.agent.system_prompt_snapshot();
        let mut agent = self.session.build_turn_agent(
            AgentId::new(format!("turn-engine-{}", uuid::Uuid::now_v7())),
            self.session.profile.llm.clone(),
            Arc::clone(&self.session.tools),
            system_prompt,
            request.reporter,
            None,
        );
        if let Some(cancel) = request.turn_cancel {
            agent = agent.with_turn_cancel(cancel);
        }

        let model = agent.model_id().to_string();
        let media = request.media.clone();
        let prompt = request.prompt.clone();
        let token_tracker = Arc::new(TokenTracker::new());
        let attachments = TurnAttachmentContext::default();

        let fut = agent.process_message_tracked_with_attachments(
            &prompt,
            &history,
            media.clone(),
            attachments,
            token_tracker,
        );
        let fut: std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<ConversationResponse>> + Send + '_>,
        > = match request.user_question_requester {
            Some(requester) => Box::pin(USER_QUESTION_CTX.scope(requester, fut)),
            None => Box::pin(fut),
        };
        let result = match request.approval_requester {
            Some(requester) => TOOL_APPROVAL_CTX.scope(requester, fut).await,
            None => fut.await,
        };

        self.session.agent_deps.persist_retry_state();
        let response = result?;

        // Persist user prompt + assistant/tool response messages to session history.
        // `SessionManager::add_message_with_seq` is fail-closed for Assistant/Tool
        // rows without an explicit `thread_id` (M8.10 PR F), so stamp every row
        // belonging to this turn with a shared turn thread id and propagate any
        // persistence error.
        let thread_id = format!("turn-{}", uuid::Uuid::now_v7());
        {
            let mut guard = self.session.sessions.lock().await;
            let mut user_msg = Message::user(prompt);
            user_msg.media = media;
            user_msg.thread_id = Some(thread_id.clone());
            guard
                .add_message_with_seq(&session_key, user_msg)
                .await
                .wrap_err("persist user message")?;
            let mut skipped_user = false;
            for msg in &response.messages {
                if !skipped_user && msg.role == octos_core::MessageRole::User {
                    skipped_user = true;
                    continue;
                }
                let mut msg = msg.clone();
                if msg.thread_id.is_none() {
                    msg.thread_id = Some(thread_id.clone());
                }
                guard
                    .add_message_with_seq(&session_key, msg)
                    .await
                    .wrap_err("persist turn response message")?;
            }
            if response
                .messages
                .iter()
                .rev()
                .find(|m| m.role == octos_core::MessageRole::Assistant)
                .is_none_or(|m| m.content.trim() != response.content.trim())
                && !response.content.trim().is_empty()
            {
                let mut assistant_msg = Message::assistant(response.content.clone());
                assistant_msg.thread_id = Some(thread_id);
                guard
                    .add_message_with_seq(&session_key, assistant_msg)
                    .await
                    .wrap_err("persist assistant reply")?;
            }
        }

        Ok(TurnOutcome { response, model })
    }
}

/// Options for bootstrapping a local in-process [`ProfileRuntime`] without
/// requiring the HTTP/WebSocket `api` feature.
pub struct LocalProfileBootstrapOptions {
    pub config: Config,
    pub profile: UserProfile,
    pub data_dir: PathBuf,
    pub config_home: PathBuf,
    pub no_retry: bool,
    pub provider: Option<Arc<dyn LlmProvider>>,
    pub tool_profile: Option<ProfileDefinition>,
    pub save_episodes: bool,
}

/// Metadata for an ambient-config invocation. The resolved Config remains
/// authoritative; this only supplies profile identity and profile-only knobs.
pub fn local_profile(id: &str, config: &Config) -> UserProfile {
    let mut settings = ProfileConfig {
        spend_limits: config.spend_limits.clone(),
        env_vars: config.env_vars.clone(),
        sandbox: config.sandbox.clone(),
        approval_policy: config.approval_policy.clone(),
        hooks: config.hooks.clone(),
        memory: config.memory.clone(),
        ..Default::default()
    };
    if let Some(gateway) = &config.gateway {
        settings.gateway.system_prompt = gateway.system_prompt.clone();
        settings.gateway.browser_timeout_secs = gateway.browser_timeout_secs;
        settings.gateway.max_output_tokens = gateway.max_output_tokens;
    }
    settings.gateway.max_iterations = config.max_iterations;
    UserProfile {
        id: id.to_owned(),
        name: id.to_owned(),
        enabled: false,
        public_subdomain: None,
        parent_id: None,
        data_dir: None,
        config: settings,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    }
}

pub fn resolve_stored_profile(id: Option<&str>, data_dir: &Path) -> Result<Option<UserProfile>> {
    let Some(id) = id.filter(|id| !id.contains('/') && !id.contains(std::path::MAIN_SEPARATOR))
    else {
        return Ok(None);
    };
    let store = crate::profiles::ProfileStore::open_unified(data_dir)?;
    Ok(store
        .get(id)?
        .map(|profile| store.resolve_runtime_profile(&profile)))
}

pub async fn bootstrap_local_profile_runtime(
    options: LocalProfileBootstrapOptions,
    profile_data_dir: &Path,
    ephemeral: bool,
) -> Result<Arc<ProfileRuntime>> {
    std::fs::create_dir_all(&options.data_dir).wrap_err("create local runtime directory")?;
    let mut runtime = ProfileRuntime::bootstrap_resolved(
        &options.profile,
        profile_data_dir,
        Some(&options.config_home),
        if ephemeral {
            BootstrapRole::Gateway
        } else {
            BootstrapRole::Serve
        },
        options.config,
        None,
        options.no_retry,
        options.provider,
    )
    .await?;
    {
        let runtime = Arc::get_mut(&mut runtime)
            .ok_or_else(|| eyre::eyre!("local profile published before tool policy binding"))?;
        runtime.session_store_root = ephemeral.then(|| options.data_dir.clone());
        runtime.session_defaults = Some(AgentConfig {
            max_iterations: super::turn_policy::max_iterations(
                runtime.max_iterations,
                super::turn_policy::TurnIntent::Interactive,
            ),
            save_episodes: options.save_episodes && !ephemeral,
            ..super::session::configured_agent_defaults(runtime)
        });
    }
    if let Some(tool_profile) = options.tool_profile {
        let runtime = Arc::get_mut(&mut runtime)
            .ok_or_else(|| eyre::eyre!("local profile published before tool policy binding"))?;
        let mut tools = runtime.tool_specs.snapshot_excluding(&[]);
        if let Some(template) = &tool_profile.system_prompt_template {
            if let Some(template) = octos_services::runtime_prompts::load_profile_prompt_template(
                &tool_profile.name,
                template,
            ) {
                runtime.prompt_parts.pre_memory = template;
                runtime.prompt_parts.uses_bundled_base = false;
                runtime.system_prompt = runtime.prompt_parts.joined();
            }
        }
        runtime.agent_profile = Some(Arc::new(tool_profile));
        runtime.apply_tool_envelope(&mut tools);
        runtime.tool_specs = Arc::new(tools);
    }
    Ok(runtime)
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use octos_llm::{ChatConfig, ChatResponse, ToolSpec};
    use octos_memory::RecallConfig;

    struct InertTestProvider;

    #[async_trait]
    impl LlmProvider for InertTestProvider {
        async fn chat(
            &self,
            _messages: &[Message],
            _tools: &[ToolSpec],
            _config: &ChatConfig,
        ) -> eyre::Result<ChatResponse> {
            unreachable!("unit test must not invoke fake-model turns")
        }

        fn model_id(&self) -> &str {
            "inert-test-model"
        }

        fn provider_name(&self) -> &str {
            "inert"
        }
    }

    struct DummyEmbedder;

    #[async_trait]
    impl EmbeddingProvider for DummyEmbedder {
        async fn embed(&self, texts: &[&str]) -> eyre::Result<Vec<Vec<f32>>> {
            Ok(texts.iter().map(|_| vec![0.0; 4]).collect())
        }
        fn dimension(&self) -> usize {
            4
        }
    }

    #[tokio::test]
    async fn t20_agent_runtime_deps_wires_all_subsystems_consistently() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let memory = Arc::new(
            EpisodeStore::open(&tmp.path().join("episodes.redb"))
                .await
                .expect("store"),
        );
        let recall = Arc::new(
            RecallStore::open(&tmp.path().join("recall"), RecallConfig::default()).expect("recall"),
        );
        let embedder: Arc<dyn EmbeddingProvider> = Arc::new(DummyEmbedder);
        let file_state_cache = Arc::new(FileStateCache::default());
        let output_router = Arc::new(SubAgentOutputRouter::new(tmp.path().join("subagent_out")));
        let summary_gen = Arc::new(AgentSummaryGenerator::new(
            Arc::new(InertTestProvider),
            Arc::clone(&output_router),
            octos_agent::TaskSupervisor::new(),
        ));
        let hooks = Arc::new(HookExecutor::new(vec![]));
        let retry_state = Arc::new(StdMutex::new(LoopRetryState::default()));
        let sandbox = SandboxConfig::default();

        let deps = AgentRuntimeDeps {
            config: AgentConfig::default(),
            sandbox: Some(sandbox.clone()),
            workspace_root: Some(tmp.path().to_path_buf()),
            parent_session_key: Some("cli:test".to_string()),
            file_state_cache: Some(Arc::clone(&file_state_cache)),
            subagent_output_router: Some(Arc::clone(&output_router)),
            subagent_summary_generator: Some(Arc::clone(&summary_gen)),
            embedder: Some(Arc::clone(&embedder)),
            recall: Some(Arc::clone(&recall)),
            hooks: Some(Arc::clone(&hooks)),
            hook_context: Some(HookContext {
                session_id: Some("cli:test".to_string()),
                profile_id: Some("_main".to_string()),
            }),
            snapshot_manager: None,
            session_scope: None,
            profile: None,
            agent_definitions: None,
            persistent_retry_state: Some(Arc::clone(&retry_state)),
            retry_state_path: Some(tmp.path().join("sessions/retry_state.json")),
            compaction_runner: None,
            compaction_workspace: None,
            verifier_config: None,
            session_usage_base: None,
            shutdown: None,
        };

        let agent = deps.build_agent(
            AgentId::new("t20-test"),
            Arc::new(InertTestProvider),
            Arc::new(ToolRegistry::new()),
            memory,
            "system prompt".to_string(),
            None,
        );

        assert!(agent.file_state_cache().is_some());
        assert!(agent.subagent_output_router().is_some());
        assert!(agent.subagent_summary_generator().is_some());
        assert!(agent.sandbox_config().is_some());
        assert_eq!(agent.workspace_root(), Some(tmp.path()));
        assert_eq!(agent.parent_session_key(), Some("cli:test"));
        assert!(agent.embedder().is_some());
        assert!(agent.recall().is_some());
        assert!(agent.hooks().is_some());
        assert_eq!(
            agent.hook_context().and_then(|c| c.session_id),
            Some("cli:test".to_string())
        );
        assert!(agent.persistent_retry_state().is_some());
    }

    #[tokio::test]
    async fn t20_session_runtime_bootstrap_with_permissions_preserves_sandbox_and_approval_policy()
    {
        let tmp = tempfile::tempdir().expect("tempdir");
        let workspace = tmp.path().join("ws");
        std::fs::create_dir_all(&workspace).expect("create ws");
        let data_dir = tmp.path().join("data");
        let cfg = Config {
            provider: Some("inert".to_string()),
            model: Some("inert-test-model".to_string()),
            ..Config::default()
        };
        let profile = local_profile("_main", &cfg);
        let profile_runtime = bootstrap_local_profile_runtime(
            LocalProfileBootstrapOptions {
                config: cfg,
                profile,
                data_dir: data_dir.clone(),
                config_home: data_dir.clone(),
                no_retry: true,
                provider: Some(Arc::new(InertTestProvider)),
                tool_profile: None,
                save_episodes: false,
            },
            &data_dir,
            false,
        )
        .await
        .expect("bootstrap profile runtime");

        // Verify goal tools are registered even without `--features api` so
        // direct `octos chat --goals` has a working tool surface.
        assert!(
            profile_runtime.tool_specs.get("goal_get").is_some(),
            "goal_get must be registered in non-api builds"
        );

        let session_key = SessionKey::new("cli", "t20-direct-perms");
        let requested_perms = octos_agent::EffectivePermissions::read_only();
        let session = SessionRuntime::bootstrap_with_permissions(
            &profile_runtime,
            session_key,
            Some(workspace),
            requested_perms.clone(),
        )
        .await
        .expect("bootstrap session runtime with explicit permissions");

        // Verify SessionRuntime preserves the requested sandbox/approval policy
        // instead of overriding with workspace-write defaults, and wires all
        // core AgentRuntimeDeps subsystems cleanly.
        assert_eq!(session.permissions, requested_perms);
        assert!(session.agent_deps.file_state_cache.is_some());
        assert!(session.agent_deps.subagent_output_router.is_some());
        assert!(session.agent_deps.subagent_summary_generator.is_some());
        assert!(session.agent_deps.persistent_retry_state.is_some());
        assert!(session.agent_deps.sandbox.is_some());

        let engine = TurnEngine::from_session(Arc::clone(&session));
        assert_eq!(engine.session().permissions, requested_perms);
    }

    #[tokio::test]
    async fn t20_build_turn_agent_preserves_shared_tool_registry_and_supervisor() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let workspace = tmp.path().join("ws-shared");
        std::fs::create_dir_all(&workspace).expect("create ws");
        let data_dir = tmp.path().join("data");
        let cfg = Config {
            provider: Some("inert".to_string()),
            model: Some("inert-test-model".to_string()),
            ..Config::default()
        };
        let profile = local_profile("_main", &cfg);
        let profile_runtime = bootstrap_local_profile_runtime(
            LocalProfileBootstrapOptions {
                config: cfg,
                profile,
                data_dir: data_dir.clone(),
                config_home: data_dir.clone(),
                no_retry: true,
                provider: Some(Arc::new(InertTestProvider)),
                tool_profile: None,
                save_episodes: false,
            },
            &data_dir,
            false,
        )
        .await
        .expect("bootstrap profile runtime");

        let session_key = SessionKey::new("cli", "t20-shared-supervisor");
        let session = SessionRuntime::bootstrap_with_permissions(
            &profile_runtime,
            session_key.clone(),
            Some(workspace.clone()),
            octos_agent::EffectivePermissions::workspace_write(),
        )
        .await
        .expect("bootstrap session runtime");

        // Mirror turn_service.rs: snapshot per-turn registry, bind session_key
        // and supervisor-backed tools, keep a second Arc handle on the turn side.
        let mut turn_registry = session.tools.snapshot_excluding(&[]);
        turn_registry.set_session_key(session_key.0.clone());
        let supervisor = turn_registry.supervisor();
        let task_id = supervisor.register("audit", "spawn-subagent-1", Some(&session_key.0));
        let shared_registry = Arc::new(turn_registry);

        let agent = session.build_turn_agent(
            AgentId::new("t20-turn-agent"),
            Arc::new(InertTestProvider),
            Arc::clone(&shared_registry),
            "system prompt".to_string(),
            None,
            None,
        );

        assert!(
            Arc::ptr_eq(agent.tool_registry(), &shared_registry),
            "build_turn_agent must not snapshot away the shared per-turn ToolRegistry"
        );
        assert!(
            Arc::ptr_eq(&agent.tool_registry().supervisor(), &supervisor),
            "ctx.task_supervisor in Agent must be the exact supervisor SpawnTool registered into"
        );
        assert!(
            agent
                .tool_registry()
                .supervisor()
                .get_task(&task_id)
                .is_some(),
            "spawn_agent must resolve the supervised task_id registered on the shared supervisor"
        );
        assert_eq!(agent.workspace_root(), Some(workspace.as_path()));
    }
}

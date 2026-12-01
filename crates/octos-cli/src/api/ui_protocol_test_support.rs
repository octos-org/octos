use super::*;
use serde_json::Value;

pub(crate) async fn make_m11e_profile_with_llm_and_sandbox(
    profile_id: &str,
    data_dir: &std::path::Path,
    llm: Arc<dyn octos_llm::LlmProvider>,
    sandbox: octos_agent::SandboxConfig,
) -> Arc<crate::runtime::ProfileRuntime> {
    std::fs::create_dir_all(data_dir).expect("profile data dir");
    // These fixtures model profiles that existed at server startup, so they
    // keep the pre-upgrade per-profile chat root. Registration now requires
    // real pre-upgrade data (T-0670), so plant the entry an upgraded profile
    // would actually have left behind.
    let legacy_root = data_dir.join("chats");
    std::fs::create_dir_all(&legacy_root).expect("legacy chats root");
    std::fs::write(legacy_root.join(".pre-upgrade"), b"").expect("pre-upgrade evidence");
    crate::runtime::chat_workspace::register_existing_profile(data_dir)
        .expect("existing-profile chat root");
    let memory = Arc::new(
        octos_memory::EpisodeStore::open(data_dir)
            .await
            .expect("episode store"),
    );
    let memory_store = Arc::new(
        octos_memory::MemoryStore::open(data_dir)
            .await
            .expect("memory store"),
    );
    let tool_config = Arc::new(
        octos_agent::ToolConfigStore::open(data_dir)
            .await
            .expect("tool config store"),
    );
    let base_tools = Arc::new(octos_agent::ToolRegistry::with_builtins_and_sandbox(
        data_dir,
        octos_agent::create_sandbox(&sandbox),
    ));
    let recall = Arc::new(
        octos_memory::RecallStore::open(data_dir, octos_memory::RecallConfig::default())
            .expect("recall store"),
    );
    Arc::new(crate::runtime::ProfileRuntime {
        profile_id: profile_id.to_string(),
        data_dir: data_dir.to_path_buf(),
        session_store_root: None,
        config: crate::config::Config::default(),
        artifact_retention: Default::default(),
        llm,
        goal_verifier_llm: None,
        adaptive_router: None,
        runtime_qos_catalog: None,
        credential_pool: None,
        content_classifier: None,
        primary_model_id: "m11e-stub".to_string(),
        provider_name: "stub".to_string(),
        credentials: HashMap::new(),
        skills_dir: None,
        skills_fingerprint: crate::runtime::profile::skills_layer_fingerprint(&[
            data_dir.join("skills")
        ]),
        fingerprint_moved: false,
        plugin_env_template: Vec::new(),
        tool_policy: None,
        default_sandbox: sandbox,
        max_iterations: None,
        session_defaults: None,
        agent_profile: None,
        format_after_edit: false,
        snapshots: None,
        tool_specs: Arc::clone(&base_tools),
        plugin_tool_names: Vec::new(),
        skill_actions: Vec::new(),
        mcp_client: None,
        plugin_reload: Some(Arc::new(
            crate::runtime::profile::ProfilePluginReloadConfig {
                base_tools: Arc::clone(&base_tools),
                plugin_dirs: vec![data_dir.join("skills")],
                plugin_env: Vec::new(),
                work_dir: data_dir.to_path_buf(),
                synthesis_config: None,
                require_signed: false,
                verified_cache_dir: data_dir.join("verified-cache"),
                tool_policy: None,
                context_filter: Vec::new(),
                host_hooks: Vec::new(),
                gateway_system_prompt: None,
                skill_filter: None,
            },
        )),
        plugin_dirs: vec![data_dir.join("skills")],
        plugin_prompt_fragments: Vec::new(),
        plugin_hooks: Vec::new(),
        review_config: None,
        human_approval_rules: None,
        system_prompt: "test-system-prompt".to_string(),
        prompt_parts: crate::commands::gateway::prompt::GatewayPromptParts {
            uses_bundled_base: false,
            pre_memory: "test-system-prompt".to_string(),
            post_memory: String::new(),
        },
        memory,
        memory_store,
        recall,
        embedder: None,
        memory_inject_tokens: 2500,
        memory_refresh_enabled: false,
        memory_refresh: None,
        tool_config,
        cron_service: None,
        runtime_lifecycle: None,
        pipeline_factory: None,
        hook_executor: None,
        lane_routing: None,
        voice: crate::config::VoiceConfig::default(),
    })
}

pub(crate) async fn state_with_profile_llm(
    data_dir: &std::path::Path,
    profile_id: &str,
    llm: Arc<dyn octos_llm::LlmProvider>,
) -> (
    Arc<AppState>,
    Arc<crate::runtime::ProfileRuntime>,
    crate::runtime::chat_workspace::HiddenFixtureCleanup,
) {
    state_with_profile_llm_and_sandbox(
        data_dir,
        profile_id,
        llm,
        octos_agent::SandboxConfig::default(),
    )
    .await
}

/// The profile the chat workspace tests run as.
pub(crate) const CHAT_PROFILE: &str = "t0596";

pub(crate) fn chat_key(chat: &str) -> SessionKey {
    SessionKey::with_profile(CHAT_PROFILE, "api", chat)
}

pub(crate) async fn create_chat(
    state: &Arc<AppState>,
    session_id: SessionKey,
) -> Result<PathBuf, Value> {
    let params = ChatCreateParams {
        session_id,
        profile_id: CHAT_PROFILE.into(),
    };
    session_chat_create_result(state, None, params)
        .await
        .map(|created| PathBuf::from(created.workspace_root))
        .map_err(|error| error.data.unwrap()["kind"].clone())
}

/// The session delete `session/delete` runs, of `id` as the admin: its status.
pub(crate) async fn delete_session_as_admin(
    state: &Arc<AppState>,
    id: &SessionKey,
) -> axum::http::StatusCode {
    let response = crate::api::handlers::delete_session(
        State(Arc::clone(state)),
        HeaderMap::new(),
        Some(axum::Extension(crate::api::router::AuthIdentity::Admin)),
        axum::extract::Path(id.to_string()),
    )
    .await;
    response.status()
}

/// Bootstrapping a profile runtime registers its chats root in the
/// process-global hidden-folder set. The returned cleanup handle removes
/// those registrations when it drops — bind it (e.g. `_hidden`) so it
/// outlives the test's tempdir usage but not the tempdir itself (T-0700).
pub(crate) async fn state_with_profile_llm_and_sandbox(
    data_dir: &std::path::Path,
    profile_id: &str,
    llm: Arc<dyn octos_llm::LlmProvider>,
    sandbox: octos_agent::SandboxConfig,
) -> (
    Arc<AppState>,
    Arc<crate::runtime::ProfileRuntime>,
    crate::runtime::chat_workspace::HiddenFixtureCleanup,
) {
    std::fs::create_dir_all(data_dir).expect("data dir");
    let cleanup = crate::runtime::chat_workspace::hidden_fixture_cleanup(data_dir);

    let sessions = Arc::new(tokio::sync::Mutex::new(
        octos_bus::SessionManager::open(data_dir).expect("session manager"),
    ));

    let profile_data_dir = data_dir.join("profiles").join(profile_id).join("data");
    let profile_runtime =
        make_m11e_profile_with_llm_and_sandbox(profile_id, &profile_data_dir, llm, sandbox).await;

    let mut profiles = HashMap::new();
    profiles.insert(profile_id.to_string(), profile_runtime.clone());

    let state = Arc::new(AppState {
        profiles,
        sessions: Some(sessions),
        ..AppState::empty_for_tests()
    });

    (state, profile_runtime, cleanup)
}

// T-0636: the two runs of a `SessionTurnService` twin test, one through the
// WebSocket handler and one through the service with no socket.

// ---------------------------------------------------------------------------
// OctoSense ADR 0004 G1 (kernel half): an external client's approvals go only
// to that client (UPCR-2026-036).
// ---------------------------------------------------------------------------

pub(crate) async fn until<T>(what: &str, mut ready: impl FnMut() -> Option<T>) -> T {
    for _ in 0..1000 {
        if let Some(done) = ready() {
            return done;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{what} did not happen");
}

/// A stub model's reply: run `tool_calls`, or else end the turn with
/// `content`.
pub(crate) fn stub_reply(
    content: Option<&str>,
    tool_calls: Vec<octos_core::ToolCall>,
) -> octos_llm::ChatResponse {
    octos_llm::ChatResponse {
        content: content.map(str::to_owned),
        reasoning_content: None,
        stop_reason: if tool_calls.is_empty() {
            octos_llm::StopReason::EndTurn
        } else {
            octos_llm::StopReason::ToolUse
        },
        tool_calls,
        usage: octos_llm::TokenUsage {
            input_tokens: 1,
            output_tokens: 1,
            ..Default::default()
        },
        provider_index: None,
    }
}

// ---- T-0752: shared ledger-event constructors for hydrate tests ----

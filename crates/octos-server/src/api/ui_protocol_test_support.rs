use super::*;
use serde_json::Value;

async fn make_m11e_profile_with_llm(
    profile_id: &str,
    data_dir: &std::path::Path,
    llm: Arc<dyn octos_llm::LlmProvider>,
) -> Arc<crate::runtime::ProfileRuntime> {
    std::fs::create_dir_all(data_dir).expect("profile data dir");
    let legacy_root = data_dir.join("chats");
    std::fs::create_dir_all(&legacy_root).expect("legacy chats root");
    std::fs::write(legacy_root.join(".pre-upgrade"), b"").expect("pre-upgrade evidence");
    crate::runtime::chat_workspace::register_existing_profile(data_dir).expect("chat root");
    let memory = Arc::new(octos_memory::EpisodeStore::open(data_dir).await.unwrap());
    let memory_store = Arc::new(octos_memory::MemoryStore::open(data_dir).await.unwrap());
    let tool_config = Arc::new(octos_agent::ToolConfigStore::open(data_dir).await.unwrap());
    let sandbox = octos_agent::SandboxConfig::default();
    let base_tools = Arc::new(octos_agent::ToolRegistry::with_builtins_and_sandbox(
        data_dir,
        octos_agent::create_sandbox(&sandbox),
    ));
    let recall = Arc::new(
        octos_memory::RecallStore::open(data_dir, octos_memory::RecallConfig::default()).unwrap(),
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
        plugin_reload: None,
        plugin_dirs: vec![data_dir.join("skills")],
        plugin_prompt_fragments: Vec::new(),
        plugin_hooks: Vec::new(),
        review_config: None,
        human_approval_rules: None,
        system_prompt: "test-system-prompt".to_string(),
        prompt_parts: octos_services::runtime_prompts::GatewayPromptParts {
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
    crate::api::handlers::delete_session(
        state,
        &HeaderMap::new(),
        Some(&AuthIdentity::Admin),
        &id.0,
        None,
    )
    .await
    .status()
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
    std::fs::create_dir_all(data_dir).expect("data dir");
    let cleanup = crate::runtime::chat_workspace::hidden_fixture_cleanup(data_dir);
    let sessions = Arc::new(tokio::sync::Mutex::new(
        octos_bus::SessionManager::open(data_dir).expect("session manager"),
    ));
    let profile_runtime = make_m11e_profile_with_llm(
        profile_id,
        &data_dir.join("profiles").join(profile_id).join("data"),
        llm,
    )
    .await;
    let profiles = HashMap::from([(profile_id.to_string(), profile_runtime.clone())]);
    let state = Arc::new(AppState {
        profiles: crate::runtime::ProfileRuntimeRegistry::from_startup(profiles),
        sessions: Some(sessions),
        ..AppState::empty_for_tests()
    });
    (state, profile_runtime, cleanup)
}

pub(crate) fn stub_reply(content: Option<&str>) -> octos_llm::ChatResponse {
    octos_llm::ChatResponse {
        content: content.map(str::to_owned),
        reasoning_content: None,
        stop_reason: octos_llm::StopReason::EndTurn,
        tool_calls: Vec::new(),
        usage: octos_llm::TokenUsage {
            input_tokens: 1,
            output_tokens: 1,
            ..Default::default()
        },
        provider_index: None,
    }
}

#[test]
fn admin_onboarding_and_solo_boundary_are_enforced() {
    use crate::config::DeploymentMode;
    use crate::user_store::{User, UserRole, UserStore};
    use octos_ui_protocol::ui_protocol::ProfileLocalCreateParams as Params;
    let dir = tempfile::tempdir().unwrap();
    let (profiles, users) = (
        Arc::new(crate::profiles::ProfileStore::open_unified(dir.path()).unwrap()),
        Arc::new(UserStore::open(dir.path()).unwrap()),
    );
    for (id, role) in [
        ("demoted", UserRole::User),
        ("alice", UserRole::User),
        ("boss", UserRole::Admin),
    ] {
        users
            .save(&User {
                id: id.into(),
                email: format!("{id}@t.local"),
                name: id.into(),
                role,
                created_at: Utc::now(),
                last_login_at: None,
            })
            .unwrap();
    }
    let st = AppState {
        deployment_mode: DeploymentMode::Local,
        solo_login_enabled: false,
        profile_store: Some(profiles),
        user_store: Some(users),
        ..AppState::empty_for_tests()
    };
    let mk = |r: &str| Params {
        requested_id: Some(r.into()),
        name: r.into(),
        username: String::new(),
        email: String::new(),
        make_default: Some(true),
    };
    let u = |id: &str, role| AuthIdentity::User {
        id: id.into(),
        role,
        account_created_at: None,
    };
    let (boss, demoted, alice, p, m) = (
        u("boss", UserRole::Admin),
        u("demoted", UserRole::Admin),
        u("alice", UserRole::User),
        dir.path().to_str().unwrap(),
        APPUI_METHOD_PROFILE_LLM_UPSERT,
    );
    let r = create_or_get_local_profile_for_connection(
        &st,
        Some(&AuthIdentity::Admin),
        false,
        false,
        mk("coding"),
    )
    .unwrap();
    assert_eq!(
        (r.profile_id.as_str(), r.runtime_mode.as_str()),
        ("coding", "local")
    );
    assert!(onboarding_workspace_probe_result(&st, Some(&boss), false, false, p).is_ok());
    assert_eq!(
        authorize_profile_llm_mutation(&st, m, Some(&boss), Some("boss"), false, false, false)
            .unwrap(),
        None
    );
    assert!(create_or_get_local_solo_profile(&st, mk("solo-x")).is_err());
    for (id, e, i) in [
        (None, false, false),
        (Some(&alice), false, false),
        (Some(&demoted), false, false),
        (Some(&AuthIdentity::Admin), true, false),
        (Some(&AuthIdentity::Admin), false, true),
    ] {
        assert!(create_or_get_local_profile_for_connection(&st, id, e, i, mk("x")).is_err());
        assert!(onboarding_workspace_probe_result(&st, id, e, i, p).is_err());
        assert!(authorize_profile_llm_mutation(&st, m, id, Some("alice"), e, i, false).is_err());
    }
    let tenant = AppState {
        deployment_mode: DeploymentMode::Tenant,
        ..st
    };
    assert!(
        create_or_get_local_profile_for_connection(
            &tenant,
            Some(&AuthIdentity::Admin),
            false,
            false,
            mk("t")
        )
        .is_err()
    );
    let caps = ConnectionUiFeatures::from_headers_and_query(&HeaderMap::new(), None)
        .advertised_capabilities(&tenant);
    assert!(
        !caps
            .supported_methods
            .iter()
            .any(|x| x == APPUI_METHOD_PROFILE_LOCAL_CREATE || x == m)
    );
}

use super::*;

async fn dispatch_raw_rpc_for_test(
    state: &Arc<AppState>,
    method: &str,
    params: Value,
    connection_identity: Option<&AuthIdentity>,
    connection_profile_id: Option<&str>,
) -> Value {
    let (tx, mut rx) = mpsc::channel(16);
    let ws = WsConnection::new_with_runtime(tx, state.server_runtime().clone());
    dispatch_on_connection_for_test(
        &ws,
        state,
        &mut rx,
        method,
        params,
        connection_identity,
        connection_profile_id,
    )
    .await
}

#[tokio::test]
async fn should_reject_cross_tenant_profile_llm_list_when_bound_to_profile_a() {
    let state = Arc::new(AppState::empty_for_tests());
    let identity = AuthIdentity::User {
        id: "profile-a".to_string(),
        account_created_at: None,
        role: crate::user_store::UserRole::User,
    };
    let resp = dispatch_raw_rpc_for_test(
        &state,
        APPUI_METHOD_PROFILE_LLM_LIST,
        json!({ "profile_id": "profile-b" }),
        Some(&identity),
        Some("profile-a"),
    )
    .await;
    assert!(
        resp.get("error").is_some(),
        "cross-tenant profile/llm/list must be rejected, got: {resp}"
    );
}

#[tokio::test]
async fn should_reject_cross_tenant_session_compact_and_mode_set_when_bound_to_profile_a() {
    let state = Arc::new(AppState::empty_for_tests());
    let identity = AuthIdentity::User {
        id: "profile-a".to_string(),
        account_created_at: None,
        role: crate::user_store::UserRole::User,
    };

    let compact_resp = dispatch_raw_rpc_for_test(
        &state,
        APPUI_METHOD_SESSION_COMPACT,
        json!({ "profile_id": "profile-b", "session_id": "profile-b:api:sess-1" }),
        Some(&identity),
        Some("profile-a"),
    )
    .await;
    let compact_kind = compact_resp["error"]["data"]["kind"].as_str();
    assert_eq!(
        compact_kind,
        Some("auth_scope_violation"),
        "cross-tenant session/compact must return auth_scope_violation, got: {compact_resp}"
    );

    let mode_resp = dispatch_raw_rpc_for_test(
        &state,
        APPUI_METHOD_SESSION_COMPACT_MODE_SET,
        json!({ "profile_id": "profile-b", "session_id": "profile-b:api:sess-1", "mode": "llm" }),
        Some(&identity),
        Some("profile-a"),
    )
    .await;
    assert!(
        mode_resp.get("error").is_some(),
        "cross-tenant session/compact/mode/set must be rejected, got: {mode_resp}"
    );

    // Mismatched session_id profile alongside matching params.profile_id must also fail.
    let mismatch = raw_scoped_llm_profile_id(
        Some("profile-a".to_string()),
        Some(&SessionKey::with_profile("profile-b", "api", "sess-1")),
        Some("profile-a"),
    );
    assert!(
        mismatch.is_err(),
        "mismatched session_id profile must be rejected even when params.profile_id matches"
    );
}

#[tokio::test]
async fn should_not_serve_hardcoded_mock_auth_rpc_payloads_on_prod_ws() {
    let state = Arc::new(AppState::empty_for_tests());

    let verify_resp = dispatch_raw_rpc_for_test(
        &state,
        APPUI_METHOD_AUTH_VERIFY,
        json!({ "email": "victim@example.com", "code": "000000" }),
        None,
        None,
    )
    .await;
    assert!(
        verify_resp.get("error").is_some(),
        "auth/verify must not return mock token on WS, got: {verify_resp}"
    );
    assert!(
        !verify_resp.to_string().contains("local-appui-token"),
        "must never emit hardcoded local-appui-token: {verify_resp}"
    );

    let send_resp = dispatch_raw_rpc_for_test(
        &state,
        APPUI_METHOD_AUTH_SEND_CODE,
        json!({ "email": "victim@example.com" }),
        None,
        None,
    )
    .await;
    assert!(
        send_resp.get("error").is_some(),
        "auth/send_code must not return mock acceptance on WS, got: {send_resp}"
    );

    let me_resp =
        dispatch_raw_rpc_for_test(&state, APPUI_METHOD_AUTH_ME, json!({}), None, None).await;
    assert!(
        me_resp.get("error").is_some(),
        "unauthenticated auth/me must fail closed, got: {me_resp}"
    );

    let status_resp =
        dispatch_raw_rpc_for_test(&state, APPUI_METHOD_AUTH_STATUS, json!({}), None, None).await;
    assert_eq!(
        status_resp["result"]["authenticated"].as_bool(),
        Some(false),
        "unauthenticated auth/status must not report authenticated=true: {status_resp}"
    );
}

#[tokio::test]
async fn should_isolate_session_compaction_mode_override_per_profile() {
    let state = Arc::new(AppState::empty_for_tests());
    let id_a = AuthIdentity::User {
        id: "compact-iso-a".to_string(),
        account_created_at: None,
        role: crate::user_store::UserRole::User,
    };
    let session = SessionKey("shared-default-key".to_string());

    let resp = dispatch_raw_rpc_for_test(
        &state,
        APPUI_METHOD_SESSION_COMPACT_MODE_SET,
        json!({ "session_id": session.0, "mode": "llm" }),
        Some(&id_a),
        Some("compact-iso-a"),
    )
    .await;
    assert_eq!(resp["result"]["mode"].as_str(), Some("llm"));
    assert!(session_compaction_llm_enabled(
        "compact-iso-a",
        &session,
        &state
    ));
    assert!(
        !session_compaction_llm_enabled("compact-iso-b", &session, &state),
        "compaction mode set by profile A must not bleed into profile B"
    );
}

#[tokio::test]
async fn m1_codex_compact_mode_set_uses_open_profile_fallback_for_raw_session_id() {
    let state = Arc::new(AppState::empty_for_tests());
    let session = SessionKey("m1-codex-raw-unscoped-session".to_string());
    state
        .server_runtime()
        .session_open_profiles
        .record(session.clone(), "tenant-open-prof");

    let resp = dispatch_raw_rpc_for_test(
        &state,
        APPUI_METHOD_SESSION_COMPACT_MODE_SET,
        json!({ "session_id": session.0, "mode": "llm" }),
        None,
        None,
    )
    .await;
    assert_eq!(resp["result"]["mode"].as_str(), Some("llm"));
    assert!(
        session_compaction_llm_enabled("tenant-open-prof", &session, &state),
        "unscoped raw session_id must bind compaction override to its open profile"
    );
    assert!(
        !session_compaction_llm_enabled(MAIN_PROFILE_ID, &session, &state),
        "override must not land under _main when raw session belongs to tenant-open-prof"
    );
}

#[tokio::test]
async fn t17_profile_list_set_default_delete_rpcs_and_tenant_authorization() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let store = Arc::new(
        crate::profiles::ProfileStore::open_unified(tmp.path()).expect("open profile store"),
    );
    let now = chrono::Utc::now();
    for id in ["personal", "work", "alice"] {
        store
            .save(&crate::profiles::UserProfile {
                id: id.to_string(),
                name: format!("Profile {id}"),
                public_subdomain: None,
                enabled: true,
                data_dir: None,
                parent_id: None,
                config: crate::profiles::ProfileConfig::default(),
                created_at: now,
                updated_at: now,
            })
            .expect("save profile");
    }

    let state = Arc::new(AppState {
        profile_store: Some(store.clone()),
        ..AppState::without_services(tmp.path())
    });

    // 1. Local solo profile/list sees all top-level profiles.
    let list_resp =
        dispatch_raw_rpc_for_test(&state, APPUI_METHOD_PROFILE_LIST, json!({}), None, None).await;
    let listed_ids: Vec<&str> = list_resp["result"]["profiles"]
        .as_array()
        .expect("profiles array")
        .iter()
        .filter_map(|entry| entry["profile_id"].as_str())
        .collect();
    assert_eq!(listed_ids, vec!["alice", "personal", "work"]);

    // 2. Non-admin tenant user sees ONLY their own profile and cannot mutate defaults/delete.
    let alice_id = AuthIdentity::User {
        id: "alice".to_string(),
        account_created_at: None,
        role: crate::user_store::UserRole::User,
    };
    let alice_list = dispatch_raw_rpc_for_test(
        &state,
        APPUI_METHOD_PROFILE_LIST,
        json!({}),
        Some(&alice_id),
        Some("alice"),
    )
    .await;
    let alice_ids: Vec<&str> = alice_list["result"]["profiles"]
        .as_array()
        .expect("alice profiles array")
        .iter()
        .filter_map(|entry| entry["profile_id"].as_str())
        .collect();
    assert_eq!(alice_ids, vec!["alice"]);

    let alice_set_def = dispatch_raw_rpc_for_test(
        &state,
        APPUI_METHOD_PROFILE_SET_DEFAULT,
        json!({ "profile_id": "work" }),
        Some(&alice_id),
        Some("alice"),
    )
    .await;
    assert!(
        alice_set_def.get("error").is_some(),
        "non-admin tenant must not call profile/set_default: {alice_set_def}"
    );

    let alice_delete = dispatch_raw_rpc_for_test(
        &state,
        APPUI_METHOD_PROFILE_DELETE,
        json!({ "profile_id": "work" }),
        Some(&alice_id),
        Some("alice"),
    )
    .await;
    assert!(
        alice_delete.get("error").is_some(),
        "non-admin tenant must not call profile/delete: {alice_delete}"
    );

    // 3. Local solo profile/set_default updates default pointer.
    let set_def = dispatch_raw_rpc_for_test(
        &state,
        APPUI_METHOD_PROFILE_SET_DEFAULT,
        json!({ "profile_id": "work" }),
        None,
        None,
    )
    .await;
    assert_eq!(
        set_def["result"]["default_profile_id"].as_str(),
        Some("work")
    );
    assert_eq!(store.default_profile().as_deref(), Some("work"));

    // 4. Deleting _main is rejected.
    let del_main = dispatch_raw_rpc_for_test(
        &state,
        APPUI_METHOD_PROFILE_DELETE,
        json!({ "profile_id": MAIN_PROFILE_ID }),
        None,
        None,
    )
    .await;
    assert!(del_main.get("error").is_some());

    // 5. Deleting "work" removes it from store, clears default pointer, and invalidates runtime generation.
    let gen_before = state.profiles.generation("work");
    let del_work = dispatch_raw_rpc_for_test(
        &state,
        APPUI_METHOD_PROFILE_DELETE,
        json!({ "profile_id": "work" }),
        None,
        None,
    )
    .await;
    assert_eq!(del_work["result"]["deleted"].as_bool(), Some(true));
    assert!(del_work["result"]["default_profile_id"].is_null());
    assert!(store.get("work").expect("get work").is_none());
    assert!(store.default_profile().is_none());
    assert!(
        state.profiles.generation("work") > gen_before,
        "profile/delete must invalidate cached ProfileRuntime generation"
    );
}

#[tokio::test]
async fn t17_peer_prepare_auto_start_registers_peer_wire_and_emits_peer_updated() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let workspace = tmp.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("create workspace");
    let store = Arc::new(
        crate::profiles::ProfileStore::open_unified(tmp.path()).expect("open profile store"),
    );
    let now = chrono::Utc::now();
    let owner_profile = "peer-owner";
    store
        .save(&crate::profiles::UserProfile {
            id: owner_profile.to_string(),
            name: "Peer Owner".to_string(),
            public_subdomain: None,
            enabled: true,
            data_dir: None,
            parent_id: None,
            config: crate::profiles::ProfileConfig::default(),
            created_at: now,
            updated_at: now,
        })
        .expect("save peer-owner");

    let state = Arc::new(AppState {
        profile_store: Some(store),
        ..AppState::without_services(tmp.path())
    });

    let (tx, mut rx) = mpsc::channel(16);
    let ws = WsConnection::new_with_runtime(tx, state.server_runtime().clone());
    let ledger = Arc::new(UiProtocolLedger::with_config(
        crate::api::ui_protocol_ledger::LedgerConfig::ephemeral(64),
    ));
    let contracts = Arc::new(UiProtocolContractStores::default());
    let active_turns: SharedActiveTurns = Arc::new(TokioMutex::new(HashMap::new()));
    let connection_turns: SharedConnectionTurns = Arc::new(TokioMutex::new(HashMap::new()));
    let master_session = SessionKey::with_profile(owner_profile, "api", "t17-peer-master");
    let req = RpcRequest {
        jsonrpc: "2.0".to_string(),
        id: "req-peer".to_string(),
        method: APPUI_METHOD_PEER_PREPARE.to_string(),
        params: json!({
            "brief": "Audit server-autonomous peer launch",
            "cwd": workspace.to_string_lossy(),
            "profile_id": owner_profile,
            "session_id": master_session.0,
            "names": ["t17-auto-peer"],
            "auto_start": true
        }),
    };
    let handled = handle_raw_appui_rpc_with_identity(
        &ws,
        &state,
        &ledger,
        &contracts,
        &active_turns,
        &connection_turns,
        ConnectionUiFeatures::default(),
        &HeaderMap::new(),
        None,
        None,
        None,
        "req-peer".to_string(),
        &req,
    )
    .await;
    assert!(handled);

    let mut rpc_resp: Option<Value> = None;
    let mut saw_peer_updated = false;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline && (rpc_resp.is_none() || !saw_peer_updated) {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Some(WsMessage::Text(text))) => {
                let frame: Value = serde_json::from_str(&text).expect("valid frame json");
                if frame.get("id").and_then(Value::as_str) == Some("req-peer") {
                    rpc_resp = Some(frame);
                } else if frame.get("method").and_then(Value::as_str)
                    == Some(octos_ui_protocol::ui_protocol::methods::PEER_UPDATED)
                {
                    saw_peer_updated = true;
                }
            }
            _ => break,
        }
    }

    let resp = rpc_resp.expect("expected peer/prepare rpc response");
    assert_eq!(
        resp["result"]["auto_started"].as_bool(),
        Some(true),
        "{resp}"
    );
    let peer_session_id = resp["result"]["peer_session_id"]
        .as_str()
        .expect("peer_session_id in result");
    assert!(
        peer_session_id.contains("#peer-t17-auto-peer"),
        "unexpected peer_session_id: {peer_session_id}"
    );
    assert!(
        saw_peer_updated,
        "server-autonomous peer/prepare must emit passive peer/updated notification"
    );
    assert_eq!(
        peer_wire_registry()
            .resolve(&peer_wire_key(owner_profile, "t17-auto-peer"))
            .as_ref()
            .map(|k| k.0.as_str()),
        Some(peer_session_id),
        "server-autonomous peer must register its wire session key immediately"
    );
}

#[tokio::test]
async fn m3_codex_solo_admin_mutations_and_main_peer_session_key_and_tenant_isolation() {
    // 1. Autonomous peer session key for an unprofiled `_main` originator MUST
    //    carry the `_main:` profile prefix so peer wire registration, result
    //    persistence, and peer_close interruption resolve `profile_id()`.
    let unprofiled = SessionKey::new("api", "web-main");
    let main_peer_key = autonomous_peer_session_key(&unprofiled, MAIN_PROFILE_ID, "peer-alpha");
    assert_eq!(main_peer_key.profile_id(), Some(MAIN_PROFILE_ID));
    assert_eq!(
        peer_slug_and_profile(&main_peer_key),
        Some((MAIN_PROFILE_ID, "alpha"))
    );

    // 2. Non-`_main` profiles unconditionally isolate from host `auth.json`
    //    (`bypass_auth_store`) and host process env (`bypass_host_env`), even
    //    when `env_vars` is empty (preventing self-service key clearing from
    //    falling back to operator billing).
    let now = chrono::Utc::now();
    let empty_tenant = crate::profiles::UserProfile {
        id: "tenant-empty".to_string(),
        name: "Tenant Empty".to_string(),
        public_subdomain: None,
        enabled: true,
        data_dir: None,
        parent_id: None,
        config: crate::profiles::ProfileConfig::default(),
        created_at: now,
        updated_at: now,
    };
    let tenant_cfg = crate::profiles::config_from_profile(&empty_tenant, None);
    assert!(tenant_cfg.bypass_auth_store);
    assert!(tenant_cfg.bypass_host_env);

    let mut keyed_tenant = empty_tenant.clone();
    keyed_tenant.id = "tenant-keyed".to_string();
    keyed_tenant
        .config
        .env_vars
        .insert("OPENAI_API_KEY".to_string(), "sk-tenant".to_string());
    let keyed_cfg = crate::profiles::config_from_profile(&keyed_tenant, None);
    assert!(keyed_cfg.bypass_auth_store);
    assert!(keyed_cfg.bypass_host_env);

    let main_profile = crate::profiles::UserProfile {
        id: MAIN_PROFILE_ID.to_string(),
        ..empty_tenant.clone()
    };
    let main_cfg = crate::profiles::config_from_profile(&main_profile, None);
    assert!(!main_cfg.bypass_auth_store);
    assert!(!main_cfg.bypass_host_env);

    // 3. Normal solo admin session (`AuthIdentity::User { role: Admin }`) must
    //    be authorized for `profile/set_default` and `profile/delete`.
    let tmp = tempfile::tempdir().expect("tempdir");
    let store = Arc::new(
        crate::profiles::ProfileStore::open_unified(tmp.path()).expect("open profile store"),
    );
    for id in ["solo-owner", "secondary"] {
        store
            .save(&crate::profiles::UserProfile {
                id: id.to_string(),
                name: id.to_string(),
                ..empty_tenant.clone()
            })
            .expect("save profile");
    }
    let state = Arc::new(AppState {
        profile_store: Some(store.clone()),
        ..AppState::without_services(tmp.path())
    });
    let solo_admin = AuthIdentity::User {
        id: "solo-owner".to_string(),
        account_created_at: None,
        role: crate::user_store::UserRole::Admin,
    };
    let set_def = dispatch_raw_rpc_for_test(
        &state,
        APPUI_METHOD_PROFILE_SET_DEFAULT,
        json!({ "profile_id": "secondary" }),
        Some(&solo_admin),
        Some("solo-owner"),
    )
    .await;
    assert_eq!(
        set_def["result"]["default_profile_id"].as_str(),
        Some("secondary"),
        "solo admin user session must be allowed to call profile/set_default: {set_def}"
    );
    let del = dispatch_raw_rpc_for_test(
        &state,
        APPUI_METHOD_PROFILE_DELETE,
        json!({ "profile_id": "secondary" }),
        Some(&solo_admin),
        Some("solo-owner"),
    )
    .await;
    assert_eq!(
        del["result"]["deleted"].as_bool(),
        Some(true),
        "solo admin user session must be allowed to call profile/delete: {del}"
    );
}

#[tokio::test]
async fn t19_server_runtime_isolates_concurrent_app_states() {
    let tmp_a = tempfile::tempdir().expect("tempdir a");
    let tmp_b = tempfile::tempdir().expect("tempdir b");
    let state_a = Arc::new(AppState::without_services(tmp_a.path()));
    let state_b = Arc::new(AppState::without_services(tmp_b.path()));

    let session = SessionKey("shared-session-id".to_string());
    let turn_id = TurnId::new();

    // Mutate every key registry on state_a and confirm state_b sees none of it.
    state_a
        .server_runtime()
        .session_workspaces
        .set_resolved(
            MAIN_PROFILE_ID,
            session.clone(),
            tmp_a.path().to_path_buf(),
            Some(tmp_a.path().to_path_buf()),
            false,
        )
        .unwrap();
    state_a
        .server_runtime()
        .session_open_profiles
        .record(session.clone(), "tenant-a");
    state_a
        .server_runtime()
        .session_context_statuses
        .set(session.clone(), json!({ "tokens": 42 }));
    state_a
        .server_runtime()
        .session_compaction_overrides
        .set(MAIN_PROFILE_ID, &session, true);
    let _admission_a = TurnAdmission::enter(state_a.server_runtime(), &session, &turn_id);
    btw_live_draft_append(state_a.server_runtime(), &session, &turn_id, "draft from A");
    let fork_a = ForkReservation::try_acquire(state_a.server_runtime(), tmp_a.path(), &session);
    assert!(fork_a.is_some());
    let goal_event = UiNotification::SessionGoalCleared(
        octos_ui_protocol::ui_protocol::SessionGoalClearedEvent {
            session_id: session.clone(),
            profile_id: Some(MAIN_PROFILE_ID.to_string()),
            cleared: true,
            goal: None,
            transition_actor: "operator".to_string(),
            generation: 5,
        },
    );
    assert!(goal_event_passes_generation_guard(
        state_a.server_runtime(),
        &goal_event
    ));
    // Re-sending same generation on A is rejected, while B's watermark is independent.
    assert!(!goal_event_passes_generation_guard(
        state_a.server_runtime(),
        &goal_event
    ));
    assert!(goal_event_passes_generation_guard(
        state_b.server_runtime(),
        &goal_event
    ));

    assert!(
        session_workspace_root_for_profile(state_b.server_runtime(), None, &session).is_none(),
        "workspace binding leaked across AppStates"
    );
    assert_eq!(
        session_bound_profile_id(state_a.server_runtime(), &session).as_deref(),
        Some("tenant-a")
    );
    assert!(
        session_bound_profile_id(state_b.server_runtime(), &session).is_none(),
        "session open profile leaked across AppStates"
    );
    assert!(
        state_b
            .server_runtime()
            .session_context_statuses
            .get(&session)
            .is_none(),
        "context status leaked across AppStates"
    );
    assert_eq!(
        state_b
            .server_runtime()
            .session_compaction_overrides
            .get(MAIN_PROFILE_ID, &session),
        None
    );
    assert!(TurnAdmission::in_progress(
        state_a.server_runtime(),
        &session,
        &turn_id
    ));
    assert!(!TurnAdmission::in_progress(
        state_b.server_runtime(),
        &session,
        &turn_id
    ));
    assert_eq!(
        btw_live_draft_tail(state_a.server_runtime(), &session, &turn_id),
        "draft from A"
    );
    assert!(btw_live_draft_tail(state_b.server_runtime(), &session, &turn_id).is_empty());
    // Same directory + session key can be reserved on B because reservations live per ServerRuntime.
    let fork_b = ForkReservation::try_acquire(state_b.server_runtime(), tmp_a.path(), &session);
    assert!(fork_b.is_some());
}

#[tokio::test]
async fn t19_frame_sink_and_unified_dispatch_handle_ws_and_stdio_modes() {
    struct RecordingSink {
        stdio: bool,
        failed: std::sync::atomic::AtomicBool,
        frames: StdMutex<Vec<WsMessage>>,
    }
    impl FrameSink for RecordingSink {
        fn is_stdio(&self) -> bool {
            self.stdio
        }
        fn mark_failed(&self) {
            self.failed.store(true, Ordering::Release);
        }
        fn send_lifecycle_frame(&self, frame: WsMessage) -> Result<(), SendError> {
            self.frames
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(frame);
            Ok(())
        }
    }

    // 1. FrameSink enforces WS close-1008 vs stdio error-only on auth scope violation.
    let auth_err = authenticated_scope_mismatch_error("outside profile", "alice", Some("bob"));
    let ws_sink = RecordingSink {
        stdio: false,
        failed: std::sync::atomic::AtomicBool::new(false),
        frames: StdMutex::new(Vec::new()),
    };
    send_scope_error(&ws_sink, "req-ws".into(), auth_err.clone());
    let ws_frames = ws_sink.frames.lock().unwrap().clone();
    assert_eq!(ws_frames.len(), 2, "WS must enqueue close 1008 then error");
    assert!(matches!(
        ws_frames[0],
        WsMessage::Close(Some(axum::extract::ws::CloseFrame { code: 1008, .. }))
    ));

    let stdio_sink = RecordingSink {
        stdio: true,
        failed: std::sync::atomic::AtomicBool::new(false),
        frames: StdMutex::new(Vec::new()),
    };
    send_scope_error(&stdio_sink, "req-stdio".into(), auth_err);
    let stdio_frames = stdio_sink.frames.lock().unwrap().clone();
    assert_eq!(
        stdio_frames.len(),
        1,
        "Stdio must enqueue RPC error without closing the stdio writer"
    );
    assert!(matches!(stdio_frames[0], WsMessage::Text(_)));

    // 2. Unified dispatch_ui_command handles both WebSocket and Stdio modes.
    let tmp = tempfile::tempdir().expect("tempdir");
    let state = Arc::new(AppState::without_services(tmp.path()));
    let ledger = event_ledger(&state).await;
    let contracts = state.server_runtime().contracts.clone();
    let active_turns = state.server_runtime().active_turns.clone();
    let connection_turns: SharedConnectionTurns = Arc::new(TokioMutex::new(HashMap::new()));
    let live_forwarders: SharedLiveForwarders = Arc::new(TokioMutex::new(HashMap::new()));
    let headers = HeaderMap::new();

    // Dispatch SystemStatusGet in WebSocket mode.
    let (ws_tx, mut ws_rx) = mpsc::channel::<WsMessage>(16);
    let ws_conn = WsConnection::new_with_runtime(ws_tx, state.server_runtime().clone());
    let mut ws_btw = Vec::new();
    let mut session_open_profile = None;
    let mut external_opened = HashSet::new();
    dispatch_ui_command(
        &mut OupConnectionDispatchCtx {
            ws: &ws_conn,
            state: &state,
            ledger: &ledger,
            contracts: &contracts,
            active_turns: &active_turns,
            connection_turns: &connection_turns,
            live_forwarders: &live_forwarders,
            connection_headers: &headers,
            features: ConnectionUiFeatures::default(),
            btw_aside_tasks: &mut ws_btw,
            mode: OupTransportMode::WebSocket {
                connection_identity: None,
                connection_profile_id: None,
                routed_profile_id: None,
                session_open_profile_id: &mut session_open_profile,
                connection_is_external: false,
                external_opened_sessions: &mut external_opened,
                session_ingress_scope: None,
            },
        },
        "ws-status-1".into(),
        UiCommand::SystemStatusGet(octos_ui_protocol::ui_protocol::SystemStatusGetParams {}),
    )
    .await;
    let WsMessage::Text(ws_reply) = ws_rx.recv().await.expect("ws status reply") else {
        panic!("expected text frame from WS dispatch");
    };
    let ws_json: Value = serde_json::from_str(&ws_reply).expect("valid ws json");
    assert_eq!(ws_json["id"], "ws-status-1");
    assert!(ws_json.get("result").is_some(), "ws reply: {ws_json}");

    // Dispatch SystemStatusGet + MemoryRecords in Stdio mode through the SAME dispatcher.
    let (stdio_tx, stdio_rx) = std::sync::mpsc::sync_channel::<WsMessage>(16);
    let stdio_conn = WsConnection::new_stdio_with_runtime(stdio_tx, state.server_runtime().clone());
    let mut stdio_btw = Vec::new();
    let mut stdio_profile = None;
    dispatch_ui_command(
        &mut OupConnectionDispatchCtx {
            ws: &stdio_conn,
            state: &state,
            ledger: &ledger,
            contracts: &contracts,
            active_turns: &active_turns,
            connection_turns: &connection_turns,
            live_forwarders: &live_forwarders,
            connection_headers: &headers,
            features: ConnectionUiFeatures::stdio_defaults(),
            btw_aside_tasks: &mut stdio_btw,
            mode: OupTransportMode::Stdio {
                connection_profile_id: &mut stdio_profile,
            },
        },
        "stdio-status-1".into(),
        UiCommand::SystemStatusGet(octos_ui_protocol::ui_protocol::SystemStatusGetParams {}),
    )
    .await;
    let WsMessage::Text(stdio_reply) = stdio_rx.recv().expect("stdio status reply") else {
        panic!("expected text frame from stdio dispatch");
    };
    let stdio_json: Value = serde_json::from_str(&stdio_reply).expect("valid stdio json");
    assert_eq!(stdio_json["id"], "stdio-status-1");
    assert!(
        stdio_json.get("result").is_some(),
        "stdio reply: {stdio_json}"
    );
}

#[test]
fn t19_oup_transport_decomposition_has_no_mutable_production_statics() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let facade_path = manifest_dir.join("src/api/ui_protocol_transport.rs");
    let facade_src = std::fs::read_to_string(&facade_path).expect("read ui_protocol_transport.rs");
    assert!(
        facade_src.lines().count() < 1_000,
        "ui_protocol_transport.rs must remain a thin facade (<1000 LOC), found {}",
        facade_src.lines().count()
    );

    let oup_dir = manifest_dir.join("src/api/oup");
    let mut module_count = 0usize;
    for entry in std::fs::read_dir(&oup_dir).expect("read src/api/oup") {
        let entry = entry.expect("dir entry");
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        module_count += 1;
        let content = std::fs::read_to_string(&path).expect("read oup module");
        let mut prev_cfg_test = false;
        for (idx, line) in content.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed == "#[cfg(test)]" {
                prev_cfg_test = true;
                continue;
            }
            if trimmed.starts_with("//") {
                continue;
            }
            if trimmed.starts_with("static ")
                || trimmed.starts_with("pub static ")
                || trimmed.starts_with("pub(crate) static ")
                || trimmed.starts_with("pub(super) static ")
            {
                let allowed_non_registry = prev_cfg_test
                    || trimmed.contains("PING_SECS")
                    || trimmed.contains("PROBE_COUNTER")
                    || trimmed.contains("MESSAGE_PROJECTION_OVERRIDE")
                    || trimmed.contains("UI_PROTOCOL_DELIVERY_METRICS_FOR_TEST")
                    || trimmed.contains("TURN_ADMISSION_TEST_PAUSES")
                    || trimmed.contains("static SLOT: OnceLock");
                assert!(
                    allowed_non_registry,
                    "unexpected production static in {}:L{}: {}",
                    path.display(),
                    idx + 1,
                    trimmed
                );
            }
            if !trimmed.starts_with("#[") && !trimmed.starts_with("//") && !trimmed.is_empty() {
                prev_cfg_test = false;
            }
        }
    }
    assert!(
        module_count >= 15,
        "expected decomposed api/oup/ modules, found {module_count}"
    );
}

#[tokio::test]
async fn t20_turn_service_uses_shared_build_turn_agent_preserving_subsystems() {
    use crate::runtime::SessionRuntime;
    use crate::runtime::turn_engine::{
        LocalProfileBootstrapOptions, bootstrap_local_profile_runtime, load_retry_state,
        local_profile,
    };
    use octos_core::{AgentId, SessionKey};

    // 1. Structural check: OUP turn_service must construct per-turn agents via
    //    `session_runtime.build_turn_agent(` rather than bypassing `AgentRuntimeDeps`
    //    with raw `Agent::new_shared(`.
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let turn_service_src =
        std::fs::read_to_string(manifest_dir.join("src/api/oup/turn_service.rs"))
            .expect("read turn_service.rs");
    assert!(
        turn_service_src.contains("session_runtime\n        .build_turn_agent(")
            || turn_service_src.contains("session_runtime.build_turn_agent("),
        "turn_service.rs must build per-turn agents via session_runtime.build_turn_agent"
    );
    assert!(
        !turn_service_src.contains("Agent::new_shared("),
        "turn_service.rs must not bypass AgentRuntimeDeps via raw Agent::new_shared("
    );

    // 2. Runtime parity check: SessionRuntime::build_turn_agent preserves every
    //    session-scoped subsystem and persists retry-state updates cleanly.
    let tmp = tempfile::tempdir().expect("tempdir");
    let workspace = tmp.path().join("ws");
    std::fs::create_dir_all(&workspace).expect("create workspace");
    let data_dir = tmp.path().join("data");
    let cfg = crate::config::Config {
        provider: Some("test".to_string()),
        model: Some("test-model".to_string()),
        ..crate::config::Config::default()
    };
    let profile = local_profile("_main", &cfg);
    let profile_runtime = bootstrap_local_profile_runtime(
        LocalProfileBootstrapOptions {
            config: cfg,
            profile,
            data_dir: data_dir.clone(),
            config_home: data_dir.clone(),
            no_retry: true,
            provider: Some(Arc::new(NoopTestLlm)),
            tool_profile: None,
            save_episodes: false,
        },
        &data_dir,
        false,
    )
    .await
    .expect("bootstrap profile runtime");

    let session = SessionRuntime::bootstrap(
        &profile_runtime,
        SessionKey::new("web", "t20-oup-parity"),
        Some(workspace.clone()),
    )
    .await
    .expect("bootstrap session runtime");

    let turn_agent = session.build_turn_agent(
        AgentId::new("ui-protocol-test"),
        profile_runtime.llm.clone(),
        Arc::clone(&session.tools),
        "system".to_string(),
        None,
        None,
    );

    assert!(turn_agent.file_state_cache().is_some());
    assert!(turn_agent.subagent_output_router().is_some());
    assert!(turn_agent.subagent_summary_generator().is_some());
    assert!(turn_agent.sandbox_config().is_some());
    assert_eq!(turn_agent.workspace_root(), Some(workspace.as_path()));
    assert!(turn_agent.persistent_retry_state().is_some());
    assert_eq!(
        turn_agent.hook_context().and_then(|c| c.profile_id),
        Some("_main".to_string())
    );

    // Mutate retry state through the turn agent's handle, persist via
    // `agent_deps.persist_retry_state()`, and confirm reload sees the update.
    {
        let retry_handle = turn_agent
            .persistent_retry_state()
            .expect("persistent retry state");
        let mut guard = retry_handle.lock().unwrap();
        guard.grace_calls_fired += 1;
    }
    session.agent_deps.persist_retry_state();
    let retry_path = session
        .agent_deps
        .retry_state_path
        .as_ref()
        .expect("retry_state_path");
    assert!(retry_path.exists(), "retry_state sidecar must be persisted");
    let reloaded = load_retry_state(retry_path);
    assert_eq!(reloaded.grace_calls_fired, 1);
}

struct NoopTestLlm;

#[async_trait::async_trait]
impl octos_llm::LlmProvider for NoopTestLlm {
    async fn chat(
        &self,
        _messages: &[octos_core::Message],
        _tools: &[octos_llm::ToolSpec],
        _config: &octos_llm::ChatConfig,
    ) -> eyre::Result<octos_llm::ChatResponse> {
        Ok(octos_llm::ChatResponse {
            content: Some("ok".to_string()),
            tool_calls: vec![],
            usage: octos_llm::TokenUsage::default(),
            stop_reason: octos_llm::StopReason::EndTurn,
            reasoning_content: None,
            provider_index: None,
        })
    }

    fn model_id(&self) -> &str {
        "noop-test-model"
    }

    fn provider_name(&self) -> &str {
        "noop"
    }
}

#[tokio::test]
async fn polish_oup_profile_delete_stops_running_profile_and_sub_account_gateways() {
    use crate::process_manager::{ProcessManager, ProcessState};
    use crate::profiles::{ProfileConfig, ProfileStore, UserProfile};

    let tmp = tempfile::tempdir().expect("tempdir");
    let store = Arc::new(ProfileStore::open_unified(tmp.path()).expect("open profile store"));
    let pm = Arc::new(ProcessManager::new(store.clone()));

    let now = chrono::Utc::now();
    let alice = UserProfile {
        id: "alice".to_string(),
        name: "Alice".to_string(),
        enabled: true,
        data_dir: None,
        parent_id: None,
        public_subdomain: None,
        config: ProfileConfig::default(),
        created_at: now,
        updated_at: now,
    };
    let alice_sub = UserProfile {
        id: "alice-sub".to_string(),
        name: "Alice Sub".to_string(),
        parent_id: Some("alice".to_string()),
        ..alice.clone()
    };
    let bob = UserProfile {
        id: "bob".to_string(),
        name: "Bob".to_string(),
        ..alice.clone()
    };
    store.save(&alice).expect("save alice");
    store.save(&alice_sub).expect("save alice-sub");
    store.save(&bob).expect("save bob");

    let alice_stop_rx = pm.register_running_for_test(&alice).await;
    let sub_stop_rx = pm.register_running_for_test(&alice_sub).await;
    let bob_stop_rx = pm.register_running_for_test(&bob).await;

    assert_eq!(pm.status("alice").await.status, ProcessState::Running);
    assert_eq!(pm.status("alice-sub").await.status, ProcessState::Running);
    assert_eq!(pm.status("bob").await.status, ProcessState::Running);

    let state = Arc::new(AppState {
        profile_store: Some(store.clone()),
        process_manager: Some(pm.clone()),
        ..AppState::without_services(tmp.path())
    });

    let del = dispatch_raw_rpc_for_test(
        &state,
        APPUI_METHOD_PROFILE_DELETE,
        json!({ "profile_id": "alice" }),
        Some(&AuthIdentity::Admin),
        None,
    )
    .await;
    assert_eq!(
        del["result"]["deleted"].as_bool(),
        Some(true),
        "OUP profile/delete must succeed: {del}"
    );

    // Both the deleted profile and its sub-account must have been stopped.
    assert_eq!(pm.status("alice").await.status, ProcessState::Stopped);
    assert_eq!(pm.status("alice-sub").await.status, ProcessState::Stopped);
    assert!(
        *alice_stop_rx.borrow(),
        "OUP profile/delete must signal stop_tx for deleted profile gateway"
    );
    assert!(
        *sub_stop_rx.borrow(),
        "OUP profile/delete must signal stop_tx for deleted sub-account gateway"
    );

    // Unrelated profile gateway must remain running.
    assert_eq!(pm.status("bob").await.status, ProcessState::Running);
    assert!(
        !*bob_stop_rx.borrow(),
        "unrelated profile gateway must not be stopped"
    );
}

#[tokio::test]
async fn polish_peer_close_awaits_turn_abort_before_reclaiming_wt_and_retains_wt_on_timeout() {
    use std::sync::atomic::{AtomicBool, Ordering};

    fn run_git(dir: &std::path::Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = tmp.path().join("workspace");
    let peers_root = tmp.path().join("data").join("peers");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    std::fs::create_dir_all(&peers_root).expect("mkdir peers");

    run_git(&repo, &["init", "-b", "main"]);
    run_git(&repo, &["config", "user.email", "test@example.com"]);
    run_git(&repo, &["config", "user.name", "Test"]);
    std::fs::write(repo.join("README.md"), "base\n").expect("write readme");
    run_git(&repo, &["add", "README.md"]);
    run_git(&repo, &["commit", "-m", "init"]);

    let setup_peer = |slug: &str| {
        let peer_dir = peers_root.join(slug);
        let wt = peer_dir.join("wt");
        std::fs::create_dir_all(&peer_dir).expect("mkdir peer");
        run_git(
            &repo,
            &[
                "clone",
                "--no-hardlinks",
                "--quiet",
                repo.to_str().unwrap(),
                wt.to_str().unwrap(),
            ],
        );
        run_git(&wt, &["config", "user.email", "test@example.com"]);
        run_git(&wt, &["config", "user.name", "Test"]);
        run_git(&wt, &["checkout", "-b", &format!("peer/{slug}")]);
        std::fs::write(wt.join("work.txt"), format!("output-{slug}\n")).expect("write work");
        run_git(&wt, &["add", "work.txt"]);
        run_git(&wt, &["commit", "-m", "peer work"]);
        std::fs::write(peer_dir.join("brief.md"), "brief").expect("write brief");
        (peer_dir, wt)
    };

    // Case 1: peer turn takes ~60ms to finish aborting; `peer_close` MUST wait
    // until the turn acks before reclaiming `wt/`.
    let profile_id = "polish-peer-close-order-profile";
    let slug_ok = "polish-abort-order";
    let (peer_dir_ok, wt_ok) = setup_peer(slug_ok);
    let peer_session_ok =
        SessionKey::with_profile_topic(profile_id, "api", "origin-1", &format!("peer-{slug_ok}"));
    peer_wire_registry().register(peer_wire_key(profile_id, slug_ok), peer_session_ok.clone());

    let runtime = Arc::new(ServerRuntime::new());
    let contracts = Arc::new(UiProtocolContractStores::default());
    let turn_state_ok = Arc::new(TokioMutex::new(TurnState::Active));
    let (interrupt_tx_ok, mut interrupt_rx_ok) = mpsc::channel::<()>(1);
    let dummy_handle_ok = tokio::spawn(async {});
    runtime.active_turns.lock().await.insert(
        peer_session_ok.clone(),
        ActiveTurn {
            store: peer_session_ok.clone(),
            dispatched_prompt: None,
            turn_id: TurnId::new(),
            profile_id: profile_id.to_string(),
            state: turn_state_ok.clone(),
            interrupt_tx: Arc::new(TokioMutex::new(Some(interrupt_tx_ok))),
            steer: None,
            abort: dummy_handle_ok.abort_handle(),
            turn_cancel: tokio_util::sync::CancellationToken::new(),
            owner: None,
        },
    );

    let wt_existed_before_ack = Arc::new(AtomicBool::new(false));
    let wt_flag_for_task = wt_existed_before_ack.clone();
    let wt_path_for_task = wt_ok.clone();
    let state_for_task = turn_state_ok.clone();
    let turn_task = tokio::spawn(async move {
        interrupt_rx_ok
            .recv()
            .await
            .expect("peer_close must send interrupt signal");
        tokio::time::sleep(Duration::from_millis(60)).await;
        // `wt/` must STILL exist while the peer turn is finishing its abort.
        wt_flag_for_task.store(wt_path_for_task.exists(), Ordering::Release);
        let mut st = state_for_task.lock().await;
        if let TurnState::Interrupting { ack, .. } =
            std::mem::replace(&mut *st, TurnState::Terminal(TerminalReason::Interrupted))
        {
            let _ = ack.send(());
        }
    });

    close_authorized_peer_with_abort_timeout(
        &runtime,
        &peers_root,
        &peer_dir_ok,
        slug_ok,
        "origin-1",
        profile_id,
        &contracts,
        &|_| {},
        &|_| {},
        Duration::from_secs(2),
    )
    .await
    .expect("close_authorized_peer must succeed");
    turn_task.await.expect("turn task finished");

    assert!(
        wt_existed_before_ack.load(Ordering::Acquire),
        "wt/ must NOT be deleted before the peer's in-flight turn acknowledges abort"
    );
    assert!(
        !wt_ok.exists(),
        "wt/ must be reclaimed after the peer turn stops and branch collection succeeds"
    );

    // Case 2: wedged turn never acknowledges interrupt — bounded timeout must
    // unblock `peer_close` promptly and retain `wt/` so a live turn is not raced.
    let slug_stuck = "polish-abort-timeout";
    let (peer_dir_stuck, wt_stuck) = setup_peer(slug_stuck);
    let peer_session_stuck = SessionKey::with_profile_topic(
        profile_id,
        "api",
        "origin-2",
        &format!("peer-{slug_stuck}"),
    );
    peer_wire_registry().register(
        peer_wire_key(profile_id, slug_stuck),
        peer_session_stuck.clone(),
    );
    let turn_state_stuck = Arc::new(TokioMutex::new(TurnState::Active));
    let (interrupt_tx_stuck, _interrupt_rx_stuck) = mpsc::channel::<()>(1);
    let dummy_handle_stuck = tokio::spawn(async {});
    runtime.active_turns.lock().await.insert(
        peer_session_stuck.clone(),
        ActiveTurn {
            store: peer_session_stuck.clone(),
            dispatched_prompt: None,
            turn_id: TurnId::new(),
            profile_id: profile_id.to_string(),
            state: turn_state_stuck,
            interrupt_tx: Arc::new(TokioMutex::new(Some(interrupt_tx_stuck))),
            steer: None,
            abort: dummy_handle_stuck.abort_handle(),
            turn_cancel: tokio_util::sync::CancellationToken::new(),
            owner: None,
        },
    );

    let start = std::time::Instant::now();
    close_authorized_peer_with_abort_timeout(
        &runtime,
        &peers_root,
        &peer_dir_stuck,
        slug_stuck,
        "origin-2",
        profile_id,
        &contracts,
        &|_| {},
        &|_| {},
        Duration::from_millis(60),
    )
    .await
    .expect("bounded abort timeout must still complete peer_close");
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "peer_close must not hang past its bounded abort timeout"
    );
    assert!(
        wt_stuck.exists(),
        "wt/ must be retained when turn abort timed out to avoid racing a live turn"
    );
    assert!(
        peer_is_closed(&peers_root, slug_stuck),
        "close marker must remain durable even when turn abort timed out"
    );
}

#[tokio::test]
async fn polish_autonomous_peer_kickoff_refuses_admission_after_close_marker() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let peers_root = tmp.path().join("peers");
    let slug = "kickoff-race-peer";
    let peer_dir = peers_root.join(slug);
    std::fs::create_dir_all(&peer_dir).expect("mkdir peer");
    std::fs::write(peer_dir.join("brief.md"), "peer brief").expect("write brief");

    let active_turns: SharedActiveTurns = Arc::new(TokioMutex::new(HashMap::new()));
    let peer_session = SessionKey::with_profile_topic(
        MAIN_PROFILE_ID,
        "api",
        "origin-kickoff",
        &format!("peer-{slug}"),
    );

    let make_turn = || {
        let (interrupt_tx, _interrupt_rx) = mpsc::channel::<()>(1);
        let dummy = tokio::spawn(async {});
        ActiveTurn {
            store: SessionKey("test-turn".to_string()),
            dispatched_prompt: None,
            turn_id: TurnId::new(),
            profile_id: MAIN_PROFILE_ID.to_string(),
            state: Arc::new(TokioMutex::new(TurnState::Active)),
            interrupt_tx: Arc::new(TokioMutex::new(Some(interrupt_tx))),
            steer: None,
            abort: dummy.abort_handle(),
            turn_cancel: tokio_util::sync::CancellationToken::new(),
            owner: None,
        }
    };

    // Once the durable `closed` marker lands, autonomous kickoff MUST refuse
    // admission and leave `active_turns` empty.
    peer_io::write_peer_file_atomic(&peer_dir, "closed", "origin-kickoff\n1\n")
        .expect("write close marker");
    let outcome = try_admit_autonomous_peer_turn(
        &active_turns,
        &peers_root,
        slug,
        &peer_session,
        make_turn(),
    )
    .await;
    assert_eq!(outcome, AutonomousPeerAdmission::Closed);
    assert!(
        active_turns.lock().await.is_empty(),
        "closed peer must never be inserted into active_turns by autonomous kickoff"
    );

    // An open peer (without `closed` marker) admits normally.
    std::fs::remove_file(peer_dir.join("closed")).expect("remove close marker");
    let open_outcome = try_admit_autonomous_peer_turn(
        &active_turns,
        &peers_root,
        slug,
        &peer_session,
        make_turn(),
    )
    .await;
    assert_eq!(open_outcome, AutonomousPeerAdmission::Admitted);
    assert!(active_turns.lock().await.contains_key(&peer_session));
}

#[tokio::test]
async fn polish_peer_purge_close_leaves_active_turn_for_purge_to_stop_and_report() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let tmp = tempfile::tempdir().expect("tempdir");
    let peers_root = tmp.path().join("data").join("peers");
    let profile_id = "polish-peer-purge-order-profile";
    let slug = "polish-purge-order";
    let peer_dir = peers_root.join(slug);
    std::fs::create_dir_all(&peer_dir).expect("mkdir peer");
    std::fs::write(peer_dir.join("brief.md"), "brief").expect("write brief");

    let peer_session =
        SessionKey::with_profile_topic(profile_id, "api", "origin-purge", &format!("peer-{slug}"));
    peer_wire_registry().register(peer_wire_key(profile_id, slug), peer_session.clone());

    let runtime = ServerRuntime::new();
    let (interrupt_tx, mut interrupt_rx) = mpsc::channel::<()>(1);
    let turn_cancel = tokio_util::sync::CancellationToken::new();
    let dummy = tokio::spawn(std::future::pending::<()>());
    runtime.active_turns.lock().await.insert(
        peer_session.clone(),
        ActiveTurn {
            store: peer_session.clone(),
            dispatched_prompt: None,
            turn_id: TurnId::new(),
            profile_id: profile_id.to_string(),
            state: Arc::new(TokioMutex::new(TurnState::Active)),
            interrupt_tx: Arc::new(TokioMutex::new(Some(interrupt_tx))),
            steer: None,
            abort: dummy.abort_handle(),
            turn_cancel: turn_cancel.clone(),
            owner: None,
        },
    );

    let closed_emitted = AtomicBool::new(false);
    close_authorized_peer_for_purge(
        &runtime,
        &peers_root,
        &peer_dir,
        slug,
        "origin-purge",
        profile_id,
        &runtime.contracts,
        &|_| {
            closed_emitted.store(true, Ordering::SeqCst);
        },
        &|_| {},
    )
    .await
    .expect("close_authorized_peer_for_purge succeeds");

    assert!(
        peer_dir.join("closed").exists(),
        "durable close marker written"
    );
    assert!(closed_emitted.load(Ordering::SeqCst), "peer/closed emitted");
    assert!(
        peer_wire_registry()
            .resolve(&peer_wire_key(profile_id, slug))
            .is_none(),
        "live wire evicted"
    );
    assert!(
        !turn_cancel.is_cancelled() && interrupt_rx.try_recv().is_err(),
        "purge-mode close must NOT prematurely interrupt the active root turn before host tool calls fail with peer_purged"
    );
    assert!(
        runtime
            .active_turns
            .lock()
            .await
            .contains_key(&peer_session),
        "active root turn stays registered so peer/purge step 3 stops it and records it in interrupted"
    );
    dummy.abort();
}

#[tokio::test]
async fn peer_send_input_wakes_autonomous_peer_and_close_or_shutdown_retires_waker() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let peers_root = tmp.path().join("data").join("peers");
    let profile_id = "peer-wake-unit-profile";
    let slug = "wake-worker";
    let origin = "peer-wake-unit-profile:cli:chat";
    let peer_dir = peers_root.join(slug);
    std::fs::create_dir_all(&peer_dir).expect("mkdir peer");
    std::fs::write(peer_dir.join("brief.md"), "initial brief").expect("write brief");
    std::fs::write(peer_dir.join("originator"), origin).expect("write originator");

    let peer_session =
        SessionKey::with_profile_topic(profile_id, "cli", "chat", &format!("peer-{slug}"));
    peer_wire_registry().register(peer_wire_key(profile_id, slug), peer_session.clone());

    let runtime = ServerRuntime::new();
    let waker = runtime.register_autonomous_peer_waker(&peer_session);
    let wake_fut = waker.notified();
    tokio::pin!(wake_fut);
    // Poll once so the Notify waiter is registered before send_input fires.
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(5), &mut wake_fut)
            .await
            .is_err()
    );

    let delivery = deliver_peer_send_input(
        &runtime,
        profile_id,
        &peers_root,
        origin,
        &TurnId::new(),
        octos_agent::PeerSendInputRequest {
            slug: slug.to_string(),
            message: "Repair round 1".to_string(),
            occurrence_id: "call-wake-1".to_string(),
            inputs: Vec::new(),
        },
        None,
    )
    .expect("deliver_peer_send_input succeeds");
    assert_eq!(delivery, octos_agent::PeerSendInputDelivery::Queued);
    tokio::time::timeout(std::time::Duration::from_millis(200), wake_fut)
        .await
        .expect("deliver_peer_send_input must wake registered autonomous peer immediately");
    assert!(
        default_agent_orchestrator().has_pending_peer_send_input_for_peer(profile_id, slug),
        "continuation must be queued for the peer"
    );

    let close_fut = waker.notified();
    tokio::pin!(close_fut);
    close_authorized_peer_with_abort_timeout(
        &runtime,
        &peers_root,
        &peer_dir,
        slug,
        origin,
        profile_id,
        &runtime.contracts,
        &|_| {},
        &|_| {},
        std::time::Duration::from_millis(200),
    )
    .await
    .expect("close_peer_on_server succeeds");
    tokio::time::timeout(std::time::Duration::from_millis(200), close_fut)
        .await
        .expect("peer_close must wake parked autonomous peer loop to exit");
    assert!(
        !runtime.notify_autonomous_peer(&peer_session),
        "peer_close must remove the autonomous peer waker"
    );

    // shutdown_autonomous_peers wakes remaining peers and flips shutdown flag.
    let other_session = SessionKey::with_profile_topic(profile_id, "cli", "chat", "peer-other");
    let other_waker = runtime.register_autonomous_peer_waker(&other_session);
    let shutdown_fut = other_waker.notified();
    tokio::pin!(shutdown_fut);
    assert!(!runtime.autonomous_peers_shutting_down());
    runtime.shutdown_autonomous_peers();
    assert!(runtime.autonomous_peers_shutting_down());
    tokio::time::timeout(std::time::Duration::from_millis(200), shutdown_fut)
        .await
        .expect("shutdown_autonomous_peers must wake all registered wakers");
    assert!(!runtime.notify_autonomous_peer(&other_session));
}

#[tokio::test]
async fn autonomous_peer_executes_peer_send_input_followup_turn_without_global_drain() {
    use async_trait::async_trait;
    use octos_core::{Message, MessageRole};
    use octos_llm::{ChatConfig, ChatResponse, LlmProvider, StopReason, TokenUsage, ToolSpec};

    struct ScriptedPeerProvider {
        prompts: Arc<StdMutex<Vec<String>>>,
    }

    #[async_trait]
    impl LlmProvider for ScriptedPeerProvider {
        async fn chat(
            &self,
            messages: &[Message],
            _tools: &[ToolSpec],
            _config: &ChatConfig,
        ) -> eyre::Result<ChatResponse> {
            let last_user = messages
                .iter()
                .rev()
                .find(|m| m.role == MessageRole::User)
                .map(|m| m.content.clone())
                .unwrap_or_default();
            let turn_idx = {
                let mut seen = self.prompts.lock().unwrap();
                seen.push(last_user);
                seen.len()
            };
            Ok(ChatResponse {
                content: Some(format!("peer-reply-{turn_idx}")),
                reasoning_content: None,
                tool_calls: Vec::new(),
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
                provider_index: None,
            })
        }

        fn model_id(&self) -> &str {
            "scripted-peer-model"
        }

        fn provider_name(&self) -> &str {
            "scripted"
        }
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let workspace = tmp.path().join("workspace");
    let data_dir = tmp.path().join("data");
    std::fs::create_dir_all(&workspace).expect("mkdir workspace");
    std::fs::create_dir_all(&data_dir).expect("mkdir data");

    let profile_id = "peer-followup-e2e-profile";
    let slug = "maker-p17";
    let origin = SessionKey::with_profile(profile_id, "cli", "chat");
    let peers_root = data_dir.join("peers");
    let peer_dir = peers_root.join(slug);
    std::fs::create_dir_all(&peer_dir).expect("mkdir peer");
    let brief = "Build initial P17 candidate";
    let brief_path = peer_dir.join("brief.md");
    std::fs::write(&brief_path, brief).expect("write brief");
    std::fs::write(peer_dir.join("originator"), &origin.0).expect("write originator");

    let prompts = Arc::new(StdMutex::new(Vec::<String>::new()));
    let provider: Arc<dyn LlmProvider> = Arc::new(ScriptedPeerProvider {
        prompts: Arc::clone(&prompts),
    });
    let cfg = crate::config::Config {
        provider: Some("scripted".to_string()),
        model: Some("scripted-peer-model".to_string()),
        ..crate::config::Config::default()
    };
    let profile = crate::runtime::turn_engine::local_profile(profile_id, &cfg);
    let profile_runtime = crate::runtime::turn_engine::bootstrap_local_profile_runtime(
        crate::runtime::turn_engine::LocalProfileBootstrapOptions {
            config: cfg,
            profile,
            data_dir: data_dir.clone(),
            config_home: data_dir.clone(),
            no_retry: true,
            provider: Some(provider),
            tool_profile: None,
            save_episodes: false,
        },
        &data_dir,
        false,
    )
    .await
    .expect("bootstrap profile runtime");

    let mut state = AppState::without_services(&data_dir);
    state
        .profiles
        .insert(profile_id.to_string(), profile_runtime);
    let state = Arc::new(state);
    let ledger = Arc::new(UiProtocolLedger::with_config(
        crate::api::ui_protocol_ledger::LedgerConfig::ephemeral(64),
    ));
    let contracts = Arc::clone(&state.server_runtime().contracts);
    let (tx, mut rx) = mpsc::channel(32);
    let notify_ws: Arc<dyn TurnConnection> = Arc::new(WsConnection::new_with_runtime(
        tx,
        state.server_runtime().clone(),
    ));

    // Notice: spawn_global_master_continuation_drain is NOT running (exact
    // `octos chat --peers` condition).
    let peer_session = spawn_autonomous_peer_session(
        &tokio::runtime::Handle::current(),
        Arc::clone(&state),
        Arc::clone(&ledger),
        Arc::clone(&contracts),
        notify_ws,
        origin.clone(),
        profile_id.to_string(),
        slug.to_string(),
        format!("peer-{slug}"),
        brief.to_string(),
        brief_path.to_string_lossy().into_owned(),
        workspace.clone(),
        None,
    );

    // Wait for Turn 1 ("completed") to finish.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut completed_turns = 0usize;
    while completed_turns < 1 {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        let Some(WsMessage::Text(frame)) = tokio::time::timeout(rem, rx.recv())
            .await
            .expect("timed out waiting for peer turn 1")
        else {
            continue;
        };
        let v: Value = serde_json::from_str(&frame).expect("json frame");
        if v.get("method").and_then(Value::as_str)
            == Some(octos_ui_protocol::ui_protocol::methods::PEER_UPDATED)
            && v.pointer("/params/status").and_then(Value::as_str) == Some("completed")
        {
            completed_turns += 1;
        }
    }
    assert_eq!(prompts.lock().unwrap().len(), 1);

    // Now inject a follow-up repair turn via deliver_peer_send_input while peer is IDLE.
    let delivery = deliver_peer_send_input(
        state.server_runtime(),
        profile_id,
        &peers_root,
        &origin.0,
        &TurnId::new(),
        octos_agent::PeerSendInputRequest {
            slug: slug.to_string(),
            message: "Repair round 1: align P17 rotated labels".to_string(),
            occurrence_id: "call-followup-1".to_string(),
            inputs: Vec::new(),
        },
        None,
    )
    .expect("deliver_peer_send_input succeeds");
    assert_eq!(delivery, octos_agent::PeerSendInputDelivery::Queued);

    // Turn 2 must wake immediately and complete WITHOUT global drain.
    let deadline2 = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while completed_turns < 2 {
        let rem = deadline2.saturating_duration_since(tokio::time::Instant::now());
        let Some(WsMessage::Text(frame)) = tokio::time::timeout(rem, rx.recv())
            .await
            .expect("timed out waiting for autonomous peer follow-up turn 2")
        else {
            continue;
        };
        let v: Value = serde_json::from_str(&frame).expect("json frame");
        if v.get("method").and_then(Value::as_str)
            == Some(octos_ui_protocol::ui_protocol::methods::PEER_UPDATED)
            && v.pointer("/params/status").and_then(Value::as_str) == Some("completed")
        {
            completed_turns += 1;
        }
    }

    let seen = prompts.lock().unwrap().clone();
    assert_eq!(
        seen.len(),
        2,
        "autonomous peer must execute both turn 1 and follow-up turn 2"
    );
    assert!(
        seen[0].contains(brief),
        "turn 1 should receive initial brief, got: {}",
        seen[0]
    );
    assert!(
        seen[1].contains("Repair round 1: align P17 rotated labels"),
        "turn 2 should receive peer_send_input message, got: {}",
        seen[1]
    );

    // Cleanly close the peer and verify its waker is retired.
    close_authorized_peer_with_abort_timeout(
        state.server_runtime(),
        &peers_root,
        &peer_dir,
        slug,
        &origin.0,
        profile_id,
        &contracts,
        &|_| {},
        &|_| {},
        std::time::Duration::from_secs(2),
    )
    .await
    .expect("close_peer_on_server succeeds");
    assert!(!state.server_runtime().notify_autonomous_peer(&peer_session));
}

#[tokio::test(start_paused = true)]
async fn busy_writer_sends_due_ping_before_more_queued_data() {
    let (tx, rx) = mpsc::channel(2);
    tx.try_send(WsMessage::text("first")).unwrap();
    tx.try_send(WsMessage::text("second")).unwrap();
    drop(tx);
    let (_frames, frame_rx) = tokio::sync::watch::channel(None);
    let mut sent = Vec::new();
    let sink = futures::sink::unfold(&mut sent, |sent, frame| async move {
        if sent.is_empty() {
            tokio::time::sleep(ws_liveness_ping_interval()).await;
        }
        sent.push(frame);
        Ok::<_, std::convert::Infallible>(sent)
    });
    writer::run(Box::pin(sink), rx, frame_rx).await;
    assert_eq!(sent.len(), 4, "{sent:?}");
    assert_eq!(sent[0], WsMessage::text("first"));
    assert!(matches!(sent[1], WsMessage::Ping(_)));
    assert!(matches!(&sent[2], WsMessage::Text(text) if text.contains("server/heartbeat")));
    assert_eq!(sent[3], WsMessage::text("second"));
}

#[test]
fn workspace_events_keep_their_committing_store() {
    let ledger = UiProtocolLedger::with_config(LedgerConfig::ephemeral(8));
    let wire = SessionKey("fixture:api:shared".into());
    let open = |scope: &str| {
        ledger.set_session_scope(&wire, Some(scope.to_owned()));
        let bound = ledger.bound(&wire, Some(scope.to_owned()));
        let receiver = ledger.subscribe(&bound.storage_session_id(&wire));
        (bound, receiver)
    };
    let (alpha, mut first) = open("alpha");
    let (beta, second) = open("beta");
    let payload = PayloadV2::UserMessage {
        text: "alpha marker".into(),
        files: vec![],
    };
    let event = alpha
        .try_emit_envelope_v2(&wire, "thread".into(), payload, None)
        .unwrap()
        .unwrap();
    assert_eq!(first.try_recv().unwrap(), event);
    assert_eq!(alpha.snapshot_with_cursor(&wire, None).unwrap().0, [event]);
    assert!(second.is_empty());
    assert!(beta.snapshot_with_cursor(&wire, None).unwrap().0.is_empty());
}

async fn dispatch_on_connection_for_test(
    ws: &WsConnection,
    state: &Arc<AppState>,
    rx: &mut mpsc::Receiver<WsMessage>,
    method: &str,
    params: Value,
    connection_identity: Option<&AuthIdentity>,
    connection_profile_id: Option<&str>,
) -> Value {
    let ledger = Arc::new(UiProtocolLedger::with_config(
        crate::api::ui_protocol_ledger::LedgerConfig::ephemeral(64),
    ));
    let contracts = Arc::new(UiProtocolContractStores::default());
    let active_turns: SharedActiveTurns = Arc::new(TokioMutex::new(HashMap::new()));
    let connection_turns: SharedConnectionTurns = Arc::new(TokioMutex::new(HashMap::new()));
    let req = RpcRequest {
        jsonrpc: "2.0".to_string(),
        id: "req-1".to_string(),
        method: method.to_string(),
        params,
    };
    let handled = handle_raw_appui_rpc_with_identity(
        ws,
        state,
        &ledger,
        &contracts,
        &active_turns,
        &connection_turns,
        ConnectionUiFeatures::default(),
        &HeaderMap::new(),
        connection_identity,
        connection_profile_id,
        None,
        "req-1".to_string(),
        &req,
    )
    .await;
    assert!(handled, "expected method {method} to be dispatched");
    let frame = rx.recv().await.expect("expected rpc response frame");
    let text = match frame {
        WsMessage::Text(text) => text.to_string(),
        other => panic!("unexpected ws frame: {other:?}"),
    };
    serde_json::from_str(&text).expect("valid json-rpc response")
}

/// r11 F-01: same profile, same bare session id opened in two workspaces —
/// `session/append_message` must follow the binding THIS connection opened,
/// never the last-opened workspace.
#[tokio::test]
async fn append_message_lands_on_the_connections_own_workspace_binding() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir_a = tmp.path().join("ws-a");
    let dir_b = tmp.path().join("ws-b");
    std::fs::create_dir_all(&dir_a).unwrap();
    std::fs::create_dir_all(&dir_b).unwrap();
    let state = Arc::new(AppState::without_services(tmp.path()));
    let wire = SessionKey("dup-workspace-session".to_string());
    let store_for = |dir: &std::path::Path| {
        let ledger = Arc::new(UiProtocolLedger::with_config(
            crate::api::ui_protocol_ledger::LedgerConfig::ephemeral(64),
        ));
        let sessions = Arc::new(TokioMutex::new(
            octos_bus::SessionManager::open(dir).unwrap(),
        ));
        OpenedStore {
            wire_id: wire.clone(),
            profile: MAIN_PROFILE_ID.to_string(),
            reference: None,
            workspace: Some(connection::SessionWorkspaceBinding {
                root: dir.to_path_buf(),
                runtime_hint: Some(dir.to_path_buf()),
            }),
            ledger,
            sessions,
        }
    };
    let (tx_a, mut rx_a) = mpsc::channel(16);
    let ws_a = WsConnection::new_with_runtime(tx_a, state.server_runtime().clone());
    let (tx_b, mut rx_b) = mpsc::channel(16);
    let ws_b = WsConnection::new_with_runtime(tx_b, state.server_runtime().clone());
    let _reg_a = ws_a.register_live_forwarder(store_for(&dir_a));
    let _reg_b = ws_b.register_live_forwarder(store_for(&dir_b));
    // Last-opened global binding points at B — the pre-fix sink for a bare id.
    state
        .server_runtime()
        .session_workspaces
        .set_resolved(
            MAIN_PROFILE_ID,
            wire.clone(),
            dir_b.clone(),
            Some(dir_b.clone()),
            false,
        )
        .unwrap();

    // Driver-only command: call the handler directly with the same plumbing
    // the driver provides (the dispatch layer adds nothing here).
    let ledger = Arc::new(UiProtocolLedger::with_config(
        crate::api::ui_protocol_ledger::LedgerConfig::ephemeral(64),
    ));
    rpc_history_content::handle_session_append_message(
        &ws_a,
        &state,
        &ledger,
        None,
        None,
        "req-1".to_string(),
        SessionAppendMessageParams {
            session_id: wire.clone(),
            role: "user".to_string(),
            content: "marker-A".to_string(),
            media: Vec::new(),
            source: "external_record:probe".to_string(),
            client_message_id: None,
            thread_id: None,
            participant: None,
            session_ref: None,
        },
    )
    .await;
    let frame = rx_a.recv().await.expect("append response frame");
    let text = match frame {
        WsMessage::Text(text) => text.to_string(),
        other => panic!("unexpected ws frame: {other:?}"),
    };
    let append: Value = serde_json::from_str(&text).expect("valid json-rpc response");
    assert!(append.get("result").is_some(), "append from A: {append}");
    let sessions_a = ws_a
        .live_forwarder_sessions
        .lock()
        .unwrap()[&wire]
        .store
        .sessions
        .clone();
    let sessions_b = ws_b
        .live_forwarder_sessions
        .lock()
        .unwrap()[&wire]
        .store
        .sessions
        .clone();
    let list_a = sessions_a.lock().await.list_sessions();
    let list_b = sessions_b.lock().await.list_sessions();
    assert_eq!(list_a.len(), 1, "A owns the appended row: {list_a:?}");
    assert!(list_b.is_empty(), "B must not receive A's write: {list_b:?}");
    let _ = rx_b;
}


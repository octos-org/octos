#[path = "ui_protocol_test_support.rs"]
pub(crate) mod test_support;
use super::*;

async fn dispatch_raw_rpc_for_test(
    state: &Arc<AppState>,
    method: &str,
    params: Value,
    connection_identity: Option<&AuthIdentity>,
    connection_profile_id: Option<&str>,
) -> Value {
    let (tx, mut rx) = mpsc::channel(16);
    let ws = WsConnection::new(tx);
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
        &ws,
        state,
        &ledger,
        &contracts,
        &active_turns,
        &connection_turns,
        ConnectionUiFeatures::default(),
        &HeaderMap::new(),
        connection_identity,
        connection_profile_id,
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

#[tokio::test]
async fn should_reject_cross_tenant_profile_llm_list_when_bound_to_profile_a() {
    let state = Arc::new(AppState::empty_for_tests());
    let identity = AuthIdentity::User {
        id: "profile-a".to_string(),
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
    session_open_profiles().record(session.clone(), "tenant-open-prof");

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
    let ws = WsConnection::new(tx);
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

    // 2. Non-`_main` profiles with empty env_vars must still isolate from
    //    host `auth.json` and host process env (`bypass_auth_store` + `bypass_host_env`).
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

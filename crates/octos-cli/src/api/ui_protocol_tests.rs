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

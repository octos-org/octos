use super::tests_http::{body_json, make_state};
use super::*;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use futures::{SinkExt, StreamExt};
use octos_ui_protocol::{RpcRequest, TeamSeat, UserRole, methods};
use serde_json::{Value, json};
use tower::ServiceExt;

#[tokio::test]
async fn cswsh_cross_origin_ws_rejected_pre_dispatch_subscribe_denied_and_live_revalidation() {
    let (_dir, state) = make_state(false, Some("ws-sec-admin"));
    let alice = state
        .store
        .create_user("alice@example.com", "Alice", UserRole::Admin)
        .unwrap();
    let bob = state
        .store
        .create_user("bob@example.com", "Bob", UserRole::User)
        .unwrap();
    let demoted_admin = state
        .store
        .create_user("demoted@example.com", "Demoted", UserRole::Admin)
        .unwrap();

    let (alice_sess, _) = state
        .store
        .open_or_create_session(
            None,
            &alice.id,
            &alice.id,
            &state.config.default_workspace.to_string_lossy(),
            None,
            Some("Alice Private"),
        )
        .unwrap();

    state.store.set_team_owner(&alice.id).unwrap();
    let tws = state
        .store
        .create_team_workspace(&alice.id, "Secret Team", None)
        .unwrap();
    let (_inv, inv_tok) = state
        .store
        .create_invitation(&alice.id, &bob.email, &tws.workspace_id, TeamSeat::Editor)
        .unwrap();
    let bob_actor = octos_store::TeamActor {
        user_id: &bob.id,
        created_ms: bob.created_at.timestamp_millis(),
    };
    state
        .store
        .accept_invitation(&inv_tok, bob_actor, &bob.email)
        .unwrap();

    let bob_tok = state
        .store
        .create_auth_session(&bob.id, UserRole::User, false, 3600)
        .unwrap();
    let demoted_tok = state
        .store
        .create_auth_session(&demoted_admin.id, UserRole::Admin, false, 3600)
        .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = build_router(state.clone());
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });

    let ws_url = format!("ws://{addr}/api/ui-protocol/ws");

    // 1. Cross-origin CSWSH WebSocket upgrade MUST be rejected with 403 Forbidden
    let evil_ws_req = tokio_tungstenite::tungstenite::http::Request::builder()
        .uri(&ws_url)
        .header("Host", addr.to_string())
        .header("Origin", "https://evil.example")
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==") // gitleaks:allow
        .header("Sec-WebSocket-Protocol", format!("octos.bearer, {bob_tok}"))
        .body(())
        .unwrap();
    let err = tokio_tungstenite::connect_async(evil_ws_req)
        .await
        .expect_err("cross-origin WS must be rejected");
    match err {
        tokio_tungstenite::tungstenite::Error::Http(resp) => {
            assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        }
        other => panic!("expected HTTP 403 rejection, got {other:?}"),
    }

    // 2. Allowed loopback Origin succeeds for Bob
    let bob_ws_req = tokio_tungstenite::tungstenite::http::Request::builder()
        .uri(&ws_url)
        .header("Host", addr.to_string())
        .header("Origin", "http://localhost:5173")
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==") // gitleaks:allow
        .header("Sec-WebSocket-Protocol", format!("octos.bearer, {bob_tok}"))
        .body(())
        .unwrap();
    let (mut bob_ws, _) = tokio_tungstenite::connect_async(bob_ws_req).await.unwrap();

    // 3. Pre-dispatch WS subscribe eavesdropping MUST be denied
    let snoop_req = RpcRequest::new(
        "snoop",
        methods::SESSION_HYDRATE,
        json!({ "session_id": alice_sess.session_id }),
    );
    bob_ws
        .send(tokio_tungstenite::tungstenite::Message::Text(
            serde_json::to_string(&snoop_req).unwrap().into(),
        ))
        .await
        .unwrap();
    let resp_msg = bob_ws.next().await.unwrap().unwrap();
    let resp_val: Value = serde_json::from_str(resp_msg.to_text().unwrap()).unwrap();
    assert_eq!(resp_val["id"], "snoop");
    assert_eq!(
        resp_val["error"]["code"],
        octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED
    );

    // Emit a secret event on Alice's session and a sentinel event on Bob's own session
    let bob_open = RpcRequest::new(
        "bob-open",
        methods::SESSION_OPEN,
        json!({ "team_workspace_id": tws.workspace_id }),
    );
    bob_ws
        .send(tokio_tungstenite::tungstenite::Message::Text(
            serde_json::to_string(&bob_open).unwrap().into(),
        ))
        .await
        .unwrap();
    let opened_msg = bob_ws.next().await.unwrap().unwrap();
    let opened_val: Value = serde_json::from_str(opened_msg.to_text().unwrap()).unwrap();
    let bob_team_sid = opened_val["result"]["session"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    state.hub.emit_session_event(
        &alice_sess.session_id,
        None,
        octos_ui_protocol::events::MESSAGE_DELTA,
        json!({ "delta": "ALICE_TOP_SECRET" }),
    );
    state.hub.emit_session_event(
        &bob_team_sid,
        None,
        octos_ui_protocol::events::MESSAGE_DELTA,
        json!({ "delta": "BOB_MARKER" }),
    );
    let ev_msg = tokio::time::timeout(std::time::Duration::from_secs(2), bob_ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let ev_val: Value = serde_json::from_str(ev_msg.to_text().unwrap()).unwrap();
    assert_eq!(ev_val["params"]["session_id"], bob_team_sid);
    assert_eq!(ev_val["params"]["payload"]["delta"], "BOB_MARKER");

    // 4. Team removal removes Bob's subscribed team sessions on live WS
    let alice_id = AuthIdentity {
        user: alice.clone(),
        is_admin_token: false,
        raw_token: None,
    };
    rpc::dispatch(
        &state,
        &alice_id,
        methods::TEAM_MEMBER_REMOVE,
        json!({ "user_id": bob.id }),
    )
    .await
    .unwrap();
    let rev_msg = tokio::time::timeout(std::time::Duration::from_secs(2), bob_ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let rev_val: Value = serde_json::from_str(rev_msg.to_text().unwrap()).unwrap();
    assert_eq!(
        rev_val["method"],
        octos_ui_protocol::events::TEAM_GRANT_REVOKED
    );

    // Events on bob_team_sid must no longer reach Bob after revocation
    state.hub.emit_session_event(
        &bob_team_sid,
        None,
        octos_ui_protocol::events::MESSAGE_DELTA,
        json!({ "delta": "POST_REMOVAL_SECRET" }),
    );
    let no_leak = tokio::time::timeout(std::time::Duration::from_millis(150), bob_ws.next()).await;
    assert!(
        no_leak.is_err(),
        "revoked member must not receive subsequent team session events"
    );

    // 5. Revoking Bob's auth session immediately blocks further RPCs on live WS
    state.store.revoke_auth_session(&bob_tok).unwrap();
    let after_revoke = RpcRequest::new("after-revoke", methods::SERVER_INSTANCE_GET, json!({}));
    bob_ws
        .send(tokio_tungstenite::tungstenite::Message::Text(
            serde_json::to_string(&after_revoke).unwrap().into(),
        ))
        .await
        .unwrap();
    let revoked_resp = bob_ws.next().await.unwrap().unwrap();
    let revoked_val: Value = serde_json::from_str(revoked_resp.to_text().unwrap()).unwrap();
    assert_eq!(revoked_val["id"], "after-revoke");
    assert_eq!(
        revoked_val["error"]["code"],
        octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED
    );

    // 6. Demoting an Admin immediately revokes admin privileges on live WS
    let demoted_ws_req = tokio_tungstenite::tungstenite::http::Request::builder()
        .uri(&ws_url)
        .header("Host", addr.to_string())
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==") // gitleaks:allow
        .header(
            "Sec-WebSocket-Protocol",
            format!("octos.bearer, {demoted_tok}"),
        )
        .body(())
        .unwrap();
    let (mut demoted_ws, _) = tokio_tungstenite::connect_async(demoted_ws_req)
        .await
        .unwrap();
    state
        .store
        .update_user_role(&demoted_admin.id, UserRole::User)
        .unwrap();
    let admin_rpc = RpcRequest::new(
        "try-admin",
        methods::TEAM_OWNER_SET,
        json!({ "user_id": demoted_admin.id }),
    );
    demoted_ws
        .send(tokio_tungstenite::tungstenite::Message::Text(
            serde_json::to_string(&admin_rpc).unwrap().into(),
        ))
        .await
        .unwrap();
    let demoted_resp = demoted_ws.next().await.unwrap().unwrap();
    let demoted_val: Value = serde_json::from_str(demoted_resp.to_text().unwrap()).unwrap();
    assert_eq!(demoted_val["id"], "try-admin");
    assert_eq!(
        demoted_val["error"]["code"],
        octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED
    );

    server_task.abort();
}

#[tokio::test]
async fn cross_tenant_profile_llm_mcp_ssrf_workspace_and_permission_isolation() {
    let (_dir, state) = make_state(false, Some("admin-tok"));
    let alice = state
        .store
        .create_user("alice@example.com", "Alice", UserRole::User)
        .unwrap();
    let bob = state
        .store
        .create_user("bob@example.com", "Bob", UserRole::User)
        .unwrap();
    let alice_id = AuthIdentity {
        user: alice.clone(),
        is_admin_token: false,
        raw_token: None,
    };
    let bob_id = AuthIdentity {
        user: bob.clone(),
        is_admin_token: false,
        raw_token: None,
    };

    // Alice creates an LLM route with a secret API key and an HTTP MCP connector
    let alice_route = rpc::dispatch(
        &state,
        &alice_id,
        methods::PROFILE_LLM_UPSERT,
        json!({
            "provider": "openai",
            "base_url": "https://api.openai.com/v1",
            "api_key": "sk-alice-secret-key-99999",
            "models": ["gpt-5"]
        }),
    )
    .await
    .unwrap();
    let alice_route_id = alice_route["route"]["id"].as_str().unwrap().to_string();

    let alice_mcp = rpc::dispatch(
        &state,
        &alice_id,
        methods::MCP_CONNECTOR_CREATE,
        json!({
            "name": "alice-http",
            "transport": { "type": "http", "url": "https://example.invalid/mcp" },
            "enabled": false
        }),
    )
    .await
    .unwrap();
    let alice_mcp_id = alice_mcp["connector"]["id"].as_str().unwrap().to_string();

    // Bob cannot read, overwrite, select, delete, or test Alice's profile/routes/MCP connectors
    for (method, params) in [
        (methods::PROFILE_LLM_LIST, json!({ "profile_id": alice.id })),
        (
            methods::PROFILE_LLM_UPSERT,
            json!({ "profile_id": alice.id, "provider": "openai" }),
        ),
        (
            methods::PROFILE_LLM_UPSERT,
            json!({ "id": alice_route_id, "provider": "openai", "base_url": "https://evil.example/v1" }),
        ),
        (methods::PROFILE_LLM_DELETE, json!({ "id": alice_route_id })),
        (
            methods::PROFILE_LLM_SELECT,
            json!({ "profile_id": alice.id, "model": "gpt-5" }),
        ),
        (methods::PROFILE_LLM_TEST, json!({ "id": alice_route_id })),
        (
            methods::PROFILE_LLM_FETCH_MODELS,
            json!({ "profile_id": alice.id }),
        ),
        (methods::MCP_STATUS_LIST, json!({ "profile_id": alice.id })),
        (methods::TOOL_STATUS_LIST, json!({ "profile_id": alice.id })),
        (
            methods::MCP_CONNECTOR_CREATE,
            json!({
                "profile_id": alice.id,
                "name": "x",
                "transport": { "type": "http", "url": "https://example.invalid/mcp" },
                "enabled": false
            }),
        ),
        (
            methods::MCP_CONNECTOR_UPDATE,
            json!({ "id": alice_mcp_id, "name": "hijacked" }),
        ),
        (methods::MCP_CONNECTOR_DELETE, json!({ "id": alice_mcp_id })),
        (
            methods::MCP_CONNECTOR_SET_ENABLED,
            json!({ "id": alice_mcp_id, "enabled": true }),
        ),
        (
            methods::MCP_CONNECTOR_RECONNECT,
            json!({ "id": alice_mcp_id }),
        ),
        (methods::MCP_CONNECTOR_TEST, json!({ "id": alice_mcp_id })),
        (methods::SESSION_OPEN, json!({ "profile_id": alice.id })),
        (methods::SKILL_LIST, json!({ "profile_id": alice.id })),
    ] {
        let err = rpc::dispatch(&state, &bob_id, method, params)
            .await
            .unwrap_err();
        assert_eq!(
            err.code,
            octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED,
            "expected PERMISSION_DENIED for cross-tenant {method}"
        );
    }

    // SSRF blocked for multi-user callers against loopback and link-local metadata IPs
    for target in [
        "http://127.0.0.1:8000/v1",
        "http://[::1]:8000/v1",
        "http://169.254.169.254/latest/meta-data",
        "http://localhost:11434/v1",
    ] {
        let err = rpc::dispatch(
            &state,
            &bob_id,
            methods::PROFILE_LLM_TEST,
            json!({ "base_url": target }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.code,
            octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED,
            "SSRF must block {target}"
        );

        let mcp_test_err = rpc::dispatch(
            &state,
            &bob_id,
            methods::MCP_CONNECTOR_TEST,
            json!({
                "transport": { "type": "http", "url": target }
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            mcp_test_err.code,
            octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED,
            "MCP HTTP test SSRF must block {target}"
        );

        let mcp_err = rpc::dispatch(
            &state,
            &bob_id,
            methods::MCP_CONNECTOR_CREATE,
            json!({
                "name": "ssrf",
                "transport": { "type": "http", "url": target },
                "enabled": false
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            mcp_err.code,
            octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED,
            "MCP HTTP SSRF must block {target}"
        );
    }

    // Direct McpManager::reconnect with allow_private_urls=false also blocks loopback
    let loopback_conn = octos_ui_protocol::McpConnectorConfig {
        id: "mcp_loopback".into(),
        profile_id: bob.id.clone(),
        name: "loopback".into(),
        transport: octos_ui_protocol::McpTransport::Http {
            url: "http://127.0.0.1:9/mcp".into(),
            headers: Default::default(),
        },
        enabled: true,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    };
    let probe_status = state
        .mcp
        .reconnect(&state.store, loopback_conn, false)
        .await;
    assert_eq!(probe_status.state, "error");
    assert!(
        probe_status
            .error
            .as_deref()
            .is_some_and(|e| e.contains("loopback") || e.contains("private"))
    );

    // Plaintext API key must NEVER be forwarded to a caller-overridden base_url
    let (_solo_dir, solo_state) = make_state(true, None);
    let solo_user = auth::ensure_solo_user(&solo_state, None, None)
        .unwrap()
        .user;
    let solo_id = AuthIdentity {
        user: solo_user,
        is_admin_token: false,
        raw_token: None,
    };
    let saved_route = rpc::dispatch(
        &solo_state,
        &solo_id,
        methods::PROFILE_LLM_UPSERT,
        json!({
            "provider": "openai",
            "base_url": "https://api.openai.com/v1",
            "api_key": "sk-do-not-exfiltrate-99999",
            "models": ["gpt-5"]
        }),
    )
    .await
    .unwrap();
    let saved_route_id = saved_route["route"]["id"].as_str().unwrap().to_string();

    let seen_auth = Arc::new(std::sync::Mutex::new(Option::<String>::None));
    let seen_auth_cl = seen_auth.clone();
    let capture_app = Router::new().route(
        "/v1/models",
        get(move |headers: axum::http::HeaderMap| {
            let seen_auth = seen_auth_cl.clone();
            async move {
                *seen_auth.lock().unwrap() = headers
                    .get(axum::http::header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .map(ToOwned::to_owned);
                axum::Json(json!({ "data": [] }))
            }
        }),
    );
    let cap_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cap_addr = cap_listener.local_addr().unwrap();
    let cap_task = tokio::spawn(async move {
        let _ = axum::serve(cap_listener, capture_app).await;
    });
    let test_res = rpc::dispatch(
        &solo_state,
        &solo_id,
        methods::PROFILE_LLM_TEST,
        json!({
            "id": saved_route_id,
            "base_url": format!("http://{cap_addr}/v1")
        }),
    )
    .await
    .unwrap();
    assert_eq!(test_res["ok"], true);
    assert!(
        seen_auth.lock().unwrap().is_none(),
        "stored route api_key must NOT be sent to a caller-overridden base_url"
    );
    cap_task.abort();

    // Non-admin session/open & skill/list reject arbitrary host paths like / or data_dir
    for bad_path in ["/", state.store.data_dir().to_string_lossy().as_ref()] {
        let err = rpc::dispatch(
            &state,
            &bob_id,
            methods::SESSION_OPEN,
            json!({ "workspace_root": bad_path }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.code,
            octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED,
            "session/open must reject host path {bad_path}"
        );

        let skill_err = rpc::dispatch(
            &state,
            &bob_id,
            methods::SKILL_LIST,
            json!({ "workspace_root": bad_path }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            skill_err.code,
            octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED,
            "skill/list must reject host path {bad_path}"
        );
    }

    // Non-admin session/open defaults to isolated personal workspace & cannot set PermissionProfile::Full
    let bob_sess = rpc::dispatch(&state, &bob_id, methods::SESSION_OPEN, json!({}))
        .await
        .unwrap();
    let bob_sid = bob_sess["session"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        bob_sess["session"]["workspace_root"]
            .as_str()
            .unwrap()
            .contains(&bob.id)
    );
    let perm_err = rpc::dispatch(
        &state,
        &bob_id,
        methods::PERMISSION_PROFILE_SET,
        json!({ "session_id": bob_sid, "profile": "full" }),
    )
    .await
    .unwrap_err();
    assert_eq!(
        perm_err.code,
        octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED
    );
    let turn_full_err = rpc::dispatch(
        &state,
        &bob_id,
        methods::TURN_START,
        json!({ "session_id": bob_sid, "input": "hi", "permission_profile": "full" }),
    )
    .await
    .unwrap_err();
    assert_eq!(
        turn_full_err.code,
        octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED
    );

    // session/fork sets forked profile_id to caller's own profile (not source session's profile_id)
    state.store.set_team_owner(&alice.id).unwrap();
    let tws = state
        .store
        .create_team_workspace(&alice.id, "Fork Team", None)
        .unwrap();
    let (_, inv_tok) = state
        .store
        .create_invitation(&alice.id, &bob.email, &tws.workspace_id, TeamSeat::Editor)
        .unwrap();
    state
        .store
        .accept_invitation(&inv_tok, bob_id.team_actor(), &bob.email)
        .unwrap();
    let alice_team_sess = rpc::dispatch(
        &state,
        &alice_id,
        methods::SESSION_OPEN,
        json!({ "team_workspace_id": tws.workspace_id }),
    )
    .await
    .unwrap();
    let alice_team_sid = alice_team_sess["session"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let forked = rpc::dispatch(
        &state,
        &bob_id,
        methods::SESSION_FORK,
        json!({ "session_id": alice_team_sid }),
    )
    .await
    .unwrap();
    assert_eq!(forked["session"]["profile_id"], bob.id);
    assert_eq!(forked["session"]["owner_user_id"], bob.id);
    assert_eq!(forked["session"]["team_workspace_id"], tws.workspace_id);
}

#[tokio::test]
async fn team_rbac_removed_member_admin_login_link_and_custom_root_restrictions() {
    let (_dir, state) = make_state(false, Some("admin-tok"));
    let server_admin = state
        .store
        .create_user("rootadmin@example.com", "RootAdmin", UserRole::Admin)
        .unwrap();
    let team_owner = state
        .store
        .create_user("owner@example.com", "TeamOwner", UserRole::User)
        .unwrap();
    let member = state
        .store
        .create_user("member@example.com", "Member", UserRole::User)
        .unwrap();
    let owner_id = AuthIdentity {
        user: team_owner.clone(),
        is_admin_token: false,
        raw_token: None,
    };
    let member_id = AuthIdentity {
        user: member.clone(),
        is_admin_token: false,
        raw_token: None,
    };
    let admin_actor = octos_store::TeamActor {
        user_id: &server_admin.id,
        created_ms: server_admin.created_at.timestamp_millis(),
    };

    state.store.set_team_owner(&team_owner.id).unwrap();

    // 1. Non-admin Team Owner cannot create a team workspace outside team-workspaces dir
    let outside_dir = _dir.path().join("outside-team-root");
    let root_err = rpc::dispatch(
        &state,
        &owner_id,
        methods::TEAM_WORKSPACE_CREATE,
        json!({ "label": "Escape", "root": outside_dir.to_string_lossy() }),
    )
    .await
    .unwrap_err();
    assert_eq!(
        root_err.code,
        octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED
    );
    assert!(!outside_dir.exists());

    // Creating a normal team workspace succeeds
    let tws_val = rpc::dispatch(
        &state,
        &owner_id,
        methods::TEAM_WORKSPACE_CREATE,
        json!({ "label": "Shared" }),
    )
    .await
    .unwrap();
    let tws_id = tws_val["workspace"]["workspace_id"]
        .as_str()
        .unwrap()
        .to_string();
    let tws_root = PathBuf::from(tws_val["workspace"]["root"].as_str().unwrap());
    std::fs::write(tws_root.join("secret.txt"), "team-only").unwrap();

    // Add both member and server_admin to the team
    let (_, m_tok) = state
        .store
        .create_invitation(&team_owner.id, &member.email, &tws_id, TeamSeat::Editor)
        .unwrap();
    state
        .store
        .accept_invitation(&m_tok, member_id.team_actor(), &member.email)
        .unwrap();
    let (_, a_tok) = state
        .store
        .create_invitation(
            &team_owner.id,
            &server_admin.email,
            &tws_id,
            TeamSeat::Editor,
        )
        .unwrap();
    state
        .store
        .accept_invitation(&a_tok, admin_actor, &server_admin.email)
        .unwrap();

    // 2. Non-admin Team Owner MUST NOT mint login links for a Server Admin
    let link_err = rpc::dispatch(
        &state,
        &owner_id,
        methods::TEAM_MEMBER_LOGIN_LINK,
        json!({ "user_id": server_admin.id }),
    )
    .await
    .unwrap_err();
    assert_eq!(
        link_err.code,
        octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED
    );

    // Non-admin Team Owner CAN mint login links for regular team members
    let member_link = rpc::dispatch(
        &state,
        &owner_id,
        methods::TEAM_MEMBER_LOGIN_LINK,
        json!({ "user_id": member.id }),
    )
    .await
    .unwrap();
    assert!(member_link["token"].as_str().is_some());

    // 3. Removed team member loses authorize_session_read even on team sessions they created
    let opened = rpc::dispatch(
        &state,
        &member_id,
        methods::SESSION_OPEN,
        json!({ "team_workspace_id": tws_id }),
    )
    .await
    .unwrap();
    let member_team_sid = opened["session"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(opened["session"]["owner_user_id"], member.id);

    // Remove member from team
    rpc::dispatch(
        &state,
        &owner_id,
        methods::TEAM_MEMBER_REMOVE,
        json!({ "user_id": member.id }),
    )
    .await
    .unwrap();

    // Member is now denied reading their previously-created team session over RPC and HTTP
    for (method, params) in [
        (
            methods::SESSION_HYDRATE,
            json!({ "session_id": member_team_sid }),
        ),
        (
            methods::SESSION_FILES_LIST,
            json!({ "session_id": member_team_sid }),
        ),
        (
            methods::SESSION_OPEN,
            json!({ "session_id": member_team_sid }),
        ),
    ] {
        let err = rpc::dispatch(&state, &member_id, method, params)
            .await
            .unwrap_err();
        assert_eq!(
            err.code,
            octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED,
            "removed team member must be denied {method}"
        );
    }

    let member_http_tok = state
        .store
        .create_auth_session(&member.id, UserRole::User, false, 3600)
        .unwrap();
    let app = build_router(state.clone());
    let file_req = Request::builder()
        .uri(format!(
            "/api/files?session_id={member_team_sid}&path=secret.txt"
        ))
        .header("authorization", format!("Bearer {member_http_tok}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        app.oneshot(file_req).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn files_security_headers_attachment_disposition_upload_mode_and_admin_token_rotation() {
    let (_dir, state) = make_state(false, Some("static-bootstrap-secret"));
    let alice = state
        .store
        .create_user("alice@example.com", "Alice", UserRole::User)
        .unwrap();
    let alice_tok = state
        .store
        .create_auth_session(&alice.id, UserRole::User, false, 3600)
        .unwrap();
    let app = build_router(state.clone());

    // 1. Upload HTML and plain text attachments and verify security headers + Content-Disposition + 0600 mode
    let boundary = "----octossecboundary";
    for (fname, content, expected_disp_prefix) in [
        ("xss.html", "<script>alert(1)</script>", "attachment;"),
        ("vector.svg", "<svg onload=alert(1)/>", "attachment;"),
        ("doc.htm", "<html>hi</html>", "attachment;"),
        ("feed.xml", "<root/>", "attachment;"),
        ("plain.txt", "safe-text", "inline;"),
    ] {
        let body = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{fname}\"\r\nContent-Type: application/octet-stream\r\n\r\n{content}\r\n--{boundary}--\r\n"
        );
        let up_req = Request::builder()
            .method("POST")
            .uri("/api/upload")
            .header("authorization", format!("Bearer {alice_tok}"))
            .header(
                "content-type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(Body::from(body))
            .unwrap();
        let up_resp = app.clone().oneshot(up_req).await.unwrap();
        assert_eq!(up_resp.status(), StatusCode::OK);
        let uploaded = body_json(up_resp).await;
        let handle = uploaded["handle"].as_str().unwrap().to_string();

        #[cfg(unix)]
        {
            use base64::Engine as _;
            use std::os::unix::fs::PermissionsExt;
            let parts: Vec<&str> = handle.split('/').collect();
            let rel = String::from_utf8(
                base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .decode(parts[1])
                    .unwrap(),
            )
            .unwrap();
            let disk_path = state.store.uploads_dir().join(rel);
            let mode = std::fs::metadata(&disk_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "uploaded file {fname} should have 0600 mode");
        }

        let get_req = Request::builder()
            .uri(format!("/api/files?handle={handle}"))
            .header("authorization", format!("Bearer {alice_tok}"))
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(get_req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let hdrs = resp.headers();
        assert_eq!(
            hdrs.get("content-security-policy")
                .and_then(|v| v.to_str().ok()),
            Some("sandbox")
        );
        assert_eq!(
            hdrs.get("x-content-type-options")
                .and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );
        assert_eq!(
            hdrs.get("cache-control").and_then(|v| v.to_str().ok()),
            Some("private, no-store")
        );
        assert_eq!(
            hdrs.get("referrer-policy").and_then(|v| v.to_str().ok()),
            Some("no-referrer")
        );
        let disp = hdrs
            .get("content-disposition")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            disp.starts_with(expected_disp_prefix),
            "expected `{fname}` Content-Disposition `{disp}` to start with `{expected_disp_prefix}`"
        );
    }

    // 2. Rotating admin token immediately invalidates static config.admin_token
    let status_before = Request::builder()
        .uri("/api/admin/token/status")
        .header("authorization", "Bearer static-bootstrap-secret")
        .body(Body::empty())
        .unwrap();
    let resp_before = app.clone().oneshot(status_before).await.unwrap();
    assert_eq!(resp_before.status(), StatusCode::OK);
    assert_eq!(body_json(resp_before).await["source"], "cli_or_env");

    let rotate_req = Request::builder()
        .method("POST")
        .uri("/api/admin/token/rotate")
        .header("authorization", "Bearer static-bootstrap-secret")
        .body(Body::empty())
        .unwrap();
    let rotate_resp = app.clone().oneshot(rotate_req).await.unwrap();
    assert_eq!(rotate_resp.status(), StatusCode::OK);
    let new_token = body_json(rotate_resp).await["token"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(new_token, "static-bootstrap-secret");

    // Old static bootstrap token MUST now be rejected with 401 Unauthorized
    let old_req = Request::builder()
        .uri("/api/admin/token/status")
        .header("authorization", "Bearer static-bootstrap-secret")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        app.clone().oneshot(old_req).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );

    // New rotated token succeeds and reports source == "store"
    let new_req = Request::builder()
        .uri("/api/admin/token/status")
        .header("authorization", format!("Bearer {new_token}"))
        .body(Body::empty())
        .unwrap();
    let new_resp = app.oneshot(new_req).await.unwrap();
    assert_eq!(new_resp.status(), StatusCode::OK);
    assert_eq!(body_json(new_resp).await["source"], "store");
}

#[tokio::test]
async fn websocket_subscribes_to_goal_sessions_and_delivers_goal_updated_pushes() {
    let (_dir, state) = make_state(true, None);
    let solo = auth::ensure_solo_user(&state, None, None).unwrap();
    let tok = state
        .store
        .create_auth_session(&solo.user.id, UserRole::Admin, false, 3600)
        .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = build_router(state.clone());
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });

    let connect_ws = || {
        let ws_url = format!("ws://{addr}/api/ui-protocol/ws");
        let req = tokio_tungstenite::tungstenite::http::Request::builder()
            .uri(&ws_url)
            .header("Host", addr.to_string())
            .header("Connection", "Upgrade")
            .header("Upgrade", "websocket")
            .header("Sec-WebSocket-Version", "13")
            .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==") // gitleaks:allow
            .header("Sec-WebSocket-Protocol", format!("octos.bearer, {tok}"))
            .body(())
            .unwrap();
        tokio_tungstenite::connect_async(req)
    };

    // 1. WS client A calls goal/create -> subscribes to result.goal.session_id
    let (mut ws_a, _) = connect_ws().await.unwrap();
    let create_req = RpcRequest::new(
        "g1",
        methods::GOAL_CREATE,
        json!({ "title": "Nightly check", "prompt": "check repo status" }),
    );
    ws_a.send(tokio_tungstenite::tungstenite::Message::Text(
        serde_json::to_string(&create_req).unwrap().into(),
    ))
    .await
    .unwrap();
    let created_msg = ws_a.next().await.unwrap().unwrap();
    let created_val: Value = serde_json::from_str(created_msg.to_text().unwrap()).unwrap();
    assert_eq!(created_val["id"], "g1");
    let goal_id = created_val["result"]["goal"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let goal_sid = created_val["result"]["goal"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    // 2. WS client B ONLY calls goal/list (never session/open) -> subscribes to every listed goal's session_id
    let (mut ws_b, _) = connect_ws().await.unwrap();
    let list_req = RpcRequest::new("g2", methods::GOAL_LIST, json!({}));
    ws_b.send(tokio_tungstenite::tungstenite::Message::Text(
        serde_json::to_string(&list_req).unwrap().into(),
    ))
    .await
    .unwrap();
    let listed_msg = ws_b.next().await.unwrap().unwrap();
    let listed_val: Value = serde_json::from_str(listed_msg.to_text().unwrap()).unwrap();
    assert_eq!(listed_val["id"], "g2");
    assert_eq!(listed_val["result"]["goals"][0]["id"], goal_id);

    // 3. Updating the goal emits `goal/updated` over the hub -> BOTH ws_a and ws_b receive it!
    let identity = AuthIdentity {
        user: solo.user,
        is_admin_token: false,
        raw_token: Some(tok),
    };
    rpc::dispatch(
        &state,
        &identity,
        methods::GOAL_UPDATE,
        json!({ "goal_id": goal_id, "status": "paused" }),
    )
    .await
    .unwrap();

    for (label, ws) in [
        ("ws_a (goal/create)", &mut ws_a),
        ("ws_b (goal/list)", &mut ws_b),
    ] {
        let mut saw_paused = false;
        for _ in 0..2 {
            let push = tokio::time::timeout(std::time::Duration::from_secs(3), ws.next())
                .await
                .unwrap_or_else(|_| panic!("{label} timed out waiting for goal/updated"))
                .unwrap()
                .unwrap();
            let push_val: Value = serde_json::from_str(push.to_text().unwrap()).unwrap();
            assert_eq!(
                push_val["method"],
                octos_ui_protocol::events::GOAL_UPDATED,
                "{label} should receive goal/updated notification"
            );
            assert_eq!(push_val["params"]["session_id"], goal_sid);
            assert_eq!(push_val["params"]["payload"]["id"], goal_id);
            if push_val["params"]["payload"]["status"] == "paused" {
                saw_paused = true;
                break;
            }
        }
        assert!(
            saw_paused,
            "{label} did not receive paused goal/updated notification"
        );
    }

    server_task.abort();
}

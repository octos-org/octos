use super::*;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use futures::{SinkExt, StreamExt};
use octos_ui_protocol::{RpcRequest, TeamSeat, UserRole, methods};
use serde_json::{Value, json};
use tower::ServiceExt;

pub(super) fn make_state(
    solo: bool,
    admin_token: Option<&str>,
) -> (tempfile::TempDir, Arc<AppState>) {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    let store = Arc::new(Store::open(dir.path()).unwrap());
    let mut cfg = ServerConfig::new("127.0.0.1:0".parse().unwrap(), solo, ws);
    cfg.admin_token = admin_token.map(ToOwned::to_owned);
    cfg.allow_missing_connect_info_for_tests = true;
    let state = AppState::new(cfg, store, Arc::new(backend::StubTurnBackend::new()));
    (dir, state)
}

pub(super) async fn body_json(resp: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn solo_mode_enforces_no_proxy_headers_and_logs_in() {
    let (_dir, state) = make_state(true, None);
    let app = build_router(state);

    // Proxy header must be rejected even in solo mode (fail-closed)
    let req = Request::builder()
        .method("POST")
        .uri("/api/auth/solo")
        .header("x-forwarded-for", "203.0.113.1")
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // Direct local solo create succeeds and returns token
    let req = Request::builder()
        .method("POST")
        .uri("/api/auth/solo/create")
        .header("content-type", "application/json")
        .body(Body::from(json!({ "name": "Shu" }).to_string()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let val = body_json(resp).await;
    let token = val["token"].as_str().unwrap().to_string();

    // Token works on /api/auth/me
    let req = Request::builder()
        .uri("/api/auth/me")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let me = body_json(resp).await;
    assert_eq!(me["user_id"], "local");
}

#[tokio::test]
async fn multi_user_login_link_and_invite_flow() {
    let (_dir, state) = make_state(false, Some("admin-secret-123"));
    let app = build_router(state.clone());

    // Solo endpoint must be forbidden in multi-user mode
    let req = Request::builder()
        .method("POST")
        .uri("/api/auth/solo")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        app.clone().oneshot(req).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );

    // Admin creates Alice and mints a one-time login link
    let req = Request::builder()
        .method("POST")
        .uri("/api/admin/users")
        .header("authorization", "Bearer admin-secret-123")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({ "email": "alice@example.com", "name": "Alice" }).to_string(),
        ))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let alice_id = body_json(resp).await["id"].as_str().unwrap().to_string();

    let req = Request::builder()
        .method("POST")
        .uri("/api/admin/users/login-link")
        .header("authorization", "Bearer admin-secret-123")
        .header("content-type", "application/json")
        .body(Body::from(json!({ "user_id": alice_id }).to_string()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let link_token = body_json(resp).await["token"].as_str().unwrap().to_string();

    // Alice consumes the login link
    let req = Request::builder()
        .method("POST")
        .uri("/api/auth/link")
        .header("content-type", "application/json")
        .body(Body::from(json!({ "token": link_token }).to_string()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let v1 = body_json(resp).await;
    assert_eq!(v1["ok"], true);
    let alice_session = v1["token"].as_str().unwrap().to_string();

    // Reusing the one-time link fails
    let req = Request::builder()
        .method("POST")
        .uri("/api/auth/link")
        .header("content-type", "application/json")
        .body(Body::from(json!({ "token": link_token }).to_string()))
        .unwrap();
    let v2 = body_json(app.clone().oneshot(req).await.unwrap()).await;
    assert_eq!(v2["ok"], false);

    // Designate Alice as team owner, create workspace, invite Bob (who has no account yet)
    state.store.set_team_owner(&alice_id).unwrap();
    let ws = state
        .store
        .create_team_workspace(&alice_id, "Shared Team", None)
        .unwrap();
    let (_inv, inv_tok) = state
        .store
        .create_invitation(
            &alice_id,
            "bob@example.com",
            &ws.workspace_id,
            TeamSeat::Reviewer,
        )
        .unwrap();

    // Bob signs up and joins directly via POST /api/auth/invite
    let req = Request::builder()
        .method("POST")
        .uri("/api/auth/invite")
        .header("content-type", "application/json")
        .body(Body::from(json!({ "token": inv_tok }).to_string()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let bob_login = body_json(resp).await;
    assert_eq!(bob_login["ok"], true);
    let bob_token = bob_login["token"].as_str().unwrap().to_string();
    assert!(!alice_session.is_empty());

    // Bob opens a session in the team workspace (read ok) but cannot start a turn (reviewer seat)
    let bob_id = auth::resolve_identity(&state, &bob_token).unwrap().unwrap();
    let opened = rpc::dispatch(
        &state,
        &bob_id,
        methods::SESSION_OPEN,
        json!({ "team_workspace_id": ws.workspace_id }),
    )
    .await
    .unwrap();
    let sid = opened["session"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let err = rpc::dispatch(
        &state,
        &bob_id,
        methods::TURN_START,
        json!({ "session_id": sid, "input": "hello" }),
    )
    .await
    .unwrap_err();
    assert_eq!(
        err.code,
        octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED
    );
}

#[tokio::test]
async fn websocket_jsonrpc_streaming_turn_and_preview_sign() {
    let (_dir, state) = make_state(false, Some("ws-admin-tok"));
    let admin = state
        .store
        .create_user("owner@example.com", "Owner", UserRole::Admin)
        .unwrap();
    state.store.set_team_owner(&admin.id).unwrap();
    let tws = state
        .store
        .create_team_workspace(&admin.id, "Docs", None)
        .unwrap();
    std::fs::write(PathBuf::from(&tws.root).join("readme.txt"), "hello team").unwrap();

    let admin_sess = state
        .store
        .create_auth_session(&admin.id, UserRole::Admin, false, 3600)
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
    let req = tokio_tungstenite::tungstenite::http::Request::builder()
        .uri(&ws_url)
        .header("Host", addr.to_string())
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==") // gitleaks:allow
        .header(
            "Sec-WebSocket-Protocol",
            format!("octos.bearer, {admin_sess}"),
        )
        .body(())
        .unwrap();

    let (mut ws_stream, _) = tokio_tungstenite::connect_async(req).await.unwrap();

    // 1. Capabilities check
    let cap_req = RpcRequest::new("1", methods::CONFIG_CAPABILITIES_LIST, json!({}));
    ws_stream
        .send(tokio_tungstenite::tungstenite::Message::Text(
            serde_json::to_string(&cap_req).unwrap().into(),
        ))
        .await
        .unwrap();
    let msg = ws_stream.next().await.unwrap().unwrap();
    let val: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
    assert_eq!(val["id"], "1");
    assert_eq!(
        val["result"]["capabilities"]["protocol"],
        octos_ui_protocol::UI_PROTOCOL_V2
    );
    assert_eq!(
        val["result"]["capabilities"]["schema_version"],
        octos_ui_protocol::UI_PROTOCOL_V2_SCHEMA_VERSION
    );
    assert_eq!(
        val["result"]["capabilities"]["version"]["protocol"],
        octos_ui_protocol::UI_PROTOCOL_V2
    );
    assert_eq!(
        val["result"]["capabilities"]["version"]["schema_version"],
        octos_ui_protocol::UI_PROTOCOL_V2_SCHEMA_VERSION
    );
    assert_eq!(
        val["result"]["capabilities"]["version"]["jsonrpc"],
        octos_ui_protocol::JSON_RPC_VERSION
    );
    assert_eq!(
        val["result"]["capabilities"]["capabilities_schema_version"],
        octos_ui_protocol::UI_PROTOCOL_CAPABILITIES_SCHEMA_VERSION
    );

    let inst_req = RpcRequest::new("1b", methods::SERVER_INSTANCE_GET, json!({}));
    ws_stream
        .send(tokio_tungstenite::tungstenite::Message::Text(
            serde_json::to_string(&inst_req).unwrap().into(),
        ))
        .await
        .unwrap();
    let msg = ws_stream.next().await.unwrap().unwrap();
    let inst_val: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
    assert_eq!(inst_val["id"], "1b");
    assert_eq!(
        inst_val["result"]["protocol"],
        octos_ui_protocol::UI_PROTOCOL_V2
    );

    // 2. Open session & run streaming turn
    let open_req = RpcRequest::new("2", methods::SESSION_OPEN, json!({}));
    ws_stream
        .send(tokio_tungstenite::tungstenite::Message::Text(
            serde_json::to_string(&open_req).unwrap().into(),
        ))
        .await
        .unwrap();
    let msg = ws_stream.next().await.unwrap().unwrap();
    let val: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
    let sid = val["result"]["session"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    let turn_req = RpcRequest::new(
        "3",
        methods::TURN_START,
        json!({ "session_id": sid, "input": "ping" }),
    );
    ws_stream
        .send(tokio_tungstenite::tungstenite::Message::Text(
            serde_json::to_string(&turn_req).unwrap().into(),
        ))
        .await
        .unwrap();

    let mut saw_delta = false;
    let mut saw_completed = false;
    for _ in 0..10 {
        let msg = tokio::time::timeout(std::time::Duration::from_secs(3), ws_stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let v: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
        if v.get("method").and_then(Value::as_str) == Some(octos_ui_protocol::events::MESSAGE_DELTA)
        {
            saw_delta = true;
        }
        if v.get("method").and_then(Value::as_str)
            == Some(octos_ui_protocol::events::TURN_COMPLETED)
        {
            saw_completed = true;
            break;
        }
    }
    assert!(saw_delta && saw_completed);

    // 3. Sign & fetch team preview URL over HTTP
    let sign_req = RpcRequest::new(
        "4",
        methods::TEAM_WORKSPACE_PREVIEW_SIGN,
        json!({ "workspace_id": tws.workspace_id, "path": "readme.txt" }),
    );
    ws_stream
        .send(tokio_tungstenite::tungstenite::Message::Text(
            serde_json::to_string(&sign_req).unwrap().into(),
        ))
        .await
        .unwrap();
    let msg = ws_stream.next().await.unwrap().unwrap();
    let v: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
    let preview_path = v["result"]["url"].as_str().unwrap().to_string();
    let fetched = reqwest::get(format!("http://{addr}{preview_path}"))
        .await
        .unwrap();
    assert_eq!(fetched.status(), StatusCode::OK);
    assert_eq!(fetched.text().await.unwrap(), "hello team");

    server_task.abort();
}

#[tokio::test]
async fn team_revocation_pushes_ws_event_and_enforces_conditional_writes() {
    let (_dir, state) = make_state(false, Some("team-admin"));
    let owner = state
        .store
        .create_user("lead@example.com", "Lead", UserRole::Admin)
        .unwrap();
    let dev = state
        .store
        .create_user("dev@example.com", "Dev", UserRole::User)
        .unwrap();
    state.store.set_team_owner(&owner.id).unwrap();
    let ws = state
        .store
        .create_team_workspace(&owner.id, "App", None)
        .unwrap();
    let (_inv, inv_tok) = state
        .store
        .create_invitation(&owner.id, &dev.email, &ws.workspace_id, TeamSeat::Editor)
        .unwrap();
    let dev_actor = octos_store::TeamActor {
        user_id: &dev.id,
        created_ms: dev.created_at.timestamp_millis(),
    };
    let grant = state
        .store
        .accept_invitation(&inv_tok, dev_actor, &dev.email)
        .unwrap();

    let dev_sess = state
        .store
        .create_auth_session(&dev.id, UserRole::User, false, 3600)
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
    let req = tokio_tungstenite::tungstenite::http::Request::builder()
        .uri(&ws_url)
        .header("Host", addr.to_string())
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==") // gitleaks:allow
        .header(
            "Sec-WebSocket-Protocol",
            format!("octos.bearer, {dev_sess}"),
        )
        .body(())
        .unwrap();
    let (mut ws_stream, _) = tokio_tungstenite::connect_async(req).await.unwrap();

    let owner_id = AuthIdentity {
        user: owner.clone(),
        is_admin_token: false,
        raw_token: None,
    };

    // Stale expected_revision must fail with CONFLICT
    let err = rpc::dispatch(
        &state,
        &owner_id,
        methods::TEAM_MEMBER_SEAT_SET,
        json!({
            "user_id": dev.id,
            "workspace_id": ws.workspace_id,
            "seat": "reviewer",
            "expected_revision": 42
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, octos_ui_protocol::rpc_error_codes::CONFLICT);

    // Matching revision downgrades Dev to reviewer and pushes team/grant/revoked over WS
    rpc::dispatch(
        &state,
        &owner_id,
        methods::TEAM_MEMBER_SEAT_SET,
        json!({
            "user_id": dev.id,
            "workspace_id": ws.workspace_id,
            "seat": "reviewer",
            "expected_revision": grant.grant_revision
        }),
    )
    .await
    .unwrap();

    let msg = tokio::time::timeout(std::time::Duration::from_secs(3), ws_stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let v: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
    assert_eq!(v["method"], octos_ui_protocol::events::TEAM_GRANT_REVOKED);
    assert_eq!(v["params"]["user_id"], dev.id);

    server_task.abort();
}

#[tokio::test]
async fn upload_isolation_and_mcp_connector_crud() {
    let (_dir, state) = make_state(false, Some("admin-tok"));
    let alice = state
        .store
        .create_user("alice@example.com", "Alice", UserRole::User)
        .unwrap();
    let bob = state
        .store
        .create_user("bob@example.com", "Bob", UserRole::User)
        .unwrap();
    let alice_tok = state
        .store
        .create_auth_session(&alice.id, UserRole::User, false, 3600)
        .unwrap();
    let bob_tok = state
        .store
        .create_auth_session(&bob.id, UserRole::User, false, 3600)
        .unwrap();

    let app = build_router(state.clone());

    // Upload a file as Alice
    let boundary = "----octosboundary";
    let body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"note.txt\"\r\nContent-Type: text/plain\r\n\r\nhello-secret\r\n--{boundary}--\r\n"
    );
    let req = Request::builder()
        .method("POST")
        .uri("/api/upload")
        .header("authorization", format!("Bearer {alice_tok}"))
        .header(
            "content-type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(Body::from(body))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let uploaded = body_json(resp).await;
    let handle = uploaded["handle"].as_str().unwrap().to_string();
    assert!(handle.starts_with("up/"));

    // Alice can read her upload
    let req = Request::builder()
        .uri(format!("/api/files?handle={handle}"))
        .header("authorization", format!("Bearer {alice_tok}"))
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
    assert_eq!(&bytes[..], b"hello-secret");

    // Bob is forbidden from reading Alice's upload
    let req = Request::builder()
        .uri(format!("/api/files?handle={handle}"))
        .header("authorization", format!("Bearer {bob_tok}"))
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // MCP CRUD via RPC: non-admin in multi-user mode cannot create stdio connectors
    let alice_id = AuthIdentity {
        user: alice,
        is_admin_token: false,
        raw_token: None,
    };
    let stdio_err = rpc::dispatch(
        &state,
        &alice_id,
        methods::MCP_CONNECTOR_CREATE,
        json!({
            "name": "octos-office",
            "transport": { "type": "stdio", "command": "octos-office", "args": [] }
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(
        stdio_err.code,
        octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED
    );

    let created = rpc::dispatch(
        &state,
        &alice_id,
        methods::MCP_CONNECTOR_CREATE,
        json!({
            "name": "remote-mcp",
            "transport": {
                "type": "http",
                "url": "https://example.invalid/mcp",
                "headers": { "Authorization": "Bearer super-secret-token-1234", "X-Custom": "plain" }
            },
            "enabled": false
        }),
    )
    .await
    .unwrap();
    let cid = created["connector"]["id"].as_str().unwrap().to_string();
    assert_ne!(
        created["connector"]["transport"]["headers"]["Authorization"],
        "Bearer super-secret-token-1234"
    );
    assert_eq!(
        created["connector"]["transport"]["headers"]["X-Custom"],
        "plain"
    );

    let listed = rpc::dispatch(&state, &alice_id, methods::MCP_STATUS_LIST, json!({}))
        .await
        .unwrap();
    assert_eq!(listed["connectors"].as_array().unwrap().len(), 1);
    assert_ne!(
        listed["connectors"][0]["connector"]["transport"]["headers"]["Authorization"],
        "Bearer super-secret-token-1234"
    );

    rpc::dispatch(
        &state,
        &alice_id,
        methods::MCP_CONNECTOR_SET_ENABLED,
        json!({ "id": cid, "enabled": false }),
    )
    .await
    .unwrap();
    let tools = rpc::dispatch(&state, &alice_id, methods::TOOL_STATUS_LIST, json!({}))
        .await
        .unwrap();
    assert!(!tools["tools"].as_array().unwrap().is_empty());

    rpc::dispatch(
        &state,
        &alice_id,
        methods::MCP_CONNECTOR_DELETE,
        json!({ "id": cid }),
    )
    .await
    .unwrap();
    let listed2 = rpc::dispatch(&state, &alice_id, methods::MCP_STATUS_LIST, json!({}))
        .await
        .unwrap();
    assert_eq!(listed2["connectors"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn usage_summary_and_session_search_work_over_http_and_rpc() {
    let (_dir, state) = make_state(false, Some("admin-tok"));
    let alice = state
        .store
        .create_user("alice@example.com", "Alice", UserRole::User)
        .unwrap();
    let alice_tok = state
        .store
        .create_auth_session(&alice.id, UserRole::User, false, 3600)
        .unwrap();
    let alice_id = AuthIdentity {
        user: alice.clone(),
        is_admin_token: false,
        raw_token: Some(alice_tok.clone()),
    };

    let (sess, _) = state
        .store
        .open_or_create_session(
            None,
            &alice.id,
            &alice.id,
            "/tmp",
            None,
            Some("Refactor Failover"),
        )
        .unwrap();
    state
        .store
        .append_message(
            &sess.session_id,
            Some("t1"),
            "assistant",
            "Switched to backup Claude model on 429 error",
            None,
            &[],
            &[],
            Some(&octos_ui_protocol::TurnUsage {
                input_tokens: 120,
                output_tokens: 45,
                cache_read_tokens: 80,
                cache_write_tokens: 0,
                ..Default::default()
            }),
        )
        .unwrap();

    // RPC usage/summary
    let rpc_usage = rpc::dispatch(&state, &alice_id, methods::USAGE_SUMMARY, json!({}))
        .await
        .unwrap();
    assert_eq!(rpc_usage["totals"]["input_tokens"], 120);
    assert_eq!(rpc_usage["totals"]["output_tokens"], 45);
    assert_eq!(rpc_usage["totals"]["cache_read_tokens"], 80);
    assert_eq!(rpc_usage["totals"]["turns"], 1);

    // HTTP GET /api/my/usage
    let app = build_router(state.clone());
    let req = Request::builder()
        .uri("/api/my/usage")
        .header("authorization", format!("Bearer {alice_tok}"))
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let http_usage = body_json(resp).await;
    assert_eq!(http_usage["totals"]["turns"], 1);

    // A turn that failed after using tokens is counted too.
    let store = &state.store;
    let user = store.append_message(
        &sess.session_id,
        Some("t2"),
        "user",
        "again",
        None,
        &[],
        &[],
        None,
    );
    user.unwrap();
    let used = octos_ui_protocol::TurnUsage {
        input_tokens: 200,
        output_tokens: 100,
        cache_read_tokens: 1800,
        cache_write_tokens: 0,
        ..Default::default()
    };
    store.set_turn_usage(&sess.session_id, "t2", &used).unwrap();
    let totals = store.usage_summary(&alice.id, None).unwrap().totals;
    assert_eq!(
        (totals.input_tokens, totals.cache_read_tokens, totals.turns),
        (320, 1880, 2)
    );

    // RPC session/search
    let search = rpc::dispatch(
        &state,
        &alice_id,
        methods::SESSION_SEARCH,
        json!({ "query": "backup Claude" }),
    )
    .await
    .unwrap();
    let hits = search["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["session_id"], sess.session_id);
    assert_eq!(hits[0]["matched_in"], "message");
    assert!(
        hits[0]["snippet"]
            .as_str()
            .unwrap()
            .contains("**backup Claude**")
    );
}

#[tokio::test]
async fn cors_origin_allowlist_and_solo_cookie_origin_enforcement() {
    // 1. Unit checks on origin allowlist predicate
    for allowed in [
        "http://localhost",
        "http://localhost:5173",
        "http://127.0.0.1",
        "http://127.0.0.1:8080",
        "http://[::1]",
        "http://[::1]:5173",
        "https://localhost",
        "https://localhost:8443",
    ] {
        assert!(
            auth::is_allowed_browser_origin_with_extra(allowed, None),
            "expected loopback origin `{allowed}` to be allowed"
        );
    }
    assert!(auth::is_allowed_browser_origin_with_extra(
        "https://app.octos.example",
        Some("https://other.example, https://app.octos.example/")
    ));
    for blocked in [
        "https://evil.example",
        "http://localhost.evil.com",
        "http://127.0.0.1.evil.com",
        "http://localhost@evil.com",
        "http://localhost:5173/path",
        "null",
        "file://localhost",
        "https://sub.app.octos.example",
    ] {
        assert!(
            !auth::is_allowed_browser_origin_with_extra(blocked, Some("https://app.octos.example")),
            "expected origin `{blocked}` to be rejected"
        );
    }

    // 2. HTTP CORS does not reflect arbitrary cross-site origins
    let (_dir, solo_state) = make_state(true, None);
    let solo_app = build_router(solo_state.clone());

    let evil_cors = Request::builder()
        .uri("/healthz")
        .header("origin", "https://evil.example")
        .body(Body::empty())
        .unwrap();
    let resp = solo_app.clone().oneshot(evil_cors).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        resp.headers().get("access-control-allow-origin").is_none(),
        "arbitrary cross-site Origin must never be reflected in CORS headers"
    );

    let local_cors = Request::builder()
        .uri("/healthz")
        .header("origin", "http://localhost:5173")
        .body(Body::empty())
        .unwrap();
    let resp = solo_app.clone().oneshot(local_cors).await.unwrap();
    assert_eq!(
        resp.headers()
            .get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok()),
        Some("http://localhost:5173")
    );

    // 3. Cross-origin POST /api/auth/solo and /api/auth/solo/create rejected with 403
    for path in ["/api/auth/solo", "/api/auth/solo/create"] {
        let req = Request::builder()
            .method("POST")
            .uri(path)
            .header("origin", "https://evil.example")
            .body(Body::empty())
            .unwrap();
        let resp = solo_app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "path {path}");
    }

    // Cross-origin ambient --solo access to protected route rejected with 403
    let req = Request::builder()
        .uri("/api/auth/me")
        .header("origin", "https://evil.example")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        solo_app.clone().oneshot(req).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );

    // Allowed localhost Origin on POST /api/auth/solo succeeds
    let req = Request::builder()
        .method("POST")
        .uri("/api/auth/solo")
        .header("origin", "http://localhost:5173")
        .body(Body::empty())
        .unwrap();
    let resp = solo_app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // 4. Cross-origin cookie-authenticated request rejected with 403
    let (_dir2, multi_state) = make_state(false, Some("admin-tok"));
    let alice = multi_state
        .store
        .create_user("alice@example.com", "Alice", UserRole::User)
        .unwrap();
    let tok = multi_state
        .store
        .create_auth_session(&alice.id, UserRole::User, false, 3600)
        .unwrap();
    let multi_app = build_router(multi_state);

    let evil_cookie = Request::builder()
        .uri("/api/auth/me")
        .header("cookie", format!("octos_session={tok}"))
        .header("origin", "https://evil.example")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        multi_app
            .clone()
            .oneshot(evil_cookie)
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );

    let local_cookie = Request::builder()
        .uri("/api/auth/me")
        .header("cookie", format!("octos_session={tok}"))
        .header("host", "127.0.0.1:8080")
        .header("origin", "http://localhost:5173")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        multi_app
            .clone()
            .oneshot(local_cookie)
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    // Localhost Origin against a remote multi-user Host must be rejected (blocks localhost CSWSH).
    let remote_localhost_cookie = Request::builder()
        .uri("/api/auth/me")
        .header("cookie", format!("octos_session={tok}"))
        .header("host", "octos.example.com")
        .header("origin", "http://localhost:5173")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        multi_app
            .clone()
            .oneshot(remote_localhost_cookie)
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );

    // Same-origin LAN & reverse-proxy cookie requests succeed without OCTOS_CORS_ORIGINS
    let lan_cookie = Request::builder()
        .uri("/api/auth/me")
        .header("cookie", format!("octos_session={tok}"))
        .header("host", "192.168.1.12:18049")
        .header("origin", "http://192.168.1.12:18049")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        multi_app
            .clone()
            .oneshot(lan_cookie)
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    let proxied_cookie = Request::builder()
        .uri("/api/auth/me")
        .header("cookie", format!("octos_session={tok}"))
        .header("host", "octos:18049")
        .header("x-forwarded-host", "octos.example.com")
        .header("x-forwarded-proto", "https")
        .header("origin", "https://octos.example.com")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        multi_app
            .clone()
            .oneshot(proxied_cookie)
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    let proxied_scheme_mismatch = Request::builder()
        .uri("/api/auth/me")
        .header("cookie", format!("octos_session={tok}"))
        .header("host", "octos:18049")
        .header("x-forwarded-host", "octos.example.com")
        .header("x-forwarded-proto", "https")
        .header("origin", "http://octos.example.com")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        multi_app
            .oneshot(proxied_scheme_mismatch)
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
}

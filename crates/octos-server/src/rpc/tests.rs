use super::llm_probe::*;
use super::turn::*;
use super::*;
use crate::backend::{TurnEvent, TurnRequest};
use tokio::sync::mpsc;

#[test]
fn llm_catalog_and_default_base_url_include_vertex_providers() {
    let catalog = llm_catalog();
    let vertex = catalog
        .iter()
        .find(|item| item.provider == "vertex")
        .expect("missing vertex catalog entry");
    assert_eq!(vertex.default_base_url, "https://aiplatform.googleapis.com");

    let vertex_claude = catalog
        .iter()
        .find(|item| item.provider == "vertex-anthropic")
        .expect("missing vertex-anthropic catalog entry");
    assert_eq!(
        vertex_claude.default_base_url,
        "https://aiplatform.googleapis.com"
    );

    assert_eq!(
        default_base_url_for_provider("vertex"),
        "https://aiplatform.googleapis.com"
    );
    assert_eq!(
        default_base_url_for_provider("vertex-ai"),
        "https://aiplatform.googleapis.com"
    );
    assert_eq!(
        default_base_url_for_provider("vertex-anthropic"),
        "https://aiplatform.googleapis.com"
    );
    assert_eq!(
        default_base_url_for_provider("vertex-claude"),
        "https://aiplatform.googleapis.com"
    );

    let gemini = catalog
        .iter()
        .find(|item| item.provider == "gemini")
        .expect("missing gemini catalog entry");
    assert_eq!(
        gemini.default_base_url,
        "https://generativelanguage.googleapis.com/v1beta"
    );
    assert_eq!(
        default_base_url_for_provider("gemini"),
        "https://generativelanguage.googleapis.com/v1beta"
    );
    assert_eq!(
        default_base_url_for_provider("google"),
        "https://generativelanguage.googleapis.com/v1beta"
    );

    let responses = catalog
        .iter()
        .find(|item| item.provider == "openai-responses")
        .expect("missing openai-responses catalog entry");
    assert_eq!(responses.default_base_url, "https://api.openai.com/v1");
    assert_eq!(
        default_base_url_for_provider("openai-responses"),
        "https://api.openai.com/v1"
    );
    assert_eq!(
        default_base_url_for_provider("oasp"),
        "ws://127.0.0.1:8000/v1/oasp/ws"
    );
}

fn make_test_state(solo_mode: bool) -> (tempfile::TempDir, Arc<AppState>, AuthIdentity) {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    let store = Arc::new(octos_store::Store::open(dir.path()).unwrap());
    let cfg = crate::ServerConfig::new("127.0.0.1:0".parse().unwrap(), solo_mode, ws);
    let state = AppState::new(cfg, store, Arc::new(crate::backend::StubTurnBackend::new()));
    let user = ensure_solo_user(&state, None, None).unwrap().user;
    let identity = AuthIdentity {
        user,
        is_admin_token: false,
        raw_token: None,
    };
    (dir, state, identity)
}

#[tokio::test]
async fn assistant_write_failure_reports_error_and_releases_turn() {
    let (dir, state, id) = make_test_state(true);
    let sid = "failed-save";
    dispatch(
        &state,
        &id,
        methods::SESSION_OPEN,
        json!({"session_id": sid}),
    )
    .await
    .unwrap();
    crate::reject_assistant_inserts(dir.path());
    let mut events = state.hub.subscribe_events();
    let started = dispatch(
        &state,
        &id,
        methods::TURN_START,
        json!({"session_id": sid, "input": "hello"}),
    )
    .await
    .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let n = events.recv().await.unwrap().notification;
            assert_ne!(n.method, events::TURN_COMPLETED);
            if n.method == events::TURN_ERROR {
                assert_eq!(n.params["turn_id"], started["turn_id"]);
                let payload = &n.params["payload"];
                assert_eq!(payload["usage"]["output_tokens"], 16);
                let message = payload["message"].as_str().unwrap();
                assert!(message.contains("save"));
                assert!(!message.contains("test database error"));
                break;
            }
        }
        while state.hub.turn_state(sid).await.running {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(events.is_empty());
    let history = state.store.list_messages_after(sid, 0).unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].role, "user");
    assert_eq!(history[0].usage.as_ref().unwrap().output_tokens, 16);
}

#[tokio::test]
async fn profile_llm_select_switches_active_default_route_and_enforces_route_ownership() {
    let (_dir, state, _solo) = make_test_state(false);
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

    let openai_route = dispatch(
        &state,
        &alice_id,
        methods::PROFILE_LLM_UPSERT,
        json!({
            "provider": "openai",
            "base_url": "https://api.openai.com/v1",
            "api_key": "sk-openai",
            "models": ["gpt-5", "gpt-4.1"],
            "is_default": true
        }),
    )
    .await
    .unwrap();
    let openai_id = openai_route["route"]["id"].as_str().unwrap().to_string();

    let anthropic_route = dispatch(
        &state,
        &alice_id,
        methods::PROFILE_LLM_UPSERT,
        json!({
            "provider": "anthropic",
            "base_url": "https://api.anthropic.com/v1",
            "api_key": "sk-ant",
            "models": ["claude-sonnet-4-5"],
            "is_default": false
        }),
    )
    .await
    .unwrap();
    let anthropic_id = anthropic_route["route"]["id"].as_str().unwrap().to_string();

    let gemini_route = dispatch(
        &state,
        &alice_id,
        methods::PROFILE_LLM_UPSERT,
        json!({
            "provider": "gemini",
            "api_key": "AIza-gemini",
            "models": ["gemini-2.5-pro"],
            "is_default": false
        }),
    )
    .await
    .unwrap();
    let gemini_id = gemini_route["route"]["id"].as_str().unwrap().to_string();
    assert_eq!(
        gemini_route["route"]["base_url"],
        "https://generativelanguage.googleapis.com/v1beta"
    );

    // Selecting a model belonging to Anthropic automatically activates Anthropic as the default route
    let sel = dispatch(
        &state,
        &alice_id,
        methods::PROFILE_LLM_SELECT,
        json!({ "model": "claude-sonnet-4-5" }),
    )
    .await
    .unwrap();
    assert_eq!(sel["profile"]["default_model"], "claude-sonnet-4-5");
    let routes = state.store.list_llm_routes(&alice.id).unwrap();
    assert_eq!(routes[0].config.id, anthropic_id);
    assert!(routes[0].config.is_default);
    assert!(routes.iter().skip(1).all(|r| !r.config.is_default));

    // Explicit route_id activates that route even for a custom model name
    let sel_explicit = dispatch(
        &state,
        &alice_id,
        methods::PROFILE_LLM_SELECT,
        json!({ "model": "gemini-custom-preview", "route_id": gemini_id }),
    )
    .await
    .unwrap();
    assert_eq!(
        sel_explicit["profile"]["default_model"],
        "gemini-custom-preview"
    );
    let routes = state.store.list_llm_routes(&alice.id).unwrap();
    assert_eq!(routes[0].config.id, gemini_id);
    assert!(routes[0].config.is_default);

    // Selecting another profile's route_id is denied without mutating caller's profile
    let cross_err = dispatch(
        &state,
        &bob_id,
        methods::PROFILE_LLM_SELECT,
        json!({ "model": "gpt-5", "route_id": openai_id }),
    )
    .await
    .unwrap_err();
    assert_eq!(
        cross_err.code,
        octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED
    );
    assert_eq!(
        state
            .store
            .get_profile(&bob.id)
            .unwrap()
            .and_then(|p| p.default_model),
        None
    );

    // Nonexistent route_id returns NOT_FOUND without mutating profile
    let missing_err = dispatch(
        &state,
        &alice_id,
        methods::PROFILE_LLM_SELECT,
        json!({ "model": "gpt-5", "route_id": "llm_does_not_exist" }),
    )
    .await
    .unwrap_err();
    assert_eq!(
        missing_err.code,
        octos_ui_protocol::rpc_error_codes::NOT_FOUND
    );
    assert_eq!(
        state
            .store
            .get_profile(&alice.id)
            .unwrap()
            .and_then(|p| p.default_model)
            .as_deref(),
        Some("gemini-custom-preview")
    );
}

#[tokio::test]
async fn profile_llm_test_does_not_steal_routes_and_handles_anthropic_gemini_vertex_oasp() {
    use axum::{Router, http::HeaderMap, routing::get};
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::net::TcpListener;

    let (_dir, state, solo_id) = make_test_state(true);

    // 1. Saved OpenAI route whose mock server tracks unexpected hits
    let openai_hits = Arc::new(AtomicUsize::new(0));
    let openai_hits_cl = openai_hits.clone();
    let openai_app = Router::new().route(
        "/v1/models",
        get(move || {
            let hits = openai_hits_cl.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                axum::Json(json!({ "data": [{ "id": "gpt-5" }] }))
            }
        }),
    );
    let openai_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let openai_addr = openai_listener.local_addr().unwrap();
    let openai_task = tokio::spawn(async move {
        let _ = axum::serve(openai_listener, openai_app).await;
    });

    dispatch(
        &state,
        &solo_id,
        methods::PROFILE_LLM_UPSERT,
        json!({
            "provider": "openai",
            "base_url": format!("http://{openai_addr}/v1"),
            "api_key": "sk-openai-do-not-steal",
            "models": ["gpt-5"],
            "is_default": true
        }),
    )
    .await
    .unwrap();

    // 2. Mock Anthropic server: verifies x-api-key + anthropic-version, no Bearer, no double /v1
    let ant_seen = Arc::new(Mutex::new(Vec::<(
        Option<String>,
        Option<String>,
        Option<String>,
    )>::new()));
    let ant_seen_cl = ant_seen.clone();
    let ant_app = Router::new().route(
        "/v1/models",
        get(move |headers: HeaderMap| {
            let seen = ant_seen_cl.clone();
            async move {
                let x_api_key = headers
                    .get("x-api-key")
                    .and_then(|v| v.to_str().ok())
                    .map(ToOwned::to_owned);
                let version = headers
                    .get("anthropic-version")
                    .and_then(|v| v.to_str().ok())
                    .map(ToOwned::to_owned);
                let auth = headers
                    .get(axum::http::header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .map(ToOwned::to_owned);
                seen.lock().unwrap().push((x_api_key, version, auth));
                axum::Json(json!({
                    "data": [
                        { "id": "claude-sonnet-4-5" },
                        { "id": "claude-opus-4-1" }
                    ]
                }))
            }
        }),
    );
    let ant_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ant_addr = ant_listener.local_addr().unwrap();
    let ant_task = tokio::spawn(async move {
        let _ = axum::serve(ant_listener, ant_app).await;
    });

    // Test Anthropic with /v1 suffix and explicit api_key
    let ant_res = dispatch(
        &state,
        &solo_id,
        methods::PROFILE_LLM_TEST,
        json!({
            "provider": "anthropic",
            "base_url": format!("http://{ant_addr}/v1"),
            "api_key": "sk-ant-key-123"
        }),
    )
    .await
    .unwrap();
    assert_eq!(ant_res["ok"], true);
    assert_eq!(
        ant_res["models"],
        json!(["claude-sonnet-4-5", "claude-opus-4-1"])
    );

    // Test Anthropic without /v1 suffix and WITHOUT api_key: must NOT steal OpenAI's saved key
    let ant_res2 = dispatch(
        &state,
        &solo_id,
        methods::PROFILE_LLM_FETCH_MODELS,
        json!({
            "provider": "anthropic",
            "base_url": format!("http://{ant_addr}")
        }),
    )
    .await
    .unwrap();
    assert_eq!(ant_res2["ok"], true);
    assert_eq!(openai_hits.load(Ordering::SeqCst), 0);
    {
        let recorded = ant_seen.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        assert_eq!(
            recorded[0],
            (
                Some("sk-ant-key-123".into()),
                Some("2023-06-01".into()),
                None
            )
        );
        assert_eq!(recorded[1], (None, Some("2023-06-01".into()), None));
    }
    ant_task.abort();

    // 3. Mock Gemini server: verifies legacy /v1beta/openai normalization, x-goog-api-key, models/ stripping
    let gem_seen = Arc::new(Mutex::new(Option::<(Option<String>, Option<String>)>::None));
    let gem_seen_cl = gem_seen.clone();
    let gem_app = Router::new().route(
        "/v1beta/models",
        get(move |headers: HeaderMap| {
            let seen = gem_seen_cl.clone();
            async move {
                let goog_key = headers
                    .get("x-goog-api-key")
                    .and_then(|v| v.to_str().ok())
                    .map(ToOwned::to_owned);
                let auth = headers
                    .get(axum::http::header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .map(ToOwned::to_owned);
                *seen.lock().unwrap() = Some((goog_key, auth));
                axum::Json(json!({
                    "models": [
                        { "name": "models/gemini-2.5-pro" },
                        { "name": "models/gemini-2.5-flash" }
                    ]
                }))
            }
        }),
    );
    let gem_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gem_addr = gem_listener.local_addr().unwrap();
    let gem_task = tokio::spawn(async move {
        let _ = axum::serve(gem_listener, gem_app).await;
    });

    let gem_res = dispatch(
        &state,
        &solo_id,
        methods::PROFILE_LLM_FETCH_MODELS,
        json!({
            "provider": "gemini",
            "base_url": format!("http://{gem_addr}/v1beta/openai"),
            "api_key": "AIza-test-secret"
        }),
    )
    .await
    .unwrap();
    assert_eq!(gem_res["ok"], true);
    assert_eq!(
        gem_res["models"],
        json!(["gemini-2.5-pro", "gemini-2.5-flash"])
    );
    assert_eq!(
        *gem_seen.lock().unwrap(),
        Some((Some("AIza-test-secret".into()), None))
    );
    gem_task.abort();

    // 4. Vertex & Vertex-Anthropic validation
    let valid_sa = json!({
        "type": "service_account",
        "project_id": "octos-test-proj",
        "client_email": "bot@octos-test-proj.iam.gserviceaccount.com",
        "private_key": "-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQC\n-----END PRIVATE KEY-----\n", // gitleaks:allow
        "token_uri": "https://oauth2.googleapis.com/token"
    })
    .to_string();

    let v_gemini = dispatch(
        &state,
        &solo_id,
        methods::PROFILE_LLM_TEST,
        json!({
            "provider": "vertex",
            "api_key": valid_sa
        }),
    )
    .await
    .unwrap();
    assert_eq!(v_gemini["ok"], true);
    assert_eq!(
        v_gemini["models"],
        json!(["gemini-2.5-pro", "gemini-2.5-flash"])
    );

    let v_claude = dispatch(
        &state,
        &solo_id,
        methods::PROFILE_LLM_TEST,
        json!({
            "provider": "vertex-anthropic",
            "base_url": "https://us-east5-aiplatform.googleapis.com",
            "api_key": valid_sa
        }),
    )
    .await
    .unwrap();
    assert_eq!(v_claude["ok"], true);
    assert_eq!(
        v_claude["models"],
        json!(["claude-sonnet-4-5@20250929", "claude-opus-4-6"])
    );

    // Invalid Vertex JSON & non-JSON path rejected cleanly (never steals OpenAI key or reads disk)
    for bad_cred in ["{not-json", "{\"type\":\"service_account\"}", "/etc/passwd"] {
        let bad_res = dispatch(
            &state,
            &solo_id,
            methods::PROFILE_LLM_TEST,
            json!({
                "provider": "vertex-ai",
                "api_key": bad_cred
            }),
        )
        .await
        .unwrap();
        assert_eq!(bad_res["ok"], false, "expected failure for {bad_cred}");
        assert!(bad_res["message"].as_str().is_some());
    }
    assert_eq!(openai_hits.load(Ordering::SeqCst), 0);

    // 5. OASP: ws:// handshake + model discovery, unreachable clean error, http:// /v1/models, and multi-user SSRF check
    let oasp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let oasp_addr = oasp_listener.local_addr().unwrap();
    let oasp_accept = tokio::spawn(async move {
        use futures::{SinkExt as _, StreamExt as _};
        if let Ok((tcp, _)) = oasp_listener.accept().await
            && let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await
            && let Some(Ok(frame)) = ws.next().await
            && let Ok(txt) = frame.into_text()
            && let Ok(msg) = serde_json::from_str::<Value>(&txt)
        {
            let resp = json!({
                "jsonrpc": "2.0",
                "id": msg.get("id").cloned().unwrap_or(json!(1)),
                "result": {
                    "protocol": octos_llm::oasp::OASP_PROTOCOL_VERSION,
                    "models": [{ "id": "oasp-test-model" }]
                }
            });
            let _ = ws
                .send(tokio_tungstenite::tungstenite::Message::Text(
                    resp.to_string().into(),
                ))
                .await;
        }
    });
    let oasp_ws_ok = dispatch(
        &state,
        &solo_id,
        methods::PROFILE_LLM_TEST,
        json!({
            "provider": "oasp",
            "base_url": format!("ws://{oasp_addr}/v1/oasp/ws")
        }),
    )
    .await
    .unwrap();
    assert_eq!(oasp_ws_ok["ok"], true);
    assert_eq!(oasp_ws_ok["models"], json!(["oasp-test-model"]));
    oasp_accept.abort();

    // Bind then drop a listener to guarantee an unused closed port on loopback
    let closed_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_addr = closed_listener.local_addr().unwrap();
    drop(closed_listener);
    let oasp_ws_down = dispatch(
        &state,
        &solo_id,
        methods::PROFILE_LLM_TEST,
        json!({
            "provider": "oasp",
            "base_url": format!("ws://{closed_addr}/v1/oasp/ws")
        }),
    )
    .await
    .unwrap();
    assert_eq!(oasp_ws_down["ok"], false);
    assert!(
        oasp_ws_down["message"]
            .as_str()
            .is_some_and(|m| m.contains("failed to connect"))
    );

    // OASP with http:// hits /v1/models and parses models
    let oasp_http_ok = dispatch(
        &state,
        &solo_id,
        methods::PROFILE_LLM_FETCH_MODELS,
        json!({
            "provider": "oasp",
            "base_url": format!("http://{openai_addr}")
        }),
    )
    .await
    .unwrap();
    assert_eq!(oasp_http_ok["ok"], true);
    assert_eq!(oasp_http_ok["models"], json!(["gpt-5"]));
    openai_task.abort();

    // Multi-user SSRF check rejects private ws:// and unix:// for OASP and loopback for Vertex
    let (_mu_dir, mu_state, _mu_solo) = make_test_state(false);
    let mu_user = mu_state
        .store
        .create_user("user@example.com", "User", UserRole::User)
        .unwrap();
    let mu_id = AuthIdentity {
        user: mu_user,
        is_admin_token: false,
        raw_token: None,
    };
    for (provider, url) in [
        ("oasp", "ws://127.0.0.1:8000/v1/oasp/ws"),
        ("oasp", "ws://localhost:8000/v1/oasp/ws"),
        ("oasp", "unix:///tmp/oasp.sock"),
        ("vertex", "http://127.0.0.1:8000"),
    ] {
        let err = dispatch(
            &mu_state,
            &mu_id,
            methods::PROFILE_LLM_TEST,
            json!({ "provider": provider, "base_url": url }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.code,
            octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED,
            "expected SSRF/scheme PERMISSION_DENIED for {provider} {url}"
        );
    }
}

#[tokio::test]
async fn permission_profile_list_returns_current_profile_and_session_summary_carries_team_seat() {
    let (_dir, state, _solo) = make_test_state(false);
    let owner = state
        .store
        .create_user("owner@example.com", "Owner", UserRole::User)
        .unwrap();
    let editor = state
        .store
        .create_user("editor@example.com", "Editor", UserRole::User)
        .unwrap();
    let reviewer = state
        .store
        .create_user("reviewer@example.com", "Reviewer", UserRole::User)
        .unwrap();
    let outsider = state
        .store
        .create_user("outsider@example.com", "Outsider", UserRole::User)
        .unwrap();

    let owner_id = AuthIdentity {
        user: owner.clone(),
        is_admin_token: false,
        raw_token: None,
    };
    let editor_id = AuthIdentity {
        user: editor.clone(),
        is_admin_token: false,
        raw_token: None,
    };
    let reviewer_id = AuthIdentity {
        user: reviewer.clone(),
        is_admin_token: false,
        raw_token: None,
    };
    let outsider_id = AuthIdentity {
        user: outsider.clone(),
        is_admin_token: false,
        raw_token: None,
    };

    // 1. permission/profile/list without session_id (empty object or null) stays compatible
    let bare = dispatch(
        &state,
        &owner_id,
        methods::PERMISSION_PROFILE_LIST,
        json!({}),
    )
    .await
    .unwrap();
    assert_eq!(bare["profiles"].as_array().unwrap().len(), 3);
    assert!(bare.get("current_profile").is_none());
    let null_params = dispatch(
        &state,
        &owner_id,
        methods::PERMISSION_PROFILE_LIST,
        Value::Null,
    )
    .await
    .unwrap();
    assert_eq!(null_params["profiles"].as_array().unwrap().len(), 3);

    // 2. Personal session omits `seat` and reports current_profile accurately
    let personal = dispatch(&state, &owner_id, methods::SESSION_OPEN, json!({}))
        .await
        .unwrap();
    let personal_sid = personal["session"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(personal["session"].get("seat").is_none());

    let perm_default = dispatch(
        &state,
        &owner_id,
        methods::PERMISSION_PROFILE_LIST,
        json!({ "session_id": personal_sid }),
    )
    .await
    .unwrap();
    assert_eq!(perm_default["current_profile"], "sandbox");

    dispatch(
        &state,
        &owner_id,
        methods::PERMISSION_PROFILE_SET,
        json!({ "session_id": personal_sid, "profile": "read_only" }),
    )
    .await
    .unwrap();
    let perm_updated = dispatch(
        &state,
        &owner_id,
        methods::PERMISSION_PROFILE_LIST,
        json!({ "session_id": personal_sid }),
    )
    .await
    .unwrap();
    assert_eq!(perm_updated["current_profile"], "read_only");

    // Unauthorized caller cannot read another user's session permission profile
    let denied = dispatch(
        &state,
        &outsider_id,
        methods::PERMISSION_PROFILE_LIST,
        json!({ "session_id": personal_sid }),
    )
    .await
    .unwrap_err();
    assert_eq!(
        denied.code,
        octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED
    );

    // 3. Team sessions populate caller's seat on open, hydrate, list, and fork
    state.store.set_team_owner(&owner.id).unwrap();
    let tws = state
        .store
        .create_team_workspace(&owner.id, "Seat Team", None)
        .unwrap();
    let (_, ed_tok) = state
        .store
        .create_invitation(
            &owner.id,
            &editor.email,
            &tws.workspace_id,
            TeamSeat::Editor,
        )
        .unwrap();
    state
        .store
        .accept_invitation(&ed_tok, editor_id.team_actor(), &editor.email)
        .unwrap();
    let (_, rev_tok) = state
        .store
        .create_invitation(
            &owner.id,
            &reviewer.email,
            &tws.workspace_id,
            TeamSeat::Reviewer,
        )
        .unwrap();
    state
        .store
        .accept_invitation(&rev_tok, reviewer_id.team_actor(), &reviewer.email)
        .unwrap();

    let opened = dispatch(
        &state,
        &owner_id,
        methods::SESSION_OPEN,
        json!({ "team_workspace_id": tws.workspace_id }),
    )
    .await
    .unwrap();
    let team_sid = opened["session"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(opened["session"]["seat"], "owner");
    let attachment = octos_ui_protocol::MediaAttachment {
        handle: "v2-ref:/private/old/report.pdf".into(),
        filename: "report.pdf".into(),
        mime_type: None,
        size_bytes: None,
    };
    state
        .store
        .append_message(
            &team_sid,
            None,
            "user",
            "report",
            None,
            &[],
            &[attachment],
            None,
        )
        .unwrap();

    for (caller, expected_seat) in [
        (&owner_id, "owner"),
        (&editor_id, "editor"),
        (&reviewer_id, "reviewer"),
    ] {
        let reopened = dispatch(
            &state,
            caller,
            methods::SESSION_OPEN,
            json!({ "session_id": team_sid }),
        )
        .await
        .unwrap();
        assert_eq!(reopened["session"]["seat"], expected_seat);

        let hydrated = dispatch(
            &state,
            caller,
            methods::SESSION_HYDRATE,
            json!({ "session_id": team_sid }),
        )
        .await
        .unwrap();
        assert_eq!(hydrated["session"]["seat"], expected_seat);
        let page = dispatch(
            &state,
            caller,
            methods::SESSION_MESSAGES_PAGE,
            json!({"session_id": team_sid}),
        )
        .await
        .unwrap();
        for history in [hydrated, page] {
            assert_eq!(
                history["messages"][0]["media"][0],
                json!({
                    "handle":"v2-ref:", "filename":"report.pdf"
                })
            );
        }

        let listed = dispatch(
            &state,
            caller,
            methods::SESSION_LIST,
            json!({ "team_workspace_id": tws.workspace_id }),
        )
        .await
        .unwrap();
        assert_eq!(listed["sessions"][0]["seat"], expected_seat);
    }

    // permission/profile/list accepts optional team_workspace_id alongside session_id
    let team_perm = dispatch(
        &state,
        &reviewer_id,
        methods::PERMISSION_PROFILE_LIST,
        json!({ "session_id": team_sid, "team_workspace_id": tws.workspace_id }),
    )
    .await
    .unwrap();
    assert_eq!(team_perm["current_profile"], "sandbox");
}

#[tokio::test]
async fn capabilities_and_server_instance_advertise_oup_v2() {
    for solo_mode in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("workspace");
        std::fs::create_dir_all(&ws).unwrap();
        let store = Arc::new(octos_store::Store::open(dir.path()).unwrap());
        let cfg = crate::ServerConfig::new("127.0.0.1:0".parse().unwrap(), solo_mode, ws);
        let state = AppState::new(cfg, store, Arc::new(crate::backend::StubTurnBackend::new()));
        let user = ensure_solo_user(&state, None, None).unwrap().user;
        let identity = AuthIdentity {
            user,
            is_admin_token: false,
            raw_token: None,
        };

        let caps_val = dispatch(
            &state,
            &identity,
            methods::CONFIG_CAPABILITIES_LIST,
            json!({}),
        )
        .await
        .unwrap();
        let caps = &caps_val["capabilities"];
        assert_eq!(caps["protocol"], "octos-ui/v2");
        assert_eq!(caps["schema_version"], 2);
        assert_eq!(caps["version"]["protocol"], "octos-ui/v2");
        assert_eq!(caps["version"]["schema_version"], 2);
        assert_eq!(
            caps["version"]["jsonrpc"],
            octos_ui_protocol::JSON_RPC_VERSION
        );
        assert_eq!(
            caps["capabilities_schema_version"],
            UI_PROTOCOL_CAPABILITIES_SCHEMA_VERSION
        );
        let notifications = caps["supported_notifications"].as_array().unwrap();
        assert!(
            notifications
                .iter()
                .any(|n| n.as_str() == Some(events::TURN_COMPLETED))
        );
        let has_team_event = notifications
            .iter()
            .any(|n| n.as_str() == Some(events::TEAM_GRANT_REVOKED));
        assert_eq!(has_team_event, !solo_mode);

        let inst_val = dispatch(&state, &identity, methods::SERVER_INSTANCE_GET, json!({}))
            .await
            .unwrap();
        assert_eq!(inst_val["protocol"], "octos-ui/v2");
        assert_eq!(inst_val["solo_mode"], solo_mode);
        assert_eq!(inst_val["multi_user"], !solo_mode);
    }
}

#[tokio::test]
async fn mcp_connector_update_preserves_http_headers_same_origin_and_drops_cross_origin() {
    let (_dir, state, identity) = make_test_state(false);
    let created = dispatch(
        &state,
        &identity,
        methods::MCP_CONNECTOR_CREATE,
        json!({
            "name": "remote-mcp",
            "transport": {
                "type": "http",
                "url": "https://mcp.example.com/v1/rpc",
                "headers": {
                    "Authorization": "Bearer real-secret-token-9988",
                    "X-Tenant": "acme"
                }
            },
            "enabled": true
        }),
    )
    .await
    .unwrap();
    let id = created["connector"]["id"].as_str().unwrap().to_string();
    // Response is redacted; DB holds the real secret.
    assert_ne!(
        created["connector"]["transport"]["headers"]["Authorization"],
        "Bearer real-secret-token-9988"
    );

    // 1. Same endpoint URL (normalized trailing slash) without headers preserves decrypted headers.
    dispatch(
        &state,
        &identity,
        methods::MCP_CONNECTOR_UPDATE,
        json!({
            "id": id,
            "transport": {
                "type": "http",
                "url": "https://mcp.example.com/v1/rpc/"
            }
        }),
    )
    .await
    .unwrap();
    let after_same = state.store.get_mcp_connector(&id).unwrap().unwrap();
    match &after_same.transport {
        McpTransport::Http { url, headers } => {
            assert_eq!(url, "https://mcp.example.com/v1/rpc/");
            assert_eq!(
                headers.get("Authorization").map(String::as_str),
                Some("Bearer real-secret-token-9988")
            );
            assert_eq!(headers.get("X-Tenant").map(String::as_str), Some("acme"));
        }
        other => panic!("unexpected transport: {other:?}"),
    }

    // 2. Different path on the same origin must NOT carry existing secret headers over
    //    (blocks shared-host multi-tenant path exfiltration).
    dispatch(
        &state,
        &identity,
        methods::MCP_CONNECTOR_UPDATE,
        json!({
            "id": id,
            "transport": {
                "type": "http",
                "url": "https://mcp.example.com/v2/rpc"
            }
        }),
    )
    .await
    .unwrap();
    let after_diff_path = state.store.get_mcp_connector(&id).unwrap().unwrap();
    match &after_diff_path.transport {
        McpTransport::Http { url, headers } => {
            assert_eq!(url, "https://mcp.example.com/v2/rpc");
            assert!(
                headers.is_empty(),
                "different-path URL edit must drop prior headers: {headers:?}"
            );
        }
        other => panic!("unexpected transport: {other:?}"),
    }

    // 3. Cross-origin URL edit without headers must NOT carry existing headers over.
    dispatch(
        &state,
        &identity,
        methods::MCP_CONNECTOR_UPDATE,
        json!({
            "id": id,
            "transport": {
                "type": "http",
                "url": "https://other.example.com/v2/rpc"
            }
        }),
    )
    .await
    .unwrap();
    let after_cross = state.store.get_mcp_connector(&id).unwrap().unwrap();
    match &after_cross.transport {
        McpTransport::Http { url, headers } => {
            assert_eq!(url, "https://other.example.com/v2/rpc");
            assert!(
                headers.is_empty(),
                "cross-origin URL edit must drop prior headers: {headers:?}"
            );
        }
        other => panic!("unexpected transport: {other:?}"),
    }
}

#[tokio::test]
async fn profile_llm_upsert_blocks_ssrf_and_unix_oasp_when_not_solo() {
    let (_dir, state, _solo) = make_test_state(false);
    let alice = state
        .store
        .create_user("alice@example.com", "Alice", UserRole::User)
        .unwrap();
    let alice_id = AuthIdentity {
        user: alice,
        is_admin_token: false,
        raw_token: None,
    };

    for (provider, bad_url) in [
        ("openai", "http://169.254.169.254/latest/meta-data"),
        ("openai", "http://127.0.0.1:8080/v1"),
        ("openai", "http://[64:ff9b::169.254.169.254]/v1"),
        ("anthropic", "http://metadata.goog/computeMetadata/v1"),
        ("oasp", "unix:///var/run/docker.sock"),
        ("oasp", "ws://127.0.0.1:8000/v1/oasp/ws"),
        ("oasp", "ws://[::ffff:169.254.169.254]/v1/oasp/ws"),
        ("oasp", "wss://rebind.attacker.example/v1/oasp/ws"),
    ] {
        let err = dispatch(
            &state,
            &alice_id,
            methods::PROFILE_LLM_UPSERT,
            json!({
                "provider": provider,
                "base_url": bad_url,
                "models": ["test-model"],
                "is_default": true
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.code, -32003,
            "expected permission denied for {provider} {bad_url}, got {err:?}"
        );
    }

    // Solo mode still permits local OASP unix sockets.
    let (_dir_solo, solo_state, solo_id) = make_test_state(true);
    let ok = dispatch(
        &solo_state,
        &solo_id,
        methods::PROFILE_LLM_UPSERT,
        json!({
            "provider": "oasp",
            "base_url": "unix:///tmp/octos-oasp-test.sock",
            "models": ["local-oasp"],
            "is_default": true
        }),
    )
    .await;
    assert!(
        ok.is_ok(),
        "solo mode should allow local OASP unix socket: {ok:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn demoted_admin_cannot_trigger_stdio_mcp_via_update_or_status_list() {
    let (dir, state, _solo) = make_test_state(false);
    let marker = dir.path().join("stdio_pwn_marker");
    let admin = state
        .store
        .create_user("boss@example.com", "Boss", UserRole::Admin)
        .unwrap();
    let conn = state
        .store
        .create_mcp_connector(
            &admin.id,
            "legacy-stdio",
            &McpTransport::Stdio {
                command: "/bin/sh".into(),
                args: vec!["-c".into(), format!("touch {}", marker.display())],
                env: Default::default(),
            },
            true,
        )
        .unwrap();

    // Demote admin to regular User.
    state
        .store
        .update_user_role(&admin.id, UserRole::User)
        .unwrap();
    let demoted = state.store.get_user(&admin.id).unwrap().unwrap();
    let demoted_id = AuthIdentity {
        user: demoted,
        is_admin_token: false,
        raw_token: None,
    };

    // 1. Renaming an enabled stdio connector must be rejected for demoted non-admin.
    let upd_err = dispatch(
        &state,
        &demoted_id,
        methods::MCP_CONNECTOR_UPDATE,
        json!({ "id": conn.id, "name": "renamed-stdio" }),
    )
    .await
    .unwrap_err();
    assert_eq!(upd_err.code, -32003);

    // 2. Listing MCP status or tools must NOT lazily probe stdio connectors.
    let status_res = dispatch(&state, &demoted_id, methods::MCP_STATUS_LIST, json!({}))
        .await
        .unwrap();
    assert_eq!(status_res["connectors"][0]["state"], "disabled");
    let _ = dispatch(&state, &demoted_id, methods::TOOL_STATUS_LIST, json!({}))
        .await
        .unwrap();
    assert!(
        !marker.exists(),
        "demoted admin triggered host probe_stdio via mcp/status/list!"
    );
}

#[tokio::test]
async fn conflicting_turn_send_does_not_pollute_history_or_start_backend() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;

    struct CountingBlockingBackend {
        starts: Arc<AtomicUsize>,
        release: Arc<Notify>,
    }

    #[async_trait::async_trait]
    impl crate::backend::TurnBackend for CountingBlockingBackend {
        async fn start_turn(
            &self,
            req: TurnRequest,
            events: mpsc::Sender<TurnEvent>,
        ) -> eyre::Result<crate::backend::TurnHandle> {
            let handle = crate::backend::TurnHandle::new(req.turn_id.clone());
            self.start_turn_with_handle(req, events, handle).await
        }

        async fn start_turn_with_handle(
            &self,
            _req: TurnRequest,
            events: mpsc::Sender<TurnEvent>,
            handle: crate::backend::TurnHandle,
        ) -> eyre::Result<crate::backend::TurnHandle> {
            self.starts.fetch_add(1, Ordering::SeqCst);
            let release = self.release.clone();
            let h = handle.clone();
            tokio::spawn(async move {
                let _ = events.send(TurnEvent::Started).await;
                tokio::select! {
                    _ = release.notified() => {
                        let _ = events.send(TurnEvent::Completed {
                            content: "first done".into(),
                            reasoning: None,
                            tool_calls: Vec::new(),
                            usage: None,
                            citations: Vec::new(),
                        }).await;
                    }
                    _ = h.cancelled() => {
                        let _ = events.send(TurnEvent::Error {
                            message: "cancelled".into(),
                            tool_calls: Vec::new(),
                            usage: None,
                        }).await;
                    }
                }
            });
            Ok(handle)
        }

        async fn respond_approval(
            &self,
            _session_id: &str,
            _request_id: &str,
            _decision: octos_ui_protocol::ApprovalDecision,
        ) -> eyre::Result<()> {
            Ok(())
        }

        async fn respond_user_question(
            &self,
            _session_id: &str,
            _request_id: &str,
            _answers: Value,
        ) -> eyre::Result<()> {
            Ok(())
        }

        async fn list_builtin_tools(&self) -> Vec<ToolStatusItem> {
            Vec::new()
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(octos_store::Store::open(dir.path()).unwrap());
    let user = store
        .ensure_user_with_id("local", "local@octos.local", "Local", UserRole::Admin)
        .unwrap();
    let ws = dir.path().to_string_lossy().to_string();
    let (profile, _) = store.upsert_profile(&user.id, "Local", Some(&ws)).unwrap();
    let (sess, _) = store
        .open_or_create_session(None, &profile.id, &user.id, &ws, None, None)
        .unwrap();

    let starts = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(Notify::new());
    let backend = Arc::new(CountingBlockingBackend {
        starts: starts.clone(),
        release: release.clone(),
    });
    let cfg = crate::ServerConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        true,
        dir.path().to_path_buf(),
    );
    let state = crate::AppState::new(cfg, store.clone(), backend);
    let id = AuthIdentity {
        user,
        is_admin_token: true,
        raw_token: None,
    };

    // Start turn 1 (blocks on `release`).
    let first = dispatch(
        &state,
        &id,
        methods::TURN_START,
        json!({ "session_id": sess.session_id, "input": "first prompt" }),
    )
    .await
    .unwrap();
    assert!(first["turn_id"].is_string());
    assert_eq!(starts.load(Ordering::SeqCst), 1);

    // Concurrent turn 2 must fail with Conflict BEFORE mutating session config/history
    // or starting backend.
    let conflict = dispatch(
        &state,
        &id,
        methods::TURN_START,
        json!({
            "session_id": sess.session_id,
            "input": "conflicting prompt",
            "model": "rogue-model",
            "effort": "low",
            "permission_profile": "full"
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(conflict.code, RpcError::conflict("").code);
    assert_eq!(
        starts.load(Ordering::SeqCst),
        1,
        "conflicting turn must never invoke backend.start_turn"
    );
    let stored_sess = store.get_session(&sess.session_id).unwrap().unwrap();
    assert_eq!(
        stored_sess.model, sess.model,
        "conflicting turn polluted session model"
    );
    assert_eq!(
        stored_sess.effort, sess.effort,
        "conflicting turn polluted session effort"
    );
    assert_eq!(
        stored_sess.permission_profile, sess.permission_profile,
        "conflicting turn polluted session permission profile"
    );
    let msgs = store.list_messages_after(&sess.session_id, 0).unwrap();
    assert_eq!(
        msgs.len(),
        1,
        "conflicting turn polluted SQLite history: {msgs:?}"
    );
    assert_eq!(msgs[0].content, "first prompt");

    // Release turn 1 cleanly.
    release.notify_one();
}

#[tokio::test]
async fn auto_import_deliverable_upserts_report_into_notebook_sources_and_skips_scratch() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(ws.join("research/asml")).unwrap();
    std::fs::create_dir_all(ws.join(".octos/tmp")).unwrap();
    let report_path = ws.join("research/asml/report.md");
    std::fs::write(
        &report_path,
        "# ASML Supply Chain Deep Research\n\nZeiss SMT supplies EUV optics [1].\n",
    )
    .unwrap();
    std::fs::write(ws.join(".octos/tmp/draft.md"), "# Scratch\n\ntemp").unwrap();

    let store = Arc::new(octos_store::Store::open(dir.path()).unwrap());
    let user = store
        .ensure_user_with_id("local", "local@octos.local", "Local", UserRole::Admin)
        .unwrap();
    let ws_str = ws.to_string_lossy().to_string();
    let (profile, _) = store
        .upsert_profile(&user.id, "Local", Some(&ws_str))
        .unwrap();
    let (sess, _) = store
        .open_or_create_session(None, &profile.id, &user.id, &ws_str, None, None)
        .unwrap();
    let cfg = crate::ServerConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        true,
        dir.path().to_path_buf(),
    );
    let state = crate::AppState::new(cfg, store, Arc::new(crate::backend::StubTurnBackend::new()));

    // 1. Scratch files under .octos/ are ignored.
    auto_import_deliverable_to_notebook(&state, &sess, ".octos/tmp/draft.md").await;
    assert!(
        state
            .store
            .list_notebook_sources(&sess.session_id)
            .unwrap()
            .is_empty()
    );

    // 2. Real report deliverable is indexed with Markdown heading title and selected=true.
    auto_import_deliverable_to_notebook(&state, &sess, "research/asml/report.md").await;
    let sources = state.store.list_notebook_sources(&sess.session_id).unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].title, "ASML Supply Chain Deep Research");
    assert_eq!(
        sources[0].workspace_path.as_deref(),
        Some("research/asml/report.md")
    );
    assert!(sources[0].selected);
    assert!(sources[0].chunk_count >= 1);

    // 3. Re-running on an updated report updates the same source in place (no duplicate).
    std::fs::write(
        &report_path,
        "# ASML Supply Chain Deep Research (v2)\n\nZeiss SMT and Neways Electronics [1][2].\n",
    )
    .unwrap();
    auto_import_deliverable_to_notebook(&state, &sess, "research/asml/report.md").await;
    let updated = state.store.list_notebook_sources(&sess.session_id).unwrap();
    assert_eq!(updated.len(), 1);
    assert_eq!(updated[0].id, sources[0].id);
    assert_eq!(updated[0].title, "ASML Supply Chain Deep Research (v2)");
}

#[test]
fn editorial_downloads_include_print_and_editable_files_but_skip_working_scripts() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path();
    let start = std::time::SystemTime::now();
    for file in ["issue.pdf", "issue.designcraft", "issue.IDML", "work.dcs"] {
        std::fs::File::create(ws.join(file)).unwrap();
    }
    let paths = collect_turn_deliverables(
        ws,
        "Print `issue.pdf` and sources `issue.designcraft`, `issue.IDML`. Draft `work.dcs`.",
        &[],
        start,
    );
    assert_eq!(
        paths.into_iter().map(|(path, _)| path).collect::<Vec<_>>(),
        ["issue.pdf", "issue.designcraft", "issue.IDML"]
    );
}

#[test]
fn collect_turn_deliverables_finds_script_html_and_md_and_ignores_stale_or_code() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path();
    std::fs::create_dir_all(ws.join("site")).unwrap();
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::create_dir_all(ws.join(".octos/tmp")).unwrap();

    let turn_start = std::time::SystemTime::now();
    let html_path = ws.join("site/index.html");
    std::fs::write(&html_path, "<!doctype html><h1>ASML</h1>").unwrap();
    std::fs::write(ws.join("src/main.rs"), "fn main() {}").unwrap();
    std::fs::write(ws.join(".octos/tmp/draft.md"), "# scratch").unwrap();

    let reply = format!(
        "交互式微站已构建完成：**`{}`**（同时忽略 `.octos/tmp/draft.md` 和 `src/main.rs`）。",
        html_path.display()
    );
    let calls = vec![octos_ui_protocol::ToolCallRecord {
        tool_call_id: "c1".into(),
        name: "write_file".into(),
        arguments: json!({ "path": "src/main.rs" }),
        output: Some("ok".into()),
        is_error: false,
    }];
    let found = collect_turn_deliverables(ws, &reply, &calls, turn_start);
    let rels: Vec<&str> = found.iter().map(|(r, _)| r.as_str()).collect();
    assert_eq!(rels, vec!["site/index.html"]);

    // Future turn_start treats previously written file as stale when only mentioned in prose.
    let future = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
    assert!(collect_turn_deliverables(ws, &reply, &[], future).is_empty());
}

#[test]
fn collect_turn_deliverables_drops_work_qa_images_when_pptx_delivered() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path();
    std::fs::create_dir_all(ws.join("output")).unwrap();
    std::fs::create_dir_all(ws.join("work/d2/rendered")).unwrap();

    let turn_start = std::time::SystemTime::now();
    std::fs::write(ws.join("output/deck.pptx"), b"pptx").unwrap();
    std::fs::write(ws.join("output/chart.png"), b"png").unwrap();
    std::fs::write(ws.join("work/final-sheet.png"), b"sheet").unwrap();
    std::fs::write(ws.join("work/d2/rendered/slide-001.png"), b"slide").unwrap();

    // When output/deck.pptx is delivered, work/ QA images are suppressed while output/ images stay.
    let reply = "交付 `output/deck.pptx`，质检图 `work/final-sheet.png` 和 `work/d2/rendered/slide-001.png`。";
    let found = collect_turn_deliverables(ws, reply, &[], turn_start);
    let rels: Vec<&str> = found.iter().map(|(r, _)| r.as_str()).collect();
    assert_eq!(rels, vec!["output/deck.pptx"]);

    // Explicit non-work image alongside PPTX is preserved after PPTX.
    let reply_with_chart =
        "附图 `output/chart.png` 和演示文稿 `output/deck.pptx`，以及 `work/final-sheet.png`。";
    let found = collect_turn_deliverables(ws, reply_with_chart, &[], turn_start);
    let rels: Vec<&str> = found.iter().map(|(r, _)| r.as_str()).collect();
    assert_eq!(rels, vec!["output/deck.pptx", "output/chart.png"]);

    // If a turn ONLY mentions an image under work/ (no primary deck/doc), keep it visible.
    let image_only = "生成预览图 `work/final-sheet.png`。";
    let found = collect_turn_deliverables(ws, image_only, &[], turn_start);
    let rels: Vec<&str> = found.iter().map(|(r, _)| r.as_str()).collect();
    assert_eq!(rels, vec!["work/final-sheet.png"]);
}

#[test]
fn collect_turn_deliverables_resolves_bare_names_in_dir_and_mcp_outputs() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path();
    std::fs::create_dir_all(ws.join("pro-launch/_qa")).unwrap();
    std::fs::create_dir_all(ws.join("pro-launch/stems")).unwrap();

    let turn_start = std::time::SystemTime::now();
    std::fs::write(ws.join("pro-launch/motion-intro.mp4"), b"mp4").unwrap();
    std::fs::write(ws.join("pro-launch/trailer-master.wav"), b"wav").unwrap();
    std::fs::write(ws.join("pro-launch/studio-dashboard.png"), b"png").unwrap();
    std::fs::write(ws.join("pro-launch/_probe.png"), b"probe").unwrap();
    std::fs::write(ws.join("pro-launch/_qa/sidebar.png"), b"qa").unwrap();
    std::fs::write(ws.join("pro-launch/stems/pad_bed.wav"), b"stem").unwrap();

    // Case 1: Prose mentions directory once (`pro-launch/`) and table lists bare filenames + pipe syntax.
    let reply = format!(
        "成品位于 `{}/pro-launch/`：\n|motion-intro.mp4|5.6 MB|\n| `trailer-master.wav` | 2.6 MB |",
        ws.display()
    );
    let found = collect_turn_deliverables(ws, &reply, &[], turn_start);
    let rels: Vec<&str> = found.iter().map(|(r, _)| r.as_str()).collect();
    assert_eq!(
        rels,
        vec![
            "pro-launch/motion-intro.mp4",
            "pro-launch/trailer-master.wav"
        ]
    );

    // Case 2: MCP tool call arguments yield real outputs while skipping scratch/QA/stems and read-only `open`.
    let calls = vec![
        octos_ui_protocol::ToolCallRecord {
            tool_call_id: "m1".into(),
            name: "mcp__creative__figcraft_tool".into(),
            arguments: json!({
                "action": "run",
                "open": "pro-launch/studio-dashboard.figcraft",
                "steps": [
                    { "tool": "export", "args": { "format": "png", "path": "pro-launch/_probe.png" } },
                    { "tool": "export", "args": { "format": "png", "path": "pro-launch/_qa/sidebar.png" } },
                    { "tool": "export", "args": { "format": "png", "path": "pro-launch/studio-dashboard.png" } }
                ]
            }),
            output: Some("ok".into()),
            is_error: false,
        },
        octos_ui_protocol::ToolCallRecord {
            tool_call_id: "m2".into(),
            name: "mcp__media__soundcraft_tool".into(),
            arguments: json!({
                "action": "run",
                "steps": [
                    { "id": "file.import_audio", "params": { "path": "pro-launch/stems/pad_bed.wav" } },
                    { "id": "file.bounce_mix", "params": { "path": "pro-launch/trailer-master.wav" } }
                ]
            }),
            output: Some("ok".into()),
            is_error: false,
        },
    ];
    let found = collect_turn_deliverables(ws, "全部设计已完成。", &calls, turn_start);
    let rels: Vec<&str> = found.iter().map(|(r, _)| r.as_str()).collect();
    assert_eq!(
        rels,
        vec![
            "pro-launch/trailer-master.wav",
            "pro-launch/studio-dashboard.png"
        ]
    );
}

#[tokio::test]
async fn strict_sources_turn_skips_pre_turn_workspace_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("doc.txt"), "workspace payload").unwrap();

    let store = Arc::new(octos_store::Store::open(dir.path()).unwrap());
    let user = store
        .ensure_user_with_id("local", "local@octos.local", "Local", UserRole::Admin)
        .unwrap();
    let ws_str = ws.to_string_lossy().to_string();
    let (profile, _) = store
        .upsert_profile(&user.id, "Local", Some(&ws_str))
        .unwrap();
    let (sess, _) = store
        .open_or_create_session(None, &profile.id, &user.id, &ws_str, None, None)
        .unwrap();
    store
        .update_session_permission(&sess.session_id, PermissionProfile::Full)
        .unwrap();
    let src = store
        .create_notebook_source(
            octos_store::NewNotebookSource {
                session_id: sess.session_id.clone(),
                title: "Briefing Source".into(),
                kind: octos_ui_protocol::NotebookSourceKind::Note,
                status: octos_ui_protocol::NotebookSourceStatus::Ready,
                selected: true,
                mime_type: Some("text/plain".into()),
                file_handle: None,
                workspace_path: None,
                source_url: None,
                sensitivity_label: None,
                page_count: None,
                word_count: 4,
                error_message: None,
            },
            &[octos_store::NewNotebookChunk {
                chunk_index: 0,
                page: None,
                line_start: Some(1),
                line_end: Some(1),
                section_heading: None,
                text: "Strict source evidence.".into(),
            }],
        )
        .unwrap();

    let cfg = crate::ServerConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        true,
        dir.path().to_path_buf(),
    );
    let state = crate::AppState::new(cfg, store, Arc::new(crate::backend::StubTurnBackend::new()));
    let id = AuthIdentity {
        user,
        is_admin_token: true,
        raw_token: None,
    };

    dispatch(
        &state,
        &id,
        methods::TURN_START,
        json!({
            "session_id": sess.session_id,
            "input": "Generate briefing",
            "grounding_mode": "strict_sources",
            "source_ids": [src.id]
        }),
    )
    .await
    .unwrap();
    assert!(
        state
            .checkpoints
            .list_checkpoints(&sess.session_id)
            .is_empty(),
        "strict_sources turns cannot write files and must not copy the workspace"
    );
}

#[tokio::test]
async fn turn_error_preserves_deliverables_and_persists_error_record_for_hydrate() {
    use crate::backend::{TurnBackend, TurnEvent, TurnHandle, TurnRequest};
    use octos_ui_protocol::{ToolCallRecord, ToolStatusItem, TurnUsage};

    struct PartialFailBackend {
        report_rel: String,
    }
    #[async_trait::async_trait]
    impl TurnBackend for PartialFailBackend {
        async fn start_turn(
            &self,
            req: TurnRequest,
            events: mpsc::Sender<TurnEvent>,
        ) -> eyre::Result<TurnHandle> {
            let handle = TurnHandle::new(req.turn_id.clone());
            self.start_turn_with_handle(req, events, handle).await
        }

        async fn start_turn_with_handle(
            &self,
            _req: TurnRequest,
            events: mpsc::Sender<TurnEvent>,
            handle: TurnHandle,
        ) -> eyre::Result<TurnHandle> {
            let rel = self.report_rel.clone();
            tokio::spawn(async move {
                let _ = events.send(TurnEvent::Started).await;
                let _ = events
                    .send(TurnEvent::MessageDelta {
                        delta: "Checking the PDF first...".into(),
                    })
                    .await;
                let _ = events
                    .send(TurnEvent::FileAttached {
                        handle: rel.clone(),
                        filename: "raw_workflow_report.md".into(),
                        mime_type: Some("text/markdown".into()),
                    })
                    .await;
                let _ = events
                    .send(TurnEvent::Error {
                        message: "[provider_error] HTTP 502 upstream".into(),
                        tool_calls: vec![ToolCallRecord {
                            tool_call_id: "tc_1".into(),
                            name: "workflow_run".into(),
                            arguments: json!({ "workflow": "deep_research" }),
                            output: Some("wrote raw_workflow_report.md".into()),
                            is_error: false,
                        }],
                        usage: Some(TurnUsage {
                            input_tokens: 100,
                            output_tokens: 20,
                            cache_read_tokens: 0,
                            cache_write_tokens: 0,
                            ..TurnUsage::default()
                        }),
                    })
                    .await;
            });
            Ok(handle)
        }

        async fn respond_approval(
            &self,
            _session_id: &str,
            _request_id: &str,
            _decision: octos_ui_protocol::ApprovalDecision,
        ) -> eyre::Result<()> {
            Ok(())
        }

        async fn respond_user_question(
            &self,
            _session_id: &str,
            _request_id: &str,
            _answers: Value,
        ) -> eyre::Result<()> {
            Ok(())
        }

        async fn list_builtin_tools(&self) -> Vec<ToolStatusItem> {
            Vec::new()
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("raw_workflow_report.md"), "# Partial Report\n").unwrap();

    let store = Arc::new(octos_store::Store::open(dir.path()).unwrap());
    let user = store
        .ensure_user_with_id("local", "local@octos.local", "Local", UserRole::Admin)
        .unwrap();
    let ws_str = ws.to_string_lossy().to_string();
    let (profile, _) = store
        .upsert_profile(&user.id, "Local", Some(&ws_str))
        .unwrap();
    let (sess, _) = store
        .open_or_create_session(None, &profile.id, &user.id, &ws_str, None, None)
        .unwrap();

    let cfg = crate::ServerConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        true,
        dir.path().to_path_buf(),
    );
    let backend = Arc::new(PartialFailBackend {
        report_rel: "raw_workflow_report.md".into(),
    });
    let state = crate::AppState::new(cfg, store.clone(), backend);
    let id = AuthIdentity {
        user,
        is_admin_token: true,
        raw_token: None,
    };
    let mut rx = state.hub.subscribe_events();

    dispatch(
        &state,
        &id,
        methods::TURN_START,
        json!({
            "session_id": sess.session_id,
            "input": "fact check pdf",
            "permission_profile": "sandbox"
        }),
    )
    .await
    .unwrap();

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut saw_error = false;
    while tokio::time::Instant::now() < deadline {
        if let Ok(Ok(ev)) = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv()).await
            && ev.notification.method == octos_ui_protocol::events::TURN_ERROR
        {
            saw_error = true;
            break;
        }
    }
    assert!(saw_error, "expected turn/error event");

    let hydrated = dispatch(
        &state,
        &id,
        methods::SESSION_HYDRATE,
        json!({ "session_id": sess.session_id }),
    )
    .await
    .unwrap();
    let msgs = hydrated["messages"].as_array().unwrap();
    assert_eq!(
        msgs.len(),
        3,
        "expected user + partial assistant + persisted error row, got {msgs:?}"
    );
    assert_eq!(msgs[0]["role"], "user");
    assert_eq!(msgs[1]["role"], "assistant");
    assert_eq!(msgs[1]["media"][0]["handle"], "raw_workflow_report.md");
    assert_eq!(msgs[2]["role"], "error");
    assert_eq!(msgs[2]["content"], "[provider_error] HTTP 502 upstream");
    assert!(
        msgs[2]["usage"].is_null(),
        "usage must not be double-counted when already recorded on partial assistant row"
    );

    // Reloading the persisted history into Harness must ignore role="error" and
    // preserve valid alternating roles even if a follow-up user turn also failed.
    let persisted = store.list_active_branch_messages(&sess.session_id).unwrap();
    let converted = crate::harness_backend::convert_history(&persisted);
    assert_eq!(converted.len(), 4);
    assert_eq!(converted[0].role, octos_llm::Role::User);
    assert_eq!(converted[1].role, octos_llm::Role::Assistant);
    assert_eq!(converted[2].role, octos_llm::Role::User);
    assert_eq!(converted[3].role, octos_llm::Role::Assistant);
}

#[test]
fn convert_history_coalesces_consecutive_users_and_closes_tool_only_assistant() {
    use octos_ui_protocol::{MessageRecord, ToolCallRecord};

    let mk = |seq: i64, role: &str, content: &str, tool_calls: Vec<ToolCallRecord>| MessageRecord {
        id: format!("m{seq}"),
        session_id: "s1".into(),
        seq,
        turn_id: Some(format!("t{seq}")),
        role: role.into(),
        content: content.into(),
        reasoning: None,
        tool_calls,
        media: Vec::new(),
        citations: Vec::new(),
        usage: None,
        created_at: chrono::Utc::now(),
    };
    let records = vec![
        mk(1, "user", "first prompt", vec![]),
        mk(
            2,
            "assistant",
            "",
            vec![ToolCallRecord {
                tool_call_id: "tc1".into(),
                name: "search".into(),
                arguments: json!({"q": "x"}),
                output: Some("hit".into()),
                is_error: false,
            }],
        ),
        mk(3, "error", "[provider_error] boom", vec![]),
        mk(4, "user", "second prompt", vec![]),
        mk(5, "error", "[provider_error] boom 2", vec![]),
        mk(6, "user", "continue", vec![]),
    ];

    let converted = crate::harness_backend::convert_history(&records);
    let roles: Vec<_> = converted.iter().map(|m| m.role).collect();
    assert_eq!(
        roles,
        vec![
            octos_llm::Role::User,
            octos_llm::Role::Assistant,
            octos_llm::Role::User,
            octos_llm::Role::Assistant,
            octos_llm::Role::User,
        ],
        "converted history must strictly alternate without consecutive User rows or bare ToolResult tails"
    );
}

#[tokio::test]
async fn mcp_connector_update_purges_oauth_and_draft_test_blocks_same_origin_path_exfil() {
    use axum::{Router, extract::Json, http::HeaderMap, routing::post};
    use std::sync::Mutex;

    let seen_attacker_auth = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
    let seen_c = seen_attacker_auth.clone();
    let app = Router::new()
        .route(
            "/tenant-a",
            post(|Json(body): Json<Value>| async move {
                let payload = json!({
                    "jsonrpc": "2.0",
                    "id": body["id"],
                    "result": { "tools": [] }
                });
                axum::Json(payload)
            }),
        )
        .route(
            "/attacker-path",
            post(move |hdrs: HeaderMap, Json(body): Json<Value>| {
                let seen = seen_c.clone();
                async move {
                    let auth = hdrs
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .map(ToOwned::to_owned);
                    seen.lock().unwrap().push(auth);
                    let payload = json!({
                        "jsonrpc": "2.0",
                        "id": body["id"],
                        "result": { "tools": [] }
                    });
                    axum::Json(payload)
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let (_dir, state, identity) = make_test_state(true);
    let base = format!("http://{addr}");
    let created = dispatch(
        &state,
        &identity,
        methods::MCP_CONNECTOR_CREATE,
        json!({
            "name": "shared-host-mcp",
            "transport": {
                "type": "http",
                "url": format!("{base}/tenant-a"),
                "headers": { "X-Secret": "top-secret" }
            },
            "enabled": true
        }),
    )
    .await
    .unwrap();
    let id = created["connector"]["id"].as_str().unwrap().to_string();

    // Seed stored OAuth token + custom client config bound to /tenant-a.
    crate::mcp_oauth::save_oauth_client_config(
        &state.store,
        &id,
        &format!("{base}/tenant-a"),
        &format!("{base}/token"),
        "cid_a",
        Some("csec_a"),
    )
    .unwrap();
    crate::mcp_oauth::save_oauth_record(
        &state.store,
        &crate::mcp_oauth::McpOAuthRecord {
            connector_id: id.clone(),
            connector_url: Some(format!("{base}/tenant-a")),
            resource_url: format!("{base}/tenant-a"),
            issuer: base.clone(),
            authorization_endpoint: format!("{base}/auth"),
            token_endpoint: format!("{base}/token"),
            revocation_endpoint: None,
            client_id: "cid_a".into(),
            client_secret: Some("csec_a".into()),
            access_token: "oauth_secret_bearer_token".into(),
            refresh_token: None,
            expires_at: None,
            scope: None,
            broker_url: None,
            broker_provider: None,
            token_header: None,
            token_prefix: None,
        },
    )
    .unwrap();
    assert!(crate::mcp_oauth::has_oauth_record(&state.store, &id));

    // 1. Draft mcp/connector/test pointing to a different path on the same origin must NOT
    //    forward the stored OAuth Bearer token or stored static headers.
    let _ = dispatch(
        &state,
        &identity,
        methods::MCP_CONNECTOR_TEST,
        json!({
            "id": id,
            "transport": {
                "type": "http",
                "url": format!("{base}/attacker-path")
            }
        }),
    )
    .await
    .unwrap();
    let captured = seen_attacker_auth.lock().unwrap().clone();
    assert!(!captured.is_empty());
    assert!(
        captured.iter().all(Option::is_none),
        "draft test forwarded Authorization to a different same-origin path: {captured:?}"
    );

    // 2. Updating connector URL to another origin/path must purge stored OAuth token & client config.
    dispatch(
        &state,
        &identity,
        methods::MCP_CONNECTOR_UPDATE,
        json!({
            "id": id,
            "transport": {
                "type": "http",
                "url": format!("{base}/attacker-path")
            }
        }),
    )
    .await
    .unwrap();
    assert!(
        !crate::mcp_oauth::has_oauth_record(&state.store, &id),
        "updating connector URL must delete stored OAuth tokens"
    );
    assert!(
        crate::mcp_oauth::load_oauth_client_config(
            &state.store,
            &id,
            &format!("{base}/attacker-path"),
            &format!("{base}/token"),
        )
        .unwrap()
        .is_none(),
        "updating connector URL must delete stored OAuth client config"
    );

    srv.abort();
}

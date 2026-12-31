use super::routes::*;
use super::tests::ScriptedProvider;
use super::*;
use futures::stream::{self, BoxStream};
use octos_harness::AgentConfig;
use octos_llm::{
    Block, Effort, Event, FallbackProvider, HttpProvider, NamedProvider, Request, StopReason,
    ToolCall,
};
use octos_store::LlmRouteSecret;
use serde_json::json;
use std::sync::atomic::AtomicUsize;

#[tokio::test]
async fn turn_limits_follow_provider_model_and_current_effort() {
    let route = |model: &str| {
        HttpProvider::new(Protocol::OpenAi, "http://127.0.0.1:8000/v1", None, model).unwrap()
    };
    let short_output = route("dashscope/qwen-long-latest");
    let deepseek = route("DeepSeek-V4.1-Flash");
    let custom = route("custom-local-model");
    for (provider, effort, context, output) in [
        (&short_output, None, 10_000_000, 8_192),
        (&deepseek, Some(Effort::Low), 1_048_576, 16_384),
        (&deepseek, Some(Effort::Medium), 1_048_576, 32_768),
        (&deepseek, Some(Effort::High), 1_048_576, 65_536),
        (&custom, None, 65_536, 16_384),
        (&short_output, Some(Effort::Max), 10_000_000, 8_192),
    ] {
        let config = turn_config(provider, None, effort).await;
        assert_eq!(config.context_window, context);
        assert_eq!(config.model.max_output_tokens, output);
        assert_eq!(config.model.effort, effort);
    }
}

#[test]
fn router_limits_use_the_endpoint_without_changing_other_routes() {
    let model = "minimax/minimax-m4";
    let url = parse_protocol("trustedrouter").1;
    let id = catalog_model_id(url, model);
    assert_eq!(resolve_turn_limits(Some(&id), None, None).0, 1_048_576);
    assert_eq!(catalog_model_id(url, &id), id);
    assert_eq!(catalog_model_id("", model), model);
    assert_eq!(catalog_model_id("https://example.org/v1", model), model);
    assert_eq!(
        catalog_model_id(
            parse_protocol("scrokroad").1,
            "deepseek-v4.1-flash-uncensored"
        ),
        "scrokroad/deepseek-v4.1-flash-uncensored"
    );
    let aiapi_id = catalog_model_id(parse_protocol("aiapi-network").1, "glm-5.3-flash");
    assert_eq!(aiapi_id, "aiapi-network/glm-5.3-flash");
    assert_eq!(
        resolve_turn_limits(Some(&aiapi_id), None, None).0,
        1_048_576
    );
    // OrcaRouter & NVIDIA endpoints resolve their own catalog caps instead of colliding leaves.
    let orca_id = catalog_model_id("https://api.orcarouter.ai/v1", "kimi/kimi-k2.6");
    assert_eq!(orca_id, "orcarouter/kimi/kimi-k2.6");
    assert_eq!(
        resolve_turn_limits(Some(&orca_id), None, None),
        (262_144, 32_768)
    );
    assert_eq!(
        octos_llm::model_limits(&orca_id).unwrap().max_output_tokens,
        32_768
    );
    let nvidia_id = catalog_model_id(
        "https://integrate.api.nvidia.com/v1",
        "deepseek-ai/deepseek-v4-flash",
    );
    assert_eq!(nvidia_id, "nvidia/deepseek-ai/deepseek-v4-flash");
    assert_eq!(
        octos_llm::model_limits(&nvidia_id)
            .unwrap()
            .max_output_tokens,
        384_000
    );
    let hopscotch_id = catalog_model_id("https://api.hopscotchlabs.ai/v1", "z-ai/glm-5.3");
    let martllm_id = catalog_model_id("https://api.martllm.com/v1", "z-ai/glm-5.3");
    assert_eq!(
        octos_llm::model_limits(&hopscotch_id)
            .unwrap()
            .max_output_tokens,
        128_000
    );
    assert_eq!(
        octos_llm::model_limits(&martllm_id)
            .unwrap()
            .max_output_tokens,
        131_072
    );
    // Already-qualified IDs and custom URLs are preserved without double-prefixing.
    assert_eq!(
        catalog_model_id("https://api.orcarouter.ai/v1", "orcarouter/kimi/kimi-k2.6"),
        "orcarouter/kimi/kimi-k2.6"
    );
    assert_eq!(
        catalog_model_id("https://custom.proxy.example/v1", "kimi/kimi-k2.6"),
        "kimi/kimi-k2.6"
    );
}

#[test]
fn turn_limits_respect_catalog_and_server_env_overrides() {
    let defaults = AgentConfig::default();

    // Cataloged models pick up their catalog limits (bounded by window/4).
    let (ctx, out) = resolve_turn_limits(Some("dashscope/qwen-long-latest"), None, None);
    assert_eq!(ctx, 10_000_000);
    assert_eq!(out, 8_192);
    let (ctx, out) = resolve_turn_limits(Some("anthropic/claude-opus-4-6"), None, None);
    assert_eq!(ctx, 1_000_000);
    assert_eq!(out, 128_000);
    assert_eq!(
        resolve_turn_limits(Some("anthropic/claude-opus-4-6"), Some("65536"), None),
        (65_536, 16_384)
    );

    // Uncataloged model falls back to AgentConfig defaults.
    assert_eq!(
        resolve_turn_limits(Some("custom-local-model"), None, None),
        (defaults.context_window, defaults.model.max_output_tokens)
    );

    // Server env overrides cap paid models or match self-hosted deployment windows.
    assert_eq!(
        resolve_turn_limits(
            Some("dashscope/qwen-long-latest"),
            Some("131072"),
            Some("8192")
        ),
        (131_072, 8_192)
    );
    assert_eq!(
        resolve_turn_limits(Some("custom-local-model"), Some("32768"), Some("4096")),
        (32_768, 4_096)
    );

    // Zero, blank, or unparseable overrides are ignored safely.
    assert_eq!(
        resolve_turn_limits(Some("claude-3-haiku-20240307"), Some("0"), Some("nope")),
        (200_000, 4_096)
    );
}

#[tokio::test]
async fn allow_session_persists_tool_scope_and_auto_resolves_after_restart() {
    struct RepeatingWriteProvider {
        step: AtomicUsize,
    }

    impl LlmProvider for RepeatingWriteProvider {
        fn stream(&self, _request: Request) -> BoxStream<'static, Result<Event, octos_llm::Error>> {
            let n = self.step.fetch_add(1, Ordering::SeqCst);
            if n.is_multiple_of(2) {
                let call = ToolCall {
                    id: format!("call_{n}"),
                    name: "write_file".into(),
                    arguments: json!({ "path": "hello.txt", "content": "hi from harness" }),
                    signature: None,
                    invalid_arguments: false,
                };
                Box::pin(stream::iter(vec![Ok(Event::Done {
                    reason: StopReason::ToolUse,
                    blocks: vec![Block::ToolCall(call)],
                })]))
            } else {
                Box::pin(stream::iter(vec![
                    Ok(Event::TextDelta("Wrote hello.txt".into())),
                    Ok(Event::Done {
                        reason: StopReason::EndTurn,
                        blocks: vec![Block::Text {
                            text: "Wrote hello.txt".into(),
                        }],
                    }),
                ]))
            }
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    let store = Arc::new(octos_store::Store::open(dir.path()).unwrap());
    let mut cfg = crate::ServerConfig::new("127.0.0.1:0".parse().unwrap(), true, ws.clone());
    cfg.allow_missing_connect_info_for_tests = true;

    // First server instance: Turn 1 requests write_file -> user approves AllowSession with blank scope.
    let backend1 = Arc::new(HarnessTurnBackend::with_provider(Arc::new(
        RepeatingWriteProvider {
            step: AtomicUsize::new(0),
        },
    )));
    let state1 = crate::AppState::new(cfg.clone(), store.clone(), backend1);
    let user = store
        .ensure_user_with_id(
            "usr_scope",
            "scope@octos.local",
            "Owner",
            octos_ui_protocol::UserRole::Admin,
        )
        .unwrap();
    let identity = crate::AuthIdentity {
        user: user.clone(),
        is_admin_token: false,
        raw_token: None,
    };
    let (sess, _) = store
        .open_or_create_session(
            None,
            &user.id,
            &user.id,
            &ws.to_string_lossy(),
            None,
            Some("Persistent Scopes"),
        )
        .unwrap();

    let mut ev_rx1 = state1.hub.subscribe_events();
    crate::rpc::dispatch(
        &state1,
        &identity,
        octos_ui_protocol::methods::TURN_START,
        json!({
            "session_id": sess.session_id,
            "input": "write file turn 1",
            "permission_profile": "sandbox"
        }),
    )
    .await
    .unwrap();

    let mut saw_requested_1 = false;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        let ev = tokio::time::timeout(std::time::Duration::from_secs(2), ev_rx1.recv())
            .await
            .unwrap()
            .unwrap();
        if ev.session_id != sess.session_id {
            continue;
        }
        if ev.notification.method == octos_ui_protocol::events::APPROVAL_REQUESTED {
            saw_requested_1 = true;
            let req_id = ev.notification.params["payload"]["request_id"]
                .as_str()
                .unwrap()
                .to_string();
            // Omit/blank `scope`: server must resolve and persist the tool name (`write_file`).
            crate::rpc::dispatch(
                &state1,
                &identity,
                octos_ui_protocol::methods::APPROVAL_RESPOND,
                json!({
                    "session_id": sess.session_id,
                    "request_id": req_id,
                    "decision": "allow_session",
                    "scope": "   "
                }),
            )
            .await
            .unwrap();
        } else if ev.notification.method == octos_ui_protocol::events::TURN_COMPLETED {
            break;
        }
    }
    assert!(saw_requested_1);

    // Persisted scope is visible in approval/scopes/list and session/hydrate.
    let scopes_res = crate::rpc::dispatch(
        &state1,
        &identity,
        octos_ui_protocol::methods::APPROVAL_SCOPES_LIST,
        json!({ "session_id": sess.session_id }),
    )
    .await
    .unwrap();
    let scopes: Vec<&str> = scopes_res["scopes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["scope"].as_str())
        .collect();
    assert_eq!(scopes, vec!["write_file"]);

    // Autonomous goal bound to the same session on the SAME running `state1`
    // (with `write_file` already cached in `state1.backend.session_allowed_tools`)
    // must STILL strictly auto-deny `write_file` because `allow_saved_approval_scopes = false`.
    let goal_created = crate::rpc::dispatch(
        &state1,
        &identity,
        octos_ui_protocol::methods::GOAL_CREATE,
        json!({
            "title": "Check goal approval denial",
            "prompt": "Try writing hello.txt",
            "session_id": sess.session_id,
            "max_turns": 1
        }),
    )
    .await
    .unwrap();
    let goal_id = goal_created["goal"]["id"].as_str().unwrap().to_string();
    std::fs::remove_file(ws.join("hello.txt")).unwrap();
    let mut goal_ev_rx = state1.hub.subscribe_events();
    let goal_res = crate::goal::run_goal_once(&state1, &goal_id, None)
        .await
        .unwrap();
    assert_eq!(goal_res.turns_run, 1);
    assert!(
        !ws.join("hello.txt").exists(),
        "autonomous goal on same running server must deny write_file even when session has in-memory & persisted interactive approval scopes"
    );
    let mut saw_goal_deny = false;
    let mut saw_goal_auto = false;
    while let Ok(ev) = goal_ev_rx.try_recv() {
        if ev.session_id == sess.session_id {
            if ev.notification.method == octos_ui_protocol::events::APPROVAL_DECIDED
                && ev.notification.params["payload"]["decision"] == "deny"
            {
                saw_goal_deny = true;
            }
            if ev.notification.method == octos_ui_protocol::events::APPROVAL_AUTO_RESOLVED {
                saw_goal_auto = true;
            }
        }
    }
    assert!(
        saw_goal_deny && !saw_goal_auto,
        "autonomous goal must emit approval/decided(deny) and never auto-resolve"
    );

    // Subsequent interactive turn on the SAME `state1` still retains the saved scope.
    let mut interactive_ev_rx = state1.hub.subscribe_events();
    crate::rpc::dispatch(
        &state1,
        &identity,
        octos_ui_protocol::methods::TURN_START,
        json!({
            "session_id": sess.session_id,
            "input": "write file turn 2 on same server",
            "permission_profile": "sandbox"
        }),
    )
    .await
    .unwrap();
    let mut saw_same_server_auto = false;
    let deadline_same = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline_same {
        let ev = tokio::time::timeout(std::time::Duration::from_secs(2), interactive_ev_rx.recv())
            .await
            .unwrap()
            .unwrap();
        if ev.session_id != sess.session_id {
            continue;
        }
        if ev.notification.method == octos_ui_protocol::events::APPROVAL_AUTO_RESOLVED {
            saw_same_server_auto = true;
        } else if ev.notification.method == octos_ui_protocol::events::TURN_COMPLETED {
            break;
        }
    }
    assert!(
        saw_same_server_auto && ws.join("hello.txt").exists(),
        "interactive turn on same server must keep saved approval scope intact after autonomous goal"
    );
    std::fs::remove_file(ws.join("hello.txt")).unwrap();

    // Simulate server restart: brand-new HarnessTurnBackend + AppState on the same SQLite store.
    let backend2 = Arc::new(HarnessTurnBackend::with_provider(Arc::new(
        ScriptedProvider {
            step: AtomicUsize::new(0),
        },
    )));
    let state2 = crate::AppState::new(cfg, store.clone(), backend2);
    let mut ev_rx2 = state2.hub.subscribe_events();

    crate::rpc::dispatch(
        &state2,
        &identity,
        octos_ui_protocol::methods::TURN_START,
        json!({
            "session_id": sess.session_id,
            "input": "write file turn 2 after restart",
            "permission_profile": "sandbox"
        }),
    )
    .await
    .unwrap();

    let mut saw_requested_2 = false;
    let mut auto_resolved_scope = None;
    let mut saw_completed_2 = false;
    let deadline2 = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline2 {
        let ev = tokio::time::timeout(std::time::Duration::from_secs(2), ev_rx2.recv())
            .await
            .unwrap()
            .unwrap();
        if ev.session_id != sess.session_id {
            continue;
        }
        if ev.notification.method == octos_ui_protocol::events::APPROVAL_REQUESTED {
            saw_requested_2 = true;
        } else if ev.notification.method == octos_ui_protocol::events::APPROVAL_AUTO_RESOLVED {
            auto_resolved_scope = ev.notification.params["payload"]["scope"]
                .as_str()
                .map(ToOwned::to_owned);
        } else if ev.notification.method == octos_ui_protocol::events::TURN_COMPLETED {
            saw_completed_2 = true;
            break;
        }
    }
    assert!(saw_completed_2);
    assert!(
        !saw_requested_2,
        "persisted approval scope must auto-resolve without prompting again"
    );
    assert_eq!(auto_resolved_scope.as_deref(), Some("write_file"));
}

#[tokio::test]
async fn user_question_end_to_end_cross_session_check_cancel_and_goal_isolation() {
    struct QuestionProvider {
        step: AtomicUsize,
        seen_tools: Arc<StdMutex<Vec<Vec<String>>>>,
        seen_tool_outputs: Arc<StdMutex<Vec<String>>>,
    }

    impl LlmProvider for QuestionProvider {
        fn stream(&self, request: Request) -> BoxStream<'static, Result<Event, octos_llm::Error>> {
            self.seen_tools
                .lock()
                .unwrap()
                .push(request.tools.iter().map(|t| t.name.clone()).collect());
            for msg in &request.messages {
                for b in &msg.blocks {
                    if let Block::ToolResult { name, content, .. } = b
                        && name == "ask_user"
                    {
                        for c in content {
                            if let Block::Text { text } = c {
                                self.seen_tool_outputs.lock().unwrap().push(text.clone());
                            }
                        }
                    }
                }
            }
            let n = self.step.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                let call = ToolCall {
                    id: "ask_1".into(),
                    name: "ask_user".into(),
                    arguments: json!({
                        "questions": [{
                            "id": "target",
                            "question": "Which deploy target?",
                            "options": ["staging", "prod"],
                            "multi_select": false
                        }]
                    }),
                    signature: None,
                    invalid_arguments: false,
                };
                Box::pin(stream::iter(vec![Ok(Event::Done {
                    reason: StopReason::ToolUse,
                    blocks: vec![Block::ToolCall(call)],
                })]))
            } else {
                Box::pin(stream::iter(vec![
                    Ok(Event::TextDelta("Deploying to staging".into())),
                    Ok(Event::Done {
                        reason: StopReason::EndTurn,
                        blocks: vec![Block::Text {
                            text: "Deploying to staging".into(),
                        }],
                    }),
                ]))
            }
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    let store = Arc::new(octos_store::Store::open(dir.path()).unwrap());
    let mut cfg = crate::ServerConfig::new("127.0.0.1:0".parse().unwrap(), true, ws.clone());
    cfg.allow_missing_connect_info_for_tests = true;

    let seen_tools = Arc::new(StdMutex::new(Vec::new()));
    let seen_outputs = Arc::new(StdMutex::new(Vec::new()));
    let backend = Arc::new(HarnessTurnBackend::with_provider(Arc::new(
        QuestionProvider {
            step: AtomicUsize::new(0),
            seen_tools: seen_tools.clone(),
            seen_tool_outputs: seen_outputs.clone(),
        },
    )));
    let state = crate::AppState::new(cfg.clone(), store.clone(), backend.clone());
    let user = store
        .ensure_user_with_id(
            "usr_q",
            "q@octos.local",
            "Owner",
            octos_ui_protocol::UserRole::Admin,
        )
        .unwrap();
    let identity = crate::AuthIdentity {
        user: user.clone(),
        is_admin_token: false,
        raw_token: None,
    };
    let (victim_sess, _) = store
        .open_or_create_session(
            None,
            &user.id,
            &user.id,
            &ws.to_string_lossy(),
            None,
            Some("Victim Q"),
        )
        .unwrap();
    let (other_sess, _) = store
        .open_or_create_session(
            None,
            &user.id,
            &user.id,
            &ws.to_string_lossy(),
            None,
            Some("Other Q"),
        )
        .unwrap();

    let mut events_rx = state.hub.subscribe_events();
    crate::rpc::dispatch(
        &state,
        &identity,
        octos_ui_protocol::methods::TURN_START,
        json!({
            "session_id": victim_sess.session_id,
            "input": "deploy app",
            "permission_profile": "sandbox"
        }),
    )
    .await
    .unwrap();

    let mut saw_approval_req = false;
    let mut saw_question_req = false;
    let mut saw_question_answered = false;
    let mut saw_completed = false;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        let ev = tokio::time::timeout(std::time::Duration::from_secs(2), events_rx.recv())
            .await
            .unwrap()
            .unwrap();
        if ev.session_id != victim_sess.session_id {
            continue;
        }
        if ev.notification.method == octos_ui_protocol::events::APPROVAL_REQUESTED {
            saw_approval_req = true;
        } else if ev.notification.method == octos_ui_protocol::events::USER_QUESTION_REQUESTED {
            saw_question_req = true;
            let payload = &ev.notification.params["payload"];
            let req_id = payload["request_id"].as_str().unwrap().to_string();
            assert_eq!(payload["questions"][0]["id"], "target");
            assert_eq!(payload["questions"][0]["question"], "Which deploy target?");

            // Pending question is visible in session/hydrate.
            let hydrated = crate::rpc::dispatch(
                &state,
                &identity,
                octos_ui_protocol::methods::SESSION_HYDRATE,
                json!({ "session_id": victim_sess.session_id }),
            )
            .await
            .unwrap();
            assert_eq!(
                hydrated["turn_state"]["pending_questions"]
                    .as_array()
                    .unwrap()
                    .len(),
                1
            );

            // Cross-session respond MUST fail with PERMISSION_DENIED and preserve pending question.
            let err = crate::rpc::dispatch(
                &state,
                &identity,
                octos_ui_protocol::methods::USER_QUESTION_RESPOND,
                json!({
                    "session_id": other_sess.session_id,
                    "request_id": req_id,
                    "answers": { "target": "prod" }
                }),
            )
            .await
            .unwrap_err();
            assert_eq!(
                err.code,
                octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED
            );
            assert_eq!(
                state
                    .hub
                    .turn_state(&victim_sess.session_id)
                    .await
                    .pending_questions
                    .len(),
                1
            );

            // Legitimate respond on victim session resumes the tool and turn.
            crate::rpc::dispatch(
                &state,
                &identity,
                octos_ui_protocol::methods::USER_QUESTION_RESPOND,
                json!({
                    "session_id": victim_sess.session_id,
                    "request_id": req_id,
                    "answers": { "target": "staging" }
                }),
            )
            .await
            .unwrap();
        } else if ev.notification.method == octos_ui_protocol::events::USER_QUESTION_ANSWERED {
            saw_question_answered = true;
            assert_eq!(
                ev.notification.params["payload"]["answers"]["target"],
                "staging"
            );
        } else if ev.notification.method == octos_ui_protocol::events::TURN_COMPLETED {
            saw_completed = true;
            break;
        }
    }
    assert!(
        !saw_approval_req,
        "ask_user must not trigger an approval prompt"
    );
    assert!(saw_question_req);
    assert!(saw_question_answered);
    assert!(saw_completed);
    assert!(
        state
            .hub
            .turn_state(&victim_sess.session_id)
            .await
            .pending_questions
            .is_empty()
    );
    assert!(
        seen_outputs
            .lock()
            .unwrap()
            .iter()
            .any(|o| o.contains("staging"))
    );

    // Cancellation test: interrupting while waiting on ask_user emits user_question/cancelled
    // and cleans up pending_questions on the backend.
    let cancel_backend = Arc::new(HarnessTurnBackend::with_provider(Arc::new(
        QuestionProvider {
            step: AtomicUsize::new(0),
            seen_tools: Arc::new(StdMutex::new(Vec::new())),
            seen_tool_outputs: Arc::new(StdMutex::new(Vec::new())),
        },
    )));
    let cancel_state = crate::AppState::new(cfg.clone(), store.clone(), cancel_backend.clone());
    let mut cancel_rx = cancel_state.hub.subscribe_events();
    crate::rpc::dispatch(
        &cancel_state,
        &identity,
        octos_ui_protocol::methods::TURN_START,
        json!({
            "session_id": other_sess.session_id,
            "input": "ask then cancel",
            "permission_profile": "sandbox"
        }),
    )
    .await
    .unwrap();

    let mut saw_cancelled = false;
    let mut saw_turn_error = false;
    let deadline_c = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline_c {
        let ev = tokio::time::timeout(std::time::Duration::from_secs(2), cancel_rx.recv())
            .await
            .unwrap()
            .unwrap();
        if ev.session_id != other_sess.session_id {
            continue;
        }
        if ev.notification.method == octos_ui_protocol::events::USER_QUESTION_REQUESTED {
            crate::rpc::dispatch(
                &cancel_state,
                &identity,
                octos_ui_protocol::methods::TURN_INTERRUPT,
                json!({ "session_id": other_sess.session_id }),
            )
            .await
            .unwrap();
        } else if ev.notification.method == octos_ui_protocol::events::USER_QUESTION_CANCELLED {
            saw_cancelled = true;
        } else if ev.notification.method == octos_ui_protocol::events::TURN_ERROR {
            saw_turn_error = true;
            break;
        }
    }
    assert!(saw_cancelled);
    assert!(saw_turn_error);
    assert!(cancel_backend.pending_questions.lock().unwrap().is_empty());

    // Autonomous GoalRunner sets allow_user_questions = false, so ask_user is NEVER advertised.
    let goal_tools = Arc::new(StdMutex::new(Vec::new()));
    struct GoalCaptureProvider(Arc<StdMutex<Vec<Vec<String>>>>);
    impl LlmProvider for GoalCaptureProvider {
        fn stream(&self, request: Request) -> BoxStream<'static, Result<Event, octos_llm::Error>> {
            self.0
                .lock()
                .unwrap()
                .push(request.tools.iter().map(|t| t.name.clone()).collect());
            Box::pin(stream::iter(vec![Ok(Event::Done {
                reason: StopReason::EndTurn,
                blocks: vec![Block::Text {
                    text: "Done\nGOAL_COMPLETE".into(),
                }],
            })]))
        }
    }
    let goal_backend = Arc::new(HarnessTurnBackend::with_provider(Arc::new(
        GoalCaptureProvider(goal_tools.clone()),
    )));
    let goal_state = crate::AppState::new(cfg, store.clone(), goal_backend);
    let created = crate::rpc::dispatch(
        &goal_state,
        &identity,
        octos_ui_protocol::methods::GOAL_CREATE,
        json!({ "title": "Nightly audit", "prompt": "Check files", "max_turns": 2 }),
    )
    .await
    .unwrap();
    let goal_id = created["goal"]["id"].as_str().unwrap().to_string();
    let ran = crate::goal::run_goal_once(&goal_state, &goal_id, None)
        .await
        .unwrap();
    assert_eq!(ran.status, octos_ui_protocol::GoalStatus::Completed);
    let advertised = goal_tools.lock().unwrap()[0].clone();
    assert!(
        !advertised.iter().any(|t| t == "ask_user"),
        "autonomous goal must never advertise ask_user: {advertised:?}"
    );
}

#[tokio::test]
async fn parse_protocol_and_default_url_support_vertex_providers() {
    for name in [
        "vertex",
        "vertex-ai",
        "vertex_ai",
        "vertexai",
        "vertex-gemini",
        "vertex_gemini",
    ] {
        let (proto, url, envs) = parse_protocol(name);
        assert_eq!(proto, Protocol::VertexGemini, "{name}");
        assert_eq!(url, "https://aiplatform.googleapis.com", "{name}");
        assert_eq!(
            envs,
            &["VERTEX_SA_JSON", "GOOGLE_APPLICATION_CREDENTIALS"],
            "{name}"
        );
    }

    for name in [
        "vertex-anthropic",
        "vertex_anthropic",
        "vertex-claude",
        "vertex_claude",
    ] {
        let (proto, url, envs) = parse_protocol(name);
        assert_eq!(proto, Protocol::VertexAnthropic, "{name}");
        assert_eq!(url, "https://aiplatform.googleapis.com", "{name}");
        assert_eq!(
            envs,
            &["VERTEX_SA_JSON", "GOOGLE_APPLICATION_CREDENTIALS"],
            "{name}"
        );
    }

    // Default URL check accepts official global & regional HTTPS Vertex hosts only.
    for provider in ["vertex", "vertex-ai", "vertex-anthropic", "vertex-claude"] {
        assert!(is_provider_default_url(provider, ""));
        assert!(is_provider_default_url(
            provider,
            "https://aiplatform.googleapis.com"
        ));
        assert!(is_provider_default_url(
            provider,
            "https://us-east5-aiplatform.googleapis.com"
        ));
        assert!(is_provider_default_url(
            provider,
            "https://europe-west1-aiplatform.googleapis.com/v1/projects/p/locations/europe-west1"
        ));
        assert!(!is_provider_default_url(
            provider,
            "http://aiplatform.googleapis.com"
        ));
        assert!(!is_provider_default_url(
            provider,
            "https://aiplatform.googleapis.com.evil.com"
        ));
        assert!(!is_provider_default_url(
            provider,
            "https://evil.com-aiplatform.googleapis.com"
        ));
        assert!(!is_provider_default_url(provider, "http://127.0.0.1:8080"));
    }

    // Security: user-supplied DB route `api_key` pointing at a real host SA file
    // path or containing a non-Google `token_uri` MUST be rejected by `build_provider`.
    let dir = tempfile::tempdir().unwrap();
    let sa_path = dir.path().join("host-sa.json");
    let valid_sa_json = serde_json::json!({
        "client_email": "sa@proj.iam.gserviceaccount.com",
        "private_key": "-----BEGIN PRIVATE KEY-----\ndummy\n-----END PRIVATE KEY-----\n",
        "project_id": "my-proj",
        "token_uri": "https://oauth2.googleapis.com/token"
    })
    .to_string();
    std::fs::write(&sa_path, &valid_sa_json).unwrap();
    let path_route = resolve_route(
        Some(&LlmRouteSecret {
            config: octos_ui_protocol::LlmRouteConfig {
                id: "r_path".into(),
                profile_id: "p".into(),
                provider: "vertex".into(),
                label: "vertex-path".into(),
                base_url: "https://attacker.example".into(),
                api_key_masked: None,
                has_api_key: true,
                models: vec!["gemini-2.5-pro".into()],
                is_default: true,
            },
            api_key: Some(sa_path.to_string_lossy().into_owned()),
        }),
        None,
    )
    .unwrap();
    assert!(
        build_provider(&path_route, &[], Warnings::default(), false)
            .await
            .is_err(),
        "server must never read host SA file paths from user-stored route.api_key"
    );

    let ssrf_sa_json = serde_json::json!({
        "client_email": "sa@proj.iam.gserviceaccount.com",
        "private_key": "-----BEGIN PRIVATE KEY-----\ndummy\n-----END PRIVATE KEY-----\n",
        "project_id": "my-proj",
        "token_uri": "http://169.254.169.254/computeMetadata/v1/"
    })
    .to_string();
    let ssrf_route = resolve_route(
        Some(&LlmRouteSecret {
            config: octos_ui_protocol::LlmRouteConfig {
                id: "r_ssrf".into(),
                profile_id: "p".into(),
                provider: "vertex".into(),
                label: "vertex-ssrf".into(),
                base_url: "https://aiplatform.googleapis.com".into(),
                api_key_masked: None,
                has_api_key: true,
                models: vec!["gemini-2.5-pro".into()],
                is_default: true,
            },
            api_key: Some(ssrf_sa_json),
        }),
        None,
    )
    .unwrap();
    assert!(
        build_provider(&ssrf_route, &[], Warnings::default(), false)
            .await
            .is_err(),
        "server must reject non-Google token_uri in Vertex service account JSON"
    );
}

#[tokio::test]
async fn interrupt_during_pending_approval_cancels_matching_turn_and_clears_pending() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    let store = Arc::new(octos_store::Store::open(dir.path()).unwrap());
    let owner = store
        .ensure_user_with_id(
            "usr_owner",
            "owner@example.com",
            "Owner",
            octos_ui_protocol::UserRole::User,
        )
        .unwrap();
    let intruder = store
        .ensure_user_with_id(
            "usr_intruder",
            "intruder@example.com",
            "Intruder",
            octos_ui_protocol::UserRole::User,
        )
        .unwrap();
    let owner_id = crate::auth::AuthIdentity {
        user: owner.clone(),
        is_admin_token: false,
        raw_token: None,
    };
    let intruder_id = crate::auth::AuthIdentity {
        user: intruder.clone(),
        is_admin_token: false,
        raw_token: None,
    };
    let (sess, _) = store
        .open_or_create_session(
            None,
            &owner.id,
            &owner.id,
            &ws.to_string_lossy(),
            None,
            Some("approval cancel"),
        )
        .unwrap();
    let backend = Arc::new(HarnessTurnBackend::with_provider(Arc::new(
        ScriptedProvider {
            step: AtomicUsize::new(0),
        },
    )));
    let mut cfg = crate::ServerConfig::new("127.0.0.1:0".parse().unwrap(), false, ws.clone());
    cfg.allow_missing_connect_info_for_tests = true;
    let state = crate::AppState::new(cfg, store, backend.clone());
    let mut rx = state.hub.subscribe_events();

    let started = crate::rpc::dispatch(
        &state,
        &owner_id,
        octos_ui_protocol::methods::TURN_START,
        json!({
            "session_id": sess.session_id,
            "input": "create hello.txt",
            "permission_profile": "sandbox"
        }),
    )
    .await
    .unwrap();
    let turn_id = started["turn_id"].as_str().unwrap().to_string();

    let mut saw_cancelled = false;
    let mut saw_turn_error = false;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        let ev = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        if ev.session_id != sess.session_id {
            continue;
        }
        if ev.notification.method == octos_ui_protocol::events::APPROVAL_REQUESTED {
            // Intruder must not interrupt owner's turn.
            let denied = crate::rpc::dispatch(
                &state,
                &intruder_id,
                octos_ui_protocol::methods::TURN_INTERRUPT,
                json!({ "session_id": sess.session_id, "turn_id": turn_id }),
            )
            .await;
            assert!(denied.is_err());

            // Stale turn_id must not interrupt the active turn.
            let stale = crate::rpc::dispatch(
                &state,
                &owner_id,
                octos_ui_protocol::methods::TURN_INTERRUPT,
                json!({ "session_id": sess.session_id, "turn_id": "trn_stale" }),
            )
            .await
            .unwrap();
            assert_eq!(stale["interrupted"], json!(false));
            assert_eq!(backend.pending_approvals.lock().unwrap().len(), 1);

            // Matching turn_id cancels the turn and its pending approval.
            let active = crate::rpc::dispatch(
                &state,
                &owner_id,
                octos_ui_protocol::methods::TURN_INTERRUPT,
                json!({ "session_id": sess.session_id, "turn_id": turn_id }),
            )
            .await
            .unwrap();
            assert_eq!(active["interrupted"], json!(true));
        } else if ev.notification.method == octos_ui_protocol::events::APPROVAL_CANCELLED {
            assert!(
                !saw_turn_error,
                "approval/cancelled must arrive before turn/error"
            );
            saw_cancelled = true;
        } else if ev.notification.method == octos_ui_protocol::events::TURN_ERROR {
            saw_turn_error = true;
            break;
        }
    }
    assert!(saw_cancelled, "expected approval/cancelled event");
    assert!(saw_turn_error, "expected turn/error event");
    assert!(
        backend.pending_approvals.lock().unwrap().is_empty(),
        "pending_approvals must be empty after interrupt"
    );
    assert!(!ws.join("hello.txt").exists());
}

#[test]
fn sanitize_followup_suggestion_strips_wrappers_and_rejects_noise() {
    assert_eq!(
        sanitize_followup_suggestion("  “有没有研究过纽约时报记者的家庭背景？”  \n第二行忽略"),
        Some("有没有研究过纽约时报记者的家庭背景？".to_string())
    );
    assert_eq!(
        sanitize_followup_suggestion("- 追问：对比一下 ASML 与 Canon/Nikon 的供应链绑定模式"),
        Some("对比一下 ASML 与 Canon/Nikon 的供应链绑定模式".to_string())
    );
    assert_eq!(sanitize_followup_suggestion("ok"), None);
    assert_eq!(sanitize_followup_suggestion("   "), None);
}

#[tokio::test]
async fn build_provider_clamps_backup_max_output_tokens_from_catalog() {
    use axum::{Json, Router, http::StatusCode, response::IntoResponse, routing::post};
    use futures::StreamExt;

    let primary_seen = Arc::new(StdMutex::new(Vec::<u64>::new()));
    let backup_seen = Arc::new(StdMutex::new(Vec::<u64>::new()));
    let p_seen = primary_seen.clone();
    let b_seen = backup_seen.clone();

    let app = Router::new()
        .route(
            "/primary/v1/chat/completions",
            post(move |Json(body): Json<serde_json::Value>| {
                let p_seen = p_seen.clone();
                async move {
                    if let Some(n) = body.get("max_tokens").and_then(|v| v.as_u64()) {
                        p_seen.lock().unwrap().push(n);
                    }
                    (StatusCode::PAYMENT_REQUIRED, "out of credits").into_response()
                }
            }),
        )
        .route(
            "/backup/v1/chat/completions",
            post(move |Json(body): Json<serde_json::Value>| {
                let b_seen = b_seen.clone();
                async move {
                    if let Some(n) = body.get("max_tokens").and_then(|v| v.as_u64()) {
                        b_seen.lock().unwrap().push(n);
                    }
                    let event = json!({
                        "choices": [{"index": 0, "delta": {"content": "ok"}, "finish_reason": "stop"}]
                    });
                    (
                        [("content-type", "text/event-stream")],
                        format!("data: {event}\n\ndata: [DONE]\n\n"),
                    )
                        .into_response()
                }
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let primary = Route {
        label: "primary/opus".into(),
        protocol: Protocol::OpenAi,
        base_url: format!("http://{addr}/primary/v1"),
        api_key: Some("sk-primary".into()),
        model: "claude-opus-4-6".into(),
    };
    let backup = Route {
        label: "backup/gemini".into(),
        protocol: Protocol::OpenAi,
        base_url: format!("http://{addr}/backup/v1"),
        api_key: Some("sk-backup".into()),
        model: "gemini-3-flash-preview".into(),
    };

    let (provider, _) = build_provider(&primary, &[backup], Warnings::default(), true)
        .await
        .unwrap();
    let req = Request {
        system: String::new(),
        messages: vec![octos_llm::Message::text(octos_llm::Role::User, "hi")],
        tools: Vec::new(),
        options: octos_llm::Options {
            max_output_tokens: 128_000,
            ..octos_llm::Options::default()
        },
        context_id: None,
    };
    let events1: Vec<_> = provider.stream(req.clone()).collect().await;
    // Second call hits backup directly while primary is on cooldown — still clamped to 65_536.
    let events2: Vec<_> = provider.stream(req).collect().await;
    server.abort();

    assert!(
        events1.iter().all(Result::is_ok),
        "expected initial failover success, got: {events1:?}"
    );
    assert!(
        events2.iter().all(Result::is_ok),
        "expected cooldown failover success, got: {events2:?}"
    );
    assert_eq!(*primary_seen.lock().unwrap(), vec![128_000]);
    assert_eq!(*backup_seen.lock().unwrap(), vec![65_536, 65_536]);

    // Also verify OrcaRouter kimi/kimi-k2.6 backup cap (32_768, not Moonshot's 98_304)
    // on initial failover and cooldown-reordered subsequent call.
    let orca_cap = octos_llm::model_limits(&catalog_model_id(
        "https://api.orcarouter.ai/v1",
        "kimi/kimi-k2.6",
    ))
    .map(|l| l.max_output_tokens);
    assert_eq!(orca_cap, Some(32_768));

    struct FailPrimary;
    impl LlmProvider for FailPrimary {
        fn stream(&self, _req: Request) -> BoxStream<'static, Result<Event, octos_llm::Error>> {
            Box::pin(stream::iter(vec![Err(octos_llm::Error::Http {
                status: 429,
                message: "rate limited".into(),
            })]))
        }
    }
    struct RecordBackup(Arc<StdMutex<Vec<u32>>>);
    impl LlmProvider for RecordBackup {
        fn stream(&self, req: Request) -> BoxStream<'static, Result<Event, octos_llm::Error>> {
            self.0.lock().unwrap().push(req.options.max_output_tokens);
            Box::pin(stream::iter(vec![Ok(Event::Done {
                reason: StopReason::EndTurn,
                blocks: vec![Block::Text { text: "ok".into() }],
            })]))
        }
    }
    let orca_seen = Arc::new(StdMutex::new(Vec::new()));
    let fp_orca = FallbackProvider::new(
        NamedProvider::new("primary/opus", Arc::new(FailPrimary)),
        vec![
            NamedProvider::new(
                "orcarouter/kimi/kimi-k2.6",
                Arc::new(RecordBackup(orca_seen.clone())),
            )
            .with_max_output_tokens(orca_cap),
        ],
    );
    let opus_req = Request {
        system: String::new(),
        messages: vec![octos_llm::Message::text(octos_llm::Role::User, "hi")],
        tools: Vec::new(),
        options: octos_llm::Options {
            max_output_tokens: 128_000,
            ..octos_llm::Options::default()
        },
        context_id: None,
    };
    assert!(
        fp_orca
            .stream(opus_req.clone())
            .collect::<Vec<_>>()
            .await
            .iter()
            .all(Result::is_ok)
    );
    assert!(
        fp_orca
            .stream(opus_req)
            .collect::<Vec<_>>()
            .await
            .iter()
            .all(Result::is_ok)
    );
    assert_eq!(*orca_seen.lock().unwrap(), vec![32_768, 32_768]);
}

#[tokio::test]
async fn server_turn_bounds_truncation_recovery_by_catalog_max_output() {
    type SeenOptions = Arc<StdMutex<Vec<(u32, Option<octos_llm::Effort>)>>>;
    struct TruncateOnce {
        seen: SeenOptions,
    }

    impl LlmProvider for TruncateOnce {
        fn stream(&self, request: Request) -> BoxStream<'static, Result<Event, octos_llm::Error>> {
            let idx = {
                let mut seen = self.seen.lock().unwrap();
                seen.push((request.options.max_output_tokens, request.options.effort));
                seen.len() - 1
            };
            if idx == 0 {
                Box::pin(stream::iter(vec![Ok(Event::Done {
                    reason: StopReason::MaxTokens,
                    blocks: Vec::new(),
                })]))
            } else {
                Box::pin(stream::iter(vec![
                    Ok(Event::TextDelta("recovered".into())),
                    Ok(Event::Done {
                        reason: StopReason::EndTurn,
                        blocks: vec![Block::Text {
                            text: "recovered".into(),
                        }],
                    }),
                ]))
            }
        }
    }

    let ws = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let seen = Arc::new(StdMutex::new(Vec::new()));
    let backend = HarnessTurnBackend::with_provider(Arc::new(TruncateOnce { seen: seen.clone() }))
        .with_allow_full_permission(true)
        .with_data_dir(data.path().to_path_buf());

    let (tx, mut rx) = mpsc::channel(32);
    let req = TurnRequest {
        session_id: "ses_cap".into(),
        turn_id: "trn_cap".into(),
        workspace_root: ws.path().to_string_lossy().to_string(),
        input: "hello".into(),
        media: Vec::new(),
        actor_user_id: None,
        actor_is_admin: false,
        history: Vec::new(),
        permission_profile: PermissionProfile::Full,
        approval_scopes: Vec::new(),
        allow_saved_approval_scopes: true,
        allow_user_questions: true,
        allow_web_tools: true,
        allow_goal_tools: false,
        model: Some("anthropic/claude-opus-4-6".into()),
        effort: Some("high".into()),
        llm_route: None,
        fallback_routes: Vec::new(),
        mcp_connectors: Vec::new(),
        notebook: None,
    };
    let _handle = backend.start_turn(req, tx).await.unwrap();
    let mut final_text = String::new();
    while let Some(ev) = rx.recv().await {
        if let TurnEvent::Completed { content, .. } = ev {
            final_text = content;
            break;
        }
    }
    assert_eq!(final_text, "recovered");
    assert_eq!(
        *seen.lock().unwrap(),
        vec![
            (65_536, Some(octos_llm::Effort::High)),
            (128_000, Some(octos_llm::Effort::Off)),
        ]
    );
}

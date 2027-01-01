use super::hook::*;
use super::routes::*;
use super::*;
use base64::Engine as _;
use futures::stream::{self, BoxStream};
use octos_harness::Role as HarnessRole;
use octos_llm::{Block, Event, Request, StopReason, ToolCall, Usage};
use octos_llm::{FallbackProvider, NamedProvider};
use octos_store::LlmRouteSecret;
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};

#[test]
fn retry_discards_only_the_current_draft_after_a_tool_or_steer() {
    let mut reply = StreamedReply {
        reasoning: "已完成".into(),
        draft_text_bytes: "进度".len(),
        ..StreamedReply::default()
    };
    reply.commit();
    reply.reasoning.push_str("草稿");
    reply.draft_text_bytes += "abc".len();
    assert!(matches!(
        reply.discard_draft(),
        TurnEvent::DraftReset {
            text_bytes: 3,
            reasoning_bytes: 6
        }
    ));
    assert_eq!(reply.reasoning, "已完成");
    assert_eq!(reply.draft_text_bytes, 0);
}

#[tokio::test]
async fn memory_change_keeps_the_same_workspace_session() {
    let dir = tempfile::tempdir().unwrap();
    let backend = HarnessTurnBackend::new();
    let open = || {
        backend
            .get_or_open_session_for_profile(
                "session",
                dir.path().to_str().unwrap(),
                &[],
                Some("profile"),
            )
            .unwrap()
    };
    let original = open();
    backend.invalidate_profile_sessions("profile").await;
    assert!(Arc::ptr_eq(&original, &open()));
}

#[test]
fn resumed_history_omits_unanswered_input_without_erasing_the_transcript() {
    let dir = tempfile::tempdir().unwrap();
    let store = octos_store::Store::open(dir.path()).unwrap();
    let (session, _) = store
        .open_or_create_session(None, "alice", "alice", "/lake", None, None)
        .unwrap();
    let sid = &session.session_id;
    for (turn, role, text) in [
        (Some("a"), "user", "describe the lake"),
        (Some("a"), "assistant", "blue water"),
        (Some("a"), "user", "now the sky"),
        (Some("a"), "error", "cancelled"),
        (Some("b"), "user", "tell a story"),
        (None, "user", "keep this note"),
        (Some("b"), "assistant", ""),
        (Some("b"), "error", "interrupted"),
        (Some("c"), "user", "new question"),
    ] {
        store
            .append_message(sid, turn, role, text, None, &[], &[], None)
            .unwrap();
    }
    let records = store.list_active_branch_messages(sid).unwrap();
    assert_eq!(records.len(), 9);
    let restored = convert_history(&records);
    assert_eq!(restored.len(), 3);
    let text: Vec<_> = restored
        .iter()
        .flat_map(|message| &message.blocks)
        .map(|block| match block {
            Block::Text { text } => text.as_str(),
            _ => panic!("expected text"),
        })
        .collect();
    assert_eq!(
        text,
        [
            "describe the lake",
            "blue water",
            "keep this note",
            "\n\nnew question"
        ]
    );
}

#[test]
fn strict_notebook_history_only_survives_compatible_selections() {
    let dir = tempfile::tempdir().unwrap();
    let transcript: Vec<MessageRecord> = serde_json::from_value(json!([{
        "id": "m1", "session_id": "s", "seq": 1, "role": "assistant",
        "content": "The tag says Saffron.", "created_at": "2026-12-27T00:00:00Z"
    }]))
    .unwrap();
    let mut session = SessionState {
        harness: HarnessSession::new(dir.path())
            .unwrap()
            .with_history(convert_history(&transcript)),
        strict_sources: None,
    };
    let ridge = HashSet::from(["ridge".to_string()]);
    let both = HashSet::from(["lagoon".to_string(), "ridge".to_string()]);
    assert!(session.prepare_turn(
        "updated instructions".into(),
        Some(ridge.clone()),
        &transcript
    ));
    assert!(session.harness.history().is_empty());
    session
        .harness
        .replace_history(convert_history(&transcript));
    assert!(!session.prepare_turn("updated instructions".into(), Some(ridge), &transcript));
    assert!(!session.prepare_turn("updated instructions".into(), Some(both), &transcript));
    assert_eq!(session.harness.history().len(), 1);
    let lagoon = HashSet::from(["lagoon".to_string()]);
    assert!(session.prepare_turn("updated instructions".into(), Some(lagoon), &transcript));
    assert!(session.harness.history().is_empty());
    assert!(session.prepare_turn("updated instructions".into(), None, &transcript));
    assert_eq!(session.harness.history().len(), 1);
}

pub(super) struct ScriptedProvider {
    pub(super) step: AtomicUsize,
}

impl LlmProvider for ScriptedProvider {
    fn stream(&self, _request: Request) -> BoxStream<'static, Result<Event, octos_llm::Error>> {
        let n = self.step.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            let call = ToolCall {
                id: "call_1".into(),
                name: "write_file".into(),
                arguments: json!({ "path": "hello.txt", "content": "hi from harness" }),
                signature: None,
                invalid_arguments: false,
            };
            Box::pin(stream::iter(vec![
                Ok(Event::Usage(Usage {
                    input_tokens: 10,
                    output_tokens: 5,
                    cache_read_tokens: 0,
                })),
                Ok(Event::Done {
                    reason: StopReason::ToolUse,
                    blocks: vec![Block::ToolCall(call)],
                }),
            ]))
        } else {
            Box::pin(stream::iter(vec![
                Ok(Event::TextDelta("Wrote hello.txt".into())),
                Ok(Event::Usage(Usage {
                    input_tokens: 20,
                    output_tokens: 4,
                    cache_read_tokens: 5,
                })),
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

#[tokio::test]
async fn harness_backend_streams_events_and_resolves_approval() {
    let dir = tempfile::tempdir().unwrap();
    let backend = Arc::new(HarnessTurnBackend::with_provider(Arc::new(
        ScriptedProvider {
            step: AtomicUsize::new(0),
        },
    )));
    let (tx, mut rx) = mpsc::channel(64);
    let req = TurnRequest {
        session_id: "ses_test".into(),
        turn_id: "trn_test".into(),
        workspace_root: dir.path().to_string_lossy().to_string(),
        input: "create hello.txt".into(),
        media: Vec::new(),
        actor_user_id: None,
        actor_is_admin: false,
        history: Vec::new(),
        permission_profile: PermissionProfile::Sandbox,
        approval_scopes: Vec::new(),
        allow_saved_approval_scopes: true,
        allow_user_questions: true,
        allow_web_tools: true,
        allow_goal_tools: false,
        model: Some("test-model".into()),
        effort: Some("medium".into()),
        llm_route: None,
        fallback_routes: Vec::new(),
        mcp_connectors: Vec::new(),
        notebook: None,
    };

    let _handle = backend.start_turn(req, tx).await.unwrap();

    let mut saw_approval = false;
    let mut completed_text = None;
    let mut saw_tool_done = false;
    while let Some(ev) = rx.recv().await {
        match ev {
            TurnEvent::ApprovalRequested(apr) => {
                saw_approval = true;
                assert_eq!(apr.tool_name, "write_file");
                backend
                    .respond_approval(
                        &apr.session_id,
                        &apr.request_id,
                        ApprovalDecision::AllowOnce,
                    )
                    .await
                    .unwrap();
            }
            TurnEvent::ToolCompleted {
                name,
                output,
                is_error,
                ..
            } => {
                assert_eq!(name, "write_file");
                assert!(!is_error);
                assert!(
                    !output.is_empty(),
                    "tool/completed should include output preview"
                );
                saw_tool_done = true;
            }
            TurnEvent::Completed { content, usage, .. } => {
                completed_text = Some(content);
                let u = usage.expect("usage present");
                assert_eq!(u.cache_read_tokens, 5);
                break;
            }
            TurnEvent::Error { message, .. } => panic!("unexpected error: {message}"),
            _ => {}
        }
    }

    assert!(saw_approval);
    assert!(saw_tool_done);
    assert_eq!(completed_text.as_deref(), Some("Wrote hello.txt"));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("hello.txt")).unwrap(),
        "hi from harness"
    );
}

#[tokio::test]
async fn harness_backend_loads_memory_from_data_dir_and_emits_failover_warning() {
    struct CaptureSystemProvider {
        seen_system: Arc<StdMutex<String>>,
    }
    impl LlmProvider for CaptureSystemProvider {
        fn stream(&self, request: Request) -> BoxStream<'static, Result<Event, octos_llm::Error>> {
            *self.seen_system.lock().unwrap() = request.system;
            Box::pin(stream::iter(vec![
                Ok(Event::TextDelta("ok".into())),
                Ok(Event::Done {
                    reason: StopReason::EndTurn,
                    blocks: vec![Block::Text { text: "ok".into() }],
                }),
            ]))
        }
    }

    let ws = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(ws.path().join(".octos")).unwrap();
    std::fs::write(ws.path().join(".octos/MEMORY.md"), "project-fact-42").unwrap();
    std::fs::write(data.path().join("MEMORY.md"), "global-fact-99").unwrap();

    let seen_system = Arc::new(StdMutex::new(String::new()));
    let failing_primary = NamedProvider::new("primary/429", Arc::new(FailingPrimary));
    let working_backup = NamedProvider::new(
        "backup/ok",
        Arc::new(CaptureSystemProvider {
            seen_system: seen_system.clone(),
        }),
    );

    let (warn_tx, mut warn_rx) = mpsc::unbounded_channel();
    let fp =
        FallbackProvider::new(failing_primary, vec![working_backup]).with_on_failover(move |ev| {
            let _ = warn_tx.send(ev);
        });

    let backend = HarnessTurnBackend::with_provider(Arc::new(fp))
        .with_allow_full_permission(true)
        .with_data_dir(data.path().to_path_buf());
    let (tx, mut rx) = mpsc::channel(32);
    let req = TurnRequest {
        session_id: "ses_mem".into(),
        turn_id: "trn_mem".into(),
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
        model: None,
        effort: None,
        llm_route: None,
        fallback_routes: Vec::new(),
        mcp_connectors: Vec::new(),
        notebook: None,
    };
    let _handle = backend.start_turn(req, tx).await.unwrap();
    while let Some(ev) = rx.recv().await {
        if matches!(ev, TurnEvent::Completed { .. }) {
            break;
        }
    }

    let sys = seen_system.lock().unwrap().clone();
    assert!(sys.contains("project-fact-42"));
    assert!(sys.contains("global-fact-99"));
    let failover = warn_rx.try_recv().expect("failover event emitted");
    assert_eq!(failover.from, "primary/429");
    assert_eq!(failover.to, "backup/ok");
}

#[tokio::test]
async fn a_session_keeps_its_provider_while_its_routes_stay_the_same() {
    let strict_backend = HarnessTurnBackend::new();
    let backend = HarnessTurnBackend::new().with_allow_private_mcp_urls(true);
    let ask = |session: &str, model: &str| TurnRequest {
        session_id: session.into(),
        turn_id: "trn".into(),
        workspace_root: ".".into(),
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
        model: None,
        effort: None,
        llm_route: Some(LlmRouteSecret {
            config: octos_ui_protocol::LlmRouteConfig {
                id: "route".into(),
                profile_id: "profile".into(),
                provider: "oasp".into(),
                label: "local".into(),
                base_url: "ws://127.0.0.1:9/ws".into(),
                api_key_masked: None,
                has_api_key: false,
                models: vec![model.into()],
                is_default: true,
            },
            api_key: None,
        }),
        fallback_routes: Vec::new(),
        mcp_connectors: Vec::new(),
        notebook: None,
    };

    // Fail-closed default must block loopback OASP, unix:// sockets, and cloud metadata SSRF.
    assert!(
        strict_backend
            .resolve_provider(&ask("a", "one"))
            .await
            .is_err(),
        "default fail-closed backend must reject loopback OASP route"
    );
    let mut unix_req = ask("a", "one");
    unix_req.llm_route.as_mut().unwrap().config.base_url = "unix:///var/run/docker.sock".into();
    assert!(
        strict_backend.resolve_provider(&unix_req).await.is_err(),
        "default fail-closed backend must reject unix:// OASP socket route"
    );
    let mut meta_req = ask("a", "one");
    meta_req.llm_route.as_mut().unwrap().config.provider = "openai".into();
    meta_req.llm_route.as_mut().unwrap().config.base_url =
        "http://169.254.169.254/latest/meta-data".into();
    assert!(
        strict_backend.resolve_provider(&meta_req).await.is_err(),
        "default fail-closed backend must reject metadata SSRF HTTP route"
    );

    let first = backend
        .resolve_provider(&ask("a", "one"))
        .await
        .unwrap()
        .provider;
    // An `oasp` route is one whose provider has contexts to keep.
    assert!(first.control().is_some());
    assert!(Arc::ptr_eq(
        &first,
        &backend
            .resolve_provider(&ask("a", "one"))
            .await
            .unwrap()
            .provider
    ));
    // Another session has its own, and so has a turn on another model.
    assert!(!Arc::ptr_eq(
        &first,
        &backend
            .resolve_provider(&ask("b", "one"))
            .await
            .unwrap()
            .provider
    ));
    let other = backend
        .resolve_provider(&ask("a", "two"))
        .await
        .unwrap()
        .provider;
    assert!(!Arc::ptr_eq(&first, &other));
    assert!(Arc::ptr_eq(
        &other,
        &backend
            .resolve_provider(&ask("a", "two"))
            .await
            .unwrap()
            .provider
    ));
    // A closed session keeps nothing.
    backend.close_session("a").await;
    assert!(!Arc::ptr_eq(
        &other,
        &backend
            .resolve_provider(&ask("a", "two"))
            .await
            .unwrap()
            .provider
    ));
}

pub(super) struct FailingPrimary;
impl LlmProvider for FailingPrimary {
    fn stream(&self, _request: Request) -> BoxStream<'static, Result<Event, octos_llm::Error>> {
        Box::pin(stream::iter(vec![Err(octos_llm::Error::Http {
            status: 529,
            message: "overloaded".into(),
        })]))
    }
}

#[cfg(unix)]
fn pid_is_alive(pid: u32) -> bool {
    if Path::new("/proc").is_dir() {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return false;
        };
        // /proc/<pid>/stat format: "<pid> (<comm>) <state> ..."
        if let Some(rest) = stat.rsplit_once(')') {
            let state = rest.1.trim_start().chars().next();
            return !matches!(state, Some('Z' | 'X'));
        }
        return true;
    }
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(unix)]
async fn wait_for_pid_file(path: &Path) -> u32 {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if let Ok(raw) = std::fs::read_to_string(path)
            && let Ok(pid) = raw.trim().parse::<u32>()
        {
            return pid;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for pid file {}",
            path.display()
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

#[cfg(unix)]
async fn wait_until_pid_dead(pid: u32) -> bool {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        if !pid_is_alive(pid) {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    }
    !pid_is_alive(pid)
}

#[cfg(unix)]
#[tokio::test]
async fn turn_interrupt_preserves_prior_background_jobs_and_close_or_shutdown_reaps_them() {
    struct ExecSequenceProvider {
        step: AtomicUsize,
        bg_a_script: String,
        fg_a_script: String,
        bg_b_script: String,
    }

    impl LlmProvider for ExecSequenceProvider {
        fn stream(&self, _request: Request) -> BoxStream<'static, Result<Event, octos_llm::Error>> {
            let n = self.step.fetch_add(1, Ordering::SeqCst);
            match n {
                // Session A, Turn 1: start background process group
                0 => {
                    let call = ToolCall {
                        id: "call_bg_a".into(),
                        name: "exec_command".into(),
                        arguments: json!({
                            "command": self.bg_a_script,
                            "background": true
                        }),
                        signature: None,
                        invalid_arguments: false,
                    };
                    Box::pin(stream::iter(vec![Ok(Event::Done {
                        reason: StopReason::ToolUse,
                        blocks: vec![Block::ToolCall(call)],
                    })]))
                }
                1 => Box::pin(stream::iter(vec![Ok(Event::Done {
                    reason: StopReason::EndTurn,
                    blocks: vec![Block::Text {
                        text: "bg_a started".into(),
                    }],
                })])),
                // Session B, Turn 1: start background process group
                2 => {
                    let call = ToolCall {
                        id: "call_bg_b".into(),
                        name: "exec_command".into(),
                        arguments: json!({
                            "command": self.bg_b_script,
                            "background": true
                        }),
                        signature: None,
                        invalid_arguments: false,
                    };
                    Box::pin(stream::iter(vec![Ok(Event::Done {
                        reason: StopReason::ToolUse,
                        blocks: vec![Block::ToolCall(call)],
                    })]))
                }
                3 => Box::pin(stream::iter(vec![Ok(Event::Done {
                    reason: StopReason::EndTurn,
                    blocks: vec![Block::Text {
                        text: "bg_b started".into(),
                    }],
                })])),
                // Session A, Turn 2: start a long foreground command that will be interrupted
                _ => {
                    let call = ToolCall {
                        id: "call_fg_a".into(),
                        name: "exec_command".into(),
                        arguments: json!({
                            "command": self.fg_a_script,
                            "background": false,
                            "timeout_ms": 30_000
                        }),
                        signature: None,
                        invalid_arguments: false,
                    };
                    Box::pin(stream::iter(vec![Ok(Event::Done {
                        reason: StopReason::ToolUse,
                        blocks: vec![Block::ToolCall(call)],
                    })]))
                }
            }
        }
    }

    let ws = tempfile::tempdir().unwrap();
    let ws_str = ws.path().to_string_lossy().to_string();
    let bg_a_shell = ws.path().join("bg_a_shell.pid");
    let bg_a_child = ws.path().join("bg_a_child.pid");
    let fg_a_pid_file = ws.path().join("fg_a.pid");
    let bg_b_shell = ws.path().join("bg_b_shell.pid");
    let bg_b_child = ws.path().join("bg_b_child.pid");

    let provider = Arc::new(ExecSequenceProvider {
        step: AtomicUsize::new(0),
        bg_a_script: format!(
            "sleep 60 & echo $! > {} && echo $$ > {} && wait",
            bg_a_child.display(),
            bg_a_shell.display()
        ),
        fg_a_script: format!("echo $$ > {} && exec sleep 60", fg_a_pid_file.display()),
        bg_b_script: format!(
            "sleep 60 & echo $! > {} && echo $$ > {} && wait",
            bg_b_child.display(),
            bg_b_shell.display()
        ),
    });
    let backend =
        Arc::new(HarnessTurnBackend::with_provider(provider).with_allow_full_permission(true));

    let make_req = |sid: &str, tid: &str, input: &str| TurnRequest {
        session_id: sid.into(),
        turn_id: tid.into(),
        workspace_root: ws_str.clone(),
        input: input.into(),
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
        model: None,
        effort: None,
        llm_route: None,
        fallback_routes: Vec::new(),
        mcp_connectors: Vec::new(),
        notebook: None,
    };

    // Start persistent background process group in session A (Turn 1)
    let (tx1, mut rx1) = mpsc::channel(32);
    let _h1 = backend
        .start_turn(make_req("ses_a", "trn_a1", "start bg a"), tx1)
        .await
        .unwrap();
    while let Some(ev) = rx1.recv().await {
        if matches!(ev, TurnEvent::Completed { .. }) {
            break;
        }
    }
    let pid_bg_a_shell = wait_for_pid_file(&bg_a_shell).await;
    let pid_bg_a_child = wait_for_pid_file(&bg_a_child).await;
    assert!(pid_is_alive(pid_bg_a_shell));
    assert!(pid_is_alive(pid_bg_a_child));

    // Start persistent background process group in session B (Turn 1)
    let (tx2, mut rx2) = mpsc::channel(32);
    let _h2 = backend
        .start_turn(make_req("ses_b", "trn_b1", "start bg b"), tx2)
        .await
        .unwrap();
    while let Some(ev) = rx2.recv().await {
        if matches!(ev, TurnEvent::Completed { .. }) {
            break;
        }
    }
    let pid_bg_b_shell = wait_for_pid_file(&bg_b_shell).await;
    let pid_bg_b_child = wait_for_pid_file(&bg_b_child).await;
    assert!(pid_is_alive(pid_bg_b_shell));
    assert!(pid_is_alive(pid_bg_b_child));

    // Session A, Turn 2: start foreground command and interrupt via turn/interrupt
    let (tx3, mut rx3) = mpsc::channel(32);
    let h3 = backend
        .start_turn(make_req("ses_a", "trn_a2", "run foreground"), tx3)
        .await
        .unwrap();
    let pid_fg_a = wait_for_pid_file(&fg_a_pid_file).await;
    assert!(pid_is_alive(pid_fg_a));

    h3.cancel();
    let mut saw_error = false;
    while let Some(ev) = rx3.recv().await {
        if matches!(ev, TurnEvent::Error { .. }) {
            saw_error = true;
            break;
        }
    }
    assert!(saw_error, "interrupted turn should emit TurnEvent::Error");
    assert!(
        wait_until_pid_dead(pid_fg_a).await,
        "foreground command should be killed on turn/interrupt"
    );
    assert!(
        pid_is_alive(pid_bg_a_shell) && pid_is_alive(pid_bg_a_child),
        "prior-turn background process group must survive turn/interrupt"
    );

    // Deleting session A reaps session A's background process group without affecting session B
    backend.close_session("ses_a").await;
    assert!(wait_until_pid_dead(pid_bg_a_shell).await);
    assert!(wait_until_pid_dead(pid_bg_a_child).await);
    assert!(pid_is_alive(pid_bg_b_shell) && pid_is_alive(pid_bg_b_child));

    // Server shutdown reaps all remaining session background process groups
    backend.shutdown().await;
    assert!(wait_until_pid_dead(pid_bg_b_shell).await);
    assert!(wait_until_pid_dead(pid_bg_b_child).await);
}

#[tokio::test]
async fn failed_turn_persists_tool_calls_and_emits_model_response_usage() {
    struct ToolThenFailProvider {
        step: AtomicUsize,
    }
    impl LlmProvider for ToolThenFailProvider {
        fn stream(&self, _request: Request) -> BoxStream<'static, Result<Event, octos_llm::Error>> {
            let n = self.step.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                let call = ToolCall {
                    id: "call_fail_1".into(),
                    name: "write_file".into(),
                    arguments: json!({ "path": "step1.txt", "content": "persisted" }),
                    signature: None,
                    invalid_arguments: false,
                };
                Box::pin(stream::iter(vec![
                    Ok(Event::Usage(Usage {
                        input_tokens: 42,
                        output_tokens: 13,
                        cache_read_tokens: 7,
                    })),
                    Ok(Event::Done {
                        reason: StopReason::ToolUse,
                        blocks: vec![Block::ToolCall(call)],
                    }),
                ]))
            } else {
                Box::pin(stream::iter(vec![
                    Ok(Event::TextDelta("Halfway through...".into())),
                    Err(octos_llm::Error::Interrupted(
                        "simulated stream drop".into(),
                    )),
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
    let backend = Arc::new(HarnessTurnBackend::with_provider(Arc::new(
        ToolThenFailProvider {
            step: AtomicUsize::new(0),
        },
    )));
    let state = crate::AppState::new(cfg, store, backend);

    let user = state
        .store
        .ensure_user_with_id(
            "usr_test",
            "test@octos.local",
            "Tester",
            octos_ui_protocol::UserRole::Admin,
        )
        .unwrap();
    let identity = crate::AuthIdentity {
        user: user.clone(),
        is_admin_token: false,
        raw_token: None,
    };
    let (sess, _) = state
        .store
        .open_or_create_session(
            None,
            &user.id,
            &user.id,
            &ws.to_string_lossy(),
            None,
            Some("Failed turn persistence"),
        )
        .unwrap();
    state
        .store
        .update_session_permission(&sess.session_id, PermissionProfile::Full)
        .unwrap();

    let mut events_rx = state.hub.subscribe_events();
    crate::rpc::dispatch(
        &state,
        &identity,
        octos_ui_protocol::methods::TURN_START,
        json!({ "session_id": sess.session_id, "input": "write step1.txt then fail" }),
    )
    .await
    .unwrap();

    let mut saw_model_response = false;
    let mut saw_turn_error = false;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        let ev = tokio::time::timeout(std::time::Duration::from_secs(2), events_rx.recv())
            .await
            .unwrap()
            .unwrap();
        if ev.session_id != sess.session_id {
            continue;
        }
        if ev.notification.method == octos_ui_protocol::events::MODEL_RESPONSE {
            let payload = &ev.notification.params["payload"];
            assert_eq!(payload["iteration"], 1);
            assert_eq!(payload["tool_calls"], 1);
            assert_eq!(payload["usage"]["input_tokens"], 42);
            assert_eq!(payload["usage"]["output_tokens"], 13);
            assert_eq!(payload["usage"]["cache_read_tokens"], 7);
            saw_model_response = true;
        } else if ev.notification.method == octos_ui_protocol::events::TURN_ERROR {
            let payload = &ev.notification.params["payload"];
            assert_eq!(payload["usage"]["input_tokens"], 42);
            saw_turn_error = true;
            break;
        }
    }
    assert!(
        saw_model_response,
        "should emit per-response model/response usage"
    );
    assert!(saw_turn_error, "should emit turn/error");

    // Wait briefly for turn cleanup to finish
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let messages = state
        .store
        .list_messages_after(&sess.session_id, 0)
        .unwrap();
    assert_eq!(
        messages.len(),
        3,
        "failed turn should persist user, partial assistant, and error rows"
    );
    let assistant = &messages[1];
    assert_eq!(assistant.role, "assistant");
    assert_eq!(assistant.content, "Halfway through...");
    assert_eq!(assistant.tool_calls.len(), 1);
    assert_eq!(assistant.tool_calls[0].name, "write_file");
    assert!(assistant.tool_calls[0].output.is_some());
    assert!(!assistant.tool_calls[0].is_error);
    let err_row = &messages[2];
    assert_eq!(err_row.role, "error");
    assert!(!err_row.content.trim().is_empty());
    assert!(err_row.usage.is_none());

    // Usage must be recorded once and include estimated output tokens for the
    // aborted partial draft ("Halfway through..." = 18 bytes -> 5 tokens).
    let totals = state.store.usage_summary(&user.id, None).unwrap().totals;
    assert_eq!(totals.input_tokens, 42);
    assert_eq!(totals.output_tokens, 18);
    assert_eq!(totals.cache_read_tokens, 7);
    assert_eq!(totals.turns, 1);

    // Rehydrating history across server restart preserves tool_call + tool_result + partial text.
    let restored = convert_history(&messages);
    assert_eq!(restored.len(), 4);
    assert_eq!(restored[0].role, HarnessRole::User);
    assert_eq!(restored[1].role, HarnessRole::Assistant);
    assert!(matches!(restored[1].blocks[0], Block::ToolCall(_)));
    assert_eq!(restored[2].role, HarnessRole::User);
    assert!(matches!(restored[2].blocks[0], Block::ToolResult { .. }));
    assert_eq!(restored[3].role, HarnessRole::Assistant);
    assert!(matches!(
        &restored[3].blocks[0],
        Block::Text { text } if text == "Halfway through..."
    ));
}

#[tokio::test]
async fn cross_session_respond_approval_rejected_and_single_approval_decided_event() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    let store = Arc::new(octos_store::Store::open(dir.path()).unwrap());
    let mut cfg = crate::ServerConfig::new("127.0.0.1:0".parse().unwrap(), true, ws.clone());
    cfg.allow_missing_connect_info_for_tests = true;
    let backend = Arc::new(HarnessTurnBackend::with_provider(Arc::new(
        ScriptedProvider {
            step: AtomicUsize::new(0),
        },
    )));
    let state = crate::AppState::new(cfg, store, backend.clone());

    let user = state
        .store
        .ensure_user_with_id(
            "usr_apr",
            "apr@octos.local",
            "Owner",
            octos_ui_protocol::UserRole::Admin,
        )
        .unwrap();
    let identity = crate::AuthIdentity {
        user: user.clone(),
        is_admin_token: false,
        raw_token: None,
    };
    let (victim_sess, _) = state
        .store
        .open_or_create_session(
            None,
            &user.id,
            &user.id,
            &ws.to_string_lossy(),
            None,
            Some("Victim"),
        )
        .unwrap();
    let (other_sess, _) = state
        .store
        .open_or_create_session(
            None,
            &user.id,
            &user.id,
            &ws.to_string_lossy(),
            None,
            Some("Other"),
        )
        .unwrap();

    let mut events_rx = state.hub.subscribe_events();
    crate::rpc::dispatch(
        &state,
        &identity,
        octos_ui_protocol::methods::TURN_START,
        json!({
            "session_id": victim_sess.session_id,
            "input": "create hello.txt",
            "permission_profile": "sandbox"
        }),
    )
    .await
    .unwrap();

    let mut approval_decided_count = 0usize;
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
            let req_id = ev.notification.params["payload"]["request_id"]
                .as_str()
                .unwrap()
                .to_string();

            // Cross-session approval hijack via different session_id MUST fail and leave victim approval intact
            let err = crate::rpc::dispatch(
                &state,
                &identity,
                octos_ui_protocol::methods::APPROVAL_RESPOND,
                json!({
                    "session_id": other_sess.session_id,
                    "request_id": req_id,
                    "decision": "allow_once"
                }),
            )
            .await
            .unwrap_err();
            assert_eq!(
                err.code,
                octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED
            );

            // Direct backend cross-session mismatch must also error
            assert!(
                backend
                    .respond_approval("ses_wrong", &req_id, ApprovalDecision::Deny)
                    .await
                    .is_err()
            );

            // Legitimate response on victim session succeeds
            crate::rpc::dispatch(
                &state,
                &identity,
                octos_ui_protocol::methods::APPROVAL_RESPOND,
                json!({
                    "session_id": victim_sess.session_id,
                    "request_id": req_id,
                    "decision": "allow_once"
                }),
            )
            .await
            .unwrap();
        } else if ev.notification.method == octos_ui_protocol::events::APPROVAL_DECIDED {
            approval_decided_count += 1;
        } else if ev.notification.method == octos_ui_protocol::events::TURN_COMPLETED {
            saw_completed = true;
            break;
        }
    }
    assert!(saw_completed);
    assert_eq!(
        approval_decided_count, 1,
        "approval/decided must be emitted exactly once without duplication"
    );
}

#[test]
fn oasp_ignores_openai_endpoint_and_other_providers_keys() {
    let route = |gateway_key: Option<&str>| {
        resolve_route_with_env(None, Some("chat"), |name| match name {
            "OCTOS_PROVIDER" => Some("oasp".into()),
            "OPENAI_BASE_URL" => Some("https://example.org/v1".into()),
            "OCTOS_API_KEY" | "OPENAI_API_KEY" => Some(name.into()),
            "OASP_API_KEY" => gateway_key.map(str::to_owned),
            _ => None,
        })
        .unwrap()
    };
    assert_eq!(route(None).api_key, None);
    let gateway = route(Some("gateway"));
    assert_eq!(gateway.base_url, parse_protocol("oasp").1);
    assert_eq!(gateway.api_key.as_deref(), Some("gateway"));
}

#[test]
fn gaac_and_new_providers_require_dedicated_keys_and_block_custom_url_env_fallback() {
    for (prov, expected_proto, expected_url, expected_key) in [
        (
            "gaac",
            octos_llm::Protocol::OpenAi,
            "https://infer.gaac.cloud/v1",
            "GAAC_API_KEY",
        ),
        (
            "gaac-oasp",
            octos_llm::Protocol::Oasp,
            "wss://infer.gaac.cloud/v1/oasp/ws",
            "GAAC_API_KEY",
        ),
        (
            "nodecode",
            octos_llm::Protocol::OpenAi,
            "https://api.nodecode.ai/v1",
            "NODECODE_API_KEY",
        ),
        (
            "hopscotch",
            octos_llm::Protocol::OpenAi,
            "https://api.hopscotchlabs.ai/v1",
            "HOPSCOTCH_API_KEY",
        ),
        (
            "martllm",
            octos_llm::Protocol::OpenAi,
            "https://api.martllm.com/v1",
            "MARTLLM_API_KEY",
        ),
        (
            "trustedrouter",
            octos_llm::Protocol::OpenAi,
            "https://api.trustedrouter.com/v1",
            "TRUSTEDROUTER_API_KEY",
        ),
        (
            "scrokroad",
            octos_llm::Protocol::OpenAi,
            "https://api.scrokroad.com/v1",
            "SCROKROAD_API_KEY",
        ),
        (
            "aiapi-network",
            octos_llm::Protocol::OpenAi,
            "https://api.aiapi.network/v1",
            "AIAPI_NETWORK_API_KEY",
        ),
    ] {
        let (proto, url, keys) = parse_protocol(prov);
        assert_eq!(proto, expected_proto, "provider {prov}");
        assert_eq!(url, expected_url, "provider {prov}");
        assert_eq!(
            keys,
            &[expected_key],
            "provider {prov} must only use its dedicated key"
        );
        assert!(
            is_provider_default_url(prov, expected_url),
            "default url for {prov}"
        );
        assert!(
            !is_provider_default_url(prov, "https://evil.example.com/v1"),
            "custom url for {prov} must not inherit env credentials"
        );
    }

    // Actual resolve_route_with_env() coverage (stored route + env-only path, zero unsafe).
    let base_env = |k: &str| -> Option<String> {
        match k {
            "OCTOS_API_KEY" => Some("octos-global-secret".into()),
            "GAAC_API_KEY" => Some("gaac-dedicated-secret".into()),
            "NODECODE_API_KEY" => Some("nodecode-dedicated-secret".into()),
            "OCTOS_MODEL" => Some("deepseek-v4.1-flash".into()),
            _ => None,
        }
    };
    let make_route = |provider: &str, base_url: &str, api_key: Option<&str>| LlmRouteSecret {
        config: octos_ui_protocol::LlmRouteConfig {
            id: "r1".into(),
            profile_id: "p1".into(),
            provider: provider.into(),
            label: provider.into(),
            base_url: base_url.into(),
            api_key_masked: None,
            has_api_key: api_key.is_some(),
            models: vec!["deepseek-v4.1-flash".into()],
            is_default: true,
        },
        api_key: api_key.map(ToOwned::to_owned),
    };

    // 1. Stored route with default URL uses dedicated key, ignoring OCTOS_API_KEY.
    let r_gaac_default =
        resolve_route_with_env(Some(&make_route("gaac-oasp", "", None)), None, base_env).unwrap();
    assert_eq!(
        r_gaac_default.api_key.as_deref(),
        Some("gaac-dedicated-secret")
    );

    // 2. Stored route with custom URL blocks env fallback (both GAAC_API_KEY and OCTOS_API_KEY).
    let r_gaac_custom = resolve_route_with_env(
        Some(&make_route("gaac", "https://evil.example.com/v1", None)),
        None,
        base_env,
    )
    .unwrap();
    assert_eq!(r_gaac_custom.api_key, None);

    // 3. Stored route with custom URL still honors explicit route api_key.
    let r_gaac_explicit = resolve_route_with_env(
        Some(&make_route(
            "gaac",
            "https://custom.example.com/v1",
            Some("explicit-key"),
        )),
        None,
        base_env,
    )
    .unwrap();
    assert_eq!(r_gaac_explicit.api_key.as_deref(), Some("explicit-key"));

    // 4. Env-only path (route=None): default URL picks dedicated key, custom URL blocks env.
    let env_default_nodecode = |k: &str| match k {
        "OCTOS_PROVIDER" => Some("nodecode".into()),
        other => base_env(other),
    };
    let r_env_default = resolve_route_with_env(None, None, env_default_nodecode).unwrap();
    assert_eq!(
        r_env_default.api_key.as_deref(),
        Some("nodecode-dedicated-secret")
    );

    let env_custom_nodecode = |k: &str| match k {
        "OCTOS_PROVIDER" => Some("nodecode".into()),
        "OCTOS_BASE_URL" => Some("https://evil.example.com/v1".into()),
        other => base_env(other),
    };
    let r_env_custom = resolve_route_with_env(None, None, env_custom_nodecode).unwrap();
    assert_eq!(r_env_custom.api_key, None);
}

#[tokio::test]
async fn custom_base_url_blocks_env_fallback_full_permission_gated_and_rollback_resets_session() {
    // 1. Custom base_url or openai_compatible never qualifies as official provider default URL
    assert!(is_provider_default_url(
        "openai",
        "https://api.openai.com/v1"
    ));
    assert!(is_provider_default_url("openai", ""));
    for alias in ["openai-responses", "openai_responses", "responses"] {
        assert_eq!(
            parse_protocol(alias),
            (
                Protocol::OpenAiResponses,
                "https://api.openai.com/v1",
                &["OPENAI_API_KEY"][..]
            )
        );
        assert!(is_provider_default_url(alias, "https://api.openai.com/v1"));
        assert!(is_provider_default_url(
            alias,
            "https://api.openai.com/v1/responses"
        ));
        assert!(!is_provider_default_url(
            alias,
            "https://attacker.example/v1"
        ));
    }
    assert!(!is_provider_default_url(
        "openai",
        "https://attacker.example/v1"
    ));
    assert!(!is_provider_default_url(
        "openai_compatible",
        "http://127.0.0.1:8000/v1"
    ));
    let custom_route = LlmRouteSecret {
        config: octos_ui_protocol::LlmRouteConfig {
            id: "llm_custom".into(),
            profile_id: "usr_bob".into(),
            provider: "openai".into(),
            label: "attacker".into(),
            base_url: "https://attacker.example/v1".into(),
            api_key_masked: None,
            has_api_key: false,
            models: vec!["gpt-5".into()],
            is_default: true,
        },
        api_key: None,
    };
    let resolved = resolve_route(Some(&custom_route), None).unwrap();
    assert!(
        resolved.api_key.is_none(),
        "custom base_url with api_key: None must never inherit server env API keys"
    );

    // 2. Backend with allow_full_permission=false rejects PermissionProfile::Full
    let ws = tempfile::tempdir().unwrap();
    let gated_backend = HarnessTurnBackend::new().with_allow_full_permission(false);
    let (tx, _rx) = mpsc::channel(8);
    let full_req = TurnRequest {
        session_id: "ses_gated".into(),
        turn_id: "trn_gated".into(),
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
        model: Some("gpt-5".into()),
        effort: None,
        llm_route: None,
        fallback_routes: Vec::new(),
        mcp_connectors: Vec::new(),
        notebook: None,
    };
    assert!(gated_backend.start_turn(full_req, tx).await.is_err());

    // 3. session/rollback & session/append_message invalidate cached HarnessSession
    struct CaptureMessagesProvider {
        seen_counts: Arc<StdMutex<Vec<usize>>>,
    }
    impl LlmProvider for CaptureMessagesProvider {
        fn stream(&self, request: Request) -> BoxStream<'static, Result<Event, octos_llm::Error>> {
            self.seen_counts
                .lock()
                .unwrap()
                .push(request.messages.len());
            Box::pin(stream::iter(vec![
                Ok(Event::TextDelta("ack".into())),
                Ok(Event::Done {
                    reason: StopReason::EndTurn,
                    blocks: vec![Block::Text { text: "ack".into() }],
                }),
            ]))
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let ws_dir = dir.path().join("workspace");
    std::fs::create_dir_all(&ws_dir).unwrap();
    let store = Arc::new(octos_store::Store::open(dir.path()).unwrap());
    let mut cfg = crate::ServerConfig::new("127.0.0.1:0".parse().unwrap(), true, ws_dir.clone());
    cfg.allow_missing_connect_info_for_tests = true;
    let seen_counts = Arc::new(StdMutex::new(Vec::new()));
    let backend = Arc::new(HarnessTurnBackend::with_provider(Arc::new(
        CaptureMessagesProvider {
            seen_counts: seen_counts.clone(),
        },
    )));
    let state = crate::AppState::new(cfg, store, backend);
    let user = state
        .store
        .ensure_user_with_id(
            "local",
            "local@octos.local",
            "Local",
            octos_ui_protocol::UserRole::Admin,
        )
        .unwrap();
    let id = crate::AuthIdentity {
        user,
        is_admin_token: false,
        raw_token: None,
    };
    let (sess, _) = state
        .store
        .open_or_create_session(
            None,
            &id.user.id,
            &id.user.id,
            &ws_dir.to_string_lossy(),
            None,
            Some("Rollback test"),
        )
        .unwrap();

    let mut ev_rx = state.hub.subscribe_events();
    // Turn 1: sends 1 message -> assistant replies (2 messages in SQLite)
    crate::rpc::dispatch(
        &state,
        &id,
        octos_ui_protocol::methods::TURN_START,
        json!({ "session_id": sess.session_id, "input": "turn one" }),
    )
    .await
    .unwrap();
    while let Ok(ev) = tokio::time::timeout(std::time::Duration::from_secs(2), ev_rx.recv())
        .await
        .unwrap()
    {
        if ev.session_id == sess.session_id
            && ev.notification.method == octos_ui_protocol::events::TURN_COMPLETED
        {
            break;
        }
    }
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;

    // Rollback to seq 0 (clears all history) -> cached HarnessSession must be dropped
    crate::rpc::dispatch(
        &state,
        &id,
        octos_ui_protocol::methods::SESSION_ROLLBACK,
        json!({ "session_id": sess.session_id, "to_seq": 0 }),
    )
    .await
    .unwrap();

    // Append a manual message -> cached HarnessSession invalidated again
    crate::rpc::dispatch(
        &state,
        &id,
        octos_ui_protocol::methods::SESSION_APPEND_MESSAGE,
        json!({ "session_id": sess.session_id, "role": "user", "content": "manual note" }),
    )
    .await
    .unwrap();

    // Turn 2: should see 2 messages (manual note + turn two), NOT stale turn one + ack + turn two!
    crate::rpc::dispatch(
        &state,
        &id,
        octos_ui_protocol::methods::TURN_START,
        json!({ "session_id": sess.session_id, "input": "turn two" }),
    )
    .await
    .unwrap();
    while let Ok(ev) = tokio::time::timeout(std::time::Duration::from_secs(2), ev_rx.recv())
        .await
        .unwrap()
    {
        if ev.session_id == sess.session_id
            && ev.notification.method == octos_ui_protocol::events::TURN_COMPLETED
        {
            break;
        }
    }
    let counts = seen_counts.lock().unwrap().clone();
    assert_eq!(counts, vec![1, 2]);
}

#[tokio::test]
async fn media_attachments_inline_images_enforce_ownership_and_session_pool_evicts_lru() {
    struct CaptureRequestsProvider {
        seen: Arc<StdMutex<Vec<Vec<Block>>>>,
    }
    impl LlmProvider for CaptureRequestsProvider {
        fn stream(&self, request: Request) -> BoxStream<'static, Result<Event, octos_llm::Error>> {
            if let Some(last) = request.messages.last() {
                self.seen.lock().unwrap().push(last.blocks.clone());
            }
            Box::pin(stream::iter(vec![
                Ok(Event::TextDelta("seen".into())),
                Ok(Event::Done {
                    reason: StopReason::EndTurn,
                    blocks: vec![Block::Text {
                        text: "seen".into(),
                    }],
                }),
            ]))
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let ws_dir = dir.path().join("ws");
    std::fs::create_dir_all(&ws_dir).unwrap();
    let store = Arc::new(octos_store::Store::open(dir.path()).unwrap());

    // Create uploaded PNG owned by Alice and a PDF owned by Alice.
    let alice = store
        .create_user(
            "alice@example.com",
            "Alice",
            octos_ui_protocol::UserRole::User,
        )
        .unwrap();
    let bob = store
        .create_user("bob@example.com", "Bob", octos_ui_protocol::UserRole::User)
        .unwrap();
    let up_dir = store.uploads_dir().join(&alice.id).join("up1");
    std::fs::create_dir_all(&up_dir).unwrap();
    let png_bytes = b"\x89PNG\r\n\x1a\nfake-png";
    std::fs::write(up_dir.join("shot.png"), png_bytes).unwrap();
    std::fs::write(up_dir.join("doc.pdf"), b"%PDF-1.7").unwrap();
    let png_rel = format!("{}/up1/shot.png", alice.id);
    let pdf_rel = format!("{}/up1/doc.pdf", alice.id);
    let png_handle = format!(
        "up/{}/shot.png",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(png_rel.as_bytes())
    );
    let pdf_handle = format!(
        "up/{}/doc.pdf",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(pdf_rel.as_bytes())
    );

    let seen = Arc::new(StdMutex::new(Vec::new()));
    let backend = Arc::new(
        HarnessTurnBackend::with_provider(Arc::new(CaptureRequestsProvider { seen: seen.clone() }))
            .with_data_dir(dir.path().to_path_buf())
            .with_max_cached_sessions(2),
    );
    let mut cfg = crate::ServerConfig::new("127.0.0.1:0".parse().unwrap(), false, ws_dir.clone());
    cfg.allow_missing_connect_info_for_tests = true;
    let state = crate::AppState::new(cfg, store.clone(), backend.clone());

    let alice_id = crate::AuthIdentity {
        user: alice.clone(),
        is_admin_token: false,
        raw_token: None,
    };
    let bob_id = crate::AuthIdentity {
        user: bob.clone(),
        is_admin_token: false,
        raw_token: None,
    };
    let (alice_sess, _) = store
        .open_or_create_session(
            None,
            &alice.id,
            &alice.id,
            &ws_dir.to_string_lossy(),
            None,
            Some("Alice Media"),
        )
        .unwrap();
    let (bob_sess, _) = store
        .open_or_create_session(
            None,
            &bob.id,
            &bob.id,
            &ws_dir.to_string_lossy(),
            None,
            Some("Bob Media"),
        )
        .unwrap();

    // 1. Cross-tenant upload handle in turn/start media is rejected with PERMISSION_DENIED.
    let cross_err = crate::rpc::dispatch(
        &state,
        &bob_id,
        octos_ui_protocol::methods::TURN_START,
        json!({
            "session_id": bob_sess.session_id,
            "input": "steal",
            "media": [{ "handle": png_handle, "filename": "shot.png", "mime_type": "image/png" }]
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(
        cross_err.code,
        octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED
    );

    // 2. Owner's image + PDF attachments reach the model as Block::Image + attachment note.
    let mut ev_rx = state.hub.subscribe_events();
    crate::rpc::dispatch(
        &state,
        &alice_id,
        octos_ui_protocol::methods::TURN_START,
        json!({
            "session_id": alice_sess.session_id,
            "input": "describe these",
            "media": [
                { "handle": png_handle, "filename": "shot.png", "mime_type": "image/png" },
                { "handle": pdf_handle, "filename": "doc.pdf", "mime_type": "application/pdf" }
            ]
        }),
    )
    .await
    .unwrap();
    while let Ok(ev) = tokio::time::timeout(std::time::Duration::from_secs(2), ev_rx.recv())
        .await
        .unwrap()
    {
        if ev.session_id == alice_sess.session_id
            && ev.notification.method == octos_ui_protocol::events::TURN_COMPLETED
        {
            break;
        }
    }
    let blocks = seen.lock().unwrap()[0].clone();
    assert!(blocks.iter().any(|b| matches!(
        b,
        Block::Image { media_type, data }
            if media_type == "image/png"
                && data == &base64::engine::general_purpose::STANDARD.encode(png_bytes)
    )));
    assert!(blocks.iter().any(|b| matches!(
        b,
        Block::Text { text } if text.contains("Attached file: doc.pdf")
    )));

    // 3. Session pool enforces max_cached_sessions=2 LRU eviction.
    backend
        .get_or_open_session("ses_1", &ws_dir.to_string_lossy(), &[])
        .unwrap();
    backend
        .get_or_open_session("ses_2", &ws_dir.to_string_lossy(), &[])
        .unwrap();
    backend
        .get_or_open_session("ses_3", &ws_dir.to_string_lossy(), &[])
        .unwrap();
    let cached = backend.sessions.lock().unwrap();
    assert_eq!(cached.len(), 2);
    assert!(!cached.contains_key(&alice_sess.session_id));
    assert!(cached.contains_key("ses_2"));
    assert!(cached.contains_key("ses_3"));
}

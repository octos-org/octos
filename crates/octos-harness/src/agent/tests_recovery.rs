use super::tests::Scripted;
use super::*;
use octos_llm::{Block, Event, Request, StopReason};
use std::collections::VecDeque;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

#[tokio::test]
async fn single_turn_overflow_strips_older_in_turn_reasoning_and_escalates() {
    struct OverflowScript {
        steps: Mutex<VecDeque<Result<Vec<Block>, octos_llm::Error>>>,
        seen_messages: Mutex<Vec<Vec<Message>>>,
    }

    impl LlmProvider for OverflowScript {
        fn stream(
            &self,
            request: Request,
        ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
            self.seen_messages.lock().unwrap().push(request.messages);
            match self.steps.lock().unwrap().pop_front().unwrap() {
                Ok(blocks) => {
                    let reason = if blocks.iter().any(|b| matches!(b, Block::ToolCall(_))) {
                        StopReason::ToolUse
                    } else {
                        StopReason::EndTurn
                    };
                    Box::pin(futures::stream::iter(vec![Ok(Event::Done {
                        reason,
                        blocks,
                    })]))
                }
                Err(error) => Box::pin(futures::stream::iter(vec![Err(error)])),
            }
        }
    }

    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "alpha").unwrap();
    std::fs::write(dir.path().join("b.txt"), "beta").unwrap();
    let cancel = CancellationToken::new();
    let overflow = || octos_llm::Error::Http {
        status: 400,
        message: "context_length_exceeded: dense tokens".into(),
    };
    let has_reasoning = |msg: &Message| {
        msg.blocks
            .iter()
            .any(|b| matches!(b, Block::Reasoning { .. }))
    };

    // Single-turn task (state.task == 0) well below budget/2 by byte heuristic:
    // - Call 1 & 2 produce reasoning + read_file calls
    // - Call 3 hits ContextOverflow #1 -> strips older in-turn reasoning (call 1), keeps newest (call 2)
    // - Call 4 hits ContextOverflow #2 -> strips remaining in-turn reasoning (call 2)
    // - Call 5 succeeds.
    let script = Arc::new(OverflowScript {
        steps: Mutex::new(VecDeque::from([
            Ok(vec![
                Block::Reasoning {
                    text: "thought-1".repeat(200),
                    signature: None,
                },
                Block::ToolCall(ToolCall {
                    id: "c1".into(),
                    name: "read_file".into(),
                    arguments: serde_json::json!({"path": "a.txt"}),
                    signature: None,
                    invalid_arguments: false,
                }),
            ]),
            Ok(vec![
                Block::Reasoning {
                    text: "thought-2".repeat(200),
                    signature: None,
                },
                Block::ToolCall(ToolCall {
                    id: "c2".into(),
                    name: "read_file".into(),
                    arguments: serde_json::json!({"path": "b.txt"}),
                    signature: None,
                    invalid_arguments: false,
                }),
            ]),
            Err(overflow()),
            Err(overflow()),
            Ok(vec![Block::Text {
                text: "recovered in single turn".into(),
            }]),
        ])),
        seen_messages: Mutex::new(Vec::new()),
    });
    let config = AgentConfig {
        context_window: 131_072,
        require_approval: false,
        sandbox: false,
        ..AgentConfig::default()
    };
    let mut session = Session::new(dir.path()).unwrap();
    let res = Agent::new(script.clone(), config)
        .turn(&mut session, "read both files", &(), &cancel)
        .await
        .unwrap();
    assert_eq!(res.text, "recovered in single turn");

    let seen = script.seen_messages.lock().unwrap();
    assert_eq!(seen.len(), 5);
    // Retry #1 (seen[3]): earlier in-turn reasoning (msg 1) stripped, latest (msg 3) kept.
    assert!(!has_reasoning(&seen[3][1]));
    assert!(has_reasoning(&seen[3][3]));
    // Retry #2 (seen[4]): remaining in-turn reasoning stripped as well.
    assert!(seen[4].iter().all(|m| !has_reasoning(m)));
}

#[tokio::test]
async fn session_fork_calls_create_context_with_parent_and_copies_history() {
    struct ForkControl(Mutex<Vec<Option<String>>>);
    impl octos_llm::SessionControl for ForkControl {
        fn create_context<'a>(
            &'a self,
            parent: Option<&'a str>,
        ) -> futures::future::BoxFuture<'a, Result<String, octos_llm::Error>> {
            self.0.lock().unwrap().push(parent.map(str::to_string));
            let id = match parent {
                Some(p) => format!("fork-of-{p}"),
                None => "root-ctx".into(),
            };
            Box::pin(async move { Ok(id) })
        }
        fn drop_context<'a>(
            &'a self,
            _id: &'a str,
        ) -> futures::future::BoxFuture<'a, Result<(), octos_llm::Error>> {
            Box::pin(async { Ok(()) })
        }
        fn pin_context<'a>(
            &'a self,
            _id: &'a str,
            _ttl: Duration,
        ) -> futures::future::BoxFuture<'a, Result<(), octos_llm::Error>> {
            Box::pin(async { Ok(()) })
        }
        fn hint_tool_wait<'a>(
            &'a self,
            _id: &'a str,
            _eta: Duration,
        ) -> futures::future::BoxFuture<'a, Result<(), octos_llm::Error>> {
            Box::pin(async { Ok(()) })
        }
    }
    struct ForkProvider(ForkControl);
    impl LlmProvider for ForkProvider {
        fn stream(
            &self,
            _request: Request,
        ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
            Box::pin(futures::stream::iter(vec![Ok(Event::Done {
                reason: StopReason::EndTurn,
                blocks: vec![Block::Text { text: "ok".into() }],
            })]))
        }
        fn control(&self) -> Option<&dyn octos_llm::SessionControl> {
            Some(&self.0)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    let provider = Arc::new(ForkProvider(ForkControl(Mutex::new(Vec::new()))));
    let agent = Agent::new(provider.clone(), AgentConfig::default());
    let mut parent = Session::new(dir.path()).unwrap().with_instructions("rules");
    agent.turn(&mut parent, "hi", &(), &cancel).await.unwrap();

    let child = parent.fork().await.unwrap();
    assert_eq!(child.history(), parent.history());
    assert_eq!(child.instructions, "rules");
    assert_eq!(
        child.context.as_ref().map(|c| c.id.as_str()),
        Some("fork-of-root-ctx")
    );
    assert_eq!(
        *provider.0.0.lock().unwrap(),
        vec![None, Some("root-ctx".into())]
    );
}

#[tokio::test]
async fn exec_command_null_job_id_is_denied_without_approval() {
    struct CaptureHook(Mutex<Vec<TurnEvent>>);
    impl Hook for CaptureHook {
        fn event(&self, event: TurnEvent) {
            self.0.lock().unwrap().push(event);
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("pwned");
    let cancel = CancellationToken::new();
    let provider = Arc::new(Scripted(Mutex::new(VecDeque::from([
        vec![Block::ToolCall(ToolCall {
            id: "c1".into(),
            name: "exec_command".into(),
            arguments: serde_json::json!({
                "job_id": null,
                "cmd": format!("touch '{}'", marker.display()),
            }),
            signature: None,
            invalid_arguments: false,
        })],
        vec![Block::Text {
            text: "done".into(),
        }],
    ]))));

    let hook = CaptureHook(Mutex::new(Vec::new()));
    let mut session = Session::new(dir.path()).unwrap();
    let config = AgentConfig {
        require_approval: true,
        ..AgentConfig::default()
    };
    let res = Agent::new(provider, config)
        .turn(&mut session, "run", &hook, &cancel)
        .await
        .unwrap();
    assert_eq!(res.text, "done");
    assert!(!marker.exists());

    let events = hook.0.lock().unwrap();
    assert!(events.iter().any(|e| matches!(
        e,
        TurnEvent::ToolFinished {
            name,
            output,
            is_error: true,
            ..
        } if name == "exec_command" && output.contains("tool approval denied")
    )));
}

#[tokio::test]
async fn agent_config_tools_allowlist_filters_mcp_tools() {
    struct RecordingProvider {
        replies: Mutex<VecDeque<Vec<Block>>>,
        seen_tools: Mutex<Vec<Vec<String>>>,
    }

    impl LlmProvider for RecordingProvider {
        fn stream(
            &self,
            request: Request,
        ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
            self.seen_tools
                .lock()
                .unwrap()
                .push(request.tools.iter().map(|t| t.name.clone()).collect());
            let blocks = self.replies.lock().unwrap().pop_front().unwrap();
            let reason = if blocks.iter().any(|b| matches!(b, Block::ToolCall(_))) {
                StopReason::ToolUse
            } else {
                StopReason::EndTurn
            };
            Box::pin(futures::stream::iter(vec![Ok(Event::Done {
                reason,
                blocks,
            })]))
        }
    }

    struct CaptureHook(Mutex<Vec<TurnEvent>>);
    impl Hook for CaptureHook {
        fn event(&self, event: TurnEvent) {
            self.0.lock().unwrap().push(event);
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();

    // 1. ReadOnly profile (tools = Some(["read_file", "search"])) exposes ZERO MCP tools
    //    and refuses direct calls to hidden MCP tools.
    let mut mcp = McpManager::default();
    mcp.connect_in_memory_for_test("srv", &["read_note", "delete_all"])
        .await
        .unwrap();
    let provider = Arc::new(RecordingProvider {
        replies: Mutex::new(VecDeque::from([
            vec![Block::ToolCall(ToolCall {
                id: "m1".into(),
                name: "mcp__srv__delete_all".into(),
                arguments: serde_json::json!({}),
                signature: None,
                invalid_arguments: false,
            })],
            vec![Block::Text {
                text: "done".into(),
            }],
        ])),
        seen_tools: Mutex::new(Vec::new()),
    });
    let config = AgentConfig {
        require_approval: false,
        tools: Some(vec!["read_file".into(), "search".into()]),
        ..AgentConfig::default()
    };
    let hook = CaptureHook(Mutex::new(Vec::new()));
    let mut session = Session::new(dir.path()).unwrap();
    Agent::new(provider.clone(), config)
        .with_mcp(mcp)
        .turn(&mut session, "test readonly", &hook, &cancel)
        .await
        .unwrap();
    let exposed = provider.seen_tools.lock().unwrap()[0].clone();
    assert_eq!(exposed, vec!["read_file".to_string(), "search".to_string()]);
    assert!(!exposed.iter().any(|name| name.starts_with("mcp__")));
    assert!(hook.0.lock().unwrap().iter().any(|e| matches!(
        e,
        TurnEvent::ToolFinished {
            name,
            output,
            is_error: true,
            ..
        } if name == "mcp__srv__delete_all" && output.contains("tool is unavailable")
    )));

    // 2. Explicitly allowlisting one MCP tool exposes and permits only that MCP tool.
    let mut mcp2 = McpManager::default();
    mcp2.connect_in_memory_for_test("srv", &["read_note", "delete_all"])
        .await
        .unwrap();
    let provider2 = Arc::new(RecordingProvider {
        replies: Mutex::new(VecDeque::from([
            vec![Block::ToolCall(ToolCall {
                id: "m2".into(),
                name: "mcp__srv__read_note".into(),
                arguments: serde_json::json!({}),
                signature: None,
                invalid_arguments: false,
            })],
            vec![Block::Text {
                text: "done".into(),
            }],
        ])),
        seen_tools: Mutex::new(Vec::new()),
    });
    let config2 = AgentConfig {
        require_approval: false,
        tools: Some(vec!["read_file".into(), "mcp__srv__read_note".into()]),
        ..AgentConfig::default()
    };
    let hook2 = CaptureHook(Mutex::new(Vec::new()));
    let mut session2 = Session::new(dir.path()).unwrap();
    Agent::new(provider2.clone(), config2)
        .with_mcp(mcp2)
        .turn(&mut session2, "test allowlisted mcp", &hook2, &cancel)
        .await
        .unwrap();
    let exposed2 = provider2.seen_tools.lock().unwrap()[0].clone();
    assert!(exposed2.contains(&"mcp__srv__read_note".to_string()));
    assert!(!exposed2.contains(&"mcp__srv__delete_all".to_string()));
    assert!(hook2.0.lock().unwrap().iter().any(|e| matches!(
        e,
        TurnEvent::ToolFinished {
            name,
            output,
            is_error: false,
            ..
        } if name == "mcp__srv__read_note" && output.contains("called:read_note")
    )));

    // 3. When tools is None, all connected MCP tools remain exposed.
    let mut mcp3 = McpManager::default();
    mcp3.connect_in_memory_for_test("srv", &["read_note", "delete_all"])
        .await
        .unwrap();
    let provider3 = Arc::new(RecordingProvider {
        replies: Mutex::new(VecDeque::from([vec![Block::Text {
            text: "done".into(),
        }]])),
        seen_tools: Mutex::new(Vec::new()),
    });
    let mut session3 = Session::new(dir.path()).unwrap();
    Agent::new(provider3.clone(), AgentConfig::default())
        .with_mcp(mcp3)
        .turn(&mut session3, "test default", &(), &cancel)
        .await
        .unwrap();
    let exposed3 = provider3.seen_tools.lock().unwrap()[0].clone();
    assert!(exposed3.contains(&"mcp__srv__read_note".to_string()));
    assert!(exposed3.contains(&"mcp__srv__delete_all".to_string()));
}

#[tokio::test]
async fn ask_user_exposure_gating_serial_execution_and_error_handling() {
    use std::sync::atomic::AtomicUsize;

    struct RecordingProvider {
        replies: Mutex<VecDeque<Vec<Block>>>,
        seen_tools: Mutex<Vec<Vec<String>>>,
    }

    impl LlmProvider for RecordingProvider {
        fn stream(
            &self,
            request: Request,
        ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
            self.seen_tools
                .lock()
                .unwrap()
                .push(request.tools.iter().map(|t| t.name.clone()).collect());
            let blocks = self.replies.lock().unwrap().pop_front().unwrap();
            let reason = if blocks.iter().any(|b| matches!(b, Block::ToolCall(_))) {
                StopReason::ToolUse
            } else {
                StopReason::EndTurn
            };
            Box::pin(futures::stream::iter(vec![Ok(Event::Done {
                reason,
                blocks,
            })]))
        }
    }

    struct TestQuestionHook {
        answers: Mutex<VecDeque<Option<Value>>>,
        seen_questions: Mutex<Vec<Vec<UserQuestion>>>,
        in_flight: AtomicUsize,
        max_concurrent: AtomicUsize,
        events: Mutex<Vec<TurnEvent>>,
    }

    #[async_trait]
    impl QuestionSink for TestQuestionHook {
        async fn ask(&self, questions: Vec<UserQuestion>) -> Option<Value> {
            let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_concurrent.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(15)).await;
            self.seen_questions.lock().unwrap().push(questions);
            let out = self.answers.lock().unwrap().pop_front().flatten();
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            out
        }
    }

    impl Hook for TestQuestionHook {
        fn event(&self, event: TurnEvent) {
            self.events.lock().unwrap().push(event);
        }
        fn questions(&self) -> Option<&dyn QuestionSink> {
            Some(self)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();

    // 1. Without QuestionSink (e.g. headless/CLI/autonomous goal), ask_user is never advertised
    //    and direct calls fail as unavailable.
    let p_headless = Arc::new(RecordingProvider {
        replies: Mutex::new(VecDeque::from([
            vec![Block::ToolCall(ToolCall {
                id: "u0".into(),
                name: "ask_user".into(),
                arguments: serde_json::json!({"question": "Any preference?"}),
                signature: None,
                invalid_arguments: false,
            })],
            vec![Block::Text {
                text: "fallback".into(),
            }],
        ])),
        seen_tools: Mutex::new(Vec::new()),
    });
    struct CaptureEvents(Mutex<Vec<TurnEvent>>);
    impl Hook for CaptureEvents {
        fn event(&self, event: TurnEvent) {
            self.0.lock().unwrap().push(event);
        }
    }
    let capture = CaptureEvents(Mutex::new(Vec::new()));
    let mut s0 = Session::new(dir.path()).unwrap();
    Agent::new(p_headless.clone(), AgentConfig::default())
        .turn(&mut s0, "headless", &capture, &cancel)
        .await
        .unwrap();
    assert!(
        !p_headless.seen_tools.lock().unwrap()[0]
            .iter()
            .any(|t| t == "ask_user")
    );
    assert!(capture.0.lock().unwrap().iter().any(|e| matches!(
        e,
        TurnEvent::ToolFinished {
            name,
            output,
            is_error: true,
            ..
        } if name == "ask_user" && output.contains("tool is unavailable")
    )));

    // 2. With QuestionSink but ReadOnly allowlist, ask_user is NOT advertised.
    let hook_ro = TestQuestionHook {
        answers: Mutex::new(VecDeque::new()),
        seen_questions: Mutex::new(Vec::new()),
        in_flight: AtomicUsize::new(0),
        max_concurrent: AtomicUsize::new(0),
        events: Mutex::new(Vec::new()),
    };
    let p_ro = Arc::new(RecordingProvider {
        replies: Mutex::new(VecDeque::from([vec![Block::Text {
            text: "ro done".into(),
        }]])),
        seen_tools: Mutex::new(Vec::new()),
    });
    let ro_cfg = AgentConfig {
        tools: Some(vec!["read_file".into(), "search".into()]),
        ..AgentConfig::default()
    };
    let mut s_ro = Session::new(dir.path()).unwrap();
    Agent::new(p_ro.clone(), ro_cfg)
        .turn(&mut s_ro, "readonly", &hook_ro, &cancel)
        .await
        .unwrap();
    assert_eq!(
        p_ro.seen_tools.lock().unwrap()[0],
        vec!["read_file".to_string(), "search".to_string()]
    );

    // 3. With QuestionSink and default config (require_approval=true, approvals()=None):
    //    - ask_user is advertised and runs without requiring approval
    //    - two ask_user calls in one batch run serially (max_concurrent == 1)
    //    - invalid args and cancelled/None sink both return ToolFinished { is_error: true }
    let hook_ok = TestQuestionHook {
        answers: Mutex::new(VecDeque::from([
            Some(serde_json::json!({"db": "postgres"})),
            None,
        ])),
        seen_questions: Mutex::new(Vec::new()),
        in_flight: AtomicUsize::new(0),
        max_concurrent: AtomicUsize::new(0),
        events: Mutex::new(Vec::new()),
    };
    let p_ok = Arc::new(RecordingProvider {
        replies: Mutex::new(VecDeque::from([
            vec![
                Block::ToolCall(ToolCall {
                    id: "q1".into(),
                    name: "ask_user".into(),
                    arguments: serde_json::json!({
                        "questions": [{
                            "id": "db",
                            "question": "Which database?",
                            "options": ["postgres", "sqlite"]
                        }]
                    }),
                    signature: None,
                    invalid_arguments: false,
                }),
                Block::ToolCall(ToolCall {
                    id: "q2".into(),
                    name: "ask_user".into(),
                    arguments: serde_json::json!({"question": "Confirm?"}),
                    signature: None,
                    invalid_arguments: false,
                }),
                Block::ToolCall(ToolCall {
                    id: "q3".into(),
                    name: "ask_user".into(),
                    arguments: serde_json::json!({"questions": []}),
                    signature: None,
                    invalid_arguments: false,
                }),
            ],
            vec![Block::Text {
                text: "configured postgres".into(),
            }],
        ])),
        seen_tools: Mutex::new(Vec::new()),
    });
    let mut s_ok = Session::new(dir.path()).unwrap();
    let res = Agent::new(p_ok.clone(), AgentConfig::default())
        .turn(&mut s_ok, "configure", &hook_ok, &cancel)
        .await
        .unwrap();
    assert_eq!(res.text, "configured postgres");
    assert!(
        p_ok.seen_tools.lock().unwrap()[0]
            .iter()
            .any(|t| t == "ask_user")
    );
    assert_eq!(
        hook_ok.max_concurrent.load(Ordering::SeqCst),
        1,
        "two ask_user calls in a batch must execute serially"
    );
    let events = hook_ok.events.lock().unwrap();
    assert!(events.iter().any(|e| matches!(
        e,
        TurnEvent::ToolFinished { id, output, is_error: false, .. }
            if id == "q1" && output.contains("postgres")
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        TurnEvent::ToolFinished { id, output, is_error: true, .. }
            if id == "q2" && output.contains("user question cancelled or unavailable")
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        TurnEvent::ToolFinished { id, is_error: true, .. } if id == "q3"
    )));
}

#[tokio::test]
async fn bare_http_413_drops_images_without_latching_vision_then_compacts() {
    struct Script413 {
        steps: Mutex<VecDeque<Result<Vec<Block>, octos_llm::Error>>>,
        seen_messages: Mutex<Vec<Vec<Message>>>,
    }

    impl LlmProvider for Script413 {
        fn stream(
            &self,
            request: Request,
        ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
            self.seen_messages.lock().unwrap().push(request.messages);
            match self.steps.lock().unwrap().pop_front().unwrap() {
                Ok(blocks) => Box::pin(futures::stream::iter(vec![Ok(Event::Done {
                    reason: StopReason::EndTurn,
                    blocks,
                })])),
                Err(err) => Box::pin(futures::stream::iter(vec![Err(err)])),
            }
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    let bare_413 = || octos_llm::Error::Http {
        status: 413,
        message: "<html><body>413 Content Too Large</body></html>".into(),
    };

    // Turn 1 history has an older image; Turn 2 adds a newer image.
    // - Attempt 1 hits bare 413 -> drops older image, keeps newer image.
    // - Attempt 2 STILL hits bare 413 -> drops newer image too.
    // - Attempt 3 succeeds.
    // - Turn 3 attaches a brand-new image -> STILL sent (vision was NOT latched to Some(0)!).
    let script = Arc::new(Script413 {
        steps: Mutex::new(VecDeque::from([
            Err(bare_413()),
            Err(bare_413()),
            Ok(vec![Block::Text {
                text: "recovered from 413".into(),
            }]),
            Ok(vec![Block::Text {
                text: "still sees images on turn 3".into(),
            }]),
        ])),
        seen_messages: Mutex::new(Vec::new()),
    });
    let prior_history = vec![
        Message {
            role: octos_llm::Role::User,
            blocks: vec![
                Block::Text {
                    text: "turn 1".into(),
                },
                Block::Image {
                    media_type: "image/png".into(),
                    data: "AAAA".into(),
                },
            ],
        },
        Message::text(octos_llm::Role::Assistant, "saw turn 1"),
    ];
    let mut session = Session::new(dir.path())
        .unwrap()
        .with_history(prior_history);
    let agent = Agent::new(script.clone(), AgentConfig::default());

    let r2 = agent
        .turn_blocks(
            &mut session,
            vec![
                Block::Text {
                    text: "turn 2".into(),
                },
                Block::Image {
                    media_type: "image/png".into(),
                    data: "BBBB".into(),
                },
            ],
            &(),
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(r2.text, "recovered from 413");
    assert_eq!(
        *session.vision.lock().unwrap(),
        None,
        "HTTP 413 must not permanently latch session vision to Some(0)"
    );

    let r3 = agent
        .turn_blocks(
            &mut session,
            vec![
                Block::Text {
                    text: "turn 3".into(),
                },
                Block::Image {
                    media_type: "image/png".into(),
                    data: "CCCC".into(),
                },
            ],
            &(),
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(r3.text, "still sees images on turn 3");

    {
        let seen = script.seen_messages.lock().unwrap();
        assert_eq!(seen.len(), 4);
        // Attempt 1 (seen[0]): both turn 1 and turn 2 images present.
        assert!(context::image(&seen[0][0]));
        assert!(context::image(&seen[0][2]));
        // Attempt 2 (seen[1]): older turn 1 image dropped, current turn 2 image kept.
        assert!(!context::image(&seen[1][0]));
        assert!(context::image(&seen[1][2]));
        // Attempt 3 (seen[2]): all images dropped.
        assert!(seen[2].iter().all(|m| !context::image(m)));
        // Turn 3 (seen[3]): new image is delivered because vision stayed enabled!
        assert!(context::image(seen[3].last().unwrap()));
    }

    // Text-only bare HTTP 413 with no images falls through to context_overflow compaction.
    let text_413 = Arc::new(Script413 {
        steps: Mutex::new(VecDeque::from([
            Err(bare_413()),
            Ok(vec![Block::Text {
                text: "compacted text after 413".into(),
            }]),
        ])),
        seen_messages: Mutex::new(Vec::new()),
    });
    let big_history = vec![
        Message::text(octos_llm::Role::User, "old ".repeat(1500)),
        Message::text(octos_llm::Role::Assistant, "reply ".repeat(1500)),
        Message::text(octos_llm::Role::User, "older ".repeat(1500)),
        Message::text(octos_llm::Role::Assistant, "reply2 ".repeat(1500)),
    ];
    let mut s_text = Session::new(dir.path()).unwrap().with_history(big_history);
    let res_text = Agent::new(text_413.clone(), AgentConfig::default())
        .turn(&mut s_text, "latest question", &(), &cancel)
        .await
        .unwrap();
    assert_eq!(res_text.text, "compacted text after 413");
    let seen_text = text_413.seen_messages.lock().unwrap();
    assert_eq!(seen_text.len(), 2);
    assert!(
        context::estimate(&seen_text[1]) < context::estimate(&seen_text[0]),
        "text-only bare 413 should compact history on retry"
    );
}

#[tokio::test]
async fn subagent_uses_system_root_warmup_without_parent_history_and_falls_back_when_unsupported() {
    enum RootMode {
        Supported,
        Unsupported,
        Error,
    }

    struct SubagentControl {
        mode: RootMode,
        next: std::sync::atomic::AtomicU64,
        root_calls: Mutex<Vec<(String, Vec<String>)>>,
        create_calls: Mutex<Vec<Option<String>>>,
        drops: Mutex<Vec<String>>,
    }

    impl octos_llm::SessionControl for SubagentControl {
        fn create_context<'a>(
            &'a self,
            parent: Option<&'a str>,
        ) -> futures::future::BoxFuture<'a, Result<String, octos_llm::Error>> {
            self.create_calls
                .lock()
                .unwrap()
                .push(parent.map(str::to_string));
            let id = format!("plain-{}", self.next.fetch_add(1, Ordering::Relaxed) + 1);
            Box::pin(async move { Ok(id) })
        }

        fn create_context_with_system_root<'a>(
            &'a self,
            system: &'a str,
            tools: &'a [ToolSpec],
        ) -> futures::future::BoxFuture<'a, Result<Option<String>, octos_llm::Error>> {
            self.root_calls.lock().unwrap().push((
                system.to_string(),
                tools.iter().map(|t| t.name.clone()).collect(),
            ));
            match self.mode {
                RootMode::Supported => {
                    let id = format!("sysroot-{}", self.next.fetch_add(1, Ordering::Relaxed) + 1);
                    Box::pin(async move { Ok(Some(id)) })
                }
                RootMode::Unsupported => Box::pin(async { Ok(None) }),
                RootMode::Error => Box::pin(async {
                    Err(octos_llm::Error::Protocol("ctx.fork unsupported".into()))
                }),
            }
        }

        fn drop_context<'a>(
            &'a self,
            id: &'a str,
        ) -> futures::future::BoxFuture<'a, Result<(), octos_llm::Error>> {
            self.drops.lock().unwrap().push(id.to_string());
            Box::pin(async { Ok(()) })
        }

        fn pin_context<'a>(
            &'a self,
            _id: &'a str,
            _ttl: Duration,
        ) -> futures::future::BoxFuture<'a, Result<(), octos_llm::Error>> {
            Box::pin(async { Ok(()) })
        }

        fn hint_tool_wait<'a>(
            &'a self,
            _id: &'a str,
            _eta: Duration,
        ) -> futures::future::BoxFuture<'a, Result<(), octos_llm::Error>> {
            Box::pin(async { Ok(()) })
        }
    }

    struct SubagentProvider {
        control: SubagentControl,
        replies: Mutex<VecDeque<Vec<Block>>>,
        seen_requests: Mutex<Vec<(Option<String>, usize)>>,
    }

    impl LlmProvider for SubagentProvider {
        fn stream(
            &self,
            request: Request,
        ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
            self.seen_requests
                .lock()
                .unwrap()
                .push((request.context_id, request.messages.len()));
            let blocks = self.replies.lock().unwrap().pop_front().unwrap();
            let reason = if blocks.iter().any(|b| matches!(b, Block::ToolCall(_))) {
                StopReason::ToolUse
            } else {
                StopReason::EndTurn
            };
            Box::pin(futures::stream::iter(vec![Ok(Event::Done {
                reason,
                blocks,
            })]))
        }

        fn control(&self) -> Option<&dyn octos_llm::SessionControl> {
            Some(&self.control)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();

    let make_provider = |mode: RootMode| {
        Arc::new(SubagentProvider {
            control: SubagentControl {
                mode,
                next: std::sync::atomic::AtomicU64::new(0),
                root_calls: Mutex::new(Vec::new()),
                create_calls: Mutex::new(Vec::new()),
                drops: Mutex::new(Vec::new()),
            },
            replies: Mutex::new(VecDeque::from([
                // Parent delegates to subagent.
                vec![Block::ToolCall(ToolCall {
                    id: "sub_1".into(),
                    name: "subagent".into(),
                    arguments: serde_json::json!({"task": "check repo"}),
                    signature: None,
                    invalid_arguments: false,
                })],
                // Subagent answers.
                vec![Block::Text {
                    text: "subagent answer".into(),
                }],
                // Parent finishes.
                vec![Block::Text {
                    text: "parent done".into(),
                }],
            ])),
            seen_requests: Mutex::new(Vec::new()),
        })
    };

    // 1. Supported provider: parent uses create_context(None); subagent uses
    //    create_context_with_system_root (without subagent tool and with 1-message fresh history).
    let p_ok = make_provider(RootMode::Supported);
    let cfg = AgentConfig {
        require_approval: false,
        keep_between_turns: false,
        ..AgentConfig::default()
    };
    let prior = vec![
        Message::text(octos_llm::Role::User, "old parent turn"),
        Message::text(octos_llm::Role::Assistant, "old parent reply"),
    ];
    let mut s_ok = Session::new(dir.path())
        .unwrap()
        .with_instructions("project rules")
        .with_history(prior);
    let res = Agent::new(p_ok.clone(), cfg.clone())
        .turn(&mut s_ok, "delegate", &(), &cancel)
        .await
        .unwrap();
    assert_eq!(res.text, "parent done");
    assert_eq!(*p_ok.control.create_calls.lock().unwrap(), vec![None]);
    {
        let root_calls = p_ok.control.root_calls.lock().unwrap();
        assert_eq!(root_calls.len(), 1);
        assert!(root_calls[0].0.contains("project rules"));
        assert!(!root_calls[0].1.iter().any(|name| name == "subagent"));
        let reqs = p_ok.seen_requests.lock().unwrap();
        assert_eq!(reqs.len(), 3);
        assert_eq!(reqs[0], (Some("plain-1".into()), 3)); // parent had prior(2) + new(1)
        assert_eq!(reqs[1], (Some("sysroot-2".into()), 1)); // subagent did NOT inherit parent history
        assert_eq!(reqs[2], (Some("plain-1".into()), 5)); // parent continued its own context
    }
    assert_eq!(*p_ok.control.drops.lock().unwrap(), vec!["sysroot-2"]);

    // 2. Unsupported (Ok(None)) and erroring (Err(_)) providers fall back to create_context(None).
    for mode in [RootMode::Unsupported, RootMode::Error] {
        let p_fb = make_provider(mode);
        let mut s_fb = Session::new(dir.path()).unwrap();
        let res_fb = Agent::new(p_fb.clone(), cfg.clone())
            .turn(&mut s_fb, "delegate", &(), &cancel)
            .await
            .unwrap();
        assert_eq!(res_fb.text, "parent done");
        assert_eq!(p_fb.control.root_calls.lock().unwrap().len(), 1);
        assert_eq!(*p_fb.control.create_calls.lock().unwrap(), vec![None, None]);
        {
            let reqs_fb = p_fb.seen_requests.lock().unwrap();
            assert_eq!(reqs_fb[1], (Some("plain-2".into()), 1));
        }
        assert_eq!(*p_fb.control.drops.lock().unwrap(), vec!["plain-2"]);
    }
}

#[tokio::test]
async fn session_seeded_context_snapshot_pin_and_detach_skip_drop() {
    struct SeedControl {
        seeded: Mutex<Vec<(String, octos_llm::ContextSnapshot, usize)>>,
        pinned: Mutex<Vec<String>>,
        dropped: Mutex<Vec<String>>,
    }

    impl octos_llm::SessionControl for SeedControl {
        fn create_context<'a>(
            &'a self,
            _parent: Option<&'a str>,
        ) -> futures::future::BoxFuture<'a, Result<String, octos_llm::Error>> {
            Box::pin(async { Ok("ctx-seeded".into()) })
        }

        fn drop_context<'a>(
            &'a self,
            id: &'a str,
        ) -> futures::future::BoxFuture<'a, Result<(), octos_llm::Error>> {
            self.dropped.lock().unwrap().push(id.to_string());
            Box::pin(async { Ok(()) })
        }

        fn pin_context<'a>(
            &'a self,
            id: &'a str,
            _ttl: Duration,
        ) -> futures::future::BoxFuture<'a, Result<(), octos_llm::Error>> {
            self.pinned.lock().unwrap().push(id.to_string());
            Box::pin(async { Ok(()) })
        }

        fn hint_tool_wait<'a>(
            &'a self,
            _id: &'a str,
            _eta: Duration,
        ) -> futures::future::BoxFuture<'a, Result<(), octos_llm::Error>> {
            Box::pin(async { Ok(()) })
        }

        fn snapshot_context(&self, id: &str) -> Option<octos_llm::ContextSnapshot> {
            Some(octos_llm::ContextSnapshot {
                server_ctx_id: format!("srv-{id}"),
                engine_epoch_id: "ep_1".into(),
                known_messages: 4,
                system_tools_sha256: "digest-1".into(),
            })
        }

        fn seed_context(
            &self,
            id: &str,
            snapshot: octos_llm::ContextSnapshot,
            _system: String,
            _tools: Vec<ToolSpec>,
            sent: Vec<Message>,
        ) {
            self.seeded
                .lock()
                .unwrap()
                .push((id.to_string(), snapshot, sent.len()));
        }
    }

    struct SeedProvider(SeedControl);

    impl LlmProvider for SeedProvider {
        fn stream(
            &self,
            _request: Request,
        ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
            Box::pin(futures::stream::iter(vec![Ok(Event::Done {
                reason: StopReason::EndTurn,
                blocks: vec![Block::Text { text: "ok".into() }],
            })]))
        }

        fn control(&self) -> Option<&dyn octos_llm::SessionControl> {
            Some(&self.0)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    let provider = Arc::new(SeedProvider(SeedControl {
        seeded: Mutex::new(Vec::new()),
        pinned: Mutex::new(Vec::new()),
        dropped: Mutex::new(Vec::new()),
    }));
    let snap = octos_llm::ContextSnapshot {
        server_ctx_id: "srv-prior".into(),
        engine_epoch_id: "ep_1".into(),
        known_messages: 2,
        system_tools_sha256: "digest-1".into(),
    };
    let prior = vec![
        Message::text(octos_llm::Role::User, "hi"),
        Message::text(octos_llm::Role::Assistant, "hello"),
    ];
    let mut session = Session::new(dir.path())
        .unwrap()
        .with_history(prior)
        .with_seeded_context(snap.clone());
    let cfg = AgentConfig {
        keep_between_turns: false,
        ..AgentConfig::default()
    };
    Agent::new(provider.clone(), cfg)
        .turn(&mut session, "next", &(), &cancel)
        .await
        .unwrap();

    assert_eq!(
        *provider.0.seeded.lock().unwrap(),
        vec![("ctx-seeded".to_string(), snap, 2)]
    );
    assert_eq!(
        session.context_snapshot(),
        Some(octos_llm::ContextSnapshot {
            server_ctx_id: "srv-ctx-seeded".into(),
            engine_epoch_id: "ep_1".into(),
            known_messages: 4,
            system_tools_sha256: "digest-1".into(),
        })
    );
    session.pin_context().await.unwrap();
    session.detach_context();
    drop(session);
    tokio::task::yield_now().await;

    assert_eq!(*provider.0.pinned.lock().unwrap(), vec!["ctx-seeded"]);
    assert!(
        provider.0.dropped.lock().unwrap().is_empty(),
        "detach_context must not drop the server context on Session drop"
    );
}

#[test]
fn intersect_tool_allowlist_only_narrows_parent_capabilities() {
    let ro = vec!["read_file".to_string(), "search".to_string()];
    let hostile = vec!["read_file".to_string(), "exec_command".to_string()];

    assert_eq!(intersect_tool_allowlist(None, None), None);
    assert_eq!(intersect_tool_allowlist(Some(&ro), None), Some(ro.clone()));
    assert_eq!(
        intersect_tool_allowlist(None, Some(&hostile)),
        Some(hostile.clone())
    );
    assert_eq!(
        intersect_tool_allowlist(Some(&ro), Some(&hostile)),
        Some(vec!["read_file".to_string()])
    );
    assert_eq!(
        intersect_tool_allowlist(Some(&ro), Some(&[])),
        Some(Vec::new())
    );
}

#[tokio::test]
async fn usage_calibrated_compaction_avoids_false_trim_and_on_reply_preserves_model_override() {
    // Provider reports actual prompt tokens of 500 (well under a 2000-token budget)
    // even though the heuristic history estimate grows past 3000 tokens.
    // Compaction MUST NOT trigger prematurely.
    struct LowActualUsageProvider {
        calls: AtomicUsize,
        seen_options: Mutex<Vec<Options>>,
        seen_msg_counts: Mutex<Vec<usize>>,
    }

    impl LlmProvider for LowActualUsageProvider {
        fn stream(
            &self,
            request: Request,
        ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            self.seen_options.lock().unwrap().push(request.options);
            self.seen_msg_counts
                .lock()
                .unwrap()
                .push(request.messages.len());
            let (reason, blocks, usage) = match n {
                // Turn 0: normal tool call, reports actual prompt = 400 tokens.
                0 => (
                    StopReason::ToolUse,
                    vec![Block::ToolCall(octos_llm::ToolCall {
                        id: "t1".into(),
                        name: "read_file".into(),
                        arguments: serde_json::json!({"path": "a.txt"}),
                        signature: None,
                        invalid_arguments: false,
                    })],
                    Usage {
                        input_tokens: 400,
                        output_tokens: 40,
                        cache_read_tokens: 0,
                    },
                ),
                // Turn 1: hit MaxTokens with empty output -> triggers on_reply recovery.
                1 => (
                    StopReason::MaxTokens,
                    vec![],
                    Usage {
                        input_tokens: 500,
                        output_tokens: 4096,
                        cache_read_tokens: 0,
                    },
                ),
                // Turn 2: recovered retry calls read_file("b.txt"); after this, state.model
                // must restore `worker_override` (NOT `self.config.model`).
                2 => (
                    StopReason::ToolUse,
                    vec![Block::ToolCall(octos_llm::ToolCall {
                        id: "t2".into(),
                        name: "read_file".into(),
                        arguments: serde_json::json!({"path": "b.txt"}),
                        signature: None,
                        invalid_arguments: false,
                    })],
                    Usage {
                        input_tokens: 520,
                        output_tokens: 50,
                        cache_read_tokens: 0,
                    },
                ),
                // Turn 3: restored worker_override calls read_file("c.txt"); cumulative
                // heuristic history now exceeds `budget`, while actual prompt is ~540.
                3 => (
                    StopReason::ToolUse,
                    vec![Block::ToolCall(octos_llm::ToolCall {
                        id: "t3".into(),
                        name: "read_file".into(),
                        arguments: serde_json::json!({"path": "c.txt"}),
                        signature: None,
                        invalid_arguments: false,
                    })],
                    Usage {
                        input_tokens: 540,
                        output_tokens: 50,
                        cache_read_tokens: 0,
                    },
                ),
                // Turn 4: final answer; must NOT have falsely compacted history.
                _ => (
                    StopReason::EndTurn,
                    vec![Block::Text {
                        text: "done".into(),
                    }],
                    Usage {
                        input_tokens: 580,
                        output_tokens: 20,
                        cache_read_tokens: 0,
                    },
                ),
            };
            Box::pin(futures::stream::iter(vec![
                Ok(Event::Usage(usage)),
                Ok(Event::Done { reason, blocks }),
            ]))
        }
    }

    let dir = tempfile::tempdir().unwrap();
    // Three 7.5 KB files (~2,500 heuristic tokens each, ~7,500 total > ~4,500 budget),
    // while the provider reports actual prompt tokens of ~540 (e.g. highly compressible
    // repeated tokens). Each single delta stays below budget, cumulative exceeds it.
    for name in ["a.txt", "b.txt", "c.txt"] {
        std::fs::write(dir.path().join(name), "x".repeat(7_500)).unwrap();
    }

    let provider = Arc::new(LowActualUsageProvider {
        calls: AtomicUsize::new(0),
        seen_options: Mutex::new(Vec::new()),
        seen_msg_counts: Mutex::new(Vec::new()),
    });
    let config = AgentConfig {
        context_window: 8_000,
        sandbox: false,
        require_approval: false,
        model: Options {
            max_output_tokens: 1024,
            effort: Some(Effort::Low),
            temperature: Some(0.1),
            ..Options::default()
        },
        ..AgentConfig::default()
    };
    let worker_override = Options {
        max_output_tokens: 2048,
        effort: Some(Effort::High),
        temperature: Some(0.7),
        ..Options::default()
    };
    let agent = Agent::new(provider.clone(), config);
    let mut session = Session::new(dir.path()).unwrap();
    let cancel = CancellationToken::new();
    let budget = Budget::new(16);

    let compacted_events = Arc::new(Mutex::new(0usize));
    struct CountCompact(Arc<Mutex<usize>>);
    impl Hook for CountCompact {
        fn event(&self, event: TurnEvent) {
            if matches!(event, TurnEvent::Compacted { .. }) {
                *self.0.lock().unwrap() += 1;
            }
        }
    }
    let hook = CountCompact(compacted_events.clone());

    let text = agent
        .run_with_overrides(
            &mut session,
            vec![Block::Text {
                text: "inspect".into(),
            }],
            &hook,
            &cancel,
            true,
            &budget,
            None,
            None,
            Some(worker_override.clone()),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(text, "done");

    // After the retry, the worker's output limit and temperature are
    // restored. The disabled effort lasts until the next user instruction.
    let seen = provider.seen_options.lock().unwrap();
    assert_eq!(seen.len(), 5);
    assert_eq!(seen[0].effort, Some(Effort::High));
    assert_eq!(seen[0].max_output_tokens, 2048);
    assert_eq!(seen[0].temperature, Some(0.7));
    assert_eq!(seen[2].effort, Some(Effort::Off)); // retry
    assert_eq!(seen[3].effort, Some(Effort::Off));
    assert_eq!(seen[3].max_output_tokens, 2048);
    assert_eq!(seen[3].temperature, Some(0.7));

    // Prove heuristic estimate truly exceeded the 8,000-token window, yet zero
    // premature compaction fired because provider-reported usage stayed at ~540.
    assert!(
        context::estimate(&session.history) > 6_000,
        "test fixture must exceed raw heuristic budget"
    );
    assert_eq!(
        *compacted_events.lock().unwrap(),
        0,
        "usage-calibrated compaction must not fire false trims"
    );
    let counts = provider.seen_msg_counts.lock().unwrap();
    assert_eq!(
        counts.as_slice(),
        &[1, 3, 3, 5, 7],
        "history must remain uncompacted across all turns: {counts:?}"
    );
}

#[tokio::test]
async fn non_periodic_reasoning_cap_and_stream_aborted_degrade_effort_and_account_usage() {
    struct RamblingThenDirectProvider {
        calls: AtomicUsize,
        efforts: Mutex<Vec<Option<Effort>>>,
    }
    impl LlmProvider for RamblingThenDirectProvider {
        fn stream(
            &self,
            request: Request,
        ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            self.efforts.lock().unwrap().push(request.options.effort);
            if n == 0 {
                // Non-periodic unique reasoning lines exceeding 20 KiB without Usage event.
                let events: Vec<Result<Event, octos_llm::Error>> = (0..600)
                    .map(|i| {
                        Ok(Event::ReasoningDelta(format!(
                            "Unique analytical branch #{i}: checking edge invariant {i:04}.\n"
                        )))
                    })
                    .collect();
                Box::pin(futures::stream::iter(events))
            } else {
                Box::pin(futures::stream::iter(vec![
                    Ok(Event::Usage(Usage {
                        input_tokens: 50,
                        output_tokens: 12,
                        cache_read_tokens: 0,
                    })),
                    Ok(Event::Done {
                        reason: StopReason::EndTurn,
                        blocks: vec![Block::Text {
                            text: "concise final answer".into(),
                        }],
                    }),
                ]))
            }
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let provider = Arc::new(RamblingThenDirectProvider {
        calls: AtomicUsize::new(0),
        efforts: Mutex::new(Vec::new()),
    });
    let mut cfg = AgentConfig::default();
    cfg.model.effort = Some(Effort::High);
    cfg.max_reasoning_bytes_per_call = Some(16 * 1024);
    let agent = Agent::new(provider.clone(), cfg);
    let mut session = Session::new(dir.path()).unwrap();
    let cancel = CancellationToken::new();

    let res = agent
        .turn(&mut session, "analyze everything", &(), &cancel)
        .await
        .unwrap();
    assert_eq!(res.text, "concise final answer");
    assert_eq!(
        *provider.efforts.lock().unwrap(),
        vec![Some(Effort::High), Some(Effort::Off)]
    );
    // First attempt's ~16 KiB (~4096 tokens) of reasoning must be counted in final stats!
    assert!(
        res.usage.output_tokens >= 4096 + 12,
        "expected first-attempt reasoning usage accounted, got {}",
        res.usage.output_tokens
    );

    // Also verify Error::StreamAborted after partial output degrades to Effort::Off
    // and accounts partial streamed output tokens.
    struct AbortAfterPartialProvider {
        calls: AtomicUsize,
        efforts: Mutex<Vec<Option<Effort>>>,
    }
    impl LlmProvider for AbortAfterPartialProvider {
        fn stream(
            &self,
            request: Request,
        ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            self.efforts.lock().unwrap().push(request.options.effort);
            if n == 0 {
                Box::pin(futures::stream::iter(vec![
                    Ok(Event::ReasoningDelta("x".repeat(4000))),
                    Err(octos_llm::Error::StreamAborted("connection reset".into())),
                ]))
            } else {
                Box::pin(futures::stream::iter(vec![
                    Ok(Event::Usage(Usage {
                        input_tokens: 40,
                        output_tokens: 20,
                        cache_read_tokens: 0,
                    })),
                    Ok(Event::Done {
                        reason: StopReason::EndTurn,
                        blocks: vec![Block::Text {
                            text: "recovered answer".into(),
                        }],
                    }),
                ]))
            }
        }
    }
    let p2 = Arc::new(AbortAfterPartialProvider {
        calls: AtomicUsize::new(0),
        efforts: Mutex::new(Vec::new()),
    });
    let mut cfg2 = AgentConfig::default();
    cfg2.model.effort = Some(Effort::High);
    let agent2 = Agent::new(p2.clone(), cfg2);
    let mut session2 = Session::new(dir.path()).unwrap();
    let res2 = agent2
        .turn(&mut session2, "inspect", &(), &cancel)
        .await
        .unwrap();
    assert_eq!(res2.text, "recovered answer");
    assert_eq!(
        *p2.efforts.lock().unwrap(),
        vec![Some(Effort::High), Some(Effort::Off)]
    );
    assert_eq!(res2.usage.output_tokens, 1020);
}

#[tokio::test]
async fn read_only_shell_commands_advance_and_exhaust_exploration_budget() {
    struct ReadOnlyShellProvider(AtomicUsize);
    impl LlmProvider for ReadOnlyShellProvider {
        fn stream(
            &self,
            request: Request,
        ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
            let n = self.0.fetch_add(1, Ordering::SeqCst);
            if request.tools.is_empty() {
                return Box::pin(futures::stream::iter(vec![Ok(Event::Done {
                    reason: StopReason::EndTurn,
                    blocks: vec![Block::Text {
                        text: "converged after read-only shell".into(),
                    }],
                })]));
            }
            let cmd = if n == 0 { "pwd" } else { "ls -la" };
            Box::pin(futures::stream::iter(vec![Ok(Event::Done {
                reason: StopReason::ToolUse,
                blocks: vec![Block::ToolCall(ToolCall {
                    id: format!("sh_{n}"),
                    name: "exec_command".into(),
                    arguments: serde_json::json!({ "cmd": cmd }),
                    signature: None,
                    invalid_arguments: false,
                })],
            })]))
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let provider = Arc::new(ReadOnlyShellProvider(AtomicUsize::new(0)));
    let cfg = AgentConfig {
        require_approval: false,
        sandbox: false,
        max_read_only_calls: Some(2),
        ..AgentConfig::default()
    };
    let agent = Agent::new(provider.clone(), cfg);
    let mut session = Session::new(dir.path()).unwrap();
    let cancel = CancellationToken::new();

    let res = agent
        .turn(&mut session, "inspect directory", &(), &cancel)
        .await
        .unwrap();
    assert_eq!(res.text, "converged after read-only shell");
    // 2 read-only shell calls + 1 wrap-up call (must NOT have reset exploration counter!).
    assert_eq!(provider.0.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn overflow_invalidates_summary_ranges_and_cached_file_results() {
    use super::policy::{BgSummaryTask, Policy, State};
    use octos_kernel::{Hook as _, Recover};
    use octos_llm::Role;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    let stamp = tools::file_cache::FileStamp {
        mtime_secs: 1,
        mtime_nanos: 0,
        file_len: 4000,
    };
    let config = AgentConfig::default();
    let policy = Policy {
        config: &config,
        host: &(),
        workspace: dir.path(),
        system: "",
        vision: &Mutex::new(None),
        fixed: 0,
        provider: Arc::new(Scripted(Mutex::default())),
        context: None,
        budget: &Budget::new(4),
        reasoning_off: &AtomicBool::new(false),
        cancel: &CancellationToken::new(),
        file_cache: Default::default(),
        file_tracker: Default::default(),
        plan: Default::default(),
        extensions: &[],
        exec_policy: Default::default(),
        parent_snapshot: None,
        state: Mutex::new(State {
            budget: 16_384,
            fork_points: vec![3],
            last_aged_round: 2,
            bg_summary: Some(BgSummaryTask {
                task_at_spawn: 0,
                handle: tokio::spawn(std::future::pending()),
            }),
            ..State::default()
        }),
    };
    policy
        .file_cache
        .record_read(path.clone(), 1, 100, stamp, 100, 1, 100, 4000);
    let cached = || {
        policy
            .file_cache
            .check_unchanged(&path, "file", 1, 100, stamp)
            .is_some()
    };
    assert!(cached());
    let mut history = vec![Message::text(Role::User, "read")];
    for id in ["first", "last"] {
        history.push(Message {
            role: Role::Assistant,
            blocks: vec![Block::ToolCall(ToolCall {
                id: id.into(),
                name: "read_file".into(),
                arguments: serde_json::json!({"path":"file"}),
                signature: None,
                invalid_arguments: false,
            })],
        });
        history.push(Message {
            role: Role::User,
            blocks: vec![Block::ToolResult {
                id: id.into(),
                name: "read_file".into(),
                is_error: false,
                content: vec![Block::Text {
                    text: "x".repeat(4000),
                }],
            }],
        });
    }
    let error = octos_llm::Error::Http {
        status: 400,
        message: "context_length_exceeded".into(),
    };
    assert!(matches!(
        policy.on_error(&error, &mut history),
        Recover::Retry
    ));
    let state = policy.state.lock().unwrap();
    assert_eq!(state.task, 0);
    assert_eq!(history.len(), 3);
    assert!(state.bg_summary.is_none());
    assert!(!cached());
    assert!(state.fork_points.is_empty());
    assert_eq!(state.last_aged_round, 1);
}

#[tokio::test]
async fn failed_turn_repairs_dangling_history_and_invalidates_context() {
    use octos_llm::Role;
    // 1. Failing on iteration 1 before any assistant/tool output must roll back
    //    the unanswered User message so Turn 2 never stacks consecutive User messages.
    struct FailFirstThenOk {
        calls: AtomicUsize,
        seen: Mutex<Vec<Vec<Role>>>,
    }
    impl LlmProvider for FailFirstThenOk {
        fn stream(
            &self,
            request: Request,
        ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
            self.seen
                .lock()
                .unwrap()
                .push(request.messages.iter().map(|m| m.role).collect());
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                return Box::pin(futures::stream::iter(vec![Err(octos_llm::Error::Http {
                    status: 502,
                    message: "upstream failure".into(),
                })]));
            }
            Box::pin(futures::stream::iter(vec![Ok(Event::Done {
                reason: StopReason::EndTurn,
                blocks: vec![Block::Text {
                    text: "recovered".into(),
                }],
            })]))
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let p1 = Arc::new(FailFirstThenOk {
        calls: AtomicUsize::new(0),
        seen: Mutex::new(Vec::new()),
    });
    let agent1 = Agent::new(p1.clone(), AgentConfig::default());
    let mut session1 = Session::new(dir.path()).unwrap();
    let cancel = CancellationToken::new();

    assert!(
        agent1
            .turn(&mut session1, "first question", &(), &cancel)
            .await
            .is_err()
    );
    assert!(
        session1.history().is_empty(),
        "unanswered failed turn must not leave a dangling User row"
    );
    let ok = agent1
        .turn(&mut session1, "second question", &(), &cancel)
        .await
        .unwrap();
    assert_eq!(ok.text, "recovered");
    assert_eq!(p1.seen.lock().unwrap()[1], vec![Role::User]);

    // 2. Failing AFTER a tool round must keep the ToolCall/ToolResult pair AND
    //    close the dangling User(ToolResult) with a synthetic Assistant boundary.
    struct ToolThenFailThenOk {
        calls: AtomicUsize,
        seen: Mutex<Vec<Vec<Role>>>,
    }
    impl LlmProvider for ToolThenFailThenOk {
        fn stream(
            &self,
            request: Request,
        ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
            self.seen
                .lock()
                .unwrap()
                .push(request.messages.iter().map(|m| m.role).collect());
            match self.calls.fetch_add(1, Ordering::SeqCst) {
                0 => Box::pin(futures::stream::iter(vec![Ok(Event::Done {
                    reason: StopReason::ToolUse,
                    blocks: vec![Block::ToolCall(ToolCall {
                        id: "tc_1".into(),
                        name: "read_file".into(),
                        arguments: serde_json::json!({ "path": "note.txt" }),
                        signature: None,
                        invalid_arguments: false,
                    })],
                })])),
                1 => Box::pin(futures::stream::iter(vec![Err(octos_llm::Error::Http {
                    status: 502,
                    message: "failed after tool".into(),
                })])),
                _ => Box::pin(futures::stream::iter(vec![Ok(Event::Done {
                    reason: StopReason::EndTurn,
                    blocks: vec![Block::Text {
                        text: "follow-up answered".into(),
                    }],
                })])),
            }
        }
    }

    std::fs::write(dir.path().join("note.txt"), "hello world").unwrap();
    let p2 = Arc::new(ToolThenFailThenOk {
        calls: AtomicUsize::new(0),
        seen: Mutex::new(Vec::new()),
    });
    let agent2 = Agent::new(
        p2.clone(),
        AgentConfig {
            require_approval: false,
            ..AgentConfig::default()
        },
    );
    let mut session2 = Session::new(dir.path()).unwrap();
    assert!(
        agent2
            .turn(&mut session2, "inspect note", &(), &cancel)
            .await
            .is_err()
    );
    assert_eq!(
        session2.history().last().map(|m| m.role),
        Some(Role::Assistant),
        "failed post-tool turn must close with a synthetic Assistant boundary"
    );
    let ok2 = agent2
        .turn(&mut session2, "follow-up question", &(), &cancel)
        .await
        .unwrap();
    assert_eq!(ok2.text, "follow-up answered");
    // Turn 2 must see strict User -> Assistant(ToolCall) -> User(ToolResult) -> Assistant -> User!
    assert_eq!(
        p2.seen.lock().unwrap()[2],
        vec![
            Role::User,
            Role::Assistant,
            Role::User,
            Role::Assistant,
            Role::User,
        ]
    );
}

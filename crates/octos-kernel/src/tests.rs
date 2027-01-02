use std::sync::{Arc, atomic::AtomicUsize};
use std::time::Duration;

use super::*;

#[tokio::test]
async fn accepted_input_wakes_the_turn_and_prevents_finalization_until_drained() {
    let input = PendingInput::default();
    let wait = input.wait();
    tokio::pin!(wait);
    assert!(futures::poll!(&mut wait).is_pending());
    assert!(input.push("first".into()));
    assert!(input.push("second".into()));
    assert!(futures::poll!(&mut wait).is_ready());
    assert!(!input.finish_if_empty());
    assert_eq!(input.drain(), ["first", "second"]);
    assert!(input.finish_if_empty());
    assert!(!input.push("late".into()));
    assert!(input.close().is_empty());
}

#[test]
fn closing_returns_only_pending_input_once() {
    let input = PendingInput::default();
    assert!(input.push("read".into()));
    assert_eq!(input.drain(), ["read"]);
    assert!(input.push("pending".into()));
    assert_eq!(input.close(), ["pending"]);
    assert!(input.close().is_empty());
    assert!(!input.push("closed".into()));
}

#[tokio::test]
async fn budget_take_call_is_atomic_and_never_underflows() {
    let empty = Budget::new(0);
    assert!(!empty.take_call());
    assert_eq!(empty.calls.load(Ordering::SeqCst), 0);

    let budget = Arc::new(Budget::new(5));
    let mut handles = Vec::new();
    for _ in 0..64 {
        let b = budget.clone();
        handles.push(tokio::spawn(async move { b.take_call() }));
    }
    let mut granted = 0;
    for handle in handles {
        if handle.await.unwrap() {
            granted += 1;
        }
    }
    assert_eq!(granted, 5);
    assert_eq!(budget.calls.load(Ordering::SeqCst), 0);
    assert!(!budget.take_call());
    assert_eq!(budget.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn agent_run_does_not_underflow_when_before_request_exhausts_budget() {
    struct CountingProvider(AtomicUsize);
    impl LlmProvider for CountingProvider {
        fn stream(
            &self,
            _request: Request,
        ) -> futures::stream::BoxStream<'static, Result<Event, Error>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(futures::stream::iter(vec![Ok(Event::Done {
                reason: StopReason::EndTurn,
                blocks: vec![Block::Text { text: "ok".into() }],
            })]))
        }
    }

    struct DrainHook<'a>(&'a Budget);
    #[async_trait]
    impl Hook for DrainHook<'_> {
        async fn before_request(&self, _history: &mut Vec<Message>, _options: &mut Options) {
            assert!(self.0.take_call());
        }
    }

    let provider = CountingProvider(AtomicUsize::new(0));
    let budget = Budget::new(1);
    let hook = DrainHook(&budget);
    let agent = Agent {
        provider: &provider,
        system: String::new(),
        options: Options::default(),
        tools: Vec::new(),
        request_tools: None,
        hooks: vec![&hook],
        context: None,
    };
    let mut history = Vec::new();
    let cancel = CancellationToken::new();
    let err = agent
        .run(&mut history, "hello".into(), &cancel, &budget)
        .await
        .unwrap_err();
    assert_eq!(err.0, "budget_exhausted");
    assert_eq!(budget.calls.load(Ordering::SeqCst), 0);
    assert_eq!(provider.0.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn read_only_budget_exhaustion_triggers_grounded_tool_free_wrap_up_and_resets_on_mutation() {
    struct ReadThenWrapProvider {
        calls: AtomicUsize,
        saw_tool_free_final: Mutex<bool>,
    }
    impl LlmProvider for ReadThenWrapProvider {
        fn stream(
            &self,
            request: Request,
        ) -> futures::stream::BoxStream<'static, Result<Event, Error>> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if request.tools.is_empty() {
                *self.saw_tool_free_final.lock().unwrap() = true;
                return Box::pin(futures::stream::iter(vec![
                    Ok(Event::TextDelta("Final grounded wrap-up.".into())),
                    Ok(Event::Done {
                        reason: StopReason::EndTurn,
                        blocks: vec![Block::Text {
                            text: "Final grounded wrap-up.".into(),
                        }],
                    }),
                ]));
            }
            let call = ToolCall {
                id: format!("c_{n}"),
                name: "read_only_probe".into(),
                arguments: serde_json::json!({"step": n}),
                signature: None,
                invalid_arguments: false,
            };
            Box::pin(futures::stream::iter(vec![Ok(Event::Done {
                reason: StopReason::ToolUse,
                blocks: vec![Block::ToolCall(call)],
            })]))
        }
    }

    struct ProbeTools;
    #[async_trait]
    impl Tools for ProbeTools {
        fn specs(&self) -> Vec<ToolSpec> {
            vec![ToolSpec {
                name: "read_only_probe".into(),
                description: "read".into(),
                parameters: serde_json::json!({"type": "object"}),
            }]
        }
        fn read_only(&self, _call: &ToolCall) -> bool {
            true
        }
        async fn run(&self, _call: &ToolCall, _cancel: &CancellationToken) -> Output {
            Output {
                content: vec![Block::Text { text: "ok".into() }],
                is_error: false,
            }
        }
    }

    struct WarningCapture(Mutex<Vec<String>>);
    #[async_trait]
    impl Hook for WarningCapture {
        fn event(&self, event: TurnEvent) {
            if let TurnEvent::Warning { message } = event {
                self.0.lock().unwrap().push(message);
            }
        }
    }

    let provider = ReadThenWrapProvider {
        calls: AtomicUsize::new(0),
        saw_tool_free_final: Mutex::new(false),
    };
    let tools = ProbeTools;
    let hook = WarningCapture(Mutex::new(Vec::new()));
    let budget = Budget::new(20).with_read_only_limit(Some(2));
    let agent = Agent {
        provider: &provider,
        system: String::new(),
        options: Options::default(),
        tools: vec![&tools],
        request_tools: None,
        hooks: vec![&hook],
        context: None,
    };
    let mut history = Vec::new();
    let cancel = CancellationToken::new();
    let reply = agent
        .run(&mut history, "explore".into(), &cancel, &budget)
        .await
        .expect("should converge with grounded wrap-up instead of erroring");
    assert_eq!(reply, "Final grounded wrap-up.");
    assert!(*provider.saw_tool_free_final.lock().unwrap());
    assert_eq!(provider.calls.load(Ordering::SeqCst), 3);
    assert!(
        hook.0
            .lock()
            .unwrap()
            .iter()
            .any(|w| w.contains("read_only_budget"))
    );

    // Verify reset_read_only resets counter cleanly and soft_warning triggers at <= 20%.
    let b2 = Budget::new(10)
        .with_read_only_limit(Some(5))
        .with_max_output_tokens(Some(10_000))
        .with_max_compactions(Some(5));
    for _ in 0..4 {
        b2.record_read_only_step();
    }
    assert!(b2.snapshot().soft_warning().is_some());
    b2.reset_read_only();
    assert!(b2.snapshot().soft_warning().is_none());
    b2.add(Usage {
        input_tokens: 0,
        output_tokens: 10_000,
        cache_read_tokens: 0,
    });
    assert_eq!(
        b2.snapshot().exhausted_reason(),
        Some("output_token_budget")
    );
}

#[tokio::test]
async fn follow_up_does_not_preempt_in_flight_tools_and_runs_after_settlement() {
    struct FollowUpProvider {
        calls: AtomicUsize,
        seen_users: Mutex<Vec<String>>,
    }
    impl LlmProvider for FollowUpProvider {
        fn stream(
            &self,
            request: Request,
        ) -> futures::stream::BoxStream<'static, Result<Event, Error>> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(last_user) = request.messages.iter().rev().find_map(|m| {
                (m.role == Role::User).then(|| {
                    m.blocks
                        .iter()
                        .filter_map(|b| match b {
                            Block::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<String>()
                })
            }) && !last_user.is_empty()
            {
                self.seen_users.lock().unwrap().push(last_user);
            }
            if n == 0 {
                Box::pin(futures::stream::iter(vec![Ok(Event::Done {
                    reason: StopReason::ToolUse,
                    blocks: vec![
                        Block::ToolCall(ToolCall {
                            id: "t1".into(),
                            name: "queue_probe".into(),
                            arguments: serde_json::json!({"step": 1}),
                            signature: None,
                            invalid_arguments: false,
                        }),
                        Block::ToolCall(ToolCall {
                            id: "t2".into(),
                            name: "queue_probe".into(),
                            arguments: serde_json::json!({"step": 2}),
                            signature: None,
                            invalid_arguments: false,
                        }),
                    ],
                })]))
            } else {
                Box::pin(futures::stream::iter(vec![Ok(Event::Done {
                    reason: StopReason::EndTurn,
                    blocks: vec![Block::Text {
                        text: format!("answer-{n}"),
                    }],
                })]))
            }
        }
    }

    struct QueueProbeTool {
        input: Arc<PendingInput>,
        ran: AtomicUsize,
    }
    #[async_trait]
    impl Tools for QueueProbeTool {
        fn specs(&self) -> Vec<ToolSpec> {
            vec![ToolSpec {
                name: "queue_probe".into(),
                description: "probe".into(),
                parameters: serde_json::json!({"type": "object"}),
            }]
        }
        async fn run(&self, call: &ToolCall, _cancel: &CancellationToken) -> Output {
            self.ran.fetch_add(1, Ordering::SeqCst);
            if call.arguments["step"] == 1 {
                assert!(self.input.push_follow_up("follow-up-1".into()));
                assert!(self.input.push_follow_up("follow-up-2".into()));
            }
            Output {
                content: vec![Block::Text { text: "ok".into() }],
                is_error: false,
            }
        }
    }

    struct FollowUpHook {
        input: Arc<PendingInput>,
        applied: Mutex<Vec<String>>,
    }
    #[async_trait]
    impl Hook for FollowUpHook {
        fn pending_input(&self) -> Option<&PendingInput> {
            Some(&self.input)
        }
        fn on_follow_up(&self, text: &str) {
            self.applied.lock().unwrap().push(text.to_string());
        }
    }

    let input = Arc::new(PendingInput::default());
    let provider = FollowUpProvider {
        calls: AtomicUsize::new(0),
        seen_users: Mutex::new(Vec::new()),
    };
    let tool = QueueProbeTool {
        input: input.clone(),
        ran: AtomicUsize::new(0),
    };
    let hook = FollowUpHook {
        input: input.clone(),
        applied: Mutex::new(Vec::new()),
    };
    let budget = Budget::new(10);
    let agent = Agent {
        provider: &provider,
        system: String::new(),
        options: Options::default(),
        tools: vec![&tool],
        request_tools: None,
        hooks: vec![&hook],
        context: None,
    };
    let mut history = Vec::new();
    let cancel = CancellationToken::new();
    let final_reply = agent
        .run(&mut history, "initial".into(), &cancel, &budget)
        .await
        .unwrap();
    assert_eq!(tool.ran.load(Ordering::SeqCst), 2);
    assert_eq!(provider.calls.load(Ordering::SeqCst), 4);
    assert_eq!(final_reply, "answer-3");
    assert_eq!(
        hook.applied.lock().unwrap().as_slice(),
        &["follow-up-1".to_string(), "follow-up-2".to_string()]
    );
    assert!(!input.push_follow_up("too-late".into()));
}

#[tokio::test]
async fn truncated_replies_in_main_loop_and_wrap_up_never_succeed() {
    struct TruncatedProvider;
    impl LlmProvider for TruncatedProvider {
        fn stream(
            &self,
            _request: Request,
        ) -> futures::stream::BoxStream<'static, Result<Event, Error>> {
            Box::pin(futures::stream::iter(vec![
                Ok(Event::TextDelta("halfway cut off".into())),
                Ok(Event::Done {
                    reason: StopReason::MaxTokens,
                    blocks: vec![Block::Text {
                        text: "halfway cut off".into(),
                    }],
                }),
            ]))
        }
    }

    let provider = TruncatedProvider;
    let budget = Budget::new(4);
    let agent = Agent {
        provider: &provider,
        system: String::new(),
        options: Options::default(),
        tools: Vec::new(),
        request_tools: None,
        hooks: Vec::new(),
        context: None,
    };
    let mut history = Vec::new();
    let cancel = CancellationToken::new();
    let err = agent
        .run(&mut history, "write long report".into(), &cancel, &budget)
        .await
        .unwrap_err();
    assert_eq!(err.0, "output_truncated");

    // Also verify truncated final_grounded_wrap_up returns output_truncated (never Ok).
    struct ToolThenTruncatedWrap(AtomicUsize);
    impl LlmProvider for ToolThenTruncatedWrap {
        fn stream(
            &self,
            _request: Request,
        ) -> futures::stream::BoxStream<'static, Result<Event, Error>> {
            let n = self.0.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                Box::pin(futures::stream::iter(vec![Ok(Event::Done {
                    reason: StopReason::ToolUse,
                    blocks: vec![Block::ToolCall(ToolCall {
                        id: "c1".into(),
                        name: "ro".into(),
                        arguments: serde_json::json!({}),
                        signature: None,
                        invalid_arguments: false,
                    })],
                })]))
            } else {
                Box::pin(futures::stream::iter(vec![Ok(Event::Done {
                    reason: StopReason::MaxTokens,
                    blocks: vec![Block::Text {
                        text: "truncated wrap-up".into(),
                    }],
                })]))
            }
        }
    }
    struct RoTool;
    #[async_trait]
    impl Tools for RoTool {
        fn specs(&self) -> Vec<ToolSpec> {
            vec![ToolSpec {
                name: "ro".into(),
                description: "ro".into(),
                parameters: serde_json::json!({"type": "object"}),
            }]
        }
        fn read_only(&self, _call: &ToolCall) -> bool {
            true
        }
        async fn run(&self, _call: &ToolCall, _cancel: &CancellationToken) -> Output {
            Output {
                content: vec![Block::Text { text: "ok".into() }],
                is_error: false,
            }
        }
    }
    let p2 = ToolThenTruncatedWrap(AtomicUsize::new(0));
    let t2 = RoTool;
    let b2 = Budget::new(5).with_read_only_limit(Some(1));
    let a2 = Agent {
        provider: &p2,
        system: String::new(),
        options: Options::default(),
        tools: vec![&t2],
        request_tools: None,
        hooks: Vec::new(),
        context: None,
    };
    let mut h2 = Vec::new();
    let err2 = a2
        .run(&mut h2, "explore".into(), &cancel, &b2)
        .await
        .unwrap_err();
    assert_eq!(err2.0, "output_truncated");
}

#[tokio::test]
async fn aborted_and_reset_streams_credit_estimated_output_tokens_to_budget() {
    struct ResetThenCompleteProvider;
    impl LlmProvider for ResetThenCompleteProvider {
        fn stream(
            &self,
            _request: Request,
        ) -> futures::stream::BoxStream<'static, Result<Event, Error>> {
            let chunk = "r".repeat(4000); // ~1000 tokens
            Box::pin(futures::stream::iter(vec![
                Ok(Event::ReasoningDelta(chunk)),
                Ok(Event::Reset),
                Ok(Event::Usage(Usage {
                    input_tokens: 100,
                    output_tokens: 50,
                    cache_read_tokens: 0,
                })),
                Ok(Event::Done {
                    reason: StopReason::EndTurn,
                    blocks: vec![Block::Text {
                        text: "done".into(),
                    }],
                }),
            ]))
        }
    }
    let provider = ResetThenCompleteProvider;
    let budget = Budget::new(5);
    let agent = Agent {
        provider: &provider,
        system: String::new(),
        options: Options::default(),
        tools: Vec::new(),
        request_tools: None,
        hooks: Vec::new(),
        context: None,
    };
    let mut history = Vec::new();
    let cancel = CancellationToken::new();
    let reply = agent
        .run(&mut history, "go".into(), &cancel, &budget)
        .await
        .unwrap();
    assert_eq!(reply, "done");
    // 1000 estimated tokens from the reset reasoning attempt + 50 from final completion.
    assert_eq!(budget.usage().output_tokens, 1050);
}

#[tokio::test]
async fn wrap_up_does_not_drop_appended_follow_up_instructions() {
    struct WrapUpFollowUpProvider {
        calls: AtomicUsize,
        input: Arc<PendingInput>,
    }
    impl LlmProvider for WrapUpFollowUpProvider {
        fn stream(
            &self,
            _request: Request,
        ) -> futures::stream::BoxStream<'static, Result<Event, Error>> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                Box::pin(futures::stream::iter(vec![Ok(Event::Done {
                    reason: StopReason::ToolUse,
                    blocks: vec![Block::ToolCall(ToolCall {
                        id: "c1".into(),
                        name: "ro".into(),
                        arguments: serde_json::json!({}),
                        signature: None,
                        invalid_arguments: false,
                    })],
                })]))
            } else if n == 1 {
                // During wrap-up stream, user appends a follow-up instruction!
                assert!(self.input.push_follow_up("also check edge case".into()));
                Box::pin(futures::stream::iter(vec![Ok(Event::Done {
                    reason: StopReason::EndTurn,
                    blocks: vec![Block::Text {
                        text: "initial wrap-up".into(),
                    }],
                })]))
            } else {
                Box::pin(futures::stream::iter(vec![Ok(Event::Done {
                    reason: StopReason::EndTurn,
                    blocks: vec![Block::Text {
                        text: "addressed follow-up".into(),
                    }],
                })]))
            }
        }
    }
    struct RoTool;
    #[async_trait]
    impl Tools for RoTool {
        fn specs(&self) -> Vec<ToolSpec> {
            vec![ToolSpec {
                name: "ro".into(),
                description: "ro".into(),
                parameters: serde_json::json!({"type": "object"}),
            }]
        }
        fn read_only(&self, _call: &ToolCall) -> bool {
            true
        }
        async fn run(&self, _call: &ToolCall, _cancel: &CancellationToken) -> Output {
            Output {
                content: vec![Block::Text { text: "ok".into() }],
                is_error: false,
            }
        }
    }
    struct HookWithInput(Arc<PendingInput>);
    impl Hook for HookWithInput {
        fn pending_input(&self) -> Option<&PendingInput> {
            Some(&self.0)
        }
    }

    // Case 1: read_only_budget wrap-up continues turn when follow-up arrives during wrap-up!
    let input = Arc::new(PendingInput::default());
    let provider = WrapUpFollowUpProvider {
        calls: AtomicUsize::new(0),
        input: input.clone(),
    };
    let tool = RoTool;
    let hook = HookWithInput(input.clone());
    let budget = Budget::new(10).with_read_only_limit(Some(1));
    let agent = Agent {
        provider: &provider,
        system: String::new(),
        options: Options::default(),
        tools: vec![&tool],
        request_tools: None,
        hooks: vec![&hook],
        context: None,
    };
    let mut history = Vec::new();
    let cancel = CancellationToken::new();
    let res = agent
        .run(&mut history, "explore".into(), &cancel, &budget)
        .await
        .unwrap();
    assert_eq!(res, "addressed follow-up");
    assert_eq!(provider.calls.load(Ordering::SeqCst), 3);

    // Case 2: hard call_budget wrap-up leaves undelivered follow-up in PendingInput
    // so caller's `close()` returns it (never silently dropped!).
    let input2 = Arc::new(PendingInput::default());
    let provider2 = WrapUpFollowUpProvider {
        calls: AtomicUsize::new(0),
        input: input2.clone(),
    };
    let hook2 = HookWithInput(input2.clone());
    let hard_budget = Budget::new(1); // 1 call for tool -> call_budget exhausted -> wrap-up
    let agent2 = Agent {
        provider: &provider2,
        system: String::new(),
        options: Options::default(),
        tools: vec![&tool],
        request_tools: None,
        hooks: vec![&hook2],
        context: None,
    };
    let mut history2 = Vec::new();
    let res2 = agent2
        .run(&mut history2, "explore".into(), &cancel, &hard_budget)
        .await
        .unwrap();
    assert_eq!(res2, "initial wrap-up");
    assert_eq!(input2.close(), vec!["also check edge case".to_string()]);
}

#[test]
fn child_budget_inherits_all_parent_dimensions() {
    let parent = Budget::new(20)
        .with_read_only_limit(Some(10))
        .with_max_output_tokens(Some(5_000))
        .with_deadline_duration(Some(Duration::from_secs(60)))
        .with_max_compactions(Some(4));
    parent.record_read_only_step();
    parent.record_read_only_step();
    parent.record_compaction();
    parent.add(Usage {
        input_tokens: 100,
        output_tokens: 1_500,
        cache_read_tokens: 0,
    });

    let child = parent.derive_child(5).expect("child budget derived");
    let snap = child.snapshot();
    assert_eq!(snap.calls_remaining, 5);
    assert_eq!(snap.read_only_limit, Some(8));
    assert_eq!(snap.max_output_tokens, Some(3_500));
    assert_eq!(snap.max_compactions, Some(3));
    assert!(snap.remaining_time.is_some());
    assert_eq!(child.deadline_instant(), parent.deadline_instant());

    // Exhausted parent output budget blocks child derivation.
    parent.add(Usage {
        input_tokens: 0,
        output_tokens: 3_500,
        cache_read_tokens: 0,
    });
    assert!(parent.derive_child(5).is_none());
}

#[test]
fn workers_cannot_wrap_up_outside_their_share() {
    let parent = Budget::new(5).with_max_output_tokens(Some(2));
    let worker = BudgetShare::reserve(&parent, 1).unwrap();
    assert_eq!(worker.child.remaining_output_tokens(), Some(1));
    assert_eq!(parent.remaining_output_tokens(), Some(1));
    assert!(BudgetShare::reserve(&parent, 2).is_none());
    assert!(worker.child.take_wrap_up());
    assert!(!worker.child.take_wrap_up());
    worker.child.add(Usage {
        output_tokens: 1,
        ..Usage::default()
    });
    drop(worker);
    assert_eq!(parent.snapshot().calls_remaining, 4);
    assert_eq!(parent.remaining_output_tokens(), Some(1));
    assert!(parent.take_wrap_up());
    parent.add(Usage {
        output_tokens: 1,
        ..Usage::default()
    });
    assert!(!parent.take_wrap_up());
}

#[test]
fn concurrent_workers_return_unused_capacity_once() {
    let parent = Budget::new(9)
        .with_max_output_tokens(Some(900))
        .with_max_compactions(Some(1));
    let barrier = std::sync::Barrier::new(8);
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..8)
            .map(|_| {
                scope.spawn(|| {
                    let share = BudgetShare::reserve(&parent, 1);
                    barrier.wait();
                    let share = share.unwrap();
                    let compacted = share.child.record_compaction();
                    assert_eq!(share.child.remaining_output_tokens(), Some(100));
                    assert!(share.child.take_call());
                    share.child.add(Usage {
                        output_tokens: 25,
                        ..Usage::default()
                    });
                    compacted
                })
            })
            .collect();
        let count = workers
            .into_iter()
            .map(|t| usize::from(t.join().unwrap()))
            .sum::<usize>();
        assert_eq!(count, 1);
    });
    assert_eq!(parent.snapshot().calls_remaining, 1);
    assert_eq!(parent.remaining_output_tokens(), Some(700));
    assert_eq!(parent.usage().output_tokens, 200);
}

#[test]
fn reserve_with_output_gives_single_call_workers_full_headroom_and_splits_tight_budget() {
    // Realistic turn budget: 512 max calls, 524,288 output tokens, 5 concurrent single-call
    // map workers requesting 65,536 tokens each must NOT be starved to 524,288 / 512 = 1,024.
    let parent = Budget::new(512).with_max_output_tokens(Some(524_288));
    let mut shares = Vec::new();
    for slot in (1..=5).rev() {
        let share = BudgetShare::reserve_with_output(&parent, 1, 65_536, slot).unwrap();
        assert_eq!(share.child.remaining_output_tokens(), Some(65_536));
        shares.push(share);
    }
    assert_eq!(parent.remaining_output_tokens(), Some(524_288 - 5 * 65_536));
    for share in &shares {
        share.child.add(Usage {
            output_tokens: 2_500,
            ..Usage::default()
        });
    }
    drop(shares);
    assert_eq!(parent.remaining_output_tokens(), Some(524_288 - 12_500));
    assert_eq!(parent.usage().output_tokens, 12_500);

    // Tight budget: 5 concurrent workers + parent split 20,000 tokens evenly without overdraft.
    let tight = Budget::new(512).with_max_output_tokens(Some(20_000));
    let mut tight_shares = Vec::new();
    for slot in (1..=5).rev() {
        let share = BudgetShare::reserve_with_output(&tight, 1, 65_536, slot).unwrap();
        let alloc = share.child.remaining_output_tokens().unwrap();
        assert!((3_333..=3_334).contains(&alloc), "unexpected alloc {alloc}");
        tight_shares.push(share);
    }
    assert_eq!(tight.remaining_output_tokens(), Some(3_334));
    drop(tight_shares);
    assert_eq!(tight.remaining_output_tokens(), Some(20_000));
}

#[tokio::test]
async fn dynamic_tool_activation_appears_on_next_step_of_same_turn() {
    use std::sync::Mutex;

    struct DynamicTools {
        activated: Mutex<bool>,
    }

    #[async_trait]
    impl Tools for DynamicTools {
        fn specs(&self) -> Vec<ToolSpec> {
            let mut specs = vec![ToolSpec {
                name: "tool_search".into(),
                description: "load tool".into(),
                parameters: serde_json::json!({"type": "object"}),
            }];
            if *self.activated.lock().unwrap() {
                specs.push(ToolSpec {
                    name: "mcp__cal__list_events".into(),
                    description: "list calendar events".into(),
                    parameters: serde_json::json!({"type": "object"}),
                });
            }
            specs
        }

        fn read_only(&self, _call: &ToolCall) -> bool {
            true
        }

        async fn run(&self, call: &ToolCall, _cancel: &CancellationToken) -> Output {
            if call.name == "tool_search" {
                *self.activated.lock().unwrap() = true;
                return Output::ok("loaded mcp__cal__list_events");
            }
            if call.name == "mcp__cal__list_events" {
                return Output::ok("meeting at 10am");
            }
            Output::error("unknown tool")
        }
    }

    struct InspectingProvider {
        seen_tools: Mutex<Vec<Vec<String>>>,
    }

    impl LlmProvider for InspectingProvider {
        fn stream(
            &self,
            request: Request,
        ) -> futures::stream::BoxStream<'static, Result<Event, Error>> {
            let names: Vec<String> = request.tools.iter().map(|t| t.name.clone()).collect();
            let step = {
                let mut seen = self.seen_tools.lock().unwrap();
                seen.push(names);
                seen.len()
            };
            let events = match step {
                1 => vec![Ok(Event::Done {
                    reason: StopReason::ToolUse,
                    blocks: vec![Block::ToolCall(ToolCall {
                        id: "c1".into(),
                        name: "tool_search".into(),
                        arguments: serde_json::json!({}),
                        signature: None,
                        invalid_arguments: false,
                    })],
                })],
                2 => vec![Ok(Event::Done {
                    reason: StopReason::ToolUse,
                    blocks: vec![Block::ToolCall(ToolCall {
                        id: "c2".into(),
                        name: "mcp__cal__list_events".into(),
                        arguments: serde_json::json!({}),
                        signature: None,
                        invalid_arguments: false,
                    })],
                })],
                _ => vec![Ok(Event::Done {
                    reason: StopReason::EndTurn,
                    blocks: vec![Block::Text {
                        text: "Meeting at 10am.".into(),
                    }],
                })],
            };
            Box::pin(futures::stream::iter(events))
        }
    }

    let provider = InspectingProvider {
        seen_tools: Mutex::new(Vec::new()),
    };
    let tools = DynamicTools {
        activated: Mutex::new(false),
    };
    let agent = Agent {
        provider: &provider,
        system: "sys".into(),
        options: Options::default(),
        tools: vec![&tools],
        hooks: vec![],
        context: None,
        request_tools: None,
    };
    let mut history = Vec::new();
    let cancel = CancellationToken::new();
    let budget = Budget::new(8);
    let reply = agent
        .run(&mut history, "check calendar".to_string(), &cancel, &budget)
        .await
        .unwrap();
    assert_eq!(reply, "Meeting at 10am.");
    let seen = provider.seen_tools.lock().unwrap();
    assert_eq!(seen.len(), 3);
    assert_eq!(seen[0], vec!["tool_search".to_string()]);
    assert_eq!(
        seen[1],
        vec![
            "tool_search".to_string(),
            "mcp__cal__list_events".to_string()
        ]
    );
}

use super::policy::{RecoveryMode, State};
use super::stall::{RepeatTracker, appends_old_text};
use super::*;
use octos_kernel::Recover;
use octos_llm::{Block, Event, Request, StopReason};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

#[test]
fn parse_effort_accepts_xhigh_as_max() {
    for name in ["xhigh", " XHigh ", "max"] {
        assert_eq!(parse_effort(Some(name)), Some(Effort::Max));
    }
    assert_eq!(parse_effort(Some("unknown")), None);
}

#[test]
fn stalled_reasoning_stays_off_until_the_next_instruction() {
    let model = Options {
        effort: Some(Effort::Max),
        max_output_tokens: 8192,
        temperature: Some(0.2),
        ..Options::default()
    };
    let mut state = State {
        base_model: model.clone(),
        model,
        ..State::default()
    };
    assert!(matches!(state.stalled_reasoning(&()), Recover::Retry));
    assert!(state.recovery_mode == RecoveryMode::Direct);
    assert_eq!(state.model.effort, Some(Effort::Off));

    // Restoring a temporary output allowance after a successful call must
    // preserve the reduced effort. It is still the same user instruction.
    state.recovered_tokens = true;
    state.model.max_output_tokens *= 2;
    state.restore_model();
    assert_eq!(state.model.max_output_tokens, 8192);
    assert_eq!(state.model.temperature, Some(0.2));
    assert_eq!(state.model.effort, Some(Effort::Off));
    assert!(!state.recovered_tokens);

    assert!(matches!(state.stalled_reasoning(&()), Recover::Retry));
    assert!(state.recovery_mode == RecoveryMode::Final);
    assert!(matches!(
        state.stalled_reasoning(&()),
        Recover::Fail(("reasoning_loop", _))
    ));
    state.new_instruction();
    assert!(state.recovery_mode == RecoveryMode::Requested);
    assert_eq!(state.model.effort, Some(Effort::Max));
}

#[test]
fn stalled_reasoning_already_disabled_does_not_repeat_the_same_request() {
    let mut state = State::default();
    state.base_model.effort = Some(Effort::Off);
    state.restore_model();
    assert!(matches!(state.stalled_reasoning(&()), Recover::Retry));
    assert!(state.recovery_mode == RecoveryMode::Final);
}

#[test]
fn growing_queries_require_reused_text_and_identical_complete_results() {
    let query = |pattern: &str| ToolCall {
        id: "s".into(),
        name: "search".into(),
        arguments: serde_json::json!({"path": "src", "pattern": pattern}),
        signature: None,
        invalid_arguments: false,
    };
    let mut repeated = RepeatTracker::default();
    let mut progress = RepeatTracker::default();
    let mut errors = RepeatTracker::default();
    let padding = "a".repeat(600);
    for (i, pattern) in ["x|y|z", "x|y|z|y", "x|y|z|y|z"].iter().enumerate() {
        let call = query(pattern);
        assert!(!repeated.stalled_query(&call));
        repeated.record(&call, &tools::Output::text("src/lib.rs:15: x").into());
        // Identical head and tail with a changing match in the middle.
        let changed = format!("{padding}{i}{padding}");
        progress.record(&call, &tools::Output::text(changed).into());
        errors.record(&call, &Output::error("denied"));
    }
    let mut next = query("x|y|z|y|z|y");
    assert!(repeated.stalled_query(&next));
    assert!(!progress.stalled_query(&next));
    assert!(!errors.stalled_query(&next));
    assert!(!repeated.stalled_query(&query("x|y|z|y|z|new")));
    assert!(!repeated.stalled_query(&query("x|y|z|y|z")));
    next.arguments["path"] = serde_json::json!("tests");
    assert!(!repeated.stalled_query(&next));
}

#[test]
fn command_aliases_share_repeat_counts_but_job_polls_do_not() {
    let exec = |arguments| ToolCall {
        id: "shell".into(),
        name: "exec_command".into(),
        arguments,
        signature: None,
        invalid_arguments: false,
    };
    let poll = exec(serde_json::json!({"job_id": 7}));
    // A repeated path component can select a different workspace directory.
    assert!(!appends_old_text(
        "exec_command",
        &serde_json::json!({"cmd": "git status", "cwd": "src/"}),
        &serde_json::json!({"cmd": "git status", "cwd": "src/src/"}),
    ));
    for cmd in ["rg topic src", "cat README.md", "git status --short"] {
        let mut tracker = RepeatTracker::default();
        let (mut stop, mut nudge) = (false, false);
        let call = exec(serde_json::json!({"cmd": cmd}));
        assert!(!tools::read_only(&call));
        for args in [
            serde_json::json!({"cmd": cmd}),
            serde_json::json!({"command": cmd, "workdir": "."}),
            serde_json::json!({"cmd": cmd, "cwd": "."}),
        ] {
            let current = exec(args);
            assert!(tracker.check(&current, &mut stop, &mut nudge).is_none());
            tracker.record(&current, &tools::Output::text("Exit: 0\nunchanged").into());
            tracker.record(&poll, &tools::Output::text("running").into());
        }
        assert!(tracker.check(&poll, &mut stop, &mut nudge).is_none());
        let other_dir = exec(serde_json::json!({"cmd": cmd, "cwd": "examples"}));
        assert!(tracker.check(&other_dir, &mut stop, &mut nudge).is_none());
        assert!(!tracker.stalled_query(&call));
        assert!(tracker.check(&call, &mut stop, &mut nudge).is_some());
        assert!(nudge && !stop);
        assert!(tracker.stalled_query(&call));
        assert!(!tracker.stalled_query(&other_dir));
        assert!(!tracker.stalled_query(&poll));
    }
}

#[test]
fn growing_commands_compare_the_whole_result_and_keep_shell_permissions() {
    let query = |cmd| ToolCall {
        id: "shell".into(),
        name: "exec_command".into(),
        arguments: serde_json::json!({"cmd": cmd}),
        signature: None,
        invalid_arguments: false,
    };
    let mut repeated = RepeatTracker::default();
    let mut progress = RepeatTracker::default();
    let padding = "x".repeat(600);
    for (i, cmd) in [
        "rg -e a -e b",
        "rg -e a -e b -e a",
        "rg -e a -e b -e a -e b",
    ]
    .into_iter()
    .enumerate()
    {
        let call = query(cmd);
        assert!(!repeated.stalled_query(&call));
        repeated.record(&call, &tools::Output::text("Exit: 0\nabc").into());
        let changed = format!("Exit: 0\n{padding}{i}{padding}");
        progress.record(&call, &tools::Output::text(changed).into());
    }
    let next = query("rg -e a -e b -e a -e b -e a");
    assert!(!tools::read_only(&next));
    assert!(repeated.stalled_query(&next));
    assert!(!progress.stalled_query(&next));
    assert!(!repeated.stalled_query(&query("rg -e a -e b -e a -e b -e new")));
}

#[test]
fn repeated_tool_arguments_receive_feedback_then_stop() {
    let mut tracker = RepeatTracker::default();
    let mut stop = false;
    let mut nudge = false;
    let call = ToolCall {
        id: "c1".into(),
        name: "exec_command".into(),
        arguments: serde_json::json!({"cmd":"cargo check","cwd":"."}),
        signature: None,
        invalid_arguments: false,
    };
    let same_err = Output::error("Exit: 1\nerror[E0425]: missing");
    for i in 0..3 {
        let mut c = call.clone();
        c.id = format!("run_{i}");
        assert!(tracker.check(&c, &mut stop, &mut nudge).is_none());
        tracker.record(&c, &same_err);
    }
    // 4th and 5th calls are skipped with warning feedback + temp nudge; 6th trips `stop`.
    for i in 3..5 {
        let mut c = call.clone();
        c.id = format!("skip_{i}");
        nudge = false;
        let out = tracker.check(&c, &mut stop, &mut nudge).unwrap();
        assert!(out.is_error);
        assert!(nudge);
        assert!(!stop);
    }
    let mut c6 = call.clone();
    c6.id = "skip_5".into();
    assert!(tracker.check(&c6, &mut stop, &mut nudge).unwrap().is_error);
    assert!(stop);
}

#[test]
fn repeated_allows_interleaved_mutating_execs_and_changing_outputs_while_catching_cycles() {
    // 1. Astra63a's 11-call counterexample: T, A1, T, A2, T, A3, T, A4, T, A5, T
    let mut tracker = RepeatTracker::default();
    let mut stop = false;
    let mut nudge = false;
    let test_call = ToolCall {
        id: "t".into(),
        name: "exec_command".into(),
        arguments: serde_json::json!({"cmd":"pytest","cwd":"."}),
        signature: None,
        invalid_arguments: false,
    };
    let fail_out = Output::error("Exit: 1\n1 failed");
    for i in 0..5 {
        let mut tc = test_call.clone();
        tc.id = format!("t_{i}");
        assert!(tracker.check(&tc, &mut stop, &mut nudge).is_none());
        tracker.record(&tc, &fail_out);

        let edit_cmd = ToolCall {
            id: format!("a_{i}"),
            name: "exec_command".into(),
            arguments: serde_json::json!({"cmd": format!("sed -i 's/v{i}/v{}/' app.py", i + 1)}),
            signature: None,
            invalid_arguments: false,
        };
        assert!(tracker.check(&edit_cmd, &mut stop, &mut nudge).is_none());
        tracker.record(&edit_cmd, &tools::Output::text("Exit: 0\n").into());
    }
    assert!(tracker.check(&test_call, &mut stop, &mut nudge).is_none());
    assert!(!stop);

    // 2. Identical command whose output keeps changing (genuine progress) must NOT trip.
    let mut prog = RepeatTracker::default();
    let mut prog_stop = false;
    let mut prog_nudge = false;
    for remaining in [5, 3, 2, 1, 0] {
        let mut tc = test_call.clone();
        tc.id = format!("p_{remaining}");
        assert!(prog.check(&tc, &mut prog_stop, &mut prog_nudge).is_none());
        prog.record(
            &tc,
            &tools::Output::text(format!("Exit: 1\n{remaining} failed")).into(),
        );
    }
    assert!(!prog_stop);

    // 3. Two alternating fixed SUCCESSFUL commands (echo A / echo B) MUST still be caught!
    let mut alt = RepeatTracker::default();
    let mut alt_stop = false;
    let mut alt_nudge = false;
    let cmd_a = ToolCall {
        id: "a".into(),
        name: "exec_command".into(),
        arguments: serde_json::json!({"cmd":"echo A"}),
        signature: None,
        invalid_arguments: false,
    };
    let cmd_b = ToolCall {
        id: "b".into(),
        name: "exec_command".into(),
        arguments: serde_json::json!({"cmd":"echo B"}),
        signature: None,
        invalid_arguments: false,
    };
    let mut alt_skipped = false;
    for _ in 0..10 {
        if alt.check(&cmd_a, &mut alt_stop, &mut alt_nudge).is_some() {
            alt_skipped = true;
            if alt_stop {
                break;
            }
        } else {
            alt.record(&cmd_a, &tools::Output::text("Exit: 0\nA\n").into());
        }
        if alt.check(&cmd_b, &mut alt_stop, &mut alt_nudge).is_some() {
            alt_skipped = true;
            if alt_stop {
                break;
            }
        } else {
            alt.record(&cmd_b, &tools::Output::text("Exit: 0\nB\n").into());
        }
    }
    assert!(
        alt_skipped && alt_stop,
        "alternating fixed successful commands must trip stop"
    );

    // 4. Evicting a key from the 12-item window clears stale skip counts.
    let mut evict = RepeatTracker::default();
    let mut evict_stop = false;
    let mut evict_nudge = false;
    for _ in 0..3 {
        assert!(
            evict
                .check(&test_call, &mut evict_stop, &mut evict_nudge)
                .is_none()
        );
        evict.record(&test_call, &fail_out);
    }
    assert!(
        evict
            .check(&test_call, &mut evict_stop, &mut evict_nudge)
            .is_some()
    );
    assert!(
        evict
            .check(&test_call, &mut evict_stop, &mut evict_nudge)
            .is_some()
    );
    assert!(!evict_stop);
    for i in 0..12 {
        let rf = ToolCall {
            id: format!("r_{i}"),
            name: "read_file".into(),
            arguments: serde_json::json!({"path": format!("f{i}.rs")}),
            signature: None,
            invalid_arguments: false,
        };
        assert!(
            evict
                .check(&rf, &mut evict_stop, &mut evict_nudge)
                .is_none()
        );
        evict.record(&rf, &tools::Output::text("ok").into());
    }
    for _ in 0..3 {
        assert!(
            evict
                .check(&test_call, &mut evict_stop, &mut evict_nudge)
                .is_none()
        );
        evict.record(&test_call, &fail_out);
    }
    assert!(
        evict
            .check(&test_call, &mut evict_stop, &mut evict_nudge)
            .is_some()
    );
    assert!(
        !evict_stop,
        "stale skip count from evicted window must not cause immediate stop"
    );
}

#[test]
fn repeated_six_command_cycle_is_detected_without_blocking_progress_or_job_polls() {
    let exec = |args| ToolCall {
        id: String::new(),
        name: "exec_command".into(),
        arguments: args,
        signature: None,
        invalid_arguments: false,
    };
    let reads: Vec<_> = (1..=6)
        .map(|line| exec(serde_json::json!({"cmd": format!("sed -n '{line}p' notes.txt")})))
        .collect();
    let poll = exec(serde_json::json!({"job_id": 7}));
    let mut tracker = RepeatTracker::default();
    let (mut stop, mut nudge) = (false, false);
    for line in 7..=30 {
        let read = exec(serde_json::json!({"cmd": format!("sed -n '{line}p' notes.txt")}));
        assert!(tracker.check(&read, &mut stop, &mut nudge).is_none());
        tracker.record(&read, &tools::Output::text("same text").into());
    }
    for pass in 0..6 {
        for (i, read) in reads.iter().enumerate() {
            assert!(tracker.check(read, &mut stop, &mut nudge).is_none());
            tracker.record(
                read,
                &tools::Output::text(format!("revision {pass}, line {i}")).into(),
            );
        }
    }
    let mut warnings = 0;
    for read in reads.iter().cycle().take(6 * 7) {
        assert!(tracker.check(&poll, &mut stop, &mut nudge).is_none());
        tracker.record(&poll, &tools::Output::text("running").into());
        nudge = false;
        if let Some(skipped) = tracker.check(read, &mut stop, &mut nudge) {
            assert!(skipped.is_error);
            if stop {
                break;
            }
            assert!(nudge);
            warnings += 1;
        } else {
            tracker.record(read, &tools::Output::text("unchanged text").into());
        }
    }
    assert!(warnings >= 2 && stop);
}

#[test]
fn repeated_jittery_search_calls_trigger_temp_nudge_and_stop() {
    let mut tracker = RepeatTracker::default();
    let mut stop = false;
    let mut nudge = false;
    let call = ToolCall {
        id: "s0".into(),
        name: "mcp__web-tools__web_search".into(),
        arguments: serde_json::json!({"query": "Northwestern NYT journalist", "limit": 10}),
        signature: None,
        invalid_arguments: false,
    };
    // Even when live search results rotate slightly across retries, 3 identical
    // `(tool, args)` calls must trip skip + temperature nudge instead of looping endlessly.
    for i in 0..3 {
        let mut c = call.clone();
        c.id = format!("s{i}");
        assert!(tracker.check(&c, &mut stop, &mut nudge).is_none());
        tracker.record(
            &c,
            &tools::Output::text(format!("Results variant {i}")).into(),
        );
    }
    let skip1 = tracker.check(&call, &mut stop, &mut nudge).unwrap();
    assert!(skip1.is_error);
    assert!(nudge);
    assert!(!stop);
    nudge = false;
    let skip2 = tracker.check(&call, &mut stop, &mut nudge).unwrap();
    assert!(skip2.is_error);
    assert!(nudge);
    assert!(!stop);
    let skip3 = tracker.check(&call, &mut stop, &mut nudge).unwrap();
    assert!(skip3.is_error);
    assert!(stop);
}

#[tokio::test]
async fn empty_reasoning_only_end_turn_recovers_once_and_second_empty_fails() {
    struct EmptyThenAnswer {
        replies: Mutex<VecDeque<(StopReason, Vec<Block>)>>,
        seen_messages: Mutex<Vec<Vec<Message>>>,
    }
    impl LlmProvider for EmptyThenAnswer {
        fn stream(
            &self,
            request: Request,
        ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
            self.seen_messages.lock().unwrap().push(request.messages);
            let (reason, blocks) = self.replies.lock().unwrap().pop_front().unwrap();
            Box::pin(futures::stream::iter(vec![Ok(Event::Done {
                reason,
                blocks,
            })]))
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();

    // 1. Pure-thinking EndTurn recovers on the single retry without polluting session history.
    let p1 = Arc::new(EmptyThenAnswer {
        replies: Mutex::new(VecDeque::from([
            (
                StopReason::EndTurn,
                vec![Block::Reasoning {
                    text: "deep internal thought".into(),
                    signature: None,
                }],
            ),
            (
                StopReason::EndTurn,
                vec![Block::Text {
                    text: "recovered answer".into(),
                }],
            ),
        ])),
        seen_messages: Mutex::new(Vec::new()),
    });
    let mut s1 = Session::new(dir.path()).unwrap();
    let res = Agent::new(p1.clone(), AgentConfig::default())
        .turn(&mut s1, "solve it", &(), &cancel)
        .await
        .unwrap();
    assert_eq!(res.text, "recovered answer");
    // Session history contains only the user prompt and the recovered assistant reply.
    assert_eq!(s1.history().len(), 2);
    // Retry request carried the transient nudge without leaking thinking plaintext.
    {
        let seen = p1.seen_messages.lock().unwrap();
        assert_eq!(seen.len(), 2);
        let retry_json = serde_json::to_string(&seen[1]).unwrap();
        assert!(retry_json.contains("internal reasoning"));
        assert!(!retry_json.contains("deep internal thought"));
    }

    // 2. Two consecutive empty replies fail cleanly with `empty_response`.
    let p2 = Arc::new(EmptyThenAnswer {
        replies: Mutex::new(VecDeque::from([
            (StopReason::EndTurn, vec![]),
            (StopReason::EndTurn, vec![]),
        ])),
        seen_messages: Mutex::new(Vec::new()),
    });
    let mut s2 = Session::new(dir.path()).unwrap();
    let err = Agent::new(p2, AgentConfig::default())
        .turn(&mut s2, "still empty", &(), &cancel)
        .await
        .unwrap_err();
    assert_eq!(err.code, "empty_response");
}

pub(super) struct Scripted(pub(super) std::sync::Mutex<VecDeque<Vec<Block>>>);

impl LlmProvider for Scripted {
    fn stream(
        &self,
        _request: Request,
    ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
        let blocks = self.0.lock().unwrap().pop_front().unwrap();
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

#[tokio::test]
async fn a_reply_says_when_its_first_and_last_pieces_arrived() {
    /// One reply in two pieces and a tool call, with a wait before each, then one that comes whole.
    struct Slow(Mutex<u8>);
    impl LlmProvider for Slow {
        fn stream(
            &self,
            _request: Request,
        ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
            let mut asked = self.0.lock().unwrap();
            *asked += 1;
            let done = |text: &str, reason| {
                Ok(Event::Done {
                    reason,
                    blocks: vec![Block::Text { text: text.into() }],
                })
            };
            if *asked > 1 {
                return Box::pin(futures::stream::iter(vec![done(
                    "whole",
                    StopReason::EndTurn,
                )]));
            }
            let wait = || tokio::time::sleep(std::time::Duration::from_millis(30));
            Box::pin(futures::stream::unfold(0, move |step| async move {
                let event = match step {
                    0 => {
                        wait().await;
                        Ok(Event::ReasoningDelta("hm".into()))
                    }
                    1 => {
                        wait().await;
                        Ok(Event::TextDelta("Let me check the files first.".into()))
                    }
                    2 => {
                        wait().await;
                        Ok(Event::ToolCall(ToolCall {
                            id: "c".into(),
                            name: "none".into(),
                            arguments: serde_json::json!({}),
                            signature: None,
                            invalid_arguments: false,
                        }))
                    }
                    3 => done("Let me check the files first.", StopReason::EndTurn),
                    _ => return None,
                };
                Some((event, step + 1))
            }))
        }
    }
    struct Times(Mutex<Vec<(Option<u64>, Option<u64>)>>);
    impl Hook for Times {
        fn event(&self, event: TurnEvent) {
            if let TurnEvent::ModelResponse {
                first_output_ms,
                last_output_ms,
                ..
            } = event
            {
                self.0
                    .lock()
                    .unwrap()
                    .push((first_output_ms, last_output_ms));
            }
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let times = Times(Mutex::new(Vec::new()));
    let mut session = Session::new(dir.path()).unwrap();
    Agent::new(Arc::new(Slow(Mutex::new(0))), AgentConfig::default())
        .turn(&mut session, "explain", &times, &CancellationToken::new())
        .await
        .unwrap();
    let times = times.0.lock().unwrap();
    let (first, last) = (times[0].0.unwrap(), times[0].1.unwrap());
    assert!(first >= 30 && last >= first + 60, "{times:?}");
    assert_eq!(times[1], (None, None));
}

/// A provider that keeps contexts, and notes what it is asked.
pub(super) struct Keeping {
    replies: Scripted,
    asked: Arc<Mutex<Vec<String>>>,
}

impl Keeping {
    fn note<'a, T: Send + 'a>(
        &'a self,
        what: String,
        answer: T,
    ) -> futures::future::BoxFuture<'a, Result<T, octos_llm::Error>> {
        self.asked.lock().unwrap().push(what);
        Box::pin(async move { Ok(answer) })
    }
}

impl octos_llm::SessionControl for Keeping {
    fn create_context<'a>(
        &'a self,
        parent: Option<&'a str>,
    ) -> futures::future::BoxFuture<'a, Result<String, octos_llm::Error>> {
        self.note(format!("create {parent:?}"), "kept".to_string())
    }
    fn drop_context<'a>(
        &'a self,
        id: &'a str,
    ) -> futures::future::BoxFuture<'a, Result<(), octos_llm::Error>> {
        self.note(format!("drop {id}"), ())
    }
    fn pin_context<'a>(
        &'a self,
        id: &'a str,
        _ttl: Duration,
    ) -> futures::future::BoxFuture<'a, Result<(), octos_llm::Error>> {
        self.note(format!("pin {id}"), ())
    }
    fn hint_tool_wait<'a>(
        &'a self,
        id: &'a str,
        _eta: Duration,
    ) -> futures::future::BoxFuture<'a, Result<(), octos_llm::Error>> {
        self.note(format!("hint {id}"), ())
    }
}

impl LlmProvider for Keeping {
    fn stream(
        &self,
        request: Request,
    ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
        let asked = format!("request {:?}", request.context_id);
        self.asked.lock().unwrap().push(asked);
        self.replies.stream(request)
    }
    fn control(&self) -> Option<&dyn octos_llm::SessionControl> {
        Some(self)
    }
}

/// What the provider was asked, once `last` is among it.
pub(super) async fn asked_until(asked: &Arc<Mutex<Vec<String>>>, last: &str) -> Vec<String> {
    let seen = async {
        while !asked.lock().unwrap().iter().any(|what| what == last) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), seen)
        .await
        .unwrap();
    asked.lock().unwrap().clone()
}

#[tokio::test]
async fn a_session_keeps_one_context_with_a_provider_that_has_them() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("note.txt"), "hello").unwrap();
    let cancel = CancellationToken::new();
    let read = Block::ToolCall(ToolCall {
        id: "c1".into(),
        name: "read_file".into(),
        arguments: serde_json::json!({"path": "note.txt"}),
        signature: None,
        invalid_arguments: false,
    });
    let done = || {
        vec![Block::Text {
            text: "done".into(),
        }]
    };
    let run = |contexts: bool| {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let replies = VecDeque::from([vec![read.clone()], done(), done()]);
        let provider = Arc::new(Keeping {
            replies: Scripted(Mutex::new(replies)),
            asked: asked.clone(),
        });
        let config = AgentConfig {
            require_approval: false,
            contexts,
            ..AgentConfig::default()
        };
        (Agent::new(provider, config), asked)
    };

    let (agent, asked) = run(true);
    let mut session = Session::new(dir.path()).unwrap();
    agent
        .turn(&mut session, "read it", &(), &cancel)
        .await
        .unwrap();
    // Context::tell spawns independent tasks. A fast file read can finish
    // before the tool-wait hint runs, so check the first turn as a group.
    asked_until(&asked, "hint kept").await;
    asked_until(&asked, "pin kept").await;
    let request = "request Some(\"kept\")";
    let mut first = std::mem::take(&mut *asked.lock().unwrap());
    assert_eq!(&first[..2], ["create None", request]);
    first[2..].sort();
    assert_eq!(&first[2..], ["hint kept", "pin kept", request]);

    agent
        .turn(&mut session, "again", &(), &cancel)
        .await
        .unwrap();
    assert_eq!(asked_until(&asked, "pin kept").await, [request, "pin kept"]);
    drop(session);
    assert_eq!(
        asked_until(&asked, "drop kept").await,
        [request, "pin kept", "drop kept"]
    );

    // Switched off, the provider is asked for nothing but replies.
    let (agent, asked) = run(false);
    let mut session = Session::new(dir.path()).unwrap();
    agent
        .turn(&mut session, "read it", &(), &cancel)
        .await
        .unwrap();
    drop(session);
    let asked = asked.lock().unwrap().clone();
    assert_eq!(asked, ["request None", "request None"]);
}

#[tokio::test]
async fn a_closed_session_has_let_go_of_its_context() {
    let dir = tempfile::tempdir().unwrap();
    let asked = Arc::new(Mutex::new(Vec::new()));
    let replies = VecDeque::from([vec![Block::Text {
        text: "done".into(),
    }]]);
    let provider = Arc::new(Keeping {
        replies: Scripted(Mutex::new(replies)),
        asked: asked.clone(),
    });
    let config = AgentConfig {
        keep_between_turns: false,
        ..AgentConfig::default()
    };
    let mut session = Session::new(dir.path()).unwrap();
    Agent::new(provider, config)
        .turn(&mut session, "one", &(), &CancellationToken::new())
        .await
        .unwrap();
    session.close().await.unwrap();
    // Not kept ready for a turn that will not come, and dropped by the
    // time `close` is back: once, not again as the session goes.
    let all = ["create None", "request Some(\"kept\")", "drop kept"];
    assert_eq!(*asked.lock().unwrap(), all);
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(*asked.lock().unwrap(), all);
}

#[tokio::test]
async fn plan_only_first_turn_nudges_once_and_direct_answers_exit_immediately() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("note.txt"), "hello").unwrap();
    let cancel = CancellationToken::new();

    // 1. Planning preface on turn 1 triggers 1 nudge -> model runs read_file -> final answer.
    let p = Arc::new(Scripted(std::sync::Mutex::new(VecDeque::from([
        vec![Block::Text {
            text: "I'll start by exploring the repository structure.".into(),
        }],
        vec![Block::ToolCall(ToolCall {
            id: "c1".into(),
            name: "read_file".into(),
            arguments: serde_json::json!({"path": "note.txt"}),
            signature: None,
            invalid_arguments: false,
        })],
        vec![Block::Text {
            text: "Done reading note.txt.".into(),
        }],
    ]))));
    let agent = Agent::new(p.clone(), AgentConfig::default());
    let mut s = Session::new(dir.path()).unwrap();
    let res = agent
        .turn(&mut s, "inspect note", &(), &cancel)
        .await
        .unwrap();
    assert_eq!(res.text, "Done reading note.txt.");
    assert!(p.0.lock().unwrap().is_empty());

    // 2. Direct Q&A exits immediately on iteration 1 without nudging.
    let p2 = Arc::new(Scripted(std::sync::Mutex::new(VecDeque::from([vec![
        Block::Text { text: "42".into() },
    ]]))));
    let mut s2 = Session::new(dir.path()).unwrap();
    let res2 = Agent::new(p2, AgentConfig::default())
        .turn(&mut s2, "6*7?", &(), &cancel)
        .await
        .unwrap();
    assert_eq!(res2.text, "42");

    // 3. Repeated planning text without tools exits cleanly after at most 1 nudge.
    let p3 = Arc::new(Scripted(std::sync::Mutex::new(VecDeque::from([
        vec![Block::Text {
            text: "Let me check the files first.".into(),
        }],
        vec![Block::Text {
            text: "First, no tool is needed: final answer.".into(),
        }],
    ]))));
    let mut s3 = Session::new(dir.path()).unwrap();
    let res3 = Agent::new(p3, AgentConfig::default())
        .turn(&mut s3, "explain", &(), &cancel)
        .await
        .unwrap();
    assert_eq!(res3.text, "First, no tool is needed: final answer.");
}

#[tokio::test]
async fn large_max_output_tokens_does_not_halve_compaction_budget() {
    struct RecordHook(Mutex<Vec<TurnEvent>>);
    impl Hook for RecordHook {
        fn event(&self, event: TurnEvent) {
            self.0.lock().unwrap().push(event);
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();

    // Build ~80K estimated tokens of prior conversation (10 messages * ~8K tokens each).
    let chunk = "a".repeat(24_000);
    let history: Vec<Message> = (0..10)
        .map(|i| {
            Message::text(
                if i % 2 == 0 {
                    octos_llm::Role::User
                } else {
                    octos_llm::Role::Assistant
                },
                chunk.clone(),
            )
        })
        .collect();
    let estimated = context::estimate(&history);
    assert!(
        (79_000..=82_000).contains(&estimated),
        "expected ~80K tokens, got {estimated}"
    );

    let provider = Arc::new(Scripted(std::sync::Mutex::new(VecDeque::from([vec![
        Block::Text {
            text: "done".into(),
        },
    ]]))));
    let config = AgentConfig {
        context_window: 131_072,
        model: Options {
            max_output_tokens: 65_536,
            ..Options::default()
        },
        compaction: Compaction::Trim,
        ..AgentConfig::default()
    };

    let hook = RecordHook(Mutex::new(Vec::new()));
    let mut session = Session::new(dir.path()).unwrap().with_history(history);
    let before_len = session.history().len();
    let res = Agent::new(provider, config)
        .turn(&mut session, "short follow-up", &hook, &cancel)
        .await
        .unwrap();
    assert_eq!(res.text, "done");

    let events = hook.0.lock().unwrap();
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, TurnEvent::Compacted { .. })),
        "80K conversation inside 131K window with 65K max_output_tokens must not prematurely compact"
    );
    // Prior 10 + user prompt + assistant answer = 12 (none dropped).
    assert_eq!(session.history().len(), before_len + 2);
}

#[tokio::test]
async fn truncation_restores_only_the_token_limit_and_stops_on_consecutive_truncation() {
    struct ReplyScript {
        replies: Mutex<VecDeque<(StopReason, Vec<Block>)>>,
        seen_options: Mutex<Vec<Options>>,
    }

    impl LlmProvider for ReplyScript {
        fn stream(
            &self,
            request: Request,
        ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
            self.seen_options.lock().unwrap().push(request.options);
            let (reason, blocks) = self.replies.lock().unwrap().pop_front().unwrap();
            Box::pin(futures::stream::iter(vec![Ok(Event::Done {
                reason,
                blocks,
            })]))
        }
    }

    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "alpha").unwrap();
    std::fs::write(dir.path().join("b.txt"), "beta").unwrap();
    let cancel = CancellationToken::new();

    // (a) Tool success restores the original output budget while reasoning
    // stays disabled for this instruction, even across another truncation.
    let read_a = ToolCall {
        id: "c1".into(),
        name: "read_file".into(),
        arguments: serde_json::json!({"path": "a.txt"}),
        signature: None,
        invalid_arguments: false,
    };
    let read_b = ToolCall {
        id: "c2".into(),
        name: "read_file".into(),
        arguments: serde_json::json!({"path": "b.txt"}),
        signature: None,
        invalid_arguments: false,
    };
    let partial_call = ToolCall {
        id: "partial".into(),
        invalid_arguments: true,
        arguments: serde_json::json!({}),
        ..read_a.clone()
    };
    let script = Arc::new(ReplyScript {
        replies: Mutex::new(VecDeque::from([
            (
                StopReason::MaxTokens,
                vec![Block::Text { text: "A".into() }],
            ),
            (StopReason::ToolUse, vec![Block::ToolCall(read_a)]),
            (StopReason::ToolUse, vec![Block::ToolCall(read_b)]),
            (StopReason::MaxTokens, vec![Block::ToolCall(partial_call)]),
            (
                StopReason::EndTurn,
                vec![Block::Text {
                    text: "recovered twice".into(),
                }],
            ),
        ])),
        seen_options: Mutex::new(Vec::new()),
    });

    let config = AgentConfig {
        context_window: 131_072,
        model: Options {
            effort: Some(Effort::High),
            max_output_tokens: 8192,
            ..Options::default()
        },
        ..AgentConfig::default()
    };

    let mut session = Session::new(dir.path()).unwrap();
    let res = Agent::new(script.clone(), config.clone())
        .turn(&mut session, "read files", &(), &cancel)
        .await
        .unwrap();
    assert_eq!(res.text, "recovered twice");

    {
        let seen = script.seen_options.lock().unwrap();
        assert_eq!(seen.len(), 5);
        // Call 0 (iter 1 initial): High, 8192
        assert_eq!(seen[0].effort, Some(Effort::High));
        assert_eq!(seen[0].max_output_tokens, 8192);
        // Call 1 (iter 1 retry): Off, 16384
        assert_eq!(seen[1].effort, Some(Effort::Off));
        assert_eq!(seen[1].max_output_tokens, 16384);
        // A successful tool call restores the budget only.
        assert_eq!(seen[2].effort, Some(Effort::Off));
        assert_eq!(seen[2].max_output_tokens, 8192);
        assert_eq!(seen[3].effort, Some(Effort::Off));
        assert_eq!(seen[3].max_output_tokens, 8192);
        // Call 4 (iter 3 retry): Off, 16384
        assert_eq!(seen[4].effort, Some(Effort::Off));
        assert_eq!(seen[4].max_output_tokens, 16384);
    }

    // (b) Consecutive MaxTokens within the same iteration fails immediately with output_truncated.
    let consecutive = Arc::new(ReplyScript {
        replies: Mutex::new(VecDeque::from([
            (StopReason::MaxTokens, vec![]),
            (StopReason::MaxTokens, vec![]),
        ])),
        seen_options: Mutex::new(Vec::new()),
    });
    let mut session2 = Session::new(dir.path()).unwrap();
    let err = Agent::new(consecutive.clone(), config.clone())
        .turn(&mut session2, "still too long", &(), &cancel)
        .await
        .unwrap_err();
    assert_eq!(err.code, "output_truncated");
    assert_eq!(consecutive.seen_options.lock().unwrap().len(), 2);

    // (c) Non-reasoning model (effort: None) raises max_output_tokens without injecting Effort::Off.
    let non_reasoning = Arc::new(ReplyScript {
        replies: Mutex::new(VecDeque::from([
            (StopReason::MaxTokens, vec![]),
            (
                StopReason::EndTurn,
                vec![Block::Text {
                    text: "recovered without effort".into(),
                }],
            ),
        ])),
        seen_options: Mutex::new(Vec::new()),
    });
    // The recovery request must also leave room for input in a small window.
    let small = Arc::new(ReplyScript {
        replies: Mutex::new(VecDeque::from([
            (StopReason::MaxTokens, vec![]),
            (
                StopReason::EndTurn,
                vec![Block::Text {
                    text: "done".into(),
                }],
            ),
        ])),
        seen_options: Mutex::new(Vec::new()),
    });
    let mut short_session = Session::new(dir.path()).unwrap();
    Agent::new(
        small.clone(),
        AgentConfig {
            context_window: 24_576,
            ..config.clone()
        },
    )
    .turn(&mut short_session, "continue", &(), &cancel)
    .await
    .unwrap();
    {
        let seen = small.seen_options.lock().unwrap();
        assert_eq!(seen[0].max_output_tokens, 8192);
        assert_eq!(seen[1].max_output_tokens, 12_288);
    }

    let no_effort_config = AgentConfig {
        model: Options {
            effort: None,
            max_output_tokens: 4096,
            ..Options::default()
        },
        ..config
    };
    let mut session3 = Session::new(dir.path()).unwrap();
    let res3 = Agent::new(non_reasoning.clone(), no_effort_config)
        .turn(&mut session3, "plain model", &(), &cancel)
        .await
        .unwrap();
    assert_eq!(res3.text, "recovered without effort");
    {
        let seen3 = non_reasoning.seen_options.lock().unwrap();
        assert_eq!(seen3.len(), 2);
        assert_eq!(seen3[0].effort, None);
        assert_eq!(seen3[1].effort, None);
        assert_eq!(seen3[1].max_output_tokens, 8192);
    }

    // (d) Large windows scale MaxTokens recovery proportionally (context_window / 2)
    //     instead of stopping at a fixed 32K ceiling.
    let large = Arc::new(ReplyScript {
        replies: Mutex::new(VecDeque::from([
            (StopReason::MaxTokens, vec![]),
            (
                StopReason::EndTurn,
                vec![Block::Text {
                    text: "recovered above 32k".into(),
                }],
            ),
        ])),
        seen_options: Mutex::new(Vec::new()),
    });
    let mut large_session = Session::new(dir.path()).unwrap();
    let res4 = Agent::new(
        large.clone(),
        AgentConfig {
            context_window: 262_144,
            model: Options {
                effort: None,
                max_output_tokens: 32_768,
                ..Options::default()
            },
            ..AgentConfig::default()
        },
    )
    .turn(&mut large_session, "long output", &(), &cancel)
    .await
    .unwrap();
    assert_eq!(res4.text, "recovered above 32k");
    {
        let seen4 = large.seen_options.lock().unwrap();
        assert_eq!(seen4.len(), 2);
        assert_eq!(seen4[0].max_output_tokens, 32_768);
        assert_eq!(seen4[1].max_output_tokens, 65_536);
    }

    // (e) Model already at its catalog ceiling (e.g., Opus 4.6 128K):
    //     - with reasoning enabled, retries once at 128K with Effort::Off (never 256K);
    //     - with reasoning disabled/None, stops cleanly with output_truncated (never 256K).
    let opus_reasoning = Arc::new(ReplyScript {
        replies: Mutex::new(VecDeque::from([
            (StopReason::MaxTokens, vec![]),
            (
                StopReason::EndTurn,
                vec![Block::Text {
                    text: "recovered at 128k off".into(),
                }],
            ),
        ])),
        seen_options: Mutex::new(Vec::new()),
    });
    let mut opus_session = Session::new(dir.path()).unwrap();
    let opus_res = Agent::new(
        opus_reasoning.clone(),
        AgentConfig {
            context_window: 1_000_000,
            max_output_tokens_cap: Some(128_000),
            model: Options {
                effort: Some(Effort::High),
                max_output_tokens: 128_000,
                ..Options::default()
            },
            ..AgentConfig::default()
        },
    )
    .turn(&mut opus_session, "opus reasoning", &(), &cancel)
    .await
    .unwrap();
    assert_eq!(opus_res.text, "recovered at 128k off");
    {
        let seen = opus_reasoning.seen_options.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].max_output_tokens, 128_000);
        assert_eq!(seen[1].max_output_tokens, 128_000);
        assert_eq!(seen[1].effort, Some(Effort::Off));
    }

    let opus_plain = Arc::new(ReplyScript {
        replies: Mutex::new(VecDeque::from([(StopReason::MaxTokens, vec![])])),
        seen_options: Mutex::new(Vec::new()),
    });
    let mut opus_plain_session = Session::new(dir.path()).unwrap();
    let opus_err = Agent::new(
        opus_plain.clone(),
        AgentConfig {
            context_window: 1_000_000,
            max_output_tokens_cap: Some(128_000),
            model: Options {
                effort: None,
                max_output_tokens: 128_000,
                ..Options::default()
            },
            ..AgentConfig::default()
        },
    )
    .turn(&mut opus_plain_session, "opus plain", &(), &cancel)
    .await
    .unwrap_err();
    assert_eq!(opus_err.code, "output_truncated");
    assert_eq!(opus_plain.seen_options.lock().unwrap().len(), 1);

    // (f) Partial growth up to catalog cap (e.g., GAAC DeepSeek 262_144 -> 384_000, not 524_288).
    let ds_partial = Arc::new(ReplyScript {
        replies: Mutex::new(VecDeque::from([
            (StopReason::MaxTokens, vec![]),
            (
                StopReason::EndTurn,
                vec![Block::Text {
                    text: "recovered at 384k".into(),
                }],
            ),
        ])),
        seen_options: Mutex::new(Vec::new()),
    });
    let mut ds_session = Session::new(dir.path()).unwrap();
    let ds_res = Agent::new(
        ds_partial.clone(),
        AgentConfig {
            context_window: 1_048_576,
            max_output_tokens_cap: Some(384_000),
            model: Options {
                effort: None,
                max_output_tokens: 262_144,
                ..Options::default()
            },
            ..AgentConfig::default()
        },
    )
    .turn(&mut ds_session, "ds partial", &(), &cancel)
    .await
    .unwrap();
    assert_eq!(ds_res.text, "recovered at 384k");
    {
        let seen = ds_partial.seen_options.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].max_output_tokens, 262_144);
        assert_eq!(seen[1].max_output_tokens, 384_000);
    }

    // (g) Explicit caller override above catalog cap is preserved (never shrunk),
    //     and does not grow further.
    let explicit_high = Arc::new(ReplyScript {
        replies: Mutex::new(VecDeque::from([
            (StopReason::MaxTokens, vec![]),
            (
                StopReason::EndTurn,
                vec![Block::Text {
                    text: "preserved override".into(),
                }],
            ),
        ])),
        seen_options: Mutex::new(Vec::new()),
    });
    let mut explicit_session = Session::new(dir.path()).unwrap();
    let explicit_res = Agent::new(
        explicit_high.clone(),
        AgentConfig {
            context_window: 1_000_000,
            max_output_tokens_cap: Some(128_000),
            model: Options {
                effort: Some(Effort::High),
                max_output_tokens: 200_000,
                ..Options::default()
            },
            ..AgentConfig::default()
        },
    )
    .turn(&mut explicit_session, "explicit override", &(), &cancel)
    .await
    .unwrap();
    assert_eq!(explicit_res.text, "preserved override");
    {
        let seen = explicit_high.seen_options.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].max_output_tokens, 200_000);
        assert_eq!(seen[1].max_output_tokens, 200_000);
        assert_eq!(seen[1].effort, Some(Effort::Off));
    }

    let explicit_plain = Arc::new(ReplyScript {
        replies: Mutex::new(VecDeque::from([(StopReason::MaxTokens, vec![])])),
        seen_options: Mutex::new(Vec::new()),
    });
    let mut explicit_plain_session = Session::new(dir.path()).unwrap();
    let explicit_err = Agent::new(
        explicit_plain.clone(),
        AgentConfig {
            context_window: 1_000_000,
            max_output_tokens_cap: Some(128_000),
            model: Options {
                effort: None,
                max_output_tokens: 200_000,
                ..Options::default()
            },
            ..AgentConfig::default()
        },
    )
    .turn(&mut explicit_plain_session, "explicit plain", &(), &cancel)
    .await
    .unwrap_err();
    assert_eq!(explicit_err.code, "output_truncated");
    assert_eq!(explicit_plain.seen_options.lock().unwrap().len(), 1);
}

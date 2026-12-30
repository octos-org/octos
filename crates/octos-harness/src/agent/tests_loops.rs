use super::policy::MAX_TOTAL_EMPTY_RETRIES;
use super::stall::{RepeatTracker, strip_trailing_marker_echo};
use super::*;
use octos_llm::{Block, Event, Request, StopReason};
use std::collections::VecDeque;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

#[test]
fn budget_share_prevents_zero_launch_and_concurrent_overdraft() {
    // Exhausted parent budget refuses launch instead of overdrafting by 1.
    let empty = Budget::new(0);
    assert!(BudgetShare::reserve(&empty, 16).is_none());
    assert_eq!(empty.calls.load(Ordering::SeqCst), 0);

    // Even when all workers are busy, the parent retains its next request.
    let parent = Arc::new(Budget::new(10));
    let mut guards = Vec::new();
    for _ in 0..8 {
        if let Some(share) = BudgetShare::reserve(&parent, 4) {
            guards.push(share);
        }
    }
    let total_reserved: usize = guards
        .iter()
        .map(|g| g.child.calls.load(Ordering::SeqCst))
        .sum();
    assert_eq!(total_reserved, 9);
    assert_eq!(parent.calls.load(Ordering::SeqCst), 1);
    assert!(BudgetShare::reserve(&parent, 1).is_none());

    // After three worker requests the parent can still use all seven remaining calls.
    assert!(guards[0].child.take_call());
    assert!(guards[0].child.take_call());
    assert!(guards[1].child.take_call());
    drop(guards);
    assert_eq!(parent.calls.load(Ordering::SeqCst), 7);
}

#[test]
fn sibling_budgets_split_output_and_share_progress_before_joining() {
    let parent = Budget::new(8)
        .with_max_output_tokens(Some(1000))
        .with_read_only_limit(Some(3))
        .with_max_compactions(Some(1));
    let first = BudgetShare::reserve(&parent, 3).unwrap();
    let second = BudgetShare::reserve(&parent, 3).unwrap();
    assert_eq!(first.child.remaining_output_tokens(), Some(375));
    assert_eq!(second.child.remaining_output_tokens(), Some(375));
    assert_eq!(parent.remaining_output_tokens(), Some(250));
    first.child.record_read_only_step();
    second.child.record_read_only_step();
    first.child.reset_read_only();
    assert_eq!(parent.read_only_used(), 2);
    assert!(first.child.record_compaction());
    assert!(!second.child.record_compaction());
    assert_eq!(parent.compactions_used(), 1);
    assert!(BudgetShare::reserve(&parent, 1).is_none());
    for share in [&first, &second] {
        share.child.add(octos_llm::Usage {
            output_tokens: 200,
            ..Default::default()
        });
    }
    drop(first);
    assert_eq!(parent.remaining_output_tokens(), Some(425));
    drop(second);
    assert_eq!(parent.usage().output_tokens, 400);
    assert_eq!(parent.remaining_output_tokens(), Some(600));
    assert_eq!(parent.compactions_used(), 1);
    parent.reset_read_only();
    assert_eq!(parent.read_only_used(), 0);
}

#[tokio::test]
async fn system_prompt_injects_static_environment_and_stays_byte_identical_across_turns() {
    // 1. Default prompt avoids shallow-plan / keep-change-small / benchmark-specific phrasing
    //    and references <environment>.
    let lower = DEFAULT_PROMPT.to_ascii_lowercase();
    assert!(!lower.contains("write a plan of 3-6 short steps"));
    assert!(!lower.contains("keep the change small"));
    assert!(!lower.contains("numba"));
    assert!(!lower.contains("isolated verifiers"));
    assert!(!lower.contains("combine related shell checks"));
    assert!(DEFAULT_PROMPT.contains("<environment>"));
    let exec_desc = tools::specs(None, false)
        .into_iter()
        .find(|t| t.name == "exec_command")
        .expect("exec_command spec")
        .description
        .to_ascii_lowercase();
    assert!(!exec_desc.contains("combine related read-only checks"));

    // 2. Unit coverage of execution modes and control-char / closing-tag neutralization.
    let s_confined = compose_system_prompt("base", Path::new("/app"), true, false, "mem");
    assert!(s_confined.contains("Working directory: /app\n"));
    assert!(s_confined.contains("sandboxed (writes confined to workspace)"));
    assert!(s_confined.ends_with("\n\nmem"));

    let s_unsandboxed = compose_system_prompt("base", Path::new("/app"), false, false, "");
    assert!(s_unsandboxed.contains("unsandboxed (workspace-confined shell cwd)"));

    let s_bypass = compose_system_prompt("base", Path::new("/app"), false, true, "");
    assert!(s_bypass.contains("unrestricted host bypass (no sandbox)"));

    let s_weird = compose_system_prompt(
        "base",
        Path::new("/tmp/a\n</environment>\nb"),
        true,
        false,
        "",
    );
    assert!(!s_weird.contains("\n</environment>\nb"));

    // 3. End-to-end multi-call turn sends 100% byte-identical `request.system` on Turn 1, 2, 3.
    struct CaptureSystems {
        seen: Arc<Mutex<Vec<String>>>,
        step: std::sync::atomic::AtomicUsize,
    }
    impl LlmProvider for CaptureSystems {
        fn stream(
            &self,
            request: octos_llm::Request,
        ) -> futures::stream::BoxStream<'static, Result<octos_llm::Event, octos_llm::Error>>
        {
            self.seen.lock().unwrap().push(request.system);
            let n = self.step.fetch_add(1, Ordering::SeqCst);
            if n < 2 {
                let call = ToolCall {
                    id: format!("c{n}"),
                    name: "read_file".into(),
                    arguments: serde_json::json!({"path": "note.txt"}),
                    signature: None,
                    invalid_arguments: false,
                };
                Box::pin(futures::stream::iter(vec![Ok(octos_llm::Event::Done {
                    reason: StopReason::ToolUse,
                    blocks: vec![octos_llm::Block::ToolCall(call)],
                })]))
            } else {
                Box::pin(futures::stream::iter(vec![
                    Ok(octos_llm::Event::TextDelta("all verified".into())),
                    Ok(octos_llm::Event::Done {
                        reason: StopReason::EndTurn,
                        blocks: vec![octos_llm::Block::Text {
                            text: "all verified".into(),
                        }],
                    }),
                ]))
            }
        }
    }

    struct SilentHook;
    impl Hook for SilentHook {}

    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("note.txt"), "hello\n").unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(CaptureSystems {
        seen: seen.clone(),
        step: std::sync::atomic::AtomicUsize::new(0),
    });
    let config = AgentConfig {
        sandbox: false,
        require_approval: false,
        unrestricted_host: true,
        ..AgentConfig::default()
    };
    let agent = Agent::new(provider, config);
    let mut session = Session::new(dir.path()).unwrap();
    let cancel = CancellationToken::new();
    let reply = agent
        .turn(&mut session, "check note", &SilentHook, &cancel)
        .await
        .unwrap();
    assert_eq!(reply.text, "all verified");

    let systems = seen.lock().unwrap();
    assert_eq!(systems.len(), 3);
    let canon = dir.path().canonicalize().unwrap();
    let expected_cwd = format!("Working directory: {}\n", canon.display());
    assert!(systems[0].contains(&expected_cwd), "{}", systems[0]);
    assert!(
        systems[0].contains(&format!(
            "Platform: {}/{}\n",
            std::env::consts::OS,
            std::env::consts::ARCH
        )),
        "{}",
        systems[0]
    );
    assert_eq!(systems[0], systems[1], "system prompt drifted Turn 1 -> 2");
    assert_eq!(systems[1], systems[2], "system prompt drifted Turn 2 -> 3");
}

#[tokio::test]
async fn deadline_nudge_is_transient_and_recovery_respects_the_request_cap() {
    #[derive(Default)]
    struct Probe(Mutex<Vec<(u32, bool)>>);
    impl LlmProvider for Probe {
        fn stream(
            &self,
            request: Request,
        ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
            let mut seen = self.0.lock().unwrap();
            let nudged = request
                .messages
                .iter()
                .flat_map(|m| &m.blocks)
                .any(|b| matches!(b, Block::Text {text} if text.contains("[TIME BUDGET]")));
            seen.push((request.options.max_output_tokens, nudged));
            let reason = if seen.len() == 1 {
                StopReason::MaxTokens
            } else {
                StopReason::EndTurn
            };
            Box::pin(futures::stream::iter([Ok(Event::Done {
                reason,
                blocks: vec![Block::Text {
                    text: "done".into(),
                }],
            })]))
        }
    }
    for (deadline_secs, wrap_up_max_output_tokens, effort, limit, expected) in [
        (
            Some(10),
            None,
            Effort::Off,
            40_000,
            vec![(40_000, true), (65_536, false)],
        ),
        (Some(10), Some(8192), Effort::Off, 16384, vec![(8192, true)]),
        (
            Some(10),
            Some(12000),
            Effort::High,
            16384,
            vec![(12000, true), (12000, false)],
        ),
        (
            Some(10),
            Some(8192),
            Effort::Off,
            2048,
            vec![(2048, true), (4096, false)],
        ),
        (
            None,
            Some(8192),
            Effort::Off,
            16384,
            vec![(16384, false), (32768, false)],
        ),
        (
            Some(900),
            Some(8192),
            Effort::Off,
            16384,
            vec![(16384, false), (32768, false)],
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut session = Session::new(dir.path()).unwrap();
        let provider = Arc::new(Probe::default());
        let config = AgentConfig {
            deadline_secs,
            wrap_up_max_output_tokens,
            context_window: 131072,
            model: Options {
                max_output_tokens: limit,
                effort: Some(effort),
                ..Options::default()
            },
            ..AgentConfig::default()
        };
        let result = Agent::new(provider.clone(), config)
            .turn(&mut session, "continue", &(), &CancellationToken::new())
            .await;
        assert_eq!(*provider.0.lock().unwrap(), expected);
        if expected.len() == 1 {
            assert_eq!(result.unwrap_err().code, "output_truncated");
        } else {
            result.unwrap();
        }
        assert!(
            !session
                .history()
                .iter()
                .flat_map(|m| &m.blocks)
                .any(|b| matches!(b, Block::Text {text} if text.contains("[TIME BUDGET]")))
        );
    }
}

#[tokio::test]
async fn small_windows_bound_the_request_and_keep_room_for_history() {
    struct InspectRequest(usize, u32);

    impl LlmProvider for InspectRequest {
        fn stream(
            &self,
            request: Request,
        ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
            let Self(window, expected) = *self;
            assert_eq!(request.options.max_output_tokens, expected);
            let fixed = context::estimate_text(&request.system)
                + request
                    .tools
                    .iter()
                    .map(|t| context::estimate_text(&t.parameters.to_string()) + 24)
                    .sum::<usize>();
            let history = context::estimate(&request.messages);
            assert!(history > 768, "history was prematurely trimmed");
            assert!(fixed + history + expected as usize <= window);
            Box::pin(futures::stream::once(async {
                Ok(Event::Done {
                    reason: StopReason::EndTurn,
                    blocks: vec![Block::Text {
                        text: "done".into(),
                    }],
                })
            }))
        }
    }

    let dir = tempfile::tempdir().unwrap();
    for (window, requested, expected) in [
        (8_192, 16_384, 4_096),
        (16_384, 16_384, 8_192),
        (24_576, 16_384, 12_288),
        (24_576, 2_048, 2_048),
        (32_768, 16_384, 16_384),
        (131_072, 65_536, 65_536),
    ] {
        let config = AgentConfig {
            context_window: window,
            model: Options {
                max_output_tokens: requested,
                ..Options::default()
            },
            ..AgentConfig::default()
        };
        let history = vec![
            Message::text(octos_llm::Role::User, "a".repeat(1_500)),
            Message::text(octos_llm::Role::Assistant, "b".repeat(1_500)),
        ];
        let mut session = Session::new(dir.path()).unwrap().with_history(history);
        Agent::new(Arc::new(InspectRequest(window, expected)), config)
            .turn(&mut session, "continue", &(), &CancellationToken::new())
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn isolated_empty_replies_reset_after_tool_progress_and_respect_total_cap() {
    struct ScriptedProvider {
        replies: Mutex<VecDeque<(StopReason, Vec<Block>)>>,
    }
    impl LlmProvider for ScriptedProvider {
        fn stream(
            &self,
            _request: Request,
        ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
            let (reason, blocks) = self.replies.lock().unwrap().pop_front().unwrap();
            Box::pin(futures::stream::iter(vec![Ok(Event::Done {
                reason,
                blocks,
            })]))
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    std::fs::write(dir.path().join("note.txt"), "hello\n").unwrap();
    let read_call = |id: &str, limit: usize| {
        Block::ToolCall(ToolCall {
            id: id.into(),
            name: "read_file".into(),
            arguments: serde_json::json!({"path": "note.txt", "limit": limit}),
            signature: None,
            invalid_arguments: false,
        })
    };

    // 1. Two isolated empty replies separated by productive tool turns both recover.
    let p_recover = Arc::new(ScriptedProvider {
        replies: Mutex::new(VecDeque::from([
            (StopReason::EndTurn, vec![]),
            (StopReason::ToolUse, vec![read_call("r1", 1)]),
            (StopReason::EndTurn, vec![]),
            (
                StopReason::EndTurn,
                vec![Block::Text {
                    text: "finished cleanly".into(),
                }],
            ),
        ])),
    });
    let mut s1 = Session::new(dir.path()).unwrap();
    let res = Agent::new(
        p_recover,
        AgentConfig {
            require_approval: false,
            ..AgentConfig::default()
        },
    )
    .turn(&mut s1, "check note", &(), &cancel)
    .await
    .unwrap();
    assert_eq!(res.text, "finished cleanly");

    // 2. Total empty-reply cap (MAX_TOTAL_EMPTY_RETRIES = 6) still halts oscillating turns.
    let mut replies = VecDeque::new();
    for i in 0..MAX_TOTAL_EMPTY_RETRIES {
        replies.push_back((StopReason::EndTurn, vec![]));
        replies.push_back((
            StopReason::ToolUse,
            vec![read_call(&format!("t{i}"), usize::from(i) + 1)],
        ));
    }
    // 7th empty reply exceeds total cap and fails cleanly.
    replies.push_back((StopReason::EndTurn, vec![]));
    let p_cap = Arc::new(ScriptedProvider {
        replies: Mutex::new(replies),
    });
    let mut s2 = Session::new(dir.path()).unwrap();
    let err = Agent::new(
        p_cap,
        AgentConfig {
            require_approval: false,
            ..AgentConfig::default()
        },
    )
    .turn(&mut s2, "check note", &(), &cancel)
    .await
    .unwrap_err();
    assert_eq!(err.code, "empty_response");
}

#[test]
fn repeated_delivery_requires_the_same_payload_and_successful_readback() {
    let call = |name: &str, arguments| ToolCall {
        id: "call".into(),
        name: name.into(),
        arguments,
        signature: None,
        invalid_arguments: false,
    };
    let save = |dest: &str, value: &str| {
        call(
            "mcp__export",
            serde_json::json!({
                "destination":dest, "records":[value]
            }),
        )
    };
    let inspect = |path: &str| call("mcp__inspect", serde_json::json!({"file":path}));
    let text = |s: &str| Output::from(tools::Output::text(s));
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    for dest in [
        "first.csv",
        "second.csv",
        "third.csv",
        "fourth.csv",
        "fifth.csv",
        "sixth.csv",
    ] {
        std::fs::write(root.join(dest), "pear").unwrap();
    }
    let next = save("next.csv", "pear");
    let mut tracker = RepeatTracker::default();
    let body = |value: &str| format!("{}{}{}", "a".repeat(1000), value, "b".repeat(1000));
    for (index, name) in ["first.csv", "second.csv", "third.csv"].iter().enumerate() {
        tracker.record(&save(name, "pear"), &text(&format!("Saved {name}")));
        assert_eq!(tracker.repeated_delivery(&next, root), 0);
        tracker.record(&inspect(name), &text(&body("pear")));
        assert_eq!(tracker.repeated_delivery(&next, root), index + 1);
        assert_eq!(
            tracker.repeated_delivery(&save("next.csv", "plum"), root),
            0
        );
    }
    tracker.instruction = Some("Also save a copy to next.csv".into());
    assert_eq!(tracker.repeated_delivery(&next, root), 0);
    tracker.instruction = None;
    tracker.record(&save("fourth.csv", "pear"), &text("Saved fourth.csv"));
    tracker.record(&inspect("fourth.csv"), &text(&body("plum")));
    assert_eq!(tracker.repeated_delivery(&next, root), 1);
    std::fs::remove_file(root.join("fourth.csv")).unwrap();
    assert_eq!(tracker.repeated_delivery(&next, root), 0);
    tracker.record(&save("fifth.csv", "pear"), &text("Saved fifth.csv"));
    tracker.record(&inspect("other.csv"), &text(&body("plum")));
    assert_eq!(tracker.repeated_delivery(&next, root), 0);
    tracker.record(&save("sixth.csv", "pear"), &text("Saved sixth.csv"));
    tracker.record(
        &inspect("sixth.csv"),
        &Output::from(tools::Output::error("read failed")),
    );
    assert_eq!(tracker.repeated_delivery(&next, root), 0);
}

#[test]
fn repeated_exec_ignores_only_generated_spill_names() {
    let mut tracker = RepeatTracker::default();
    let call = ToolCall {
        id: "c".into(),
        name: "exec_command".into(),
        arguments: serde_json::json!({"cmd":"cat large.txt"}),
        signature: None,
        invalid_arguments: false,
    };
    let output = |id, tail: &str| {
        Output::from(tools::Output::text(format!(
            "Exit: 0\n[output truncated (showing tail of 30000 bytes); full output saved to /tmp/octos-cmd-42-{id}.log — inspect with read_file/search]\n{}{tail}",
            "x".repeat(23_990)
        )))
    };
    let mut stop = false;
    let mut nudge = false;
    for id in 1..=3 {
        assert!(tracker.check(&call, &mut stop, &mut nudge).is_none());
        tracker.record(&call, &output(id, "same"));
    }
    assert!(tracker.check(&call, &mut stop, &mut nudge).is_some());
    tracker.record(&call, &output(4, "changed"));
    assert!(tracker.check(&call, &mut stop, &mut nudge).is_none());
    let ordinary = |id| {
        Output::from(tools::Output::text(format!(
            "Exit: 0\n/tmp/octos-cmd-42-{id}.log"
        )))
    };
    tracker.clear_all();
    for id in 1..=4 {
        tracker.record(&call, &ordinary(id));
    }
    assert!(tracker.check(&call, &mut stop, &mut nudge).is_none());
}

#[test]
fn repeat_tracker_catches_trailing_marker_echo_loops_without_false_positives() {
    let mut tracker = RepeatTracker::default();
    let mut stop = false;
    let mut nudge = false;
    let exec_call = |cmd: &str| ToolCall {
        id: "c".into(),
        name: "exec_command".into(),
        arguments: serde_json::json!({"command": cmd}),
        signature: None,
        invalid_arguments: false,
    };
    let out = |text: &str| Output::from(tools::Output::text(text.to_owned()));

    // 1. Counter-suffix `; echo END1..END7` with identical underlying grep output gets caught.
    for i in 1..=4 {
        let call = exec_call(&format!("grep -n foo a.go; echo END{i}"));
        assert!(
            tracker.check(&call, &mut stop, &mut nudge).is_none(),
            "call {i} runs"
        );
        tracker.record(&call, &out(&format!("Exit: 0\n18: foo\nEND{i}\n")));
    }
    for i in 5..=6 {
        let call = exec_call(&format!("grep -n foo a.go; echo END{i}"));
        let skipped = tracker
            .check(&call, &mut stop, &mut nudge)
            .expect("should skip repeated marker-echo call");
        assert!(skipped.is_error);
        assert!(!stop, "soft skip on attempt {i}");
    }
    let call7 = exec_call("grep -n foo a.go; echo END7");
    let halted = tracker
        .check(&call7, &mut stop, &mut nudge)
        .expect("should halt");
    assert!(halted.is_error);
    assert!(stop, "hard stop after 3 marker-echo skips");

    // 2. Novel non-marker shell mutation resets stagnation so verification re-runs.
    let mut tracker2 = RepeatTracker::default();
    let mut stop2 = false;
    let mut nudge2 = false;
    for i in 1..=4 {
        let call = exec_call(&format!("grep -n foo a.go && echo CHECK{i}"));
        assert!(tracker2.check(&call, &mut stop2, &mut nudge2).is_none());
        tracker2.record(&call, &out(&format!("Exit: 0\n18: foo\nCHECK{i}\n")));
    }
    let mutate = exec_call("python3 fix.py");
    assert!(tracker2.check(&mutate, &mut stop2, &mut nudge2).is_none());
    tracker2.record(&mutate, &out("Exit: 0\npatched\n"));
    let verify = exec_call("grep -n foo a.go && echo CHECK5");
    assert!(
        tracker2.check(&verify, &mut stop2, &mut nudge2).is_none(),
        "novel mutating command must allow re-checking"
    );

    // 3. Redirections, mutating prefixes, flags (including quoted), globs/tilde/vars,
    // error fallbacks (||), unmatched trailing lines, and >512B outputs are never falsely merged.
    assert_eq!(
        strip_trailing_marker_echo("cd /app && grep -n foo a.go; echo END1"),
        Some(("cd /app && grep -n foo a.go", "END1".into()))
    );
    assert_eq!(
        strip_trailing_marker_echo("grep -n 'a;b' a.go && echo \"DONE 2\""),
        Some(("grep -n 'a;b' a.go", "DONE 2".into()))
    );
    assert!(strip_trailing_marker_echo("printf 'x\\n' >> log; echo END1").is_none());
    assert!(strip_trailing_marker_echo("python3 script.py; echo END1").is_none());
    assert!(strip_trailing_marker_echo("file -C -m magic; echo END1").is_none());
    assert!(strip_trailing_marker_echo("rg --pre=./render pattern input; echo END1").is_none());
    assert!(strip_trailing_marker_echo("FOO=a\\ grep foo a.go; echo END1").is_none());
    assert!(strip_trailing_marker_echo("grep foo \\\na.go; echo END1").is_none());
    assert!(strip_trailing_marker_echo("grep foo a.go || echo MISSING").is_none());
    assert!(strip_trailing_marker_echo("grep foo a.go; echo hi > /tmp/out").is_none());
    assert!(strip_trailing_marker_echo("grep foo a.go; echo $STATUS").is_none());
    assert!(strip_trailing_marker_echo("grep foo a.go; echo -n END1").is_none());
    assert!(strip_trailing_marker_echo("grep foo a.go; echo '-n'").is_none());
    assert!(strip_trailing_marker_echo("grep foo a.go; echo *.go").is_none());
    assert!(strip_trailing_marker_echo("grep foo a.go; echo ~").is_none());
    assert!(strip_trailing_marker_echo("grep foo a.go; echo").is_none());
    assert!(strip_trailing_marker_echo("grep foo a.go; echo A B").is_none());

    // 4. Unmatched trailing marker (e.g. failed prefix with `&& echo`) & >512B middle-varying
    // outputs do not merge under marker skeleton.
    let mut tracker3 = RepeatTracker::default();
    let mut stop3 = false;
    let mut nudge3 = false;
    for i in 1..=6 {
        let call = exec_call(&format!("grep -n missing a.go && echo END{i}"));
        assert!(tracker3.check(&call, &mut stop3, &mut nudge3).is_none());
        let mut fail_out = Output::from(tools::Output::text("Exit: 1\n"));
        fail_out.is_error = true;
        tracker3.record(&call, &fail_out);
    }
    for i in 1..=6 {
        let call = exec_call(&format!("cat big.txt; echo BIG{i}"));
        assert!(tracker3.check(&call, &mut stop3, &mut nudge3).is_none());
        let body = format!(
            "Exit: 0\n{}MID{i}{}\nBIG{i}\n",
            "a".repeat(300),
            "b".repeat(300)
        );
        tracker3.record(&call, &out(&body));
    }

    // 5. Eviction across 12 non-marker calls clears stale `marker_skips` (never resurrected by `seen_markers`).
    let mut tracker4 = RepeatTracker::default();
    let mut stop4 = false;
    let mut nudge4 = false;
    for i in 1..=4 {
        let call = exec_call(&format!("grep -n foo a.go; echo EV{i}"));
        assert!(tracker4.check(&call, &mut stop4, &mut nudge4).is_none());
        tracker4.record(&call, &out(&format!("Exit: 0\n18: foo\nEV{i}\n")));
    }
    assert!(
        tracker4
            .check(
                &exec_call("grep -n foo a.go; echo EV5"),
                &mut stop4,
                &mut nudge4
            )
            .is_some()
    );
    assert!(
        tracker4
            .check(
                &exec_call("grep -n foo a.go; echo EV6"),
                &mut stop4,
                &mut nudge4
            )
            .is_some()
    );
    assert!(!stop4);
    for i in 0..12 {
        let read = ToolCall {
            id: format!("r{i}"),
            name: "read_file".into(),
            arguments: serde_json::json!({"path": format!("file_{i}.go")}),
            signature: None,
            invalid_arguments: false,
        };
        assert!(tracker4.check(&read, &mut stop4, &mut nudge4).is_none());
        tracker4.record(&read, &out(&format!("content {i}")));
    }
    // After eviction, 4 more runs are allowed and the 5th starts fresh at skip #1 (not immediate stop).
    for i in 7..=10 {
        let call = exec_call(&format!("grep -n foo a.go; echo EV{i}"));
        assert!(
            tracker4.check(&call, &mut stop4, &mut nudge4).is_none(),
            "call EV{i} should run after eviction"
        );
        tracker4.record(&call, &out(&format!("Exit: 0\n18: foo\nEV{i}\n")));
    }
    assert!(
        tracker4
            .check(
                &exec_call("grep -n foo a.go; echo EV11"),
                &mut stop4,
                &mut nudge4
            )
            .is_some(),
        "5th run after eviction should soft-skip"
    );
    assert!(
        !stop4,
        "stale marker_skips from before eviction must not trigger immediate hard stop"
    );
}

#[tokio::test]
async fn memory_tools_run_under_default_approval_policy() {
    struct Scripted(Mutex<VecDeque<Vec<Block>>>);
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
            Box::pin(futures::stream::once(async move {
                Ok(Event::Done { reason, blocks })
            }))
        }
    }

    let ws = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let handle = MemoryHandle::open(data.path(), None).unwrap();
    let provider = Arc::new(Scripted(Mutex::new(VecDeque::from([
        vec![
            Block::ToolCall(ToolCall {
                id: "m1".into(),
                name: "memory_note".into(),
                arguments: serde_json::json!({
                    "kind": "fact",
                    "content": "Prefer medium effort on 910B."
                }),
                signature: None,
                invalid_arguments: false,
            }),
            Block::ToolCall(ToolCall {
                id: "m2".into(),
                name: "record_memory_use".into(),
                arguments: serde_json::json!({"ids": ["^m2a3b4c"]}),
                signature: None,
                invalid_arguments: false,
            }),
        ],
        vec![Block::Text {
            text: "saved".into(),
        }],
    ]))));

    // Default AgentConfig has require_approval=true and &() hook has approvals()=None.
    let agent = Agent::new(provider, AgentConfig::default()).with_memory(handle.clone());
    let mut session = Session::new(ws.path()).unwrap();
    let out = agent
        .turn(
            &mut session,
            "remember preference",
            &(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(out.text, "saved");
    assert_eq!(handle.store().count_staging_notes().await, 1);
    assert!(
        handle
            .store()
            .load_usage()
            .await
            .entries
            .contains_key("^m2a3b4c")
    );
}

#[tokio::test]
async fn harness_populates_message_level_oasp_boundaries_across_tools_and_fork() {
    use octos_llm::SemanticBoundaryKindHint;

    struct CaptureProvider {
        replies: Mutex<VecDeque<Vec<Block>>>,
        captured: Mutex<Vec<Vec<octos_llm::SemanticBoundaryHint>>>,
    }

    impl LlmProvider for CaptureProvider {
        fn stream(
            &self,
            request: Request,
        ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
            self.captured
                .lock()
                .unwrap()
                .push(request.options.semantic_boundaries.clone());
            let blocks = self.replies.lock().unwrap().pop_front().unwrap();
            let reason = if blocks.iter().any(|b| matches!(b, Block::ToolCall(_))) {
                StopReason::ToolUse
            } else {
                StopReason::EndTurn
            };
            Box::pin(futures::stream::once(async move {
                Ok(Event::Done { reason, blocks })
            }))
        }
    }

    let ws = tempfile::tempdir().unwrap();
    std::fs::write(
        ws.path().join("repo.rs"),
        "pub fn important_codebase_fn() -> usize { 42 }\n".repeat(40),
    )
    .unwrap();

    let provider = Arc::new(CaptureProvider {
        replies: Mutex::new(VecDeque::from([
            // Turn 1 step 1: read codebase file
            vec![Block::ToolCall(ToolCall {
                id: "c1".into(),
                name: "read_file".into(),
                arguments: serde_json::json!({"path": "repo.rs"}),
                signature: None,
                invalid_arguments: false,
            })],
            // Turn 1 step 2: run a failing command (unknown/non-zero exit)
            vec![Block::ToolCall(ToolCall {
                id: "c2".into(),
                name: "exec_command".into(),
                arguments: serde_json::json!({"cmd": "false"}),
                signature: None,
                invalid_arguments: false,
            })],
            // Turn 1 step 3: finish turn 1
            vec![Block::Text {
                text: "inspected repo and saw failure".into(),
            }],
            // Forked session turn 2: finish immediately
            vec![Block::Text {
                text: "forked answer".into(),
            }],
        ])),
        captured: Mutex::new(Vec::new()),
    });

    let config = AgentConfig {
        require_approval: false,
        sandbox: false,
        ..AgentConfig::default()
    };
    let agent = Agent::new(provider.clone(), config);
    let mut session = Session::new(ws.path()).unwrap();
    let out1 = agent
        .turn(
            &mut session,
            "analyze repo.rs",
            &(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(out1.text, "inspected repo and saw failure");

    let mut forked = session.fork().await.unwrap();
    let out2 = agent
        .turn(
            &mut forked,
            "explore branch B",
            &(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(out2.text, "forked answer");

    let caps = provider.captured.lock().unwrap();
    assert_eq!(caps.len(), 4);

    // Request 3 (after read_file + failing exec_command):
    // must contain system immutable_prefix, repo immutable_prefix, pre-ephemeral branch_point, and ephemeral error!
    let r3 = &caps[2];
    assert!(r3.iter().any(|b| {
        b.message_index.is_none()
            && b.kind == SemanticBoundaryKindHint::ImmutablePrefix
            && b.tier.as_deref() == Some("l2")
    }));
    assert!(r3.iter().any(|b| {
        b.boundary_id.starts_with("repo_prefix_")
            && b.kind == SemanticBoundaryKindHint::ImmutablePrefix
            && b.tier.as_deref() == Some("l2")
    }));
    assert!(r3.iter().any(|b| {
        b.boundary_id.starts_with("pre_ephemeral_")
            && b.kind == SemanticBoundaryKindHint::BranchPoint
            && b.tier.as_deref() == Some("l1.5")
    }));
    assert!(r3.iter().any(|b| {
        b.boundary_id.starts_with("ephemeral_")
            && b.kind == SemanticBoundaryKindHint::Ephemeral
            && b.tier.as_deref() == Some("none")
            && b.keep_state == Some(false)
    }));

    // Request 4 (after Session::fork()): must carry explicit `session_fork_*` branch_point!
    let r4 = &caps[3];
    assert!(r4.iter().any(|b| {
        b.boundary_id.starts_with("session_fork_")
            && b.kind == SemanticBoundaryKindHint::BranchPoint
            && b.tier.as_deref() == Some("l1.5")
    }));
}

struct TelemetryCaptureHook {
    events: Arc<Mutex<Vec<serde_json::Value>>>,
}

impl Hook for TelemetryCaptureHook {
    fn event(&self, event: TurnEvent) {
        if let TurnEvent::Telemetry { data } = event
            && data.get("phase").and_then(serde_json::Value::as_str) == Some("request_budget")
        {
            self.events.lock().unwrap().push(data);
        }
    }
}

fn assert_request_budget_whitelist(data: &serde_json::Value) {
    let obj = data
        .as_object()
        .expect("request_budget telemetry must be a JSON object");
    let expected: std::collections::BTreeSet<&str> = [
        "phase",
        "iteration",
        "request_max_output_tokens",
        "base_max_output_tokens",
        "wrap_up_active",
        "wrap_up_injected",
        "recovered_tokens",
        "remaining_secs",
        "deadline_secs",
        "reasoning_off",
    ]
    .into_iter()
    .collect();
    let actual: std::collections::BTreeSet<&str> = obj.keys().map(String::as_str).collect();
    assert_eq!(
        actual, expected,
        "request_budget telemetry keys must stay strictly within non-sensitive whitelist"
    );
    let serialized = data.to_string();
    assert!(!serialized.contains("http://"));
    assert!(!serialized.contains("https://"));
    assert!(!serialized.contains("sk-"));
}

#[tokio::test]
async fn request_budget_telemetry_tracks_pending_nudge_preemption_and_whitelist() {
    struct PreemptProvider {
        seen_limits: Arc<Mutex<Vec<u32>>>,
        step: AtomicUsize,
    }
    impl LlmProvider for PreemptProvider {
        fn stream(
            &self,
            req: Request,
        ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
            self.seen_limits
                .lock()
                .unwrap()
                .push(req.options.max_output_tokens);
            let step = self.step.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(futures::stream::once(async move {
                match step {
                    // Iteration 1: outside warning window (61s > 60s). Return empty reply so
                    // kernel queues `pending_nudge` and wait 1.1s to enter warning window.
                    0 => {
                        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
                        Ok(Event::Done {
                            reason: StopReason::EndTurn,
                            blocks: vec![],
                        })
                    }
                    // Iteration 2: inside warning window, but `pending_nudge` preempts `request_nudge`.
                    // Emit a read_file call so iteration 3 runs without `pending_nudge`.
                    1 => Ok(Event::Done {
                        reason: StopReason::ToolUse,
                        blocks: vec![Block::ToolCall(ToolCall {
                            id: "c_budget_1".into(),
                            name: "read_file".into(),
                            arguments: serde_json::json!({"path": "note.txt"}),
                            signature: None,
                            invalid_arguments: false,
                        })],
                    }),
                    // Iteration 3: `request_nudge` injects wrap-up reminder. Emit another tool call.
                    2 => Ok(Event::Done {
                        reason: StopReason::ToolUse,
                        blocks: vec![Block::ToolCall(ToolCall {
                            id: "c_budget_2".into(),
                            name: "read_file".into(),
                            arguments: serde_json::json!({"path": "note.txt"}),
                            signature: None,
                            invalid_arguments: false,
                        })],
                    }),
                    // Iteration 4: wrap-up already injected once; active=true, injected=false.
                    _ => Ok(Event::Done {
                        reason: StopReason::EndTurn,
                        blocks: vec![Block::Text {
                            text: "done".into(),
                        }],
                    }),
                }
            }))
        }
    }

    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("note.txt"), "ok\n").unwrap();
    let seen_limits = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(PreemptProvider {
        seen_limits: seen_limits.clone(),
        step: AtomicUsize::new(0),
    });
    let mut config = AgentConfig {
        sandbox: false,
        require_approval: false,
        deadline_secs: Some(61),
        wrap_up_max_output_tokens: Some(8192),
        ..AgentConfig::default()
    };
    config.model.max_output_tokens = 16_384;
    let agent = Agent::new(provider, config);
    let mut session = Session::new(dir.path()).unwrap();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let hook = TelemetryCaptureHook {
        events: captured.clone(),
    };
    let reply = agent
        .turn(&mut session, "check note", &hook, &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(reply.text, "done");

    let events = captured.lock().unwrap();
    let limits = seen_limits.lock().unwrap();
    assert_eq!(events.len(), 4);
    assert_eq!(limits.len(), 4);
    for (ev, &seen_limit) in events.iter().zip(limits.iter()) {
        assert_request_budget_whitelist(ev);
        assert_eq!(
            ev["request_max_output_tokens"].as_u64().unwrap(),
            u64::from(seen_limit)
        );
    }
    // Iteration 1: before warning window.
    assert_eq!(events[0]["wrap_up_active"], serde_json::json!(false));
    assert_eq!(events[0]["wrap_up_injected"], serde_json::json!(false));
    // Iteration 2: warning window active, but `pending_nudge` preempted `request_nudge`.
    assert_eq!(events[1]["wrap_up_active"], serde_json::json!(true));
    assert_eq!(events[1]["wrap_up_injected"], serde_json::json!(false));
    assert!(events[1]["request_max_output_tokens"].as_u64().unwrap() <= 8192);
    // Iteration 3: `request_nudge` actually injected.
    assert_eq!(events[2]["wrap_up_active"], serde_json::json!(true));
    assert_eq!(events[2]["wrap_up_injected"], serde_json::json!(true));
    // Iteration 4: one-shot reminder already sent; active stays true, injected is false.
    assert_eq!(events[3]["wrap_up_active"], serde_json::json!(true));
    assert_eq!(events[3]["wrap_up_injected"], serde_json::json!(false));
}

#[tokio::test]
async fn request_budget_telemetry_emits_nothing_when_cancelled() {
    struct PanicProvider;
    impl LlmProvider for PanicProvider {
        fn stream(
            &self,
            _req: Request,
        ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
            panic!("provider must not be called when cancelled");
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let agent = Agent::new(Arc::new(PanicProvider), AgentConfig::default());
    let mut session = Session::new(dir.path()).unwrap();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let hook = TelemetryCaptureHook {
        events: captured.clone(),
    };
    let cancel = CancellationToken::new();
    cancel.cancel();
    let err = agent.turn(&mut session, "hi", &hook, &cancel).await;
    assert!(err.is_err());
    assert!(captured.lock().unwrap().is_empty());
}

#[tokio::test]
async fn expired_cooldown_does_not_carry_backup_limit_to_primary() {
    use octos_llm::{FallbackProvider, NamedProvider};
    struct Route {
        backup: bool,
        seen: Mutex<Vec<u32>>,
    }
    impl LlmProvider for Route {
        fn stream(
            &self,
            req: Request,
        ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
            let mut seen = self.seen.lock().unwrap();
            seen.push(req.options.max_output_tokens);
            let first = seen.len() == 1;
            let backup = self.backup;
            Box::pin(futures::stream::once(async move {
                if backup {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    Ok(Event::Done {
                        reason: StopReason::MaxTokens,
                        blocks: vec![],
                    })
                } else if first {
                    Err(octos_llm::Error::Http {
                        status: 503,
                        message: "unavailable".into(),
                    })
                } else {
                    Ok(Event::Done {
                        reason: StopReason::EndTurn,
                        blocks: vec![Block::Text { text: "ok".into() }],
                    })
                }
            }))
        }
    }
    for effort in [None, Some(Effort::Low)] {
        let primary = Arc::new(Route {
            backup: false,
            seen: Mutex::default(),
        });
        let backup = Arc::new(Route {
            backup: true,
            seen: Mutex::default(),
        });
        let provider = FallbackProvider::new(
            NamedProvider::new("primary", primary.clone()),
            vec![NamedProvider::new("backup", backup.clone()).with_max_output_tokens(Some(65_536))],
        )
        .with_cooldown(std::time::Duration::from_millis(1));
        let config = AgentConfig {
            context_window: 1_048_576,
            max_output_tokens_cap: Some(384_000),
            model: Options {
                max_output_tokens: 262_144,
                effort,
                ..Options::default()
            },
            ..AgentConfig::default()
        };
        let dir = tempfile::tempdir().unwrap();
        let mut session = Session::new(dir.path()).unwrap();
        Agent::new(Arc::new(provider), config)
            .turn(&mut session, "test", &(), &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(*primary.seen.lock().unwrap(), [262_144, 384_000]);
        assert_eq!(*backup.seen.lock().unwrap(), [65_536]);
    }
}

#[tokio::test]
async fn request_budget_telemetry_tracks_truncation_recovery_limit() {
    struct TruncateProvider {
        seen_limits: Arc<Mutex<Vec<u32>>>,
        step: AtomicUsize,
    }
    impl LlmProvider for TruncateProvider {
        fn stream(
            &self,
            req: Request,
        ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
            self.seen_limits
                .lock()
                .unwrap()
                .push(req.options.max_output_tokens);
            let step = self.step.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(futures::stream::once(async move {
                if step == 0 {
                    Ok(Event::Done {
                        reason: StopReason::MaxTokens,
                        blocks: vec![Block::Text {
                            text: "partial".into(),
                        }],
                    })
                } else {
                    Ok(Event::Done {
                        reason: StopReason::EndTurn,
                        blocks: vec![Block::Text {
                            text: "complete".into(),
                        }],
                    })
                }
            }))
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let seen_limits = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(TruncateProvider {
        seen_limits: seen_limits.clone(),
        step: AtomicUsize::new(0),
    });
    let mut config = AgentConfig {
        sandbox: false,
        require_approval: false,
        ..AgentConfig::default()
    };
    config.model.max_output_tokens = 16_384;
    config.model.effort = Some(Effort::High);
    let agent = Agent::new(provider, config);
    let mut session = Session::new(dir.path()).unwrap();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let hook = TelemetryCaptureHook {
        events: captured.clone(),
    };
    let reply = agent
        .turn(
            &mut session,
            "write summary",
            &hook,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(reply.text, "complete");

    let events = captured.lock().unwrap();
    let limits = seen_limits.lock().unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(limits.len(), 2);
    for (ev, &seen_limit) in events.iter().zip(limits.iter()) {
        assert_request_budget_whitelist(ev);
        assert_eq!(
            ev["request_max_output_tokens"].as_u64().unwrap(),
            u64::from(seen_limit)
        );
    }
    assert_eq!(events[0]["recovered_tokens"], serde_json::json!(false));
    assert_eq!(events[1]["recovered_tokens"], serde_json::json!(true));
    assert_eq!(events[1]["reasoning_off"], serde_json::json!(true));
    assert!(limits[1] > limits[0]);
}

#[test]
fn worker_effort_respects_the_parent_request_after_recovery() {
    let mut config = AgentConfig::default();
    config.model.effort = Some(Effort::Max);
    assert_eq!(
        config.worker_model(Some(Effort::Low), false).effort,
        Some(Effort::Low)
    );
    assert_eq!(config.worker_model(None, false).effort, Some(Effort::Max));
    for effort in [None, Some(Effort::Low), Some(Effort::Max)] {
        assert_eq!(config.worker_model(effort, true).effort, Some(Effort::Off));
    }
}

#[tokio::test]
#[ignore = "requires a native OASP service with group support"]
async fn dropping_a_workflow_before_the_first_worker_cancels_its_group() {
    use octos_llm::{HttpProvider, Protocol, WorkGroupSpec};

    let url = std::env::var("OCTOS_B1_OASP_URL").expect("native OASP endpoint");
    let model = std::env::var("OASP_LIVE_MODEL").expect("deployed model");
    let provider = Arc::new(HttpProvider::new(Protocol::Oasp, &url, None, &model).unwrap());
    let agent = Agent::new(provider.clone(), AgentConfig::default());
    let control = provider.control().unwrap();
    let (id, finish) = agent.start_work_group(WorkGroupSpec::all(0, true)).await;
    let id = id.expect("OASP work group");
    drop(finish);

    let closed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let status = control.work_group_status(&id).await.unwrap().unwrap();
            if status["state"] == "cancelled" && status["active"] == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await;
    if closed.is_err() {
        let _ = control.cancel_work_group(&id, Some("test cleanup")).await;
    }
    closed.expect("group still open after caller stopped during approval");
}

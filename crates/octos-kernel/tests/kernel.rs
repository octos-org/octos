//! The loop against a scripted model: no network, no real tools.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use octos_core::{Message, MessageRole, ToolCall};
use octos_kernel::{
    Agent, CancellationToken, ChatConfig, Compaction, Hook, Model, ModelStream, RunEnd, StopReason,
    StreamEvent, TokenUsage, Tool, ToolOutput, ToolSpec, Turn, TurnDecision,
};

/// Replays one scripted stream per request and records what it was sent.
#[derive(Default)]
struct Script {
    replies: Mutex<VecDeque<Vec<StreamEvent>>>,
    requests: Mutex<Vec<Vec<Message>>>,
    /// Requests sent to the summarizer.
    summaries: Mutex<Vec<Vec<Message>>>,
}

impl Script {
    fn new(replies: Vec<Vec<StreamEvent>>) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(replies.into()),
            requests: Mutex::default(),
            summaries: Mutex::default(),
        })
    }
}

#[async_trait]
impl Model for Script {
    async fn stream(
        &self,
        messages: &[Message],
        _: &[ToolSpec],
        _: &ChatConfig,
    ) -> eyre::Result<ModelStream> {
        if Compaction::is_summary_request(messages) {
            self.summaries.lock().unwrap().push(messages.to_vec());
            let usage = TokenUsage {
                input_tokens: 7,
                ..TokenUsage::default()
            };
            let reply = vec![
                StreamEvent::TextDelta("SUMMARY".into()),
                StreamEvent::Usage(usage),
            ];
            return Ok(Box::pin(futures::stream::iter(reply)));
        }
        self.requests.lock().unwrap().push(messages.to_vec());
        let reply = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .expect("unscripted request");
        Ok(Box::pin(futures::stream::iter(reply)))
    }
}

fn text(content: &str) -> Vec<StreamEvent> {
    vec![
        StreamEvent::TextDelta(content.into()),
        StreamEvent::Done(StopReason::EndTurn),
    ]
}

fn calls(stop: StopReason, calls: &[(&str, &str)]) -> Vec<StreamEvent> {
    let mut events: Vec<StreamEvent> = calls
        .iter()
        .enumerate()
        .map(|(index, (name, arguments))| StreamEvent::ToolCallDelta {
            index,
            id: Some(format!("c{index}")),
            name: Some((*name).into()),
            arguments_delta: (*arguments).into(),
        })
        .collect();
    events.push(StreamEvent::Done(stop));
    events
}

/// Echoes its `text` argument; counts how often it ran.
struct Echo {
    name: &'static str,
    terminate: bool,
    runs: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for Echo {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.into(),
            description: String::new(),
            input_schema: serde_json::json!({"type": "object"}),
        }
    }

    async fn execute(&self, call: &ToolCall, _: &CancellationToken) -> ToolOutput {
        self.runs.fetch_add(1, Ordering::SeqCst);
        ToolOutput {
            terminate: self.terminate,
            ..ToolOutput::ok(call.arguments["text"].as_str().unwrap_or_default())
        }
    }
}

fn agent(script: &Arc<Script>, runs: &Arc<AtomicUsize>, terminate: bool) -> Agent<'static> {
    let mut agent = Agent::new(script.clone());
    agent.compaction.context_tokens = u32::MAX;
    agent.tools.push(Arc::new(Echo {
        name: "echo",
        terminate,
        runs: runs.clone(),
    }));
    agent
}

/// Each row is one run that starts from a system message and the prompt "hi":
/// the scripted replies, how the run ends, how often the echo tool ran, the
/// input tokens counted, the length of the last request the model received,
/// and the role and content of every message after the system message (a
/// content that starts with `~` only has to be contained). The echo tool asks
/// to end the run in the row that ends `Stopped`; the row that ends
/// `Cancelled` starts with a cancelled token.
#[tokio::test]
async fn scripted_runs_end_as_the_loop_contract_says() {
    use MessageRole::{Assistant as A, Tool as T, User as U};
    let usage = |input_tokens| {
        StreamEvent::Usage(TokenUsage {
            input_tokens,
            ..TokenUsage::default()
        })
    };
    let one = r#"{"text":"one"}"#;
    let two = r#"{"text":"two"}"#;
    let ask = |stop| calls(stop, &[("echo", one)]);
    let rows: Vec<(Vec<Vec<StreamEvent>>, RunEnd, usize, u32, usize, &[_])> = vec![
        // Tool calls run until the model stops asking; the second request
        // carries their results.
        (
            vec![
                calls(StopReason::ToolUse, &[("echo", one), ("echo", two)]),
                text("done"),
            ],
            RunEnd::Done,
            2,
            0,
            5,
            &[(U, "hi"), (A, ""), (T, "one"), (T, "two"), (A, "done")],
        ),
        // Calls it cannot trust are answered without being executed.
        (
            vec![
                ask(StopReason::MaxTokens),
                calls(
                    StopReason::ToolUse,
                    &[("echo", r#"{"text":"#), ("missing", "{}")],
                ),
                text("done"),
            ],
            RunEnd::Done,
            0,
            0,
            7,
            &[
                (U, "hi"),
                (A, ""),
                (T, "~output token limit"),
                (A, ""),
                (T, "~not valid JSON"),
                (T, "~not found"),
                (A, "done"),
            ],
        ),
        // The run stops when every call of a batch terminates.
        (
            vec![ask(StopReason::ToolUse)],
            RunEnd::Stopped,
            1,
            0,
            2,
            &[(U, "hi"), (A, ""), (T, "one")],
        ),
        // A cancelled run calls nothing.
        (Vec::new(), RunEnd::Cancelled, 0, 0, 0, &[(U, "hi")]),
        // Usage arrives as a running total (5, then 9; 4 before the error),
        // is counted once and kept when the run fails.
        (
            vec![
                vec![
                    usage(5),
                    ask(StopReason::ToolUse).remove(0),
                    usage(9),
                    StreamEvent::Done(StopReason::ToolUse),
                ],
                vec![usage(4), StreamEvent::Error("boom".into())],
            ],
            RunEnd::Failed,
            1,
            13,
            4,
            &[(U, "hi"), (A, ""), (T, "one")],
        ),
    ];

    for (row, (replies, end, ran, input_tokens, last_request, expected)) in
        rows.into_iter().enumerate()
    {
        let script = Script::new(replies);
        let runs = Arc::new(AtomicUsize::new(0));
        let cancel = CancellationToken::new();
        if end == RunEnd::Cancelled {
            cancel.cancel();
        }
        let mut session = vec![Message::system("sys")];
        let out = agent(&script, &runs, end == RunEnd::Stopped)
            .run(&mut session, vec![Message::user("hi")], &cancel)
            .await;

        assert_eq!(out.end, end, "row {row}");
        let error = out.error.map(|error| error.to_string());
        assert_eq!(error.is_some(), end == RunEnd::Failed, "row {row}");
        assert!(error.is_none_or(|error| error.contains("boom")));
        assert_eq!(runs.load(Ordering::SeqCst), ran, "row {row}");
        assert_eq!(out.usage.input_tokens, input_tokens, "row {row}");
        let requests = script.requests.lock().unwrap();
        assert_eq!(requests.last().map_or(0, Vec::len), last_request);
        assert_eq!(session[0].role, MessageRole::System, "row {row}");
        assert_eq!(out.messages.len(), expected.len(), "row {row}");
        assert_eq!(session.len(), expected.len() + 1, "row {row}");
        let mut call_ids = Vec::new();
        for (message, (role, content)) in session[1..].iter().zip(expected) {
            assert_eq!(message.role, *role, "row {row}");
            match content.strip_prefix('~') {
                Some(part) => assert!(message.content.contains(part), "row {row}"),
                None => assert_eq!(message.content, *content, "row {row}"),
            }
            // A tool result answers a call of the assistant message before it.
            if let Some(calls) = &message.tool_calls {
                call_ids = calls.iter().map(|call| call.id.clone()).collect();
            }
            if message.role == MessageRole::Tool {
                assert_eq!(message.tool_call_id, Some(call_ids.remove(0)));
            }
        }
    }
}

/// Steers after the first turn, asks for one extra turn after the second,
/// ends the run after the third.
#[derive(Default)]
struct Steer {
    turns: AtomicUsize,
}

#[async_trait]
impl Hook for Steer {
    async fn after_turn(&self, _: &Turn<'_>) -> TurnDecision {
        match self.turns.fetch_add(1, Ordering::SeqCst) {
            1 => TurnDecision::Continue,
            2 => TurnDecision::End,
            _ => TurnDecision::Natural,
        }
    }

    async fn steering(&self) -> Vec<Message> {
        if self.turns.load(Ordering::SeqCst) == 1 {
            vec![Message::user("also this")]
        } else {
            Vec::new()
        }
    }
}

#[tokio::test]
async fn hooks_steer_continue_and_end_the_run() {
    let script = Script::new(vec![
        text("first"),
        text("second"),
        calls(StopReason::ToolUse, &[("echo", r#"{"text":"x"}"#)]),
    ]);
    let mut agent = agent(&script, &Arc::default(), false);
    agent.hooks.push(Arc::new(Steer::default()));
    let mut session = Vec::new();
    let out = agent
        .run(
            &mut session,
            vec![Message::user("hi")],
            &CancellationToken::new(),
        )
        .await;

    // Turn 1 is followed by the steering message, turn 2 asks to continue,
    // turn 3 runs without a new prompt and is ended by the hook although the
    // model asked for a tool.
    assert_eq!(out.end, RunEnd::Stopped);
    let contents: Vec<&str> = session.iter().map(|m| m.content.as_str()).collect();
    assert_eq!(contents, ["hi", "first", "also this", "second", "", "x"]);
}

#[tokio::test]
async fn compacts_before_a_request_that_would_not_fit() {
    let script = Script::new(vec![text("done")]);
    let mut agent = agent(&script, &Arc::default(), false);
    agent.compaction = Compaction {
        context_tokens: 2_000,
        reserve_tokens: 500,
        keep_recent_tokens: 300,
    };
    let filler = "word ".repeat(400);
    let mut session = vec![Message::system("sys")];
    for round in 0..4 {
        session.push(Message::user(format!("{round} {filler}")));
        session.push(Message {
            tool_calls: Some(vec![ToolCall {
                id: format!("t{round}"),
                name: "echo".into(),
                arguments: serde_json::json!({}),
                metadata: None,
            }]),
            ..Message::assistant("")
        });
        session.push(Message {
            role: MessageRole::Tool,
            tool_call_id: Some(format!("t{round}")),
            ..Message::user(filler.clone())
        });
    }
    agent
        .run(
            &mut session,
            vec![Message::user("go on")],
            &CancellationToken::new(),
        )
        .await;

    assert_eq!(session[0].role, MessageRole::System);
    assert!(session[1].content.contains("SUMMARY"));
    // The kept part starts on a message that is not a tool result, and every
    // kept tool result still follows the assistant message that asked for it.
    assert_ne!(session[2].role, MessageRole::Tool);
    for (index, message) in session.iter().enumerate().skip(2) {
        if message.role == MessageRole::Tool {
            let asked = &session[index - 1];
            assert_eq!(
                asked.tool_calls.as_ref().unwrap()[0].id,
                *message.tool_call_id.as_ref().unwrap()
            );
        }
    }
    assert_eq!(session.last().unwrap().content, "done");
    assert!(session.len() < 14);
}

/// Sums the input tokens reported to `after_turn`.
#[derive(Default)]
struct Spend(AtomicUsize);

#[async_trait]
impl Hook for Spend {
    async fn after_turn(&self, turn: &Turn<'_>) -> TurnDecision {
        self.0
            .fetch_add(turn.usage.input_tokens as usize, Ordering::SeqCst);
        TurnDecision::Natural
    }
}

#[tokio::test]
async fn the_summary_request_fits_the_budget_for_cjk_text() {
    let script = Script::new(vec![text("done")]);
    let mut agent = agent(&script, &Arc::default(), false);
    agent.compaction = Compaction {
        context_tokens: 8_000,
        reserve_tokens: 1_000,
        keep_recent_tokens: 500,
    };
    let spend = Arc::new(Spend::default());
    agent.hooks.push(spend.clone());
    let filler = "压缩前的中文会话内容。".repeat(300);
    let mut session = vec![Message::system("sys")];
    for round in 0..12 {
        session.push(Message::user(format!("{round} {filler}")));
        session.push(Message::assistant(filler.clone()));
    }
    let out = agent
        .run(
            &mut session,
            vec![Message::user("继续")],
            &CancellationToken::new(),
        )
        .await;

    assert_eq!(out.end, RunEnd::Done);
    let summaries = script.summaries.lock().unwrap();
    let request_tokens = script.estimate_tokens(&summaries[0], &[]);
    assert!(
        request_tokens <= 7_000,
        "summary request is {request_tokens} tokens"
    );
    assert!(session[1].content.contains("SUMMARY"));
    // The summary call (7 input tokens) is billed to the turn it ran in.
    assert_eq!(spend.0.load(Ordering::SeqCst), 7);
    assert_eq!(out.usage.input_tokens, 7);
}

/// Answers every batch it is offered and records the calls it was given.
#[derive(Default)]
struct Batch(Mutex<Vec<String>>);

#[async_trait]
impl Hook for Batch {
    fn runs_tool_batches(&self) -> bool {
        true
    }

    async fn run_tool_batch(&self, calls: &[ToolCall], _: &CancellationToken) -> Vec<ToolOutput> {
        let mut seen = self.0.lock().unwrap();
        seen.extend(calls.iter().map(|call| call.name.clone()));
        // One output short: the loop answers the last call with an error.
        let answered = calls.len() - 1;
        vec![ToolOutput::ok("batched"); answered]
    }
}

#[tokio::test]
async fn a_hook_runs_the_batch_including_tools_the_loop_does_not_know() {
    let script = Script::new(vec![
        calls(
            StopReason::ToolUse,
            &[
                ("echo", r#"{"text":"one"}"#),
                ("missing", "{}"),
                ("echo", "{"),
                ("echo", r#"{"text":"two"}"#),
            ],
        ),
        text("done"),
    ]);
    let runs = Arc::new(AtomicUsize::new(0));
    let mut agent = agent(&script, &runs, false);
    let batch = Arc::new(Batch::default());
    agent.hooks.push(batch.clone());
    let mut session = Vec::new();
    let out = agent
        .run(
            &mut session,
            vec![Message::user("hi")],
            &CancellationToken::new(),
        )
        .await;

    assert_eq!(out.end, RunEnd::Done);
    assert_eq!(*batch.0.lock().unwrap(), ["echo", "missing", "echo"]);
    assert_eq!(runs.load(Ordering::SeqCst), 0);
    assert_eq!(session[2].content, "batched");
    assert_eq!(session[3].content, "batched");
    assert!(session[4].content.contains("not valid JSON"));
    assert!(session[5].content.contains("returned no result"));
}

use super::wire::build_submit_params_typed;
use super::*;
use crate::{Block, Effort, StopReason, ToolCall};
use crate::{HttpProvider, LlmProvider, Options, Protocol, ToolSpec};
use futures::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message as WsMessage;

#[test]
fn normalizes_http_and_ws_oasp_urls() {
    assert_eq!(
        normalize_ws_url("http://127.0.0.1:8000").unwrap().as_str(),
        "ws://127.0.0.1:8000/v1/oasp/ws"
    );
    assert_eq!(
        normalize_ws_url("https://llm.example.com/v1")
            .unwrap()
            .as_str(),
        "wss://llm.example.com/v1/oasp/ws"
    );
    assert_eq!(
        normalize_ws_url("ws://localhost:9000/v1/oasp/ws")
            .unwrap()
            .as_str(),
        "ws://localhost:9000/v1/oasp/ws"
    );
}

#[test]
fn hello_limits_belong_to_the_selected_deployment() {
    let hello: oasp_sdk::HelloResult = serde_json::from_value(json!({
        "models": [
            { "id": "small", "context_window": 32768, "max_output_tokens": 8192 },
            { "id": "DeepSeek-V4.1-Flash", "context_window": 1048576 },
            { "id": "partial", "context_window": 0, "max_output_tokens": 2048 }
        ]
    }))
    .unwrap();
    let base = ModelLimits {
        context_window: 131_072,
        max_output_tokens: 128_000,
    };
    let small = limits_from_hello(&hello, "small", base);
    assert_eq!(
        (
            small.context_window,
            small.max_output_for_effort(Some(Effort::High))
        ),
        (32_768, 8_192)
    );
    let large = limits_from_hello(&hello, "deepseek-v4.1-flash", base);
    assert_eq!(large.context_window, 1_048_576);
    assert_eq!(large.max_output_tokens, base.max_output_tokens);
    assert_eq!(large.max_output_for_effort(Some(Effort::Medium)), 32_768);
    assert_eq!(
        limits_from_hello(&hello, "partial", base),
        ModelLimits {
            max_output_tokens: 2_048,
            ..base
        }
    );
    assert_eq!(limits_from_hello(&hello, "other", base), base);
    // A reconnect can change limits even when the model ID stays the same.
    let restarted: oasp_sdk::HelloResult = serde_json::from_value(json!({
        "models": [{ "id": "small", "context_window": 8192 }]
    }))
    .unwrap();
    let small = limits_from_hello(&restarted, "small", base);
    assert_eq!(small.context_window, 8_192);
    assert_eq!(small.max_output_for_effort(None), 8_192);
    assert_eq!(small.max_output_tokens, base.max_output_tokens);
}

#[test]
fn encodes_oasp_request_with_reasoning_tools_and_effort() {
    let req = Request {
        system: "Be concise".into(),
        messages: vec![
            Message::text(Role::User, "check main.rs"),
            Message {
                role: Role::Assistant,
                blocks: vec![
                    Block::Reasoning {
                        text: "Inspecting".into(),
                        signature: None,
                    },
                    Block::ToolCall(ToolCall {
                        id: "call_1".into(),
                        name: "read_file".into(),
                        arguments: json!({"path": "main.rs"}),
                        signature: None,
                        invalid_arguments: false,
                    }),
                ],
            },
            Message {
                role: Role::User,
                blocks: vec![Block::ToolResult {
                    id: "call_1".into(),
                    name: "read_file".into(),
                    content: vec![Block::Text {
                        text: "fn main() {}".into(),
                    }],
                    is_error: false,
                }],
            },
        ],
        tools: vec![ToolSpec {
            name: "read_file".into(),
            description: "Read".into(),
            parameters: json!({"type": "object"}),
        }],
        options: Options {
            max_output_tokens: 4096,
            effort: Some(Effort::High),
            ..Options::default()
        },
        context_id: None,
    };
    let p = build_submit_params("deepseek-r1", &req);
    assert_eq!(p["model"], "deepseek-r1");
    assert_eq!(p["instructions"], "Be concise");
    assert_eq!(p["generation"]["reasoning_effort"], "high");
    let delta = p["delta"].as_array().unwrap();
    assert_eq!(
        (
            &delta[0]["role"],
            &delta[1]["type"],
            &delta[2]["type"],
            &delta[3]["type"]
        ),
        (
            &json!("user"),
            &json!("reasoning"),
            &json!("function_call"),
            &json!("function_call_output")
        )
    );
}

#[test]
fn decodes_streaming_reasoning_text_tool_calls_and_cache_usage() {
    let (mut dec, mut evs) = (OaspDecoder::default(), Vec::new());
    for frame in [
        json!({"type": "task.delta", "seq": 1, "kind": "reasoning", "delta": "thinking..."}),
        json!({"type": "task.delta", "seq": 1, "kind": "reasoning", "delta": "dup"}),
        json!({"type": "task.delta", "seq": 2, "kind": "text", "delta": "Checking now."}),
        json!({"type": "task.delta", "seq": 3, "kind": "tool_call_start", "item": {"type": "function_call", "id": "fc_1", "call_id": "call_9", "name": "read_file", "arguments": "{\"path\":"}}),
        json!({"type": "task.delta", "seq": 4, "kind": "tool_call_args", "item_id": "fc_1", "delta": "\"lib.rs\"}"}),
    ] {
        assert!(!dec.push(&frame, &mut evs).unwrap());
    }
    assert!(dec.push(&json!({"type": "task.completed", "seq": 5, "status": "completed", "usage": {"input_tokens": 1000, "output_tokens": 120, "input_tokens_details": {"cached_tokens": 700, "cache_write_tokens": 100}}}), &mut evs).unwrap());
    assert!(
        evs.iter()
            .any(|e| matches!(e, Event::ReasoningDelta(r) if r == "thinking..."))
    );
    assert!(
        evs.iter()
            .any(|e| matches!(e, Event::TextDelta(t) if t == "Checking now."))
    );
    assert!(evs.iter().any(|e| matches!(e, Event::Usage(u) if u.input_tokens == 300 && u.output_tokens == 120 && u.cache_read_tokens == 700)));
    assert!(evs.iter().any(|e| matches!(e, Event::Done { reason: StopReason::ToolUse, blocks } if blocks.iter().any(|b| matches!(b, Block::ToolCall(tc) if tc.id == "call_9" && tc.arguments["path"] == "lib.rs")))));
}

#[test]
fn function_only_completion_drops_unconfirmed_delimiters_from_stream_and_history() {
    let mut decoder = OaspDecoder::default();
    let mut events = Vec::new();
    for delta in ["\n\n", "<"] {
        decoder
            .push(
                &json!({"type": "task.delta", "kind": "text", "delta": delta}),
                &mut events,
            )
            .unwrap();
    }
    assert!(events.is_empty());
    decoder
        .push(
            &json!({
                "type": "task.completed", "status": "completed",
                "output": [{"type":"function_call", "call_id":"c1", "name":"read_file", "arguments":"{}"}]
            }),
            &mut events,
        )
        .unwrap();
    assert!(!events.iter().any(|e| matches!(e, Event::TextDelta(_))));
    assert!(events.iter().any(|e| matches!(
        e, Event::Done {reason: StopReason::ToolUse, blocks}
        if matches!(blocks.as_slice(), [Block::ToolCall(call)] if call.name == "read_file")
    )));
}

#[test]
fn leading_symbols_survive_text_and_message_completions_exactly_once() {
    for (deltas, output) in [
        (vec!["\n", "<", "p>", "示例</p>"], json!([])),
        (
            vec!["<"],
            json!([{"type":"message","content":[{"type":"output_text","text":"<"}]}]),
        ),
        (vec!["<", "="], json!([])),
    ] {
        let mut decoder = OaspDecoder::default();
        let mut events = Vec::new();
        let expected = deltas.concat();
        for delta in deltas {
            decoder
                .push(
                    &json!({"type":"task.delta", "kind":"text", "delta":delta}),
                    &mut events,
                )
                .unwrap();
        }
        decoder
            .push(
                &json!({"type":"task.completed","output":output}),
                &mut events,
            )
            .unwrap();
        let visible = events
            .iter()
            .filter_map(|e| match e {
                Event::TextDelta(text) => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>();
        assert_eq!(visible, expected);
        assert!(events.iter().any(|e| matches!(
            e, Event::Done {blocks, ..}
            if matches!(blocks.as_slice(), [Block::Text { text }] if text == &expected)
        )));
    }
}

#[test]
fn decoder_maps_truncated_tool_args_at_output_cap_to_max_tokens() {
    let mut dec = OaspDecoder::with_max_output(16_384);
    let mut evs = Vec::new();
    assert!(!dec.push(&json!({"type": "task.delta", "seq": 1, "kind": "tool_call_start", "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "write_file", "arguments": ""}}), &mut evs).unwrap());
    assert!(!dec.push(&json!({"type": "task.delta", "seq": 2, "kind": "tool_call_args", "item_id": "fc_1", "delta": "{\"path\":\"report.md\",\"content\":\"unterminated"}), &mut evs).unwrap());
    assert!(dec.push(&json!({"type": "task.completed", "seq": 3, "status": "completed", "usage": {"input_tokens": 5000, "output_tokens": 16384}}), &mut evs).unwrap());
    assert!(evs.iter().any(|e| matches!(
        e,
        Event::Done {
            reason: StopReason::MaxTokens,
            blocks
        } if blocks.iter().any(|b| matches!(b, Block::ToolCall(tc) if tc.invalid_arguments))
    )));
}

#[tokio::test]
async fn what_the_process_sets_goes_on_every_task() {
    let var = |pairs: &'static [(&str, &str)]| {
        move |name: &str| {
            let found = pairs.iter().find(|(key, _)| *key == name);
            found.map(|(_, value)| value.to_string())
        }
    };
    // What a variable cannot take is not applied, and the rest is.
    let (unset, ignored) = Overrides::read(var(&[
        ("OASP_GROUP_ID", " "),
        ("OASP_SHARED_CTX_ID", " "),
        ("OASP_SEED", "x"),
        ("OASP_TEMPERATURE", "1e309"),
        ("OASP_SCHEDULE_CLASS", "urgent"),
        ("OASP_PRIORITY", "256"),
    ]));
    let names = [
        "OASP_SEED",
        "OASP_TEMPERATURE",
        "OASP_SCHEDULE_CLASS",
        "OASP_PRIORITY",
    ];
    assert_eq!((&unset, &ignored[..]), (&Overrides::default(), &names[..]));
    let mut req_defaults = ask(None, &[(USER, "zero")]);
    (req_defaults.options.temperature, req_defaults.options.top_p) = (Some(1.0), Some(0.9));
    let typed = build_submit_params_typed("qwen4", &req_defaults, &unset, None, None, false);
    let generation = typed.generation.unwrap();
    assert_eq!(generation.temperature, Some(1.0));
    assert_eq!(generation.top_p, Some(0.9));

    let (set, ignored) = Overrides::read(var(&[
        ("OASP_GROUP_ID", "grp"),
        ("OASP_SEED", "777"),
        ("OASP_TEMPERATURE", "0.3"),
        ("OASP_SCHEDULE_CLASS", "Interactive"),
        ("OASP_PRIORITY", "210"),
    ]));
    assert!(ignored.is_empty());
    // As a server is sent it, with what the request asks for besides.
    let (provider, calls) = serve_with(Some(set), answering()).await;
    let mut request = ask(None, &[(USER, "one")]);
    (request.options.temperature, request.options.top_p) = (Some(1.0), Some(0.9));
    let _: Vec<_> = provider.stream(request).collect().await;
    let params = &called(&calls, "task.submit")[0].1;
    assert_eq!(params["group_id"], "grp");
    assert_eq!(params["generation"]["seed"], 777);
    assert_eq!(params["generation"]["temperature"], json!(0.3));
    assert!(params["generation"].get("top_p").is_some());
    assert_eq!(
        params["schedule"],
        json!({"class": "interactive", "priority": 210})
    );
}

#[tokio::test]
async fn shared_ctx_id_chains_turn_one_falls_back_on_missing_and_is_never_dropped() {
    let shared = Overrides {
        shared_ctx: Some("ctx-shared-root".into()),
        ..Overrides::default()
    };
    // (a) Turn 1 uses shared_ctx without instructions, Turn 2 chains off Turn 1's output_ctx_id,
    // and drop_context only drops Turn 1/2 contexts (never the external shared root).
    let (provider, calls) = serve_with(Some(shared.clone()), answering()).await;
    let control = provider.control().unwrap();
    let ctx = control.create_context(None).await.unwrap();
    let mut req1 = ask(Some(&ctx), &[(USER, "one")]);
    req1.system = "system prompt".into();
    let _: Vec<_> = provider.stream(req1).collect().await;
    let mut req2 = ask(
        Some(&ctx),
        &[(USER, "one"), (ASSISTANT, "ok"), (USER, "two")],
    );
    req2.system = "system prompt".into();
    let _: Vec<_> = provider.stream(req2).collect().await;
    control.drop_context(&ctx).await.unwrap();

    let submits = called(&calls, "task.submit");
    assert_eq!(submits[0].1["ctx_id"], "ctx-shared-root");
    assert!(submits[0].1.get("instructions").is_none());
    assert_eq!(submits[1].1["ctx_id"], "srv1");
    assert_eq!(submits[1].1["delta"].as_array().unwrap().len(), 1);
    let drops = called(&calls, "ctx.drop");
    let dropped: Vec<&str> = drops
        .iter()
        .filter_map(|(_, p)| p["ctx_id"].as_str())
        .collect();
    assert!(!dropped.contains(&"ctx-shared-root"));
    assert!(dropped.contains(&"srv1"));
    assert!(dropped.contains(&"srv2"));

    // (b) If the server returns -32010 (context not found) for shared_ctx, retry whole with instructions.
    let (provider2, calls2) = serve_with(Some(shared), |_, req| {
        if req["method"] == "task.submit" && req["params"]["ctx_id"] == "ctx-shared-root" {
            vec![Do::Send(json!({
                "jsonrpc": "2.0",
                "id": req["id"],
                "error": {"code": -32010, "message": "context not found"},
            }))]
        } else {
            vec![
                result(req, json!({"task_id": "t-ok"})),
                text("t-ok", 1, "ok"),
                completed("t-ok", 2, "srv-fresh"),
            ]
        }
    })
    .await;
    let mut req = ask(None, &[(USER, "one")]);
    req.system = "system prompt".into();
    let events: Vec<_> = provider2.stream(req).collect().await;
    assert!(events.iter().any(|e| matches!(e, Ok(Event::Done { .. }))));
    let submits2 = called(&calls2, "task.submit");
    assert_eq!(submits2.len(), 2);
    assert_eq!(submits2[0].1["ctx_id"], "ctx-shared-root");
    assert!(submits2[0].1.get("instructions").is_none());
    assert!(submits2[1].1.get("ctx_id").is_none());
    assert_eq!(submits2[1].1["instructions"], "system prompt");
}

#[test]
fn classifies_oasp_and_deepseek_overflow_and_retryable_errors() {
    let e1 = map_rpc_error(OASP_CODE_CONTEXT_LENGTH_EXCEEDED, "too many tokens");
    assert!(e1.context_overflow() && !e1.is_retryable());
    assert!(map_rpc_error(OASP_CODE_CONTEXT_WINDOW_EXCEEDED, "window full").context_overflow());
    assert!(
        classify_terminal_error(
            &json!({"type": "task.failed", "message": "DeepSeek payload_too_large"})
        )
        .context_overflow()
    );
    assert!(map_rpc_error(OASP_CODE_OVERLOADED_SHED, "busy").is_retryable());
    assert!(classify_terminal_error(&json!({"type": "task.deadline_missed"})).is_retryable());
    // Codes as the protocol numbers them: -32020 is the missed deadline,
    // and what cannot succeed when asked again is not asked again.
    assert!(map_rpc_error(-32020, "ttft deadline unachievable").is_retryable());
    for code in [-32003, -32010, -32011, -32012, -32014, -32030] {
        let error = map_rpc_error(code, "no");
        assert!(!error.is_retryable() && !error.context_overflow(), "{code}");
    }
    let shed = json!({"type": "task.cancelled", "code": OASP_CODE_OVERLOADED_SHED});
    assert!(classify_terminal_error(&shed).is_retryable());
    let cancelled = json!({"type": "task.cancelled", "reason": "group_resolved"});
    assert!(!classify_terminal_error(&cancelled).is_retryable());
    for (code, message) in [
        (
            -32602,
            "Prompt has 110496 tokens, which exceeds max_model_len=110464",
        ),
        (-32602, "request payload too large"),
        (
            -32603,
            "upstream failed: context_length_exceeded (110496 > 110464)",
        ),
    ] {
        assert!(map_rpc_error(code, message).context_overflow(), "{code}");
    }
}

#[tokio::test]
async fn loopback_websocket_oasp_provider_roundtrip() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let _ = ws.next().await.unwrap().unwrap();
        ws.send(WsMessage::Text(
            json!({"jsonrpc": "2.0", "id": 1, "result": {"protocol": OASP_PROTOCOL_VERSION}})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
        let _ = ws.next().await.unwrap().unwrap();
        ws.send(WsMessage::Text(
            json!({"jsonrpc": "2.0", "id": 2, "result": {"task_id": "t_1"}})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
        ws.send(WsMessage::Text(json!({"jsonrpc": "2.0", "method": "task/event", "params": {"type": "task.delta", "task_id": "t_1", "seq": 1, "kind": "text", "delta": "hi from oasp"}}).to_string().into())).await.unwrap();
        ws.send(WsMessage::Text(json!({"jsonrpc": "2.0", "method": "task/event", "params": {"type": "task.completed", "task_id": "t_1", "seq": 2, "status": "completed", "usage": {"input_tokens": 50, "output_tokens": 10, "input_tokens_details": {"cached_tokens": 20}}}}).to_string().into())).await.unwrap();
    });
    let provider = HttpProvider::new(
        Protocol::Oasp,
        &format!("http://{addr}"),
        Some("test-key".into()),
        "qwen4",
    )
    .unwrap();
    let req = Request {
        system: "sys".into(),
        messages: vec![Message::text(Role::User, "hello")],
        tools: Vec::new(),
        options: Options::default(),
        context_id: None,
    };
    let evs: Vec<_> = provider.stream(req).collect().await;
    assert!(
        evs.iter()
            .any(|e| matches!(e, Ok(Event::TextDelta(t)) if t == "hi from oasp"))
    );
    assert!(evs.iter().any(
        |e| matches!(e, Ok(Event::Usage(u)) if u.input_tokens == 30 && u.cache_read_tokens == 20)
    ));
    assert!(evs.iter().any(|e| matches!(
        e,
        Ok(Event::Done {
            reason: StopReason::EndTurn,
            ..
        })
    )));
    server.await.unwrap();
}

/// What a scripted server does about a call.
pub(super) enum Do {
    Send(Value),
    Pause(Duration),
    Close,
}

pub(super) type Calls = Arc<Mutex<Vec<(usize, Value)>>>;

pub(super) fn result(call: &Value, result: Value) -> Do {
    Do::Send(json!({"jsonrpc": "2.0", "id": call["id"], "result": result}))
}

pub(super) fn event(params: Value) -> Do {
    Do::Send(json!({"jsonrpc": "2.0", "method": "task/event", "params": params}))
}

pub(super) fn text(task: &str, seq: u64, text: &str) -> Do {
    event(json!({"type": "task.delta", "task_id": task, "seq": seq, "kind": "text", "delta": text}))
}

pub(super) fn completed(task: &str, seq: u64, context: &str) -> Do {
    event(
        json!({"type": "task.completed", "task_id": task, "seq": seq, "status": "completed",
        "output_ctx_id": context, "timing": {"queue_ms": 3},
        "usage": {"input_tokens": 5, "output_tokens": 1}}),
    )
}

/// A server that greets, records every call with the number of the
/// connection it came on, and answers the rest as `script` says.
pub(super) async fn serve(
    script: impl Fn(usize, &Value) -> Vec<Do> + Send + Sync + 'static,
) -> (HttpProvider, Calls) {
    serve_with(None, script).await
}

pub(super) async fn serve_with(
    set: Option<Overrides>,
    script: impl Fn(usize, &Value) -> Vec<Do> + Send + Sync + 'static,
) -> (HttpProvider, Calls) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let calls = Calls::default();
    let (seen, script) = (calls.clone(), Arc::new(script));
    tokio::spawn(async move {
        for connection in 0.. {
            let (tcp, _) = listener.accept().await.unwrap();
            let (seen, script) = (seen.clone(), script.clone());
            tokio::spawn(async move {
                // Says so when the client is gone, however the task ends.
                struct Gone(Calls, usize);
                impl Drop for Gone {
                    fn drop(&mut self) {
                        let gone = json!({"method": "(closed)"});
                        self.0.lock().unwrap().push((self.1, gone));
                    }
                }
                let _gone = Gone(seen.clone(), connection);
                let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
                while let Some(Ok(WsMessage::Text(frame))) = ws.next().await {
                    let call: Value = serde_json::from_str(&frame).unwrap();
                    seen.lock().unwrap().push((connection, call.clone()));
                    let replies = match call["method"].as_str() {
                        Some("oasp/hello") => vec![result(&call, json!({}))],
                        _ => script(connection, &call),
                    };
                    for reply in replies {
                        match reply {
                            Do::Send(frame) => {
                                let frame = WsMessage::Text(frame.to_string().into());
                                ws.send(frame).await.unwrap();
                            }
                            Do::Pause(time) => tokio::time::sleep(time).await,
                            Do::Close => return,
                        }
                    }
                }
            });
        }
    });
    let base = format!("http://{address}");
    let provider = HttpProvider::with(Protocol::Oasp, &base, None, "qwen4".into(), set);
    (provider.unwrap(), calls)
}

#[test]
fn oasp_output_budget_uses_catalog_or_explicit_request() {
    let mut req = ask(None, &[(USER, "test")]);
    for (model, requested, expected) in [
        ("gaac/deepseek-v4.1-flash", 0, Some(262_144)),
        ("custom-unknown", 0, None),
        ("custom-unknown", 131_072, Some(131_072)),
    ] {
        req.options.max_output_tokens = requested;
        let params =
            build_submit_params_typed(model, &req, &Overrides::default(), None, None, false);
        assert_eq!(params.generation.unwrap().max_output_tokens, expected);
    }
}

pub(super) fn ask(context: Option<&str>, messages: &[(Role, &str)]) -> Request {
    Request {
        system: "sys".into(),
        messages: messages
            .iter()
            .map(|(role, text)| Message::text(*role, *text))
            .collect(),
        tools: Vec::new(),
        options: Options::default(),
        context_id: context.map(str::to_string),
    }
}

pub(super) fn called(calls: &Calls, method: &str) -> Vec<(usize, Value)> {
    let calls = calls.lock().unwrap();
    let of_method = calls.iter().filter(|(_, call)| call["method"] == method);
    of_method
        .map(|(connection, call)| (*connection, call["params"].clone()))
        .collect()
}

/// Answers the nth submit as task `tN` leaving context `srvN`.
pub(super) fn answering() -> impl Fn(usize, &Value) -> Vec<Do> + Send + Sync + 'static {
    let submits = AtomicU64::new(0);
    move |_, call| match call["method"].as_str() {
        Some("task.submit") => {
            let n = submits.fetch_add(1, Ordering::Relaxed) + 1;
            let task = format!("t{n}");
            vec![
                result(call, json!({"task_id": task})),
                text(&task, 1, "ok"),
                completed(&task, 2, &format!("srv{n}")),
            ]
        }
        Some("ctx.fork") => vec![result(call, json!({"ctx_id": "forked"}))],
        _ => vec![result(call, json!({"ok": true}))],
    }
}

pub(super) const USER: Role = Role::User;
pub(super) const ASSISTANT: Role = Role::Assistant;

#[tokio::test]
async fn a_request_that_continues_a_context_sends_only_what_is_new() {
    let (provider, calls) = serve(answering()).await;
    let control = provider.control().unwrap();
    let context = control.create_context(None).await.unwrap();
    let context = Some(context.as_str());

    let first: Vec<_> = provider
        .stream(ask(context, &[(USER, "one")]))
        .collect()
        .await;
    assert!(first.iter().any(|e| matches!(e, Ok(Event::Done { .. }))));
    let turns = [(USER, "one"), (ASSISTANT, "ok"), (USER, "two")];
    let second: Vec<_> = provider.stream(ask(context, &turns)).collect().await;
    let telemetry = second.iter().find_map(|e| match e {
        Ok(Event::Telemetry(telemetry)) => Some(telemetry.clone()),
        _ => None,
    });
    let telemetry = telemetry.unwrap();
    assert_eq!(telemetry["continued_ctx_id"], "srv1");
    assert_eq!(telemetry["messages_sent"], 1);
    assert_eq!(telemetry["timing"]["queue_ms"], 3);
    // A history that is not the one the context holds is sent whole:
    // here the second reply is not the one the server gave.
    let other = [
        (USER, "one"),
        (ASSISTANT, "ok"),
        (USER, "two"),
        (ASSISTANT, "no"),
        (USER, "x"),
    ];
    let _: Vec<_> = provider.stream(ask(context, &other)).collect().await;
    // So is a request that names no context.
    let _: Vec<_> = provider.stream(ask(None, &turns)).collect().await;

    let submits = called(&calls, "task.submit");
    assert!(submits.iter().all(|(connection, _)| *connection == 0));
    assert_eq!(called(&calls, "oasp/hello").len(), 1);
    assert!(submits[0].1.get("ctx_id").is_none());
    assert_eq!(submits[0].1["instructions"], "sys");
    assert_eq!(submits[0].1["cache"], json!({"read": true, "write": true}));
    assert_eq!(submits[1].1["ctx_id"], "srv1");
    assert!(
        submits[1].1.get("instructions").is_none(),
        "continued context must omit redundant instructions"
    );
    assert_eq!(submits[1].1["cache"], json!({"read": true, "write": true}));
    let delta = submits[1].1["delta"].as_array().unwrap();
    assert_eq!(delta.len(), 1);
    assert_eq!(telemetry["request_bytes"], submits[1].1.to_string().len());
    assert!(delta[0].to_string().contains("two") && !delta[0].to_string().contains("one"));
    assert!(submits[2].1.get("ctx_id").is_none());
    assert_eq!(submits[2].1["instructions"], "sys");
    assert_eq!(submits[2].1["delta"].as_array().unwrap().len(), 5);
    assert!(submits[3].1.get("ctx_id").is_none());
    assert_eq!(submits[3].1["instructions"], "sys");
    // The line that whole request replaced is freed: its two
    // contexts, the newer first, and nothing that descends from them.
    let freed = async {
        while called(&calls, "ctx.drop").len() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), freed)
        .await
        .unwrap();
    let freed: Vec<_> = called(&calls, "ctx.drop")
        .into_iter()
        .map(|c| c.1)
        .collect();
    let dropped = |context: &str| json!({"ctx_id": context, "cascade": false});
    assert_eq!(freed[..2], [dropped("srv2"), dropped("srv1")]);
}

pub(super) async fn until(calls: &Calls, method: &str) {
    let seen = async {
        while called(calls, method).is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), seen)
        .await
        .unwrap();
}

#[tokio::test]
async fn the_connection_ends_with_the_provider() {
    let (provider, calls) = serve(answering()).await;
    let _: Vec<_> = provider.stream(ask(None, &[(USER, "one")])).collect().await;
    assert!(called(&calls, "(closed)").is_empty());
    drop(provider);
    until(&calls, "(closed)").await;
}

#[tokio::test]
async fn a_task_whose_starter_left_before_it_was_named_is_cancelled() {
    let (provider, calls) = serve(|_, call| match call["method"].as_str() {
        Some("task.submit") => vec![
            Do::Pause(Duration::from_millis(200)),
            result(call, json!({"task_id": "late"})),
        ],
        _ => vec![result(call, json!({"ok": true}))],
    })
    .await;
    let stream = provider.stream(ask(None, &[(USER, "one")]));
    until(&calls, "task.submit").await;
    drop(stream);
    until(&calls, "task.cancel").await;
    assert_eq!(called(&calls, "task.cancel")[0].1["task_id"], "late");
}

#[tokio::test]
async fn contexts_are_forked_pinned_hinted_and_dropped_on_the_server() {
    let (provider, calls) = serve(answering()).await;
    let control = provider.control().unwrap();
    let wait = Duration::from_secs(2);
    // A context no reply has filled yet is known to the client alone.
    let fresh = control.create_context(None).await.unwrap();
    control.pin_context(&fresh, wait).await.unwrap();
    control.hint_tool_wait(&fresh, wait).await.unwrap();
    control.drop_context(&fresh).await.unwrap();
    assert!(calls.lock().unwrap().is_empty());

    let parent = control.create_context(None).await.unwrap();
    let request = ask(Some(&parent), &[(USER, "one")]);
    let _: Vec<_> = provider.stream(request).collect().await;
    let child = control.create_context(Some(&parent)).await.unwrap();
    control.pin_context(&parent, wait).await.unwrap();
    control.hint_tool_wait(&parent, wait).await.unwrap();
    control.drop_context(&parent).await.unwrap();
    assert_eq!(
        called(&calls, "ctx.fork")[0].1,
        json!({"parent_ctx_id": "srv1"})
    );
    assert_eq!(
        called(&calls, "ctx.pin")[0].1,
        json!({"ctx_id": "srv1", "ttl_ms": 2000})
    );
    let hint = json!({"ctx_id": "srv1", "state": "tool_wait", "eta_ms": 2000});
    assert_eq!(called(&calls, "ctx.hint")[0].1, hint);
    assert_eq!(
        called(&calls, "ctx.drop")[0].1,
        json!({"ctx_id": "srv1", "cascade": false})
    );

    // The child continues from where the parent was.
    let turns = [(USER, "one"), (ASSISTANT, "ok"), (USER, "two")];
    let _: Vec<_> = provider.stream(ask(Some(&child), &turns)).collect().await;
    assert_eq!(called(&calls, "task.submit")[1].1["ctx_id"], "forked");
}

#[tokio::test]
async fn a_stream_nobody_listens_to_cancels_its_task() {
    let (provider, calls) = serve(|_, call| match call["method"].as_str() {
        Some("task.submit") => vec![result(call, json!({"task_id": "t1"})), text("t1", 1, "a")],
        _ => vec![result(call, json!({"ok": true}))],
    })
    .await;
    let mut stream = provider.stream(ask(None, &[(USER, "one")]));
    assert!(matches!(stream.next().await, Some(Ok(Event::TextDelta(_)))));
    drop(stream);
    let cancelled = async {
        while called(&calls, "task.cancel").is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), cancelled)
        .await
        .unwrap();
    assert_eq!(called(&calls, "task.cancel")[0].1, json!({"task_id": "t1"}));
}

/// A server that answers every request continuing a context with `refusal`.
async fn refusing(
    code: i64,
    message: &'static str,
) -> (HttpProvider, Calls, Vec<Result<Event, Error>>) {
    let answer = answering();
    let (provider, calls) = serve(move |connection, call| {
        if call["method"] == "task.submit" && call["params"].get("ctx_id").is_some() {
            let error = json!({"code": code, "message": message});
            return vec![Do::Send(
                json!({"jsonrpc": "2.0", "id": call["id"], "error": error}),
            )];
        }
        answer(connection, call)
    })
    .await;
    let context = provider
        .control()
        .unwrap()
        .create_context(None)
        .await
        .unwrap();
    let context = Some(context.as_str());
    let _: Vec<_> = provider
        .stream(ask(context, &[(USER, "one")]))
        .collect()
        .await;
    let turns = [(USER, "one"), (ASSISTANT, "ok"), (USER, "two")];
    let second: Vec<_> = provider.stream(ask(context, &turns)).collect().await;
    (provider, calls, second)
}

#[tokio::test]
async fn a_context_the_server_refuses_is_replaced_by_the_whole_request() {
    let (_provider, calls, second) = refusing(-32010, "ctx_id not found").await;
    assert!(second.iter().all(Result::is_ok));
    assert!(second.iter().any(|e| matches!(e, Ok(Event::Done { .. }))));
    let submits = called(&calls, "task.submit");
    assert_eq!(submits.len(), 3);
    assert_eq!(submits[1].1["ctx_id"], "srv1");
    assert!(submits[1].1.get("instructions").is_none());
    assert!(submits[2].1.get("ctx_id").is_none());
    assert_eq!(submits[2].1["instructions"], "sys");
    assert_eq!(submits[2].1["delta"].as_array().unwrap().len(), 3);
    // The line the server would not continue is freed by the new reply.
    until(&calls, "ctx.drop").await;
    let freed = json!({"ctx_id": "srv1", "cascade": false});
    assert_eq!(called(&calls, "ctx.drop")[0].1, freed);

    // Too long for the model, it is no shorter sent whole: the caller is
    // told, and the request is sent once.
    let (_provider, calls, second) = refusing(-32022, "context window exceeded").await;
    assert!(matches!(&second[..], [Err(error)] if error.context_overflow()));
    assert_eq!(called(&calls, "task.submit").len(), 2);
    // So is one of a group that takes no more members.
    let (_provider, calls, second) = refusing(-32014, "group closed").await;
    assert!(matches!(
        &second[..],
        [Err(Error::Http { status: 409, .. })]
    ));
    assert_eq!(called(&calls, "task.submit").len(), 2);
}

#[tokio::test]
async fn a_context_the_server_will_not_drop_does_not_keep_the_older_ones() {
    let answer = answering();
    let (provider, calls) = serve(move |connection, call| {
        if call["method"] == "ctx.drop" && call["params"]["ctx_id"] == "srv2" {
            let error = json!({"code": -32602, "message": "ctx has children"});
            return vec![Do::Send(
                json!({"jsonrpc": "2.0", "id": call["id"], "error": error}),
            )];
        }
        answer(connection, call)
    })
    .await;
    let control = provider.control().unwrap();
    let context = control.create_context(None).await.unwrap();
    let _: Vec<_> = provider
        .stream(ask(Some(&context), &[(USER, "one")]))
        .collect()
        .await;
    let turns = [(USER, "one"), (ASSISTANT, "ok"), (USER, "two")];
    let _: Vec<_> = provider.stream(ask(Some(&context), &turns)).collect().await;
    // The refusal is reported, and the older context was still asked for.
    assert!(control.drop_context(&context).await.is_err());
    let freed: Vec<_> = called(&calls, "ctx.drop")
        .into_iter()
        .map(|c| c.1)
        .collect();
    let dropped = |context: &str| json!({"ctx_id": context, "cascade": false});
    assert_eq!(freed, [dropped("srv2"), dropped("srv1")]);
}

#[tokio::test]
async fn a_task_cut_off_by_a_lost_connection_is_attached_again() {
    let (provider, calls) = serve(|connection, call| match call["method"].as_str() {
        Some("task.submit") => vec![
            result(call, json!({"task_id": "t1"})),
            text("t1", 1, "par"),
            Do::Close,
        ],
        Some("task.attach") => {
            assert_eq!(connection, 1);
            // The reply does not name the task; the events still arrive.
            vec![
                result(call, json!({"state": "running"})),
                text("t1", 2, "tial"),
                completed("t1", 3, "srv1"),
            ]
        }
        _ => vec![result(call, json!({"ok": true}))],
    })
    .await;
    let events: Vec<_> = provider.stream(ask(None, &[(USER, "one")])).collect().await;
    let said: String = events
        .iter()
        .filter_map(|e| match e {
            Ok(Event::TextDelta(text)) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(said, "partial");
    assert!(events.iter().all(Result::is_ok));
    assert!(events.iter().any(|e| matches!(e, Ok(Event::Done { .. }))));
    assert_eq!(
        called(&calls, "task.attach")[0].1,
        json!({"task_id": "t1", "after_seq": 1})
    );
    assert!(called(&calls, "task.cancel").is_empty());
}

#[tokio::test]
async fn wss_tls_connector_initializes_without_crypto_provider_panic() {
    assert_eq!(
        normalize_ws_url("https://example.com").unwrap().as_str(),
        "wss://example.com/v1/oasp/ws"
    );
    // Accept TCP then immediately close so tokio-tungstenite actually enters
    // rustls::ClientConfig::builder() and resolves a single CryptoProvider.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let acceptor = tokio::spawn(async move {
        let _ = listener.accept().await;
    });
    let (ep, redaction_url) = parse_endpoint(&format!("https://{addr}"), None).unwrap();
    let provider = OaspProvider::new(
        ep,
        redaction_url,
        None,
        "qwen4".into(),
        Overrides::default(),
    );
    let (err, _) = provider
        .client()
        .await
        .err()
        .expect("closed TLS endpoint must fail cleanly instead of succeeding");
    acceptor.await.unwrap();
    assert!(matches!(err, Error::Interrupted(_)), "{err:?}");
}

#[tokio::test]
async fn completed_and_failed_tasks_clean_up_routes_tasks_and_handle_ping() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (pong_tx, pong_rx) = tokio::sync::oneshot::channel::<Vec<u8>>();
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let mut submits = 0u64;
        let mut pong_tx = Some(pong_tx);
        while let Some(Ok(frame)) = ws.next().await {
            match frame {
                WsMessage::Pong(p) => {
                    if let Some(tx) = pong_tx.take() {
                        let _ = tx.send(p.to_vec());
                    }
                    continue;
                }
                WsMessage::Text(text) => {
                    let call: Value = serde_json::from_str(&text).unwrap();
                    match call["method"].as_str() {
                        Some("oasp/hello") => {
                            ws.send(WsMessage::Text(
                                json!({"jsonrpc": "2.0", "id": call["id"], "result": {}})
                                    .to_string()
                                    .into(),
                            ))
                            .await
                            .unwrap();
                        }
                        Some("task.submit") => {
                            submits += 1;
                            let task = format!("t_{submits}");
                            ws.send(WsMessage::Ping(b"keepalive".to_vec().into()))
                                .await
                                .unwrap();
                            ws.send(WsMessage::Text(
                                json!({"jsonrpc": "2.0", "id": call["id"], "result": {"task_id": task}})
                                    .to_string()
                                    .into(),
                            ))
                            .await
                            .unwrap();
                            if submits == 1 {
                                ws.send(WsMessage::Text(
                                    json!({"jsonrpc": "2.0", "method": "task/event", "params": {
                                        "type": "task.completed", "task_id": task, "seq": 1,
                                        "status": "completed",
                                        "output": [{"type": "message", "content": [{"type": "output_text", "text": "done"}]}],
                                        "usage": {"input_tokens": 5, "output_tokens": 1}
                                    }})
                                    .to_string()
                                    .into(),
                                ))
                                .await
                                .unwrap();
                            } else {
                                ws.send(WsMessage::Text(
                                    json!({"jsonrpc": "2.0", "method": "task/event", "params": {
                                        "type": "task.failed", "task_id": task, "seq": 1,
                                        "code": OASP_CODE_PERMISSION_DENIED,
                                        "message": "denied"
                                    }})
                                    .to_string()
                                    .into(),
                                ))
                                .await
                                .unwrap();
                            }
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
    });

    let (ep, redaction_url) = parse_endpoint(&format!("http://{addr}"), None).unwrap();
    let provider = OaspProvider::new(
        ep,
        redaction_url,
        None,
        "qwen4".into(),
        Overrides::default(),
    );
    let (tx, mut rx) = mpsc::channel(32);
    provider
        .attempt(&ask(None, &[(USER, "one")]), &tx)
        .await
        .unwrap();
    while rx.try_recv().is_ok() {}

    let (err, _) = provider
        .attempt(&ask(None, &[(USER, "two")]), &tx)
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Http { status: 401, .. }), "{err:?}");
    let pong = tokio::time::timeout(Duration::from_secs(2), pong_rx)
        .await
        .expect("server Ping must be answered with Pong")
        .unwrap();
    assert_eq!(pong, b"keepalive");
    drop(provider);
    server.await.unwrap();
}

#[test]
fn decoder_incomplete_tool_call_non_object_args_and_dedup() {
    // 1. Truncated tool call with status == "incomplete" must return StopReason::MaxTokens,
    //    and non-object JSON args must be marked invalid_arguments = true.
    let (mut dec, mut evs) = (OaspDecoder::default(), Vec::new());
    dec.push(
        &json!({
            "type": "task.delta", "seq": 1, "kind": "tool_call_start",
            "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "read_file", "arguments": "[1, 2]"}
        }),
        &mut evs,
    )
    .unwrap();
    // Duplicate summary delta with matching item_id/call_id updates rather than pushes a duplicate.
    dec.push(
        &json!({
            "type": "task.delta", "seq": 2, "kind": "tool_call",
            "item_id": "fc_1", "call_id": "call_1", "name": "read_file", "arguments": "[1, 2, 3]"
        }),
        &mut evs,
    )
    .unwrap();
    assert!(
        dec.push(
            &json!({
                "type": "task.completed", "seq": 3, "status": "incomplete",
                "usage": {
                    "input_tokens": 500,
                    "output_tokens": 50,
                    "input_tokens_details": {"cached_tokens": 100, "cache_write_tokens": 80}
                }
            }),
            &mut evs,
        )
        .unwrap()
    );
    let calls: Vec<_> = evs
        .iter()
        .filter_map(|e| match e {
            Event::ToolCall(tc) => Some(tc),
            _ => None,
        })
        .collect();
    assert_eq!(
        calls.len(),
        1,
        "tool_call delta must deduplicate: {calls:?}"
    );
    assert!(
        calls[0].invalid_arguments,
        "non-object JSON must be invalid"
    );
    assert!(matches!(
        evs.last(),
        Some(Event::Done {
            reason: StopReason::MaxTokens,
            ..
        })
    ));
    assert!(evs.iter().any(|e| matches!(
        e,
        Event::Usage(u) if u.input_tokens == 400 && u.cache_read_tokens == 100
    )));

    // 2. Non-object JSON arguments in task.completed output array also mark invalid_arguments.
    let (mut dec2, mut evs2) = (OaspDecoder::default(), Vec::new());
    assert!(
        dec2.push(
            &json!({
                "type": "task.completed", "seq": 1, "status": "completed",
                "output": [
                    {"type": "function_call", "call_id": "c1", "name": "f", "arguments": [1, 2]}
                ]
            }),
            &mut evs2,
        )
        .unwrap()
    );
    assert!(evs2.iter().any(|e| matches!(
        e,
        Event::ToolCall(tc) if tc.id == "c1" && tc.invalid_arguments
    )));
}

#[tokio::test]
async fn replayed_task_completed_does_not_emit_duplicate_telemetry() {
    let (provider, _calls) = serve(|_, call| match call["method"].as_str() {
        Some("task.submit") => vec![
            result(call, json!({"task_id": "t1"})),
            text("t1", 1, "hi"),
            text("t1", 2, "!"),
            // Stale replayed task.completed (seq 1 <= last_seq 2) must be ignored.
            completed("t1", 1, "stale_srv"),
            completed("t1", 3, "real_srv"),
        ],
        _ => vec![result(call, json!({"ok": true}))],
    })
    .await;
    let events: Vec<_> = provider.stream(ask(None, &[(USER, "hi")])).collect().await;
    let telemetries: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            Ok(Event::Telemetry(t)) => Some(t),
            _ => None,
        })
        .collect();
    assert_eq!(telemetries.len(), 1, "{telemetries:?}");
    assert_eq!(telemetries[0]["output_ctx_id"], "real_srv");
}

#[test]
fn filter_session_anchors_drops_foreign_cluster_anchors() {
    let http = HttpProvider::new(
        Protocol::Oasp,
        "ws://127.0.0.1:8000/v1/oasp/ws",
        None,
        "DeepSeek-V4.1-Flash",
    )
    .unwrap();
    let provider = http.oasp().unwrap();
    let mut raw = Vec::new();
    for i in 0..4 {
        raw.push(SemanticAnchor {
            boundary_id: format!("session_anchor_{i}"),
            ctx_id: Some("ctx_session_42".into()),
            token_pos: (i as u64 + 1) * 1024,
            ..Default::default()
        });
    }
    for i in 0..253 {
        raw.push(SemanticAnchor {
            boundary_id: format!("foreign_anchor_{i}"),
            ctx_id: Some(format!("ctx_other_{i}")),
            token_pos: 2048,
            ..Default::default()
        });
    }
    provider.retain_session_anchors("ctx_session_42", &mut raw);
    let filtered = raw;
    assert_eq!(filtered.len(), 4);
    assert!(
        filtered
            .iter()
            .all(|a| a.ctx_id.as_deref() == Some("ctx_session_42"))
    );
}

#[test]
fn scoped_anchors_keep_only_live_entries_from_the_owning_response() {
    let http = HttpProvider::new(
        Protocol::Oasp,
        "ws://127.0.0.1:8000/v1/oasp/ws",
        None,
        "DeepSeek-V4.1-Flash",
    )
    .unwrap();
    let provider = http.oasp().unwrap();
    let anchor = |owner: &str, name: &str| SemanticAnchor {
        boundary_id: name.to_owned(),
        ctx_id: Some(owner.to_owned()),
        ..Default::default()
    };
    provider.held.lock().unwrap().insert(
        "logical".to_owned(),
        Held {
            server: Some("context".to_owned()),
            line: vec!["context".to_owned()],
            anchors: vec![anchor("reply", "start"), anchor("reply", "removed")],
            ..Default::default()
        },
    );
    assert_eq!(
        provider.logical_context_id("context").as_deref(),
        Some("logical")
    );
    let mut live = vec![anchor("reply", "start"), anchor("different", "start")];
    provider.retain_session_anchors("context", &mut live);
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].ctx_id.as_deref(), Some("reply"));
    live.clear();
    provider.retain_session_anchors("context", &mut live);
    assert!(live.is_empty());
}

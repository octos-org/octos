use super::tests::{
    ASSISTANT, Calls, Do, USER, answering, ask, called, completed, result, serve, text,
};
use super::wire::next_idempotency_key;
use super::*;
use crate::{Block, ContextSnapshot, SessionControl};
use crate::{HttpProvider, LlmProvider, Protocol};
use futures::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message as WsMessage;

#[tokio::test]
async fn held_contexts_are_capped_at_max_held_contexts() {
    let (ep, redaction_url) = parse_endpoint("http://127.0.0.1:1", None).unwrap();
    let provider = OaspProvider::new(
        ep,
        redaction_url,
        None,
        "qwen4".into(),
        Overrides::default(),
    );
    let mut ids = Vec::new();
    for _ in 0..(MAX_HELD_CONTEXTS + 16) {
        ids.push(provider.create_context(None).await.unwrap());
    }
    let held = provider.held.lock().unwrap();
    assert_eq!(held.len(), MAX_HELD_CONTEXTS);
    // Oldest entries evicted, newest retained.
    assert!(!held.contains_key(&ids[0]));
    assert!(held.contains_key(ids.last().unwrap()));
}

#[tokio::test]
async fn session_control_and_connect_errors_redact_credentials_and_url_secrets() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        while let Some(Ok(WsMessage::Text(frame))) = ws.next().await {
            let call: Value = serde_json::from_str(&frame).unwrap();
            let resp = match call["method"].as_str() {
                Some("oasp/hello") => {
                    json!({"jsonrpc": "2.0", "id": call["id"], "result": {}})
                }
                Some("task.submit") => {
                    ws.send(WsMessage::Text(
                        json!({"jsonrpc": "2.0", "id": call["id"], "result": {"task_id": "t1"}})
                            .to_string()
                            .into(),
                    ))
                    .await
                    .unwrap();
                    json!({
                        "jsonrpc": "2.0", "method": "task/event",
                        "params": {
                            "type": "task.completed", "task_id": "t1", "seq": 1,
                            "status": "completed", "output_ctx_id": "srv1",
                            "output": [{"type": "message", "content": [{"type": "output_text", "text": "ok"}]}]
                        }
                    })
                }
                _ => json!({
                    "jsonrpc": "2.0", "id": call["id"],
                    "error": {
                        "code": OASP_CODE_PERMISSION_DENIED,
                        "message": "rejected key sk-oasp-secret for ws://alice:pw-secret@host/v1/oasp/ws?token=q-secret"
                    }
                }),
            };
            ws.send(WsMessage::Text(resp.to_string().into()))
                .await
                .unwrap();
        }
    });

    let url = format!("http://alice:pw-secret@{addr}/v1?token=q-secret");
    let provider =
        HttpProvider::new(Protocol::Oasp, &url, Some("sk-oasp-secret".into()), "qwen4").unwrap();
    let control = provider.control().unwrap();
    let ctx = control.create_context(None).await.unwrap();
    let _: Vec<_> = provider
        .stream(ask(Some(&ctx), &[(USER, "hi")]))
        .collect()
        .await;

    let errs = [
        control
            .pin_context(&ctx, Duration::from_secs(5))
            .await
            .unwrap_err(),
        control
            .hint_tool_wait(&ctx, Duration::from_secs(5))
            .await
            .unwrap_err(),
        control.create_context(Some(&ctx)).await.unwrap_err(),
        control.drop_context(&ctx).await.unwrap_err(),
    ];
    for err in errs {
        let msg = err.to_string();
        assert!(!msg.contains("sk-oasp-secret"), "leaked api_key: {msg}");
        assert!(!msg.contains("pw-secret"), "leaked password: {msg}");
        assert!(!msg.contains("q-secret"), "leaked query token: {msg}");
        assert!(!msg.contains("alice"), "leaked username: {msg}");
    }
    drop(provider);
    server.await.unwrap();

    // Also verify WS connect failure redacts URL userinfo/query + key.
    let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_addr = closed.local_addr().unwrap();
    let bad_srv = tokio::spawn(async move {
        let (mut tcp, _) = closed.accept().await.unwrap();
        let mut buf = [0u8; 1024];
        let _ = tokio::io::AsyncReadExt::read(&mut tcp, &mut buf).await;
        let body = "unauthorized sk-conn-secret";
        let resp = format!(
            "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = tokio::io::AsyncWriteExt::write_all(&mut tcp, resp.as_bytes()).await;
    });
    let (bad_ep, bad_url) = parse_endpoint(
        &format!("http://bob:conn-pw@{closed_addr}/v1?token=conn-tok"),
        Some("sk-conn-secret".into()),
    )
    .unwrap();
    let bad_provider = OaspProvider::new(
        bad_ep,
        bad_url,
        Some("sk-conn-secret".into()),
        "qwen4".into(),
        Overrides::default(),
    );
    let connect_err = bad_provider.client().await.err().unwrap().0.to_string();
    bad_srv.await.unwrap();
    assert!(!connect_err.contains("sk-conn-secret"), "{connect_err}");
    assert!(!connect_err.contains("conn-pw"), "{connect_err}");
    assert!(!connect_err.contains("conn-tok"), "{connect_err}");
    assert!(!connect_err.contains("bob"), "{connect_err}");
}

#[tokio::test]
async fn task_attach_captures_early_events_and_recovers_from_task_not_found() {
    // 1. Server streams replayed task/event frames BEFORE replying to task.attach.
    let (provider, _calls) = serve(|connection, call| match call["method"].as_str() {
        Some("task.submit") => vec![
            result(call, json!({"task_id": "t-early"})),
            text("t-early", 1, "hel"),
            Do::Close,
        ],
        Some("task.attach") => {
            assert_eq!(connection, 1);
            vec![
                text("t-early", 2, "lo"),
                completed("t-early", 3, "srv-early"),
                result(call, json!({"state": "completed"})),
            ]
        }
        _ => vec![result(call, json!({"ok": true}))],
    })
    .await;
    let events: Vec<_> = provider.stream(ask(None, &[(USER, "hi")])).collect().await;
    let mut combined = String::new();
    for ev in &events {
        if let Ok(Event::TextDelta(t)) = ev {
            combined.push_str(t);
        }
    }
    assert_eq!(combined, "hello");
    assert!(events.iter().any(|e| matches!(e, Ok(Event::Done { .. }))));

    // 2a. Pre-output `-32011` (TaskNotFound before any output streamed) retries fresh task.submit.
    let submits = Arc::new(AtomicU64::new(0));
    let submits_ref = submits.clone();
    let (provider2, calls2) = serve(move |_, call| match call["method"].as_str() {
        Some("task.submit") => {
            let n = submits_ref.fetch_add(1, Ordering::Relaxed) + 1;
            if n == 1 {
                vec![result(call, json!({"task_id": "t-lost"})), Do::Close]
            } else {
                vec![
                    result(call, json!({"task_id": "t-fresh"})),
                    text("t-fresh", 1, "recovered"),
                    completed("t-fresh", 2, "srv-fresh"),
                ]
            }
        }
        Some("task.attach") => vec![Do::Send(json!({
            "jsonrpc": "2.0",
            "id": call["id"],
            "error": {"code": -32011, "message": "task not found"}
        }))],
        _ => vec![result(call, json!({"ok": true}))],
    })
    .await;
    let events2: Vec<_> = provider2
        .stream(ask(None, &[(USER, "retry")]))
        .collect()
        .await;
    assert!(events2.iter().any(|e| matches!(e, Ok(Event::Reset))));
    assert!(events2.iter().any(|e| matches!(
        e,
        Ok(Event::Done { blocks, .. }) if blocks.iter().any(|b| matches!(b, Block::Text { text } if text == "recovered"))
    )));
    assert_eq!(called(&calls2, "task.submit").len(), 2);

    // 2b. Post-output `-32011` (output already streamed before disconnect) MUST NOT blindly
    //     replay identical parameters on the transport; surfaces non-retryable StreamAborted
    //     so Policy can account usage and degrade effort.
    let (provider3, calls3) = serve(move |_, call| match call["method"].as_str() {
        Some("task.submit") => vec![
            result(call, json!({"task_id": "t-partial"})),
            text("t-partial", 1, "partial-draft"),
            Do::Close,
        ],
        Some("task.attach") => vec![Do::Send(json!({
            "jsonrpc": "2.0",
            "id": call["id"],
            "error": {"code": -32011, "message": "task not found"}
        }))],
        _ => vec![result(call, json!({"ok": true}))],
    })
    .await;
    let events3: Vec<_> = provider3
        .stream(ask(None, &[(USER, "no-blind-replay")]))
        .collect()
        .await;
    assert!(
        events3
            .iter()
            .any(|e| matches!(e, Err(Error::StreamAborted(_)))),
        "expected non-retryable StreamAborted after partial output, got {events3:?}"
    );
    assert_eq!(called(&calls3, "task.submit").len(), 1);
}

#[tokio::test]
async fn transient_overload_preserves_held_context_and_tools_change_invalidates_it() {
    let overload_once = Arc::new(AtomicU64::new(0));
    let overload_ref = overload_once.clone();
    let answer = answering();
    let (provider, calls) = serve(move |connection, call| {
        if call["method"] == "task.submit"
            && call["params"].get("ctx_id").is_some()
            && overload_ref.fetch_add(1, Ordering::Relaxed) == 0
        {
            return vec![Do::Send(json!({
                "jsonrpc": "2.0",
                "id": call["id"],
                "error": {"code": -32021, "message": "server overloaded"}
            }))];
        }
        answer(connection, call)
    })
    .await;

    let control = provider.control().unwrap();
    let ctx = control.create_context(None).await.unwrap();
    let tool_a = crate::ToolSpec {
        name: "read_file".into(),
        description: "read".into(),
        parameters: json!({"type": "object"}),
    };
    let tool_b = crate::ToolSpec {
        name: "mcp__srv__search".into(),
        description: "search".into(),
        parameters: json!({"type": "object"}),
    };

    // Turn 1 with [tool_a] -> creates srv1.
    let mut r1 = ask(Some(&ctx), &[(USER, "one")]);
    r1.tools = vec![tool_a.clone()];
    let _: Vec<_> = provider.stream(r1).collect().await;

    // Turn 2 with same [tool_a] hits transient -32021 on first try -> retry MUST keep ctx_id="srv1".
    let mut r2 = ask(
        Some(&ctx),
        &[(USER, "one"), (ASSISTANT, "ok"), (USER, "two")],
    );
    r2.tools = vec![tool_a.clone()];
    let ev2: Vec<_> = provider.stream(r2).collect().await;
    assert!(ev2.iter().any(|e| matches!(e, Ok(Event::Done { .. }))));

    // Turn 3 adds tool_b -> tools changed, so MUST send whole request without ctx_id.
    let mut r3 = ask(
        Some(&ctx),
        &[
            (USER, "one"),
            (ASSISTANT, "ok"),
            (USER, "two"),
            (ASSISTANT, "ok"),
            (USER, "three"),
        ],
    );
    r3.tools = vec![tool_a, tool_b];
    let ev3: Vec<_> = provider.stream(r3).collect().await;
    assert!(ev3.iter().any(|e| matches!(e, Ok(Event::Done { .. }))));

    let submits = called(&calls, "task.submit");
    assert_eq!(submits.len(), 4);
    assert!(submits[0].1.get("ctx_id").is_none());
    assert_eq!(submits[1].1["ctx_id"], "srv1"); // failed with -32021
    assert_eq!(submits[2].1["ctx_id"], "srv1"); // retry preserved warm ctx_id
    assert!(
        submits[3].1.get("ctx_id").is_none(),
        "changing request.tools must invalidate held context prefix"
    );
}

#[tokio::test]
async fn drop_line_drops_children_before_parents_sequentially() {
    let srv2_dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let srv2_flag = srv2_dropped.clone();
    let answer = answering();
    let (provider, calls) = serve(move |connection, call| {
        if call["method"] == "ctx.drop" {
            let id = call["params"]["ctx_id"].as_str().unwrap_or("");
            if id == "srv2" {
                srv2_flag.store(true, Ordering::SeqCst);
                return vec![
                    Do::Pause(Duration::from_millis(30)),
                    result(call, json!({"ok": true})),
                ];
            }
            if id == "srv1" && !srv2_flag.load(Ordering::SeqCst) {
                return vec![Do::Send(json!({
                    "jsonrpc": "2.0",
                    "id": call["id"],
                    "error": {"code": -32602, "message": "ctx has children"}
                }))];
            }
        }
        answer(connection, call)
    })
    .await;

    let control = provider.control().unwrap();
    let ctx = control.create_context(None).await.unwrap();
    let _: Vec<_> = provider
        .stream(ask(Some(&ctx), &[(USER, "one")]))
        .collect()
        .await;
    let _: Vec<_> = provider
        .stream(ask(
            Some(&ctx),
            &[(USER, "one"), (ASSISTANT, "ok"), (USER, "two")],
        ))
        .collect()
        .await;

    control
        .drop_context(&ctx)
        .await
        .expect("sequential child-first drop_line must not trigger ctx has children");
    let drops: Vec<_> = called(&calls, "ctx.drop")
        .into_iter()
        .map(|(_, p)| p["ctx_id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(drops, vec!["srv2", "srv1"]);
}

#[cfg(unix)]
#[tokio::test]
async fn unix_domain_socket_oasp_provider_roundtrip() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let dir = tempfile::tempdir().unwrap();
    let sock_path = dir.path().join("oasp.sock");
    let listener = tokio::net::UnixListener::bind(&sock_path).unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read_half, mut write_half) = stream.into_split();
        let mut lines = BufReader::new(read_half).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if line.trim().is_empty() {
                continue;
            }
            let call: Value = serde_json::from_str(&line).unwrap();
            let frames: Vec<Value> = match call["method"].as_str() {
                Some("oasp/hello") => vec![json!({
                    "jsonrpc": "2.0", "id": call["id"],
                    "result": { "protocol": OASP_PROTOCOL_VERSION, "engine_epoch_id": "ep_uds_1" }
                })],
                Some("task.submit") => vec![
                    json!({
                        "jsonrpc": "2.0", "id": call["id"],
                        "result": { "task_id": "tsk_uds_1" }
                    }),
                    json!({
                        "jsonrpc": "2.0", "method": "task/event",
                        "params": { "type": "task.delta", "task_id": "tsk_uds_1", "seq": 1, "kind": "text", "delta": "from-uds" }
                    }),
                    json!({
                        "jsonrpc": "2.0", "method": "task/event",
                        "params": { "type": "task.completed", "task_id": "tsk_uds_1", "seq": 2, "status": "completed", "output_ctx_id": "srv_uds_1" }
                    }),
                ],
                _ => vec![json!({ "jsonrpc": "2.0", "id": call["id"], "result": { "ok": true } })],
            };
            for f in frames {
                let mut raw = f.to_string();
                raw.push('\n');
                write_half.write_all(raw.as_bytes()).await.unwrap();
            }
        }
    });

    let url = format!("unix://{}", sock_path.display());
    let provider = HttpProvider::new(Protocol::Oasp, &url, None, "qwen4").unwrap();
    let events: Vec<_> = provider
        .stream(ask(None, &[(USER, "hello uds")]))
        .collect()
        .await;
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Ok(Event::TextDelta(t)) if t == "from-uds")),
        "{events:?}"
    );
    assert_eq!(
        provider.oasp().unwrap().engine_epoch_id().as_deref(),
        Some("ep_uds_1")
    );
    drop(provider);
    let _ = server.await;
}

#[tokio::test]
async fn engine_epoch_change_invalidates_held_contexts_and_groups_and_dedup_work() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Calls::default();
    let seen = calls.clone();
    let conn_count = Arc::new(AtomicU64::new(0));
    let conn_counter = conn_count.clone();

    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                break;
            };
            let conn_id = conn_counter.fetch_add(1, Ordering::Relaxed) as usize;
            let seen = seen.clone();
            tokio::spawn(async move {
                let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
                let mut submit_n = 0usize;
                while let Some(Ok(WsMessage::Text(frame))) = ws.next().await {
                    let call: Value = serde_json::from_str(&frame).unwrap();
                    seen.lock().unwrap().push((conn_id, call.clone()));
                    match call["method"].as_str() {
                        Some("oasp/hello") => {
                            let epoch = if conn_id == 0 { "ep_1" } else { "ep_2" };
                            ws.send(WsMessage::Text(
                                json!({
                                    "jsonrpc": "2.0", "id": call["id"],
                                    "result": { "protocol": OASP_PROTOCOL_VERSION, "engine_epoch_id": epoch }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await
                            .unwrap();
                        }
                        Some("task.submit") => {
                            submit_n += 1;
                            // On connection 0, submit 1 returns normal; submit 2 triggers dedup replay
                            // and then closes connection so next call reconnects with new epoch ep_2.
                            if conn_id == 0 && submit_n == 1 {
                                for f in [
                                    json!({"jsonrpc":"2.0","id":call["id"],"result":{"task_id":"t_ep1","deduplicated":true}}),
                                ] {
                                    ws.send(WsMessage::Text(f.to_string().into()))
                                        .await
                                        .unwrap();
                                }
                            } else {
                                for f in [
                                    json!({"jsonrpc":"2.0","id":call["id"],"result":{"task_id":"t_ep2"}}),
                                    json!({"jsonrpc":"2.0","method":"task/event","params":{"type":"task.delta","task_id":"t_ep2","seq":1,"kind":"text","delta":"fresh-after-epoch"}}),
                                    json!({"jsonrpc":"2.0","method":"task/event","params":{"type":"task.completed","task_id":"t_ep2","seq":2,"status":"completed","output_ctx_id":"srv_ep2"}}),
                                ] {
                                    ws.send(WsMessage::Text(f.to_string().into()))
                                        .await
                                        .unwrap();
                                }
                            }
                        }
                        Some("task.attach") => {
                            let tid = call["params"]["task_id"].as_str().unwrap().to_string();
                            for f in [
                                json!({"jsonrpc":"2.0","method":"task/event","params":{"type":"task.delta","task_id":tid,"seq":1,"kind":"text","delta":"dedup-replayed"}}),
                                json!({"jsonrpc":"2.0","method":"task/event","params":{"type":"task.completed","task_id":tid,"seq":2,"status":"completed","output_ctx_id":"srv_ep1"}}),
                                json!({"jsonrpc":"2.0","id":call["id"],"result":{"task_id":tid,"state":"completed","replayed":2}}),
                            ] {
                                ws.send(WsMessage::Text(f.to_string().into()))
                                    .await
                                    .unwrap();
                            }
                        }
                        Some("group.create") => {
                            ws.send(WsMessage::Text(
                                json!({
                                    "jsonrpc":"2.0","id":call["id"],
                                    "result":{"group_id":"grp_1","policy":call["params"]["policy"],"sealed":false,"state":"open"}
                                })
                                .to_string()
                                .into(),
                            ))
                            .await
                            .unwrap();
                        }
                        Some("group.seal") => {
                            ws.send(WsMessage::Text(
                                json!({"jsonrpc":"2.0","id":call["id"],"result":{"group_id":"grp_1","sealed":true,"total_members":0,"state":"sealed"}})
                                    .to_string()
                                    .into(),
                            ))
                            .await
                            .unwrap();
                        }
                        Some("group.status") => {
                            ws.send(WsMessage::Text(
                                json!({"jsonrpc":"2.0","id":call["id"],"result":{"group_id":"grp_1","policy":"race","state":"active","sealed":true,"satisfied":false,"total":0,"active":0,"completed":0,"failed":0,"cancelled":0}})
                                    .to_string()
                                    .into(),
                            ))
                            .await
                            .unwrap();
                        }
                        Some("group.cancel") => {
                            ws.send(WsMessage::Text(
                                json!({"jsonrpc":"2.0","id":call["id"],"result":{"group_id":"grp_1","state":"cancelled","cancelled_task_ids":[]}})
                                    .to_string()
                                    .into(),
                            ))
                            .await
                            .unwrap();
                            // Drop connection 0 after group.cancel to simulate engine restart -> ep_2.
                            return;
                        }
                        _ => {}
                    }
                }
            });
        }
    });

    let provider =
        HttpProvider::new(Protocol::Oasp, &format!("http://{addr}"), None, "qwen4").unwrap();
    let oasp = provider.oasp().unwrap();
    let control = provider.control().unwrap();
    let ctx = control.create_context(None).await.unwrap();

    // 1. Deduplicated task.submit triggers task.attach(tid, 0) replay + sends idempotency_key.
    let evs1: Vec<_> = provider
        .stream(ask(Some(&ctx), &[(USER, "first")]))
        .collect()
        .await;
    assert!(
        evs1.iter()
            .any(|e| matches!(e, Ok(Event::TextDelta(t)) if t == "dedup-replayed")),
        "{evs1:?}"
    );
    assert_eq!(oasp.engine_epoch_id().as_deref(), Some("ep_1"));

    // 2. Group lifecycle (Race / All / Quorum) via oasp-sdk.
    let grp = oasp
        .create_group(GroupCreateParams::new(GroupPolicy::Race))
        .await
        .unwrap();
    assert_eq!(grp.group_id, "grp_1");
    assert!(oasp.seal_group("grp_1").await.unwrap().sealed);
    assert_eq!(
        oasp.group_status("grp_1").await.unwrap().policy,
        GroupPolicy::Race
    );
    let _ = oasp.cancel_group("grp_1", Some("done")).await.unwrap();
    // Give the server closure a tick to mark connection closed.
    tokio::time::sleep(Duration::from_millis(20)).await;

    // 3. Reconnect hits engine_epoch_id = "ep_2": cached ctx from ep_1 MUST be invalidated
    //    so Turn 2 sends a fresh full request without stale ctx_id = "srv_ep1"!
    let evs2: Vec<_> = provider
        .stream(ask(
            Some(&ctx),
            &[
                (USER, "first"),
                (ASSISTANT, "dedup-replayed"),
                (USER, "second"),
            ],
        ))
        .collect()
        .await;
    assert!(
        evs2.iter()
            .any(|e| matches!(e, Ok(Event::TextDelta(t)) if t == "fresh-after-epoch")),
        "{evs2:?}"
    );
    assert_eq!(oasp.engine_epoch_id().as_deref(), Some("ep_2"));

    let submits = called(&calls, "task.submit");
    assert_eq!(submits.len(), 2);
    assert!(submits[0].1.get("idempotency_key").is_some());
    assert!(
        submits[1].1.get("ctx_id").is_none(),
        "epoch change must clear stale held server ctx_id before submit: {}",
        submits[1].1
    );
}

#[tokio::test]
async fn overloaded_shed_propagates_structured_retry_after_ms() {
    let (provider, _calls) = serve(|_, call| match call["method"].as_str() {
        Some("task.submit") => vec![Do::Send(json!({
            "jsonrpc": "2.0",
            "id": call["id"],
            "error": {
                "code": OASP_CODE_OVERLOADED_SHED,
                "message": "shed under memory pressure",
                "data": { "retry_after_ms": 2500 }
            }
        }))],
        _ => vec![result(call, json!({"ok": true}))],
    })
    .await;
    let oasp = provider.oasp().unwrap();
    let (tx, _rx) = mpsc::channel(8);
    let (err, retry_after) = oasp
        .attempt(&ask(None, &[(USER, "hi")]), &tx)
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Http { status: 429, .. }), "{err:?}");
    assert_eq!(retry_after, Some(Duration::from_millis(2500)));
}

#[test]
fn idempotency_keys_include_process_unique_prefix_and_increment() {
    let k1 = next_idempotency_key();
    let k2 = next_idempotency_key();
    assert_ne!(k1, k2);
    let pid_prefix = format!("octos-{}-", std::process::id());
    assert!(
        k1.starts_with(&pid_prefix),
        "expected PID-scoped prefix {pid_prefix}, got {k1}"
    );
    let parts1: Vec<&str> = k1.split('-').collect();
    let parts2: Vec<&str> = k2.split('-').collect();
    // Format: octos-<pid>-<boot_hex>-<rand16>-<seq> (never bare octos-1).
    assert_eq!(parts1.len(), 5, "{k1}");
    assert_eq!(parts1[..4], parts2[..4]);
    let seq1: u64 = parts1[4].parse().unwrap();
    let seq2: u64 = parts2[4].parse().unwrap();
    assert!(
        seq2 > seq1,
        "expected strictly increasing seq: {k1} -> {k2}"
    );
}

#[tokio::test]
async fn fallback_to_oasp_backup_keeps_stateful_ctx_id_and_omits_instructions() {
    struct FailingPrimary;
    impl LlmProvider for FailingPrimary {
        fn stream(
            &self,
            _request: Request,
        ) -> futures::stream::BoxStream<'static, Result<Event, Error>> {
            Box::pin(futures::stream::iter(vec![Err(Error::Http {
                status: 503,
                message: "primary unavailable".into(),
            })]))
        }
    }

    let (backup, calls) = serve(answering()).await;
    let fp = crate::FallbackProvider::new(
        crate::NamedProvider::new("http/primary", Arc::new(FailingPrimary)),
        vec![crate::NamedProvider::new("oasp/backup", Arc::new(backup))],
    );
    let control = fp.control().expect("OASP backup exposes SessionControl");
    let ctx = control.create_context(None).await.unwrap();

    let first: Vec<_> = fp.stream(ask(Some(&ctx), &[(USER, "one")])).collect().await;
    assert!(first.iter().any(|e| matches!(e, Ok(Event::Done { .. }))));
    let turns = [(USER, "one"), (ASSISTANT, "ok"), (USER, "two")];
    let second: Vec<_> = fp.stream(ask(Some(&ctx), &turns)).collect().await;
    assert!(second.iter().any(|e| matches!(e, Ok(Event::Done { .. }))));
    control.drop_context(&ctx).await.unwrap();

    let submits = called(&calls, "task.submit");
    assert_eq!(submits.len(), 2);
    assert!(submits[0].1.get("ctx_id").is_none());
    assert_eq!(submits[0].1["instructions"], "sys");
    assert_eq!(submits[0].1["cache"], json!({"read": true, "write": true}));
    assert_eq!(submits[1].1["ctx_id"], "srv1");
    assert!(submits[1].1.get("instructions").is_none());
    assert_eq!(submits[1].1["cache"], json!({"read": true, "write": true}));
    assert_eq!(submits[1].1["delta"].as_array().unwrap().len(), 1);
    let drops = called(&calls, "ctx.drop");
    let dropped: Vec<&str> = drops
        .iter()
        .filter_map(|(_, p)| p["ctx_id"].as_str())
        .collect();
    assert_eq!(dropped, vec!["srv2", "srv1"]);
}

#[tokio::test]
async fn system_root_warmup_reuses_root_protects_from_child_drop_and_evicts_on_32010() {
    let fork_count = Arc::new(AtomicU64::new(0));
    let submit_count = Arc::new(AtomicU64::new(0));
    let expire_root_1 = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let fc = fork_count.clone();
    let sc = submit_count.clone();
    let expire = expire_root_1.clone();

    let (provider, calls) = serve(move |_, call| match call["method"].as_str() {
        Some("ctx.fork") => {
            let n = fc.fetch_add(1, Ordering::Relaxed) + 1;
            vec![result(call, json!({"ctx_id": format!("root_{n}")}))]
        }
        Some("task.submit") => {
            if expire.load(Ordering::SeqCst) && call["params"]["ctx_id"].as_str() == Some("root_1")
            {
                return vec![Do::Send(json!({
                    "jsonrpc": "2.0",
                    "id": call["id"],
                    "error": {"code": OASP_CODE_CONTEXT_NOT_FOUND, "message": "context expired"}
                }))];
            }
            let n = sc.fetch_add(1, Ordering::Relaxed) + 1;
            let task = format!("t{n}");
            vec![
                result(call, json!({"task_id": task})),
                text(&task, 1, "ok"),
                completed(&task, 2, &format!("srv{n}")),
            ]
        }
        _ => vec![result(call, json!({"ok": true}))],
    })
    .await;

    let control = provider.control().unwrap();
    let tool = ToolSpec {
        name: "read_file".into(),
        description: "Read file".into(),
        parameters: json!({"type": "object"}),
    };
    let tools = vec![tool];

    // 1. Subagent 1 warms system root via ctx.fork(instructions, tools, warm="eager").
    let child1 = control
        .create_context_with_system_root("subagent-sys", &tools)
        .await
        .unwrap()
        .expect("OASP supports system-root warmup");
    let mut req1 = ask(Some(&child1), &[(USER, "task one")]);
    req1.system = "subagent-sys".into();
    req1.tools = tools.clone();
    let ev1: Vec<_> = provider.stream(req1).collect().await;
    assert!(ev1.iter().any(|e| matches!(e, Ok(Event::Done { .. }))));

    // Dropping child1 drops ONLY child1's srv1 and NEVER root_1.
    control.drop_context(&child1).await.unwrap();

    // 2. Subagent 2 with identical (system, tools) reuses cached root_1 with ZERO extra ctx.fork.
    let child2 = control
        .create_context_with_system_root("subagent-sys", &tools)
        .await
        .unwrap()
        .expect("cached root_1 reused");
    let mut req2 = ask(Some(&child2), &[(USER, "task two")]);
    req2.system = "subagent-sys".into();
    req2.tools = tools.clone();
    let ev2: Vec<_> = provider.stream(req2).collect().await;
    assert!(ev2.iter().any(|e| matches!(e, Ok(Event::Done { .. }))));
    control.drop_context(&child2).await.unwrap();

    // 3. Server evicts root_1 (-32010): Subagent 3 retries whole with instructions and
    //    removes stale root_1 from cache so Subagent 4 warms fresh root_2.
    let child3 = control
        .create_context_with_system_root("subagent-sys", &tools)
        .await
        .unwrap()
        .unwrap();
    expire_root_1.store(true, Ordering::SeqCst);
    let mut req3 = ask(Some(&child3), &[(USER, "task three")]);
    req3.system = "subagent-sys".into();
    req3.tools = tools.clone();
    let ev3: Vec<_> = provider.stream(req3).collect().await;
    assert!(ev3.iter().any(|e| matches!(e, Ok(Event::Done { .. }))));
    control.drop_context(&child3).await.unwrap();

    let child4 = control
        .create_context_with_system_root("subagent-sys", &tools)
        .await
        .unwrap()
        .unwrap();
    let mut req4 = ask(Some(&child4), &[(USER, "task four")]);
    req4.system = "subagent-sys".into();
    req4.tools = tools.clone();
    let ev4: Vec<_> = provider.stream(req4).collect().await;
    assert!(ev4.iter().any(|e| matches!(e, Ok(Event::Done { .. }))));
    control.drop_context(&child4).await.unwrap();

    let forks = called(&calls, "ctx.fork");
    assert_eq!(
        forks.len(),
        2,
        "expected exactly 2 ctx.fork calls (initial + after -32010 eviction), got {forks:?}"
    );
    assert_eq!(forks[0].1["model"], "qwen4");
    assert_eq!(forks[0].1["instructions"], "subagent-sys");
    assert_eq!(forks[0].1["warm"], "eager");
    assert_eq!(forks[0].1["tools"].as_array().unwrap().len(), 1);
    assert_eq!(forks[0].1["tools"][0]["name"], "read_file");

    let submits = called(&calls, "task.submit");
    assert_eq!(submits.len(), 5);
    // Subagent 1: uses root_1, omits instructions.
    assert_eq!(submits[0].1["ctx_id"], "root_1");
    assert!(submits[0].1.get("instructions").is_none());
    // Subagent 2: reuses root_1, omits instructions.
    assert_eq!(submits[1].1["ctx_id"], "root_1");
    assert!(submits[1].1.get("instructions").is_none());
    // Subagent 3: tries root_1 (-32010), then retries whole with instructions.
    assert_eq!(submits[2].1["ctx_id"], "root_1");
    assert!(submits[2].1.get("instructions").is_none());
    assert!(submits[3].1.get("ctx_id").is_none());
    assert_eq!(submits[3].1["instructions"], "subagent-sys");
    // Subagent 4: uses newly warmed root_2 without instructions.
    assert_eq!(submits[4].1["ctx_id"], "root_2");
    assert!(submits[4].1.get("instructions").is_none());

    let drops: Vec<String> = called(&calls, "ctx.drop")
        .into_iter()
        .filter_map(|(_, p)| p["ctx_id"].as_str().map(str::to_string))
        .collect();
    assert!(!drops.iter().any(|id| id == "root_1" || id == "root_2"));
    assert_eq!(drops, vec!["srv1", "srv2", "srv3", "srv4"]);
}

#[tokio::test]
async fn cross_process_snapshot_and_seed_resume_on_same_epoch_and_invalidate_on_restart() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Calls::default();
    let seen = calls.clone();
    let epoch_state = Arc::new(Mutex::new("ep_1".to_string()));
    let epoch_srv = epoch_state.clone();
    let submits = Arc::new(AtomicU64::new(0));
    let submits_srv = submits.clone();
    let conn_count = Arc::new(AtomicU64::new(0));

    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                break;
            };
            let conn_id = conn_count.fetch_add(1, Ordering::Relaxed) as usize;
            let seen = seen.clone();
            let epoch_srv = epoch_srv.clone();
            let submits_srv = submits_srv.clone();
            tokio::spawn(async move {
                let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
                while let Some(Ok(WsMessage::Text(frame))) = ws.next().await {
                    let call: Value = serde_json::from_str(&frame).unwrap();
                    seen.lock().unwrap().push((conn_id, call.clone()));
                    let replies = match call["method"].as_str() {
                        Some("oasp/hello") => {
                            let ep = epoch_srv.lock().unwrap().clone();
                            vec![result(
                                &call,
                                json!({ "protocol": OASP_PROTOCOL_VERSION, "engine_epoch_id": ep }),
                            )]
                        }
                        Some("task.submit") => {
                            let n = submits_srv.fetch_add(1, Ordering::Relaxed) + 1;
                            let task = format!("t{n}");
                            vec![
                                result(&call, json!({"task_id": task})),
                                text(&task, 1, "ok"),
                                completed(&task, 2, &format!("srv{n}")),
                            ]
                        }
                        _ => vec![result(&call, json!({"ok": true}))],
                    };
                    for r in replies {
                        if let Do::Send(val) = r {
                            ws.send(WsMessage::Text(val.to_string().into()))
                                .await
                                .unwrap();
                        }
                    }
                }
            });
        }
    });

    let base = format!("http://{addr}");

    // Process 1: completes Turn 1 and snapshots (srv1, ep_1, 2).
    let p1 = HttpProvider::new(Protocol::Oasp, &base, None, "qwen4").unwrap();
    let c1 = p1.control().unwrap();
    let ctx1 = c1.create_context(None).await.unwrap();
    let ev1: Vec<_> = p1
        .stream(ask(Some(&ctx1), &[(USER, "hello")]))
        .collect()
        .await;
    assert!(ev1.iter().any(|e| matches!(e, Ok(Event::Done { .. }))));
    let snap1 = c1
        .snapshot_context(&ctx1)
        .expect("OASP context snapshot available after Turn 1");
    let sys_digest = crate::system_tools_digest("sys", &[]);
    assert_eq!(
        snap1,
        ContextSnapshot {
            server_ctx_id: "srv1".into(),
            engine_epoch_id: "ep_1".into(),
            known_messages: 2,
            system_tools_sha256: sys_digest.clone(),
        }
    );
    drop(p1);

    // Process 2 (same epoch ep_1): seeds context from snap1 -> Turn 2 sends ctx_id="srv1",
    // omits instructions, and sends ONLY the 1 new message!
    let p2 = HttpProvider::new(Protocol::Oasp, &base, None, "qwen4").unwrap();
    let c2 = p2.control().unwrap();
    let ctx2 = c2.create_context(None).await.unwrap();
    let prior = vec![
        Message::text(Role::User, "hello"),
        Message::text(Role::Assistant, "ok"),
    ];
    c2.seed_context(
        &ctx2,
        snap1.clone(),
        "sys".into(),
        Vec::new(),
        prior.clone(),
    );
    let ev2: Vec<_> = p2
        .stream(ask(
            Some(&ctx2),
            &[(USER, "hello"), (ASSISTANT, "ok"), (USER, "follow-up")],
        ))
        .collect()
        .await;
    assert!(ev2.iter().any(|e| matches!(e, Ok(Event::Done { .. }))));
    let snap2 = c2.snapshot_context(&ctx2).unwrap();
    assert_eq!(
        snap2,
        ContextSnapshot {
            server_ctx_id: "srv2".into(),
            engine_epoch_id: "ep_1".into(),
            known_messages: 4,
            system_tools_sha256: sys_digest,
        }
    );
    drop(p2);

    // Process 2b (same epoch ep_1, changed system prompt or tools): seed MUST be
    // rejected so Turn 2b sends full instructions + history instead of reusing stale KV!
    let p2b = HttpProvider::new(Protocol::Oasp, &base, None, "qwen4").unwrap();
    let c2b = p2b.control().unwrap();
    let ctx2b = c2b.create_context(None).await.unwrap();
    c2b.seed_context(
        &ctx2b,
        snap1.clone(),
        "sys-updated".into(),
        Vec::new(),
        prior.clone(),
    );
    let mut req2b = ask(
        Some(&ctx2b),
        &[
            (USER, "hello"),
            (ASSISTANT, "ok"),
            (USER, "after-prompt-edit"),
        ],
    );
    req2b.system = "sys-updated".into();
    let ev2b: Vec<_> = p2b.stream(req2b).collect().await;
    assert!(ev2b.iter().any(|e| matches!(e, Ok(Event::Done { .. }))));
    drop(p2b);

    let p2c = HttpProvider::new(Protocol::Oasp, &base, None, "qwen4").unwrap();
    let c2c = p2c.control().unwrap();
    let ctx2c = c2c.create_context(None).await.unwrap();
    let added_tool = vec![ToolSpec {
        name: "mcp__new".into(),
        description: "Added MCP tool".into(),
        parameters: json!({"type": "object"}),
    }];
    c2c.seed_context(&ctx2c, snap1, "sys".into(), added_tool.clone(), prior);
    let mut req2c = ask(
        Some(&ctx2c),
        &[(USER, "hello"), (ASSISTANT, "ok"), (USER, "after-mcp-add")],
    );
    req2c.tools = added_tool;
    let ev2c: Vec<_> = p2c.stream(req2c).collect().await;
    assert!(ev2c.iter().any(|e| matches!(e, Ok(Event::Done { .. }))));
    drop(p2c);

    // Process 3 (server restarted -> ep_2 != ep_1): seeded srv2 MUST be invalidated on connect
    // so Turn 3 sends full history + instructions with NO stale ctx_id!
    *epoch_state.lock().unwrap() = "ep_2".into();
    let p3 = HttpProvider::new(Protocol::Oasp, &base, None, "qwen4").unwrap();
    let c3 = p3.control().unwrap();
    let ctx3 = c3.create_context(None).await.unwrap();
    let prior2 = vec![
        Message::text(Role::User, "hello"),
        Message::text(Role::Assistant, "ok"),
        Message::text(Role::User, "follow-up"),
        Message::text(Role::Assistant, "ok"),
    ];
    c3.seed_context(&ctx3, snap2, "sys".into(), Vec::new(), prior2);
    let ev3: Vec<_> = p3
        .stream(ask(
            Some(&ctx3),
            &[
                (USER, "hello"),
                (ASSISTANT, "ok"),
                (USER, "follow-up"),
                (ASSISTANT, "ok"),
                (USER, "after-restart"),
            ],
        ))
        .collect()
        .await;
    assert!(ev3.iter().any(|e| matches!(e, Ok(Event::Done { .. }))));
    drop(p3);

    let all_submits = called(&calls, "task.submit");
    assert_eq!(all_submits.len(), 5);
    // Turn 1: fresh whole request.
    assert!(all_submits[0].1.get("ctx_id").is_none());
    assert_eq!(all_submits[0].1["instructions"], "sys");
    // Turn 2 (Process 2, same epoch + matching system/tools): continued srv1, 1-message delta.
    assert_eq!(all_submits[1].1["ctx_id"], "srv1");
    assert!(all_submits[1].1.get("instructions").is_none());
    assert_eq!(all_submits[1].1["delta"].as_array().unwrap().len(), 1);
    // Turn 2b (system prompt changed): seed rejected -> full instructions + 3 messages.
    assert!(all_submits[2].1.get("ctx_id").is_none());
    assert_eq!(all_submits[2].1["instructions"], "sys-updated");
    assert_eq!(all_submits[2].1["delta"].as_array().unwrap().len(), 3);
    // Turn 2c (tools changed): seed rejected -> full instructions + 3 messages.
    assert!(all_submits[3].1.get("ctx_id").is_none());
    assert_eq!(all_submits[3].1["instructions"], "sys");
    assert_eq!(all_submits[3].1["delta"].as_array().unwrap().len(), 3);
    // Turn 3 (Process 3, restarted epoch ep_2): invalidated srv2, whole history + instructions.
    assert!(all_submits[4].1.get("ctx_id").is_none());
    assert_eq!(all_submits[4].1["instructions"], "sys");
    assert_eq!(all_submits[4].1["delta"].as_array().unwrap().len(), 5);
}

#[tokio::test]
async fn http_provider_with_oasp_shared_ctx_seeds_turn_one_without_env() {
    let (provider, calls) = serve(answering()).await;
    let provider = provider.with_oasp_shared_ctx("cli-root-ctx");
    let control = provider.control().unwrap();
    let ctx = control.create_context(None).await.unwrap();
    let ev: Vec<_> = provider
        .stream(ask(Some(&ctx), &[(USER, "hi")]))
        .collect()
        .await;
    assert!(ev.iter().any(|e| matches!(e, Ok(Event::Done { .. }))));
    let submits = called(&calls, "task.submit");
    assert_eq!(submits.len(), 1);
    assert_eq!(submits[0].1["ctx_id"], "cli-root-ctx");
    assert!(submits[0].1.get("instructions").is_none());
}

#[tokio::test]
async fn rpc_502_on_continued_context_clears_held_and_retries_whole() {
    let answer = answering();
    let (provider, calls) = serve(move |connection, call| {
        if call["method"] == "task.submit" && call["params"].get("ctx_id").is_some() {
            return vec![Do::Send(json!({
                "jsonrpc": "2.0",
                "id": call["id"],
                "error": {"code": -32000, "message": "upstream context rejected"}
            }))];
        }
        answer(connection, call)
    })
    .await;

    let control = provider.control().unwrap();
    let ctx = control.create_context(None).await.unwrap();

    // Turn 1 establishes srv1.
    let mut r1 = ask(Some(&ctx), &[(USER, "one")]);
    r1.system = "sys".into();
    let ev1: Vec<_> = provider.stream(r1).collect().await;
    assert!(ev1.iter().any(|e| matches!(e, Ok(Event::Done { .. }))));

    // Turn 2 sends ctx_id="srv1", server rejects with -32000 (mapped to 502)
    // before forwarding output -> must clear held continuation and retry whole!
    let mut r2 = ask(
        Some(&ctx),
        &[(USER, "one"), (ASSISTANT, "ok"), (USER, "two")],
    );
    r2.system = "sys".into();
    let ev2: Vec<_> = provider.stream(r2).collect().await;
    assert!(
        ev2.iter().any(|e| matches!(e, Ok(Event::Done { .. }))),
        "expected whole-request recovery after -32000 on continued ctx_id, got {ev2:?}"
    );

    let submits = called(&calls, "task.submit");
    assert_eq!(submits.len(), 3);
    assert!(submits[0].1.get("ctx_id").is_none());
    assert_eq!(submits[1].1["ctx_id"], "srv1");
    assert!(
        submits[2].1.get("ctx_id").is_none(),
        "retry after -32000 must drop stale ctx_id and send full instructions/history"
    );
    assert_eq!(submits[2].1["instructions"], "sys");
    assert_eq!(submits[2].1["delta"].as_array().unwrap().len(), 3);
}

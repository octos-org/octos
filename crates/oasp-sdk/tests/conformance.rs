//! End-to-end transport & Phase-1 conformance tests for `oasp-sdk` over both
//! WebSocket (`ws://`) and Unix Domain Socket (`unix://`) transports.

use futures::{SinkExt, StreamExt};
use oasp_sdk::{
    CtxForkParams, CtxHintParams, CtxHintState, CtxPinParams, GroupCreateParams, GroupPolicy,
    HelloParams, KvTier, OASP_PROTOCOL_VERSION, OaspClient, OaspEndpoint, OaspErrorCode, PinSpec,
    ReasoningEffort, Schedule, TaskReprioritizeParams, TaskSubmitParams, WarmMode, WorkloadClass,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio_tungstenite::tungstenite::Message as WsMessage;

/// Minimal in-process OASP/1.0-draft mock engine handling both WS and UDS frames
/// so we can test every client RPC, error code, multiplexed stream, and broadcast.
#[derive(Default)]
struct MockServerState {
    next_id: u64,
    idempotency: HashMap<String, Value>,
    contexts: HashMap<String, Value>,
    groups_sealed: HashMap<String, bool>,
}

impl MockServerState {
    fn alloc(&mut self, prefix: &str) -> String {
        self.next_id += 1;
        format!("{prefix}_{}", self.next_id)
    }

    fn handle_frame(&mut self, raw: &str) -> Vec<String> {
        let frame: Value = serde_json::from_str(raw).expect("valid JSON");
        let id = frame.get("id").cloned();
        let method = frame["method"].as_str().unwrap_or("");
        let params = frame.get("params").cloned().unwrap_or_else(|| json!({}));

        let ok = |res: Value| -> String {
            json!({"jsonrpc":"2.0","id":id.clone().unwrap_or(Value::Null),"result":res}).to_string()
        };
        let err = |code: i32, msg: &str, data: Option<Value>| -> String {
            let mut e = json!({"code":code,"message":msg});
            if let Some(d) = data {
                e["data"] = d;
            }
            json!({"jsonrpc":"2.0","id":id.clone().unwrap_or(Value::Null),"error":e}).to_string()
        };

        match method {
            "oasp/hello" => vec![ok(json!({
                "protocol": OASP_PROTOCOL_VERSION,
                "engine_epoch_id": "ep_mock_1",
                "principal_id": "tenant:test",
                "server": {"name": "mock-oasp", "version": "0.1.0"},
                "accepted_profiles": ["oasp.core.v1", "oasp.sched.v1", "oasp.group.v1"],
                "limits": {
                    "replay_capacity_events": 128,
                    "replay_ttl_ms": 300000,
                    "idempotency_ttl_ms": 900000,
                    "max_class": "interactive",
                    "max_priority": 255
                },
                "models": [{
                    "id": "mock-deepseek-v41",
                    "modality": "llm",
                    "context_window": 262144,
                    "kv_tiers": ["l1", "l1.5", "l2"],
                    "preemption_modes": ["pause_in_slot"]
                }]
            }))],
            "engine/state.get" => vec![ok(json!({
                "ts_ms": 1700000000000u64,
                "engine_epoch_id": "ep_mock_1",
                "replicas": [{
                    "id": "mock-0",
                    "models": ["mock-deepseek-v41"],
                    "active_slots": 1,
                    "max_slots": 8,
                    "prefill_queue_tokens": 0,
                    "overload": false
                }]
            }))],
            "ctx.fork" => {
                if let Some(k) = params.get("idempotency_key").and_then(Value::as_str)
                    && let Some(prev) = self.idempotency.get(&format!("ctx:{k}"))
                {
                    let mut out = prev.clone();
                    out["deduplicated"] = json!(true);
                    return vec![ok(out)];
                }
                let cid = self.alloc("ctx");
                let res = json!({
                    "ctx_id": cid,
                    "parent_ctx_id": params.get("parent_ctx_id").cloned().unwrap_or(Value::Null),
                    "owner_principal_id": "tenant:test",
                    "model": params.get("model").and_then(Value::as_str).unwrap_or("mock-deepseek-v41"),
                    "token_count": 512,
                    "cached_tokens": 0,
                    "tier": "l1",
                    "replica_id": "mock-0",
                    "pinned_until_ms": 1700000060000u64,
                    "deduplicated": false
                });
                self.contexts.insert(cid.clone(), res.clone());
                if let Some(k) = params.get("idempotency_key").and_then(Value::as_str) {
                    self.idempotency.insert(format!("ctx:{k}"), res.clone());
                }
                vec![ok(res)]
            }
            "ctx.inspect" => {
                let cid = params["ctx_id"].as_str().unwrap_or("");
                if cid == "ctx_forbidden" {
                    return vec![err(-32003, "permission denied", None)];
                }
                match self.contexts.get(cid) {
                    Some(c) => vec![ok(json!({
                        "ctx_id": cid,
                        "owner_principal_id": "tenant:test",
                        "model": c["model"],
                        "token_count": c["token_count"],
                        "tier": c["tier"],
                        "replica_id": "mock-0",
                        "children_count": 0,
                        "created_at_ms": 1700000000000u64
                    }))],
                    None => vec![err(-32010, "ctx not found", None)],
                }
            }
            "ctx.pin" => vec![ok(json!({
                "ok": true,
                "ctx_id": params["ctx_id"],
                "tier": "l1",
                "pinned_until_ms": 1700000120000u64
            }))],
            "ctx.unpin" => vec![ok(json!({"ok": true, "ctx_id": params["ctx_id"]}))],
            "ctx.hint" => {
                let cid = params["ctx_id"].as_str().unwrap_or("");
                let tier = match params["state"].as_str().unwrap_or("") {
                    "tool_wait" => "l1.5",
                    "cold" => "l2",
                    _ => "l1",
                };
                let mut frames = vec![
                    json!({
                        "jsonrpc": "2.0",
                        "method": "kv/residency",
                        "params": {
                            "ctx_id": cid,
                            "replica_id": "mock-0",
                            "prev_tier": "l1",
                            "tier": tier,
                            "token_count": 512,
                            "ts_ms": 1700000000100u64
                        }
                    })
                    .to_string(),
                ];
                if id.is_some() {
                    frames.push(ok(json!({"ok": true, "ctx_id": cid, "current_tier": tier})));
                }
                frames
            }
            "ctx.drop" => {
                let cid = params["ctx_id"].as_str().unwrap_or("").to_string();
                self.contexts.remove(&cid);
                vec![ok(json!({
                    "deleted": true,
                    "dropped_ids": [cid],
                    "freed_tokens_est": 512
                }))]
            }
            "group.create" => {
                let gid = self.alloc("grp");
                self.groups_sealed.insert(gid.clone(), false);
                vec![ok(json!({
                    "group_id": gid,
                    "policy": params["policy"],
                    "expected_members": params.get("expected_members").cloned().unwrap_or(Value::Null),
                    "sealed": false,
                    "state": "open",
                    "shared_ctx_id": params.get("shared_ctx_id").cloned().unwrap_or(Value::Null),
                    "straggler_boost": true,
                    "deduplicated": false
                }))]
            }
            "group.seal" => {
                let gid = params["group_id"].as_str().unwrap_or("").to_string();
                self.groups_sealed.insert(gid.clone(), true);
                vec![
                    ok(
                        json!({"group_id": gid, "sealed": true, "total_members": 1, "state": "satisfied"}),
                    ),
                    json!({
                        "jsonrpc": "2.0",
                        "method": "group/event",
                        "params": {
                            "type": "group.satisfied",
                            "group_id": gid,
                            "policy": "all",
                            "winner_task_ids": ["tsk_1"],
                            "cancelled_task_ids": [],
                            "ts_ms": 1700000000200u64
                        }
                    })
                    .to_string(),
                ]
            }
            "group.status" => vec![ok(json!({
                "group_id": params["group_id"],
                "policy": "all",
                "state": "satisfied",
                "sealed": true,
                "satisfied": true,
                "total": 1,
                "active": 0,
                "completed": 1,
                "failed": 0,
                "cancelled": 0,
                "winner_task_ids": ["tsk_1"]
            }))],
            "group.cancel" => vec![ok(json!({
                "group_id": params["group_id"],
                "state": "cancelled",
                "cancelled_task_ids": []
            }))],
            "task.submit" => {
                if let Some(gid) = params.get("group_id").and_then(Value::as_str)
                    && self.groups_sealed.get(gid).copied().unwrap_or(false)
                {
                    return vec![err(-32014, "group is closed", None)];
                }
                if params
                    .pointer("/schedule/ttft_deadline_ms")
                    .and_then(Value::as_u64)
                    == Some(1)
                {
                    return vec![err(-32020, "deadline_unachievable", None)];
                }
                let tid = self.alloc("tsk");
                let out_ctx = self.alloc("ctx");
                let prompt = params["delta"].to_string();
                vec![
                    ok(json!({
                        "task_id": tid,
                        "replica_id": "mock-0",
                        "state": "queued",
                        "deduplicated": false,
                        "effective_schedule": {
                            "class": "agent",
                            "priority": 140,
                            "preemptible": false,
                            "clamped": false
                        }
                    })),
                    json!({"jsonrpc":"2.0","method":"task/event","params":{"type":"task.queued","task_id":tid,"seq":1,"ts_ms":1}}).to_string(),
                    json!({"jsonrpc":"2.0","method":"task/event","params":{"type":"task.delta","task_id":tid,"kind":"reasoning","delta":"thinking","seq":2,"ts_ms":2}}).to_string(),
                    json!({"jsonrpc":"2.0","method":"task/event","params":{"type":"task.delta","task_id":tid,"kind":"text","delta":"OASP_OK","seq":3,"ts_ms":3}}).to_string(),
                    json!({"jsonrpc":"2.0","method":"task/event","params":{
                        "type":"task.completed","task_id":tid,"seq":4,"ts_ms":4,
                        "status":"completed","output_ctx_id":out_ctx,
                        "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":format!("OASP_OK:{prompt}")}]}],
                        "usage":{"input_tokens":50,"output_tokens":10,"total_tokens":60,"input_tokens_details":{"cached_tokens":40,"cache_write_tokens":0},"output_tokens_details":{"reasoning_tokens":3},"kv_tier":"l1"},
                        "timing":{"ttft_ms":15,"total_ms":45,"decode_ms":30,"tok_per_s":200.0}
                    }}).to_string(),
                ]
            }
            "task.attach" => {
                let after_seq = params["after_seq"].as_u64().unwrap_or(0);
                if after_seq == 0 {
                    return vec![err(
                        -32013,
                        "replay cursor expired",
                        Some(json!({"earliest_seq": 3, "latest_seq": 4})),
                    )];
                }
                let tid = params["task_id"].as_str().unwrap_or("tsk_1");
                vec![
                    ok(json!({"task_id": tid, "state": "completed", "earliest_seq": 3, "latest_seq": 4, "replayed": 1})),
                    json!({"jsonrpc":"2.0","method":"task/event","params":{"type":"task.completed","task_id":tid,"seq":4,"ts_ms":4,"status":"completed","output":[]}}).to_string(),
                ]
            }
            "task.reprioritize" => vec![ok(json!({
                "task_id": params["task_id"],
                "priority": 200,
                "class": "interactive",
                "clamped": false,
                "updated": true
            }))],
            "task.cancel" => vec![ok(json!({"task_id": params["task_id"], "cancelled": true}))],
            other => vec![err(-32601, &format!("method not found: {other}"), None)],
        }
    }
}

#[test]
fn endpoint_url_normalization_handles_http_ws_and_unix() {
    let ws1 = OaspEndpoint::parse("http://127.0.0.1:8000", Some("k".into())).unwrap();
    assert_eq!(ws1.http_origin().as_deref(), Some("http://127.0.0.1:8000"));
    match &ws1 {
        OaspEndpoint::WebSocket { url, api_key, .. } => {
            assert_eq!(url, "ws://127.0.0.1:8000/v1/oasp/ws");
            assert_eq!(api_key.as_deref(), Some("k"));
        }
        #[cfg(unix)]
        _ => panic!("expected WebSocket"),
    }

    let ws2 = OaspEndpoint::parse("https://api.example.com/v1", None).unwrap();
    match &ws2 {
        OaspEndpoint::WebSocket { url, .. } => {
            assert_eq!(url, "wss://api.example.com/v1/oasp/ws");
        }
        #[cfg(unix)]
        _ => panic!("expected WebSocket"),
    }

    #[cfg(unix)]
    {
        let uds = OaspEndpoint::parse("unix:///tmp/oasp.sock", None).unwrap();
        assert!(matches!(uds, OaspEndpoint::UnixSocket { .. }));
        assert_eq!(uds.http_origin(), None);
    }
}

#[tokio::test]
async fn websocket_transport_full_phase1_conformance_and_multiplexing() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = Arc::new(Mutex::new(MockServerState::default()));
    let srv_state = Arc::clone(&state);

    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        while let Some(Ok(msg)) = ws.next().await {
            if let WsMessage::Text(txt) = msg {
                let responses = srv_state.lock().await.handle_frame(txt.as_str());
                for r in responses {
                    ws.send(WsMessage::Text(r.into())).await.unwrap();
                }
            }
        }
    });

    let ep = OaspEndpoint::parse(&format!("ws://{addr}/v1/oasp/ws"), Some("secret".into()))
        .unwrap()
        .with_principal("tenant:test", Some(255));
    let client = OaspClient::connect(ep, HelloParams::default())
        .await
        .unwrap();
    assert_eq!(client.hello().protocol, OASP_PROTOCOL_VERSION);
    assert_eq!(client.engine_epoch_id(), "ep_mock_1");

    // Telemetry
    let eng = client.engine_state().await.unwrap();
    assert_eq!(eng.replicas[0].max_slots, 8);

    // ctx.fork idempotency + inspect + pin + hint (with kv/residency broadcast) + unpin
    let mut kv_rx = client.subscribe_kv_residency();
    let f1 = client
        .ctx_fork(CtxForkParams {
            idempotency_key: Some("k1".into()),
            model: Some("mock-deepseek-v41".into()),
            warm: Some(WarmMode::Eager),
            pin: Some(PinSpec {
                tier: Some(KvTier::L1),
                ttl_ms: 60_000,
            }),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(!f1.deduplicated);
    let f2 = client
        .ctx_fork(CtxForkParams {
            idempotency_key: Some("k1".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(f2.deduplicated);
    assert_eq!(f1.ctx_id, f2.ctx_id);

    let ins = client.ctx_inspect(&f1.ctx_id).await.unwrap();
    assert_eq!(ins.token_count, 512);

    // ACL -32003
    let acl_err = client.ctx_inspect("ctx_forbidden").await.unwrap_err();
    assert!(acl_err.is_permission_denied());
    assert_eq!(acl_err.rpc_code(), Some(OaspErrorCode::PermissionDenied));

    let pin_res = client
        .ctx_pin(CtxPinParams {
            ctx_id: f1.ctx_id.clone(),
            tier: Some(KvTier::L1),
            ttl_ms: Some(120_000),
        })
        .await
        .unwrap();
    assert!(pin_res.ok);

    let hint_res = client
        .ctx_hint(CtxHintParams {
            ctx_id: f1.ctx_id.clone(),
            state: CtxHintState::ToolWait,
            eta_ms: Some(2500),
            target_tier: Some(KvTier::L15),
        })
        .await
        .unwrap();
    assert_eq!(hint_res.current_tier, Some(KvTier::L15));
    let kv_ev = kv_rx.recv().await.unwrap();
    assert_eq!(kv_ev.ctx_id, f1.ctx_id);
    assert_eq!(kv_ev.tier, KvTier::L15);

    // Group + concurrent multiplexed task.submit + seal + late submit -32014 + deadline -32020
    let mut grp_rx = client.subscribe_group_events();
    let grp = client
        .group_create(GroupCreateParams::new(GroupPolicy::All))
        .await
        .unwrap();

    let (mut h1, mut h2) = tokio::try_join!(
        client.task_submit(TaskSubmitParams {
            ctx_id: Some(f1.ctx_id.clone()),
            group_id: Some(grp.group_id.clone()),
            delta: Some(json!("hello-1")),
            generation: Some(oasp_sdk::GenerationParams {
                reasoning_effort: Some(ReasoningEffort::Low),
                ..Default::default()
            }),
            ..Default::default()
        }),
        client.task_submit(TaskSubmitParams {
            ctx_id: Some(f1.ctx_id.clone()),
            group_id: Some(grp.group_id.clone()),
            delta: Some(json!("hello-2")),
            ..Default::default()
        }),
    )
    .unwrap();

    let t1_done = h1.events.wait_terminal().await.unwrap();
    let t2_done = h2.events.wait_terminal().await.unwrap();
    assert!(t1_done.completed_text().starts_with("OASP_OK:"));
    assert!(t2_done.completed_text().starts_with("OASP_OK:"));
    assert_eq!(
        t1_done
            .usage
            .as_ref()
            .unwrap()
            .input_tokens_details
            .cached_tokens,
        40
    );

    // task.attach expired cursor (-32013) + valid replay handoff
    let exp = client
        .task_attach(h1.task_id(), 0)
        .await
        .err()
        .expect("expired");
    assert!(exp.is_replay_cursor_expired());
    assert_eq!(exp.replay_bounds(), Some((3, 4)));

    let mut attached = client.task_attach(h1.task_id(), 3).await.unwrap();
    assert_eq!(attached.attach.replayed, 1);
    let replayed_done = attached.events.wait_terminal().await.unwrap();
    assert_eq!(replayed_done.seq, 4);

    // task.reprioritize & task.cancel
    let reprio = client
        .task_reprioritize(TaskReprioritizeParams {
            task_id: h1.task_id().to_string(),
            class: Some(WorkloadClass::Interactive),
            priority: Some(200),
        })
        .await
        .unwrap();
    assert!(reprio.updated);
    assert!(
        client
            .task_cancel(h1.task_id(), Some("done"))
            .await
            .unwrap()
            .cancelled
    );

    // Seal group + verify broadcast + late submit -32014
    let sealed = client.group_seal(&grp.group_id).await.unwrap();
    assert!(sealed.sealed);
    let gev = grp_rx.recv().await.unwrap();
    assert_eq!(gev.event_type, "group.satisfied");
    assert!(client.group_status(&grp.group_id).await.unwrap().satisfied);

    let late = client
        .task_submit(TaskSubmitParams {
            group_id: Some(grp.group_id.clone()),
            delta: Some(json!("too-late")),
            ..Default::default()
        })
        .await
        .err()
        .expect("late submit must fail");
    assert!(late.is_group_closed());

    // Deadline fast-fail -32020
    let dl = client
        .task_submit(TaskSubmitParams {
            delta: Some(json!("urgent")),
            schedule: Some(Schedule {
                ttft_deadline_ms: Some(1),
                ..Default::default()
            }),
            ..Default::default()
        })
        .await
        .err()
        .expect("deadline must fail");
    assert!(dl.is_deadline_missed());

    assert!(client.ctx_unpin(&f1.ctx_id).await.unwrap().ok);
    let dropped = client.ctx_drop(&f1.ctx_id, true).await.unwrap();
    assert!(dropped.deleted);
    assert_eq!(dropped.dropped_ids, vec![f1.ctx_id]);

    client.close();
    server.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn unix_domain_socket_ndjson_round_trip() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("oasp.sock");
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    let state = Arc::new(Mutex::new(MockServerState::default()));
    let srv_state = Arc::clone(&state);

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (r, mut w) = stream.into_split();
        let mut lines = BufReader::new(r).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let responses = srv_state.lock().await.handle_frame(line.trim());
            for mut resp in responses {
                resp.push('\n');
                w.write_all(resp.as_bytes()).await.unwrap();
            }
        }
    });

    let ep = OaspEndpoint::parse(&format!("unix://{}", sock.display()), None).unwrap();
    let client = OaspClient::connect(ep, HelloParams::default())
        .await
        .unwrap();
    assert_eq!(client.hello().protocol, OASP_PROTOCOL_VERSION);

    let mut handle = client
        .task_submit(TaskSubmitParams {
            model: Some("mock-deepseek-v41".into()),
            delta: Some(json!("uds-ping")),
            ..Default::default()
        })
        .await
        .unwrap();
    let done = handle.events.wait_terminal().await.unwrap();
    assert!(done.completed_text().contains("OASP_OK"));

    client.close();
    server.abort();
}

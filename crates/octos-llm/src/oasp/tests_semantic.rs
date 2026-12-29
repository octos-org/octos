use super::tests::{USER, ask};
use super::wire::build_submit_params_typed;
use super::*;
use crate::{Block, Effort, HttpProvider, LlmProvider, Options, Protocol, ToolCall};
use futures::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message as WsMessage;

#[test]
fn semantic_boundaries_align_chat_message_indices_and_gate_on_profile() {
    use crate::{SemanticBoundaryHint, SemanticBoundaryKindHint};

    let mut req = Request {
        system: "fixed system prompt".into(),
        messages: vec![
            Message::text(Role::User, "inspect the repo"),
            Message {
                role: Role::Assistant,
                blocks: vec![
                    Block::Reasoning {
                        text: "let me read two files".into(),
                        signature: None,
                    },
                    Block::ToolCall(ToolCall {
                        id: "c1".into(),
                        name: "read_file".into(),
                        arguments: json!({"path": "a.rs"}),
                        signature: None,
                        invalid_arguments: false,
                    }),
                    Block::ToolCall(ToolCall {
                        id: "c2".into(),
                        name: "read_file".into(),
                        arguments: json!({"path": "b.rs"}),
                        signature: None,
                        invalid_arguments: false,
                    }),
                ],
            },
            Message {
                role: Role::User,
                blocks: vec![
                    Block::ToolResult {
                        id: "c1".into(),
                        name: "read_file".into(),
                        content: vec![Block::Text {
                            text: "fn a() {}".into(),
                        }],
                        is_error: false,
                    },
                    Block::ToolResult {
                        id: "c2".into(),
                        name: "read_file".into(),
                        content: vec![Block::Text {
                            text: "fn b() {}".into(),
                        }],
                        is_error: false,
                    },
                ],
            },
            Message {
                role: Role::Assistant,
                blocks: vec![Block::ToolCall(ToolCall {
                    id: "c3".into(),
                    name: "exec_command".into(),
                    arguments: json!({"cmd": "cargo test"}),
                    signature: None,
                    invalid_arguments: false,
                })],
            },
            Message {
                role: Role::User,
                blocks: vec![Block::ToolResult {
                    id: "c3".into(),
                    name: "exec_command".into(),
                    content: vec![Block::Text {
                        text: "error: compile failed".into(),
                    }],
                    is_error: true,
                }],
            },
        ],
        tools: Vec::new(),
        options: crate::Options {
            semantic_boundaries: vec![
                SemanticBoundaryHint {
                    boundary_id: "sys_prefix".into(),
                    message_index: None,
                    kind: SemanticBoundaryKindHint::ImmutablePrefix,
                    tier: Some("l2".into()),
                    keep_state: Some(true),
                    pin_ttl_ms: None,
                },
                SemanticBoundaryHint {
                    boundary_id: "repo_read_2".into(),
                    message_index: Some(2),
                    kind: SemanticBoundaryKindHint::ImmutablePrefix,
                    tier: Some("l2".into()),
                    keep_state: Some(true),
                    pin_ttl_ms: None,
                },
                SemanticBoundaryHint {
                    boundary_id: "pre_ephemeral_3".into(),
                    message_index: Some(3),
                    kind: SemanticBoundaryKindHint::BranchPoint,
                    tier: Some("l1.5".into()),
                    keep_state: Some(true),
                    pin_ttl_ms: None,
                },
                SemanticBoundaryHint {
                    boundary_id: "ephemeral_err_4".into(),
                    message_index: Some(4),
                    kind: SemanticBoundaryKindHint::Ephemeral,
                    tier: Some("none".into()),
                    keep_state: Some(false),
                    pin_ttl_ms: None,
                },
            ],
            ..crate::Options::default()
        },
        context_id: None,
    };

    // Without negotiated oasp.semantic.v1 profile, semantic fields stay omitted.
    let off = build_submit_params_with_semantics("ds4f", &req, false);
    assert!(off["cache"].get("semantic_boundaries").is_none());
    assert!(off["cache"].get("semantic_auto").is_none());

    // With oasp.semantic.v1 negotiated, chat indices account for:
    // [0]=system, [1]=user, [2]=assistant(2 calls), [3]=tool(c1), [4]=tool(c2),
    // [5]=assistant(c3), [6]=tool(c3).
    let on = build_submit_params_with_semantics("ds4f", &req, true);
    let bounds = on["cache"]["semantic_boundaries"].as_array().unwrap();
    assert_eq!(bounds.len(), 4);
    assert_eq!(bounds[0]["boundary_id"], "sys_prefix");
    assert_eq!(bounds[0]["message_index"], 0);
    assert_eq!(bounds[0]["kind"], "immutable_prefix");
    assert_eq!(bounds[0]["tier"], "l2");
    assert_eq!(bounds[0]["keep_state"], true);

    assert_eq!(bounds[1]["boundary_id"], "repo_read_2");
    assert_eq!(bounds[1]["message_index"], 4);
    assert_eq!(bounds[1]["kind"], "immutable_prefix");
    assert_eq!(bounds[1]["tier"], "l2");

    assert_eq!(bounds[2]["boundary_id"], "pre_ephemeral_3");
    assert_eq!(bounds[2]["message_index"], 5);
    assert_eq!(bounds[2]["kind"], "branch_point");
    assert_eq!(bounds[2]["tier"], "l1.5");
    assert_eq!(bounds[2]["keep_state"], true);

    assert_eq!(bounds[3]["boundary_id"], "ephemeral_err_4");
    assert_eq!(bounds[3]["message_index"], 6);
    assert_eq!(bounds[3]["kind"], "ephemeral");
    assert_eq!(bounds[3]["tier"], "none");
    assert_eq!(bounds[3]["keep_state"], false);

    // Even under delta continuation (`Reuse::Held`), indices remain aligned to full history.
    let reuse = Reuse::Held("srv_ctx_1".into(), 3);
    let cont = build_submit_params_typed(
        "ds4f",
        &req,
        &Overrides::default(),
        Some(&reuse),
        None,
        true,
    );
    let cont_val = serde_json::to_value(cont).unwrap();
    let cont_bounds = cont_val["cache"]["semantic_boundaries"].as_array().unwrap();
    assert_eq!(cont_bounds[3]["message_index"], 6);
    assert_eq!(cont_bounds[3]["kind"], "ephemeral");

    // Without system prompt, indices shift cleanly by -1 and system boundary is omitted.
    req.system.clear();
    let no_sys = build_submit_params_with_semantics("ds4f", &req, true);
    let no_sys_bounds = no_sys["cache"]["semantic_boundaries"].as_array().unwrap();
    assert_eq!(no_sys_bounds.len(), 3);
    assert_eq!(no_sys_bounds[0]["boundary_id"], "repo_read_2");
    assert_eq!(no_sys_bounds[0]["message_index"], 3);
}

#[test]
fn semantic_cache_policy_tags_immutable_prefix_tool_turn_and_ephemeral() {
    // 1. Fresh context turn with semantic_v1 -> ImmutablePrefix (L2) + default_agentic auto-anchors.
    let fresh = ask(Some("ctx-1"), &[(USER, "analyze report")]);
    let p = build_submit_params_typed("dsv41", &fresh, &Overrides::default(), None, None, true);
    let cache = p.cache.expect("cache policy");
    assert_eq!(cache.read, Some(true));
    assert_eq!(cache.write, Some(true));
    let bounds = cache.semantic_boundaries.expect("semantic boundaries");
    assert_eq!(bounds.len(), 1);
    assert_eq!(bounds[0].boundary_id, "sys_ctx-1");
    assert_eq!(bounds[0].kind, Some(SemanticBoundaryKind::ImmutablePrefix));
    assert_eq!(bounds[0].tier, Some(KvTier::L2));
    assert_eq!(bounds[0].message_index, Some(0));
    let auto = cache.semantic_auto.expect("semantic_auto");
    assert_eq!(auto.retain_before_thinking, Some(true));
    assert_eq!(auto.retain_gap_tokens, Some(256));

    // 2. Continued turn with ToolResult -> ToolTurn (L1).
    let mut tool_req = ask(Some("ctx-1"), &[(USER, "analyze report")]);
    tool_req.messages.push(Message {
        role: Role::User,
        blocks: vec![Block::ToolResult {
            id: "call_1".into(),
            name: "web_search".into(),
            content: vec![Block::Text {
                text: "search hits".into(),
            }],
            is_error: false,
        }],
    });
    let reuse = Reuse::Held("srv_1".into(), 1);
    let p_tool = build_submit_params_typed(
        "dsv41",
        &tool_req,
        &Overrides::default(),
        Some(&reuse),
        None,
        true,
    );
    let tool_bounds = p_tool.cache.unwrap().semantic_boundaries.unwrap();
    assert_eq!(tool_bounds[0].kind, Some(SemanticBoundaryKind::ToolTurn));
    assert_eq!(tool_bounds[0].tier, Some(KvTier::L1));

    // 3. Ephemeral compaction summary -> write=false + Ephemeral (KvTier::None), no semantic_auto,
    //    and request-level WorkloadClass::Background maps into OASP schedule.class.
    let mut eph = ask(None, &[(USER, "summarize older history")]);
    eph.options.ephemeral = true;
    eph.options.workload_class = Some(crate::WorkloadClass::Background);
    let p_eph = build_submit_params_typed("dsv41", &eph, &Overrides::default(), None, None, true);
    assert_eq!(
        p_eph.schedule.as_ref().and_then(|s| s.class),
        Some(oasp_sdk::WorkloadClass::Background)
    );
    let eph_cache = p_eph.cache.unwrap();
    assert_eq!(eph_cache.write, Some(false));
    assert!(eph_cache.semantic_auto.is_none());
    let eph_bounds = eph_cache.semantic_boundaries.unwrap();
    assert_eq!(eph_bounds[0].kind, Some(SemanticBoundaryKind::Ephemeral));
    assert_eq!(eph_bounds[0].tier, Some(KvTier::None));
}

#[tokio::test]
async fn semantic_v1_anchors_fork_prefetch_drop_and_telemetry_roundtrip() {
    let seen = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let seen_srv = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        while let Some(Ok(WsMessage::Text(txt))) = ws.next().await {
            let frame: Value = serde_json::from_str(txt.as_str()).unwrap();
            let id = frame["id"].clone();
            let method = frame["method"].as_str().unwrap_or("").to_string();
            let params = frame["params"].clone();
            seen_srv
                .lock()
                .unwrap()
                .push((method.clone(), params.clone()));
            match method.as_str() {
                "oasp/hello" => {
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocol": OASP_PROTOCOL_VERSION,
                            "engine_epoch_id": "ep_sem_1",
                            "accepted_profiles": [
                                oasp_sdk::PROFILE_CORE_V1,
                                PROFILE_SEMANTIC_V1
                            ],
                            "models": [{"id": "dsv41"}]
                        }
                    });
                    ws.send(WsMessage::Text(resp.to_string().into()))
                        .await
                        .unwrap();
                }
                "ctx.fork" => {
                    let bid = params
                        .pointer("/semantic_boundaries/0/boundary_id")
                        .and_then(Value::as_str)
                        .or_else(|| params.get("anchor_id").and_then(Value::as_str))
                        .unwrap_or("anchor_1");
                    let ctx_id = if params.get("anchor_id").is_some() {
                        "ctx_anchor_child"
                    } else if params.get("parent_ctx_id").is_some() {
                        "ctx_branch_1"
                    } else {
                        "ctx_sys_root_1"
                    };
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "ctx_id": ctx_id,
                            "parent_ctx_id": params.get("parent_ctx_id").cloned().unwrap_or(Value::Null),
                            "anchors": [{
                                "boundary_id": bid,
                                "ctx_id": ctx_id,
                                "token_pos": 256,
                                "aligned_tokens": 256,
                                "kind": "immutable_prefix",
                                "tier": "l2",
                                "has_state": true,
                                "auto_detected": false
                            }]
                        }
                    });
                    ws.send(WsMessage::Text(resp.to_string().into()))
                        .await
                        .unwrap();
                }
                "ctx.anchors" => {
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "anchors": [{
                                "boundary_id": "octos_sys_root_1",
                                "ctx_id": "ctx_sys_root_1",
                                "token_pos": 256,
                                "aligned_tokens": 256,
                                "kind": "immutable_prefix",
                                "tier": "l2",
                                "has_state": true,
                                "auto_detected": false
                            }]
                        }
                    });
                    ws.send(WsMessage::Text(resp.to_string().into()))
                        .await
                        .unwrap();
                }
                "ctx.anchor.prefetch" => {
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "ok": true,
                            "boundary_id": params.get("boundary_id").cloned().unwrap_or(Value::Null),
                            "ctx_id": params.get("ctx_id").cloned().unwrap_or(Value::Null),
                            "hydrated_chunks": 4,
                            "hydrated_tokens": 1024,
                            "tier": "l1",
                            "elapsed_ms": 12
                        }
                    });
                    ws.send(WsMessage::Text(resp.to_string().into()))
                        .await
                        .unwrap();
                }
                "ctx.anchor.drop" => {
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "ok": true,
                            "deleted": true,
                            "boundary_id": params["boundary_id"]
                        }
                    });
                    ws.send(WsMessage::Text(resp.to_string().into()))
                        .await
                        .unwrap();
                }
                "task.submit" => {
                    ws.send(WsMessage::Text(
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {"task_id": "tsk_sem_1", "status": "queued"}
                        })
                        .to_string()
                        .into(),
                    ))
                    .await
                    .unwrap();
                    ws.send(WsMessage::Text(json!({
                        "jsonrpc": "2.0",
                        "method": "task/event",
                        "params": {
                            "type": "task.completed",
                            "task_id": "tsk_sem_1",
                            "seq": 1,
                            "status": "completed",
                            "output_ctx_id": "ctx_out_1",
                            "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "SEM_OK"}]}],
                            "usage": {
                                "input_tokens": 512,
                                "output_tokens": 8,
                                "input_tokens_details": {"cached_tokens": 480},
                                "semantic_checkpoint": {
                                    "restored_boundary_id": "octos_sys_root_1",
                                    "restored_prefix_tokens": 480,
                                    "re_prefill_tokens": 32,
                                    "anchors": [{
                                        "boundary_id": "turn_1",
                                        "ctx_id": "ctx_out_1",
                                        "token_pos": 520,
                                        "aligned_tokens": 512,
                                        "kind": "turn_end",
                                        "tier": "l1",
                                        "has_state": true,
                                        "auto_detected": true
                                    }]
                                }
                            }
                        }
                    }).to_string().into())).await.unwrap();
                }
                _ => {
                    ws.send(WsMessage::Text(
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {"deleted": true}
                        })
                        .to_string()
                        .into(),
                    ))
                    .await
                    .unwrap();
                }
            }
        }
    });

    let base = format!("ws://{addr}/v1/oasp/ws");
    let http = HttpProvider::new(Protocol::Oasp, &base, None, "dsv41").unwrap();
    let oasp = http.oasp().expect("OASP provider");
    let ctrl = http.control().expect("SessionControl");

    // 1. System-root warmup registers ImmutablePrefix (L2) + semantic_auto.
    let root_ctx = ctrl
        .create_context_with_system_root("sys prompt", &[])
        .await
        .unwrap()
        .expect("system root created");
    assert!(oasp.supports_semantic_v1());

    // 2. Submit turn -> surfaces semantic_checkpoint in Telemetry and updates context anchors.
    let evs: Vec<_> = http
        .stream(ask(Some(&root_ctx), &[(USER, "hello")]))
        .collect()
        .await;
    assert!(evs.iter().any(|e| matches!(
        e,
        Ok(Event::Telemetry(v))
            if v["semantic_checkpoint"]["restored_boundary_id"] == "octos_sys_root_1"
            && v["semantic_checkpoint"]["restored_prefix_tokens"] == 480
    )));
    assert_eq!(oasp.context_anchors(&root_ctx).len(), 1);
    assert_eq!(oasp.context_anchors(&root_ctx)[0].boundary_id, "turn_1");

    // 3. Prefetch via SessionControl promotes latest anchor to L1.
    ctrl.prefetch_context(&root_ctx).await.unwrap();

    // 4. Direct anchor RPCs: list, fork_from_anchor, drop.
    let listed = oasp.list_anchors(Some("ctx_sys_root_1")).await.unwrap();
    assert_eq!(listed.anchors.len(), 1);
    let child_ctx = oasp
        .fork_from_anchor("octos_sys_root_1", "sys prompt".into(), vec![], vec![])
        .await
        .unwrap();
    assert!(!child_ctx.is_empty());
    let dropped = oasp
        .drop_anchor(CtxAnchorDropParams {
            boundary_id: "octos_sys_root_1".into(),
            unpin: true,
        })
        .await
        .unwrap();
    assert!(dropped.ok && dropped.deleted);

    // Verify ctx.fork included semantic_boundaries & semantic_auto.
    let recorded = seen.lock().unwrap().clone();
    let first_fork = recorded
        .iter()
        .find(|(m, _)| m == "ctx.fork")
        .expect("ctx.fork called");
    assert_eq!(
        first_fork.1["semantic_boundaries"][0]["kind"],
        "immutable_prefix"
    );
    assert_eq!(first_fork.1["semantic_boundaries"][0]["tier"], "l2");
    assert!(first_fork.1.get("semantic_auto").is_some());

    server.abort();
}

#[tokio::test]
#[ignore = "requires live OASP v0.3.0 endpoint (OASP_LIVE_URL, OASP_LIVE_MODEL)"]
async fn live_oasp_semantic_v1_octos_provider_verification() {
    let base = std::env::var("OASP_LIVE_URL")
        .unwrap_or_else(|_| "ws://100.119.99.27:8088/v1/oasp/ws".into());
    let model = std::env::var("OASP_LIVE_MODEL").unwrap_or_else(|_| "DeepSeek-V4.1-Flash".into());
    let http =
        HttpProvider::new(Protocol::Oasp, &base, Some("ominix-local".into()), &model).unwrap();
    let oasp = http.oasp().expect("OASP provider");
    let ctrl = http.control().expect("SessionControl");

    // 1. Warm immutable system root (L2 SSD) + verify semantic_v1 negotiated.
    let salt = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let sys_prompt = (0..140)
        .map(|i| format!("octos_sem_{salt}_policy_{i}"))
        .collect::<Vec<_>>()
        .join(" ");
    let root_ctx = ctrl
        .create_context_with_system_root(&sys_prompt, &[])
        .await
        .expect("create_context_with_system_root")
        .expect("root context created");
    assert!(
        oasp.supports_semantic_v1(),
        "live endpoint must negotiate oasp.semantic.v1"
    );
    let root_anchors = oasp.context_anchors(&root_ctx);
    assert!(
        !root_anchors.is_empty(),
        "system root should materialize an ImmutablePrefix anchor"
    );
    let root_bid = root_anchors[0].boundary_id.clone();

    // 2. Query server anchors, prefetch to L1, and fork directly by boundary_id.
    let listed = oasp.list_anchors(None).await.expect("list_anchors");
    assert!(
        listed.anchors.iter().any(|a| a.boundary_id == root_bid),
        "server ctx.anchors must include {root_bid}"
    );
    ctrl.prefetch_context(&root_ctx)
        .await
        .expect("prefetch_context");

    let forked_ctx = oasp
        .fork_from_anchor(&root_bid, sys_prompt.clone(), vec![], vec![])
        .await
        .expect("fork_from_anchor");

    // 3. Run real turn on anchor-forked context + ephemeral throwaway turn.
    let mut req = Request {
        system: sys_prompt.clone(),
        messages: vec![Message::text(
            Role::User,
            "Reply with exactly: OCTOS_SEM_OK",
        )],
        tools: Vec::new(),
        options: Options {
            max_output_tokens: 64,
            effort: Some(Effort::Off),
            ..Default::default()
        },
        context_id: Some(forked_ctx.clone()),
    };
    let evs: Vec<_> = http.stream(req.clone()).collect().await;
    assert!(
        evs.iter().any(|e| matches!(e, Ok(Event::Done { .. }))),
        "forked turn completed: {evs:?}"
    );

    req.context_id = None;
    req.options.ephemeral = true;
    req.messages = vec![Message::text(Role::User, "Reply with exactly: EPH_OK")];
    let eph_evs: Vec<_> = http.stream(req).collect().await;
    assert!(
        eph_evs.iter().any(|e| matches!(e, Ok(Event::Done { .. }))),
        "ephemeral turn completed: {eph_evs:?}"
    );

    // 4. Clean up forked child + anchor.
    let _ = ctrl.drop_context(&forked_ctx).await;
    let _ = ctrl.drop_context(&root_ctx).await;
    let _ = oasp
        .drop_anchor(CtxAnchorDropParams {
            boundary_id: root_bid,
            unpin: true,
        })
        .await;
}

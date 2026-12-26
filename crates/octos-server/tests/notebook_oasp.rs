//! End-to-end integration test verifying OASP (`Protocol::Oasp`, `OASP/1.0-draft`)
//! with Notebook mode (`notebook.v1`):
//! - `oasp_probe` real `oasp/hello` model discovery
//! - Strict tool isolation & zero `AGENTS.md` leakage into `instructions`
//! - Multi-turn `[1]` citation preservation & monotonic `[2]` numbering
//! - Server-side `ctx_id` KV-cache reuse EVEN across adding/renaming sources (static system prompt)
//! - `cache_read_tokens` on both `turn/completed` Hub events and persisted `MessageRecord.usage`
//! - `notebook/source/chunks` context window & deterministic empty-source `StrictSources` refusal

use std::sync::{Arc, Mutex as StdMutex};

use futures::{SinkExt, StreamExt};
use octos_server::notebook::NOTEBOOK_RETRIEVE_TOOL;
use octos_server::{AppState, AuthIdentity, HarnessTurnBackend, ServerConfig, oasp_probe, rpc};
use octos_store::Store;
use octos_ui_protocol::{UserRole, events, methods};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message as WsMsg;

#[tokio::test]
async fn oasp_notebook_strict_grounding_preserves_kv_cache_citations_and_probes_models() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let recorded_submits = Arc::new(StdMutex::new(Vec::<Value>::new()));
    let submits_for_srv = recorded_submits.clone();

    let oasp_server = tokio::spawn(async move {
        let mut submit_count = 0usize;
        // Accept multiple WS connections (probe connection first, then session provider).
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                break;
            };
            let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
                continue;
            };
            while let Some(Ok(frame)) = ws.next().await {
                let Ok(text) = frame.into_text() else {
                    continue;
                };
                let Ok(msg) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                let id = msg.get("id").cloned().unwrap_or(json!(1));
                let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                match method {
                    "oasp/hello" => {
                        let resp = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "protocol": octos_llm::oasp::OASP_PROTOCOL_VERSION,
                                "engine_epoch_id": "ep_nb_1",
                                "models": [{ "id": "DeepSeek-V4.1-Flash" }]
                            }
                        });
                        let _ = ws.send(WsMsg::Text(resp.to_string().into())).await;
                    }
                    "task.submit" => {
                        submit_count += 1;
                        let params = msg.get("params").cloned().unwrap_or(json!({}));
                        submits_for_srv.lock().unwrap().push(params);
                        let task_id = format!("t_{submit_count}");
                        let ctx_id = format!("ctx_{submit_count}");
                        let _ = ws
                            .send(WsMsg::Text(
                                json!({"jsonrpc": "2.0", "id": id, "result": {"task_id": task_id}})
                                    .to_string()
                                    .into(),
                            ))
                            .await;

                        if submit_count == 1 {
                            // Turn 1 step 1: invoke `notebook_retrieve` for ARR
                            let _ = ws
                                .send(WsMsg::Text(
                                    json!({
                                        "jsonrpc": "2.0",
                                        "method": "task/event",
                                        "params": {
                                            "type": "task.completed",
                                            "task_id": task_id,
                                            "output_ctx_id": ctx_id,
                                            "seq": 1,
                                            "status": "completed",
                                            "finish_reason": "tool_calls",
                                            "output": [{
                                                "type": "function_call",
                                                "call_id": "call_oasp_1",
                                                "name": NOTEBOOK_RETRIEVE_TOOL,
                                                "arguments": "{\"query\":\"ARR\",\"limit\":4}"
                                            }],
                                            "usage": {"input_tokens": 80, "output_tokens": 12}
                                        }
                                    })
                                    .to_string()
                                    .into(),
                                ))
                                .await;
                        } else if submit_count == 2 {
                            // Turn 1 step 2: final grounded reply with [1]
                            let _ = ws
                                .send(WsMsg::Text(
                                    json!({
                                        "jsonrpc": "2.0",
                                        "method": "task/event",
                                        "params": {
                                            "type": "task.delta",
                                            "task_id": task_id,
                                            "seq": 1,
                                            "kind": "text",
                                            "delta": "Q3 ARR reached $48.5M [1]."
                                        }
                                    })
                                    .to_string()
                                    .into(),
                                ))
                                .await;
                            let _ = ws
                                .send(WsMsg::Text(
                                    json!({
                                        "jsonrpc": "2.0",
                                        "method": "task/event",
                                        "params": {
                                            "type": "task.completed",
                                            "task_id": task_id,
                                            "output_ctx_id": ctx_id,
                                            "seq": 2,
                                            "status": "completed",
                                            "usage": {
                                                "input_tokens": 120,
                                                "output_tokens": 10,
                                                "input_tokens_details": {"cached_tokens": 80}
                                            }
                                        }
                                    })
                                    .to_string()
                                    .into(),
                                ))
                                .await;
                        } else if submit_count == 3 {
                            // Turn 2: re-cite Turn 1's [1] directly from KV cache without calling tools!
                            let _ = ws
                                .send(WsMsg::Text(
                                    json!({
                                        "jsonrpc": "2.0",
                                        "method": "task/event",
                                        "params": {
                                            "type": "task.delta",
                                            "task_id": task_id,
                                            "seq": 1,
                                            "kind": "text",
                                            "delta": "In short, Q3 ARR was $48.5M [1]."
                                        }
                                    })
                                    .to_string()
                                    .into(),
                                ))
                                .await;
                            let _ = ws
                                .send(WsMsg::Text(
                                    json!({
                                        "jsonrpc": "2.0",
                                        "method": "task/event",
                                        "params": {
                                            "type": "task.completed",
                                            "task_id": task_id,
                                            "output_ctx_id": ctx_id,
                                            "seq": 2,
                                            "status": "completed",
                                            "usage": {
                                                "input_tokens": 140,
                                                "output_tokens": 9,
                                                "input_tokens_details": {"cached_tokens": 120}
                                            }
                                        }
                                    })
                                    .to_string()
                                    .into(),
                                ))
                                .await;
                        } else if submit_count == 4 {
                            // Turn 3 step 1 (after adding Q4.md!): retrieve Q4 -> should get [2]!
                            let _ = ws
                                .send(WsMsg::Text(
                                    json!({
                                        "jsonrpc": "2.0",
                                        "method": "task/event",
                                        "params": {
                                            "type": "task.completed",
                                            "task_id": task_id,
                                            "output_ctx_id": ctx_id,
                                            "seq": 1,
                                            "status": "completed",
                                            "finish_reason": "tool_calls",
                                            "output": [{
                                                "type": "function_call",
                                                "call_id": "call_oasp_2",
                                                "name": NOTEBOOK_RETRIEVE_TOOL,
                                                "arguments": "{\"query\":\"Q4 target\",\"limit\":4}"
                                            }],
                                            "usage": {
                                                "input_tokens": 170,
                                                "output_tokens": 11,
                                                "input_tokens_details": {"cached_tokens": 140}
                                            }
                                        }
                                    })
                                    .to_string()
                                    .into(),
                                ))
                                .await;
                        } else {
                            // Turn 3 step 2: cite both Turn 1 [1] and Turn 3 [2]!
                            let _ = ws
                                .send(WsMsg::Text(
                                    json!({
                                        "jsonrpc": "2.0",
                                        "method": "task/event",
                                        "params": {
                                            "type": "task.delta",
                                            "task_id": task_id,
                                            "seq": 1,
                                            "kind": "text",
                                            "delta": "Q3 was $48.5M [1] and Q4 target is $60M [2]."
                                        }
                                    })
                                    .to_string()
                                    .into(),
                                ))
                                .await;
                            let _ = ws
                                .send(WsMsg::Text(
                                    json!({
                                        "jsonrpc": "2.0",
                                        "method": "task/event",
                                        "params": {
                                            "type": "task.completed",
                                            "task_id": task_id,
                                            "output_ctx_id": ctx_id,
                                            "seq": 2,
                                            "status": "completed",
                                            "usage": {
                                                "input_tokens": 210,
                                                "output_tokens": 14,
                                                "input_tokens_details": {"cached_tokens": 170}
                                            }
                                        }
                                    })
                                    .to_string()
                                    .into(),
                                ))
                                .await;
                        }
                    }
                    "ctx.hint" | "ctx.drop" => {
                        let _ = ws
                            .send(WsMsg::Text(
                                json!({"jsonrpc": "2.0", "id": id, "result": {"ok": true}})
                                    .to_string()
                                    .into(),
                            ))
                            .await;
                    }
                    _ => {}
                }
            }
        }
    });

    // 1. Real `oasp_probe::test_oasp_llm_route` discovers models via `oasp/hello`!
    let ws_url = format!("ws://{addr}/v1/oasp/ws");
    let probe = oasp_probe::test_oasp_llm_route(&ws_url, Some("ominix-local"), true, false)
        .await
        .unwrap();
    assert!(probe.ok, "OASP probe must succeed: {:?}", probe.message);
    assert_eq!(probe.models, vec!["DeepSeek-V4.1-Flash".to_string()]);

    let dir = tempfile::tempdir().unwrap();
    let ws_dir = dir.path().join("ws");
    std::fs::create_dir_all(&ws_dir).unwrap();
    // Place a workspace AGENTS.md sentinel to prove StrictSources NEVER leaks it!
    std::fs::write(
        ws_dir.join("AGENTS.md"),
        "SECRET_WORKSPACE_RULE_DO_NOT_LEAK_INTO_STRICT_NOTEBOOK",
    )
    .unwrap();

    let store = Arc::new(Store::open(dir.path()).unwrap());
    let backend = Arc::new(
        HarnessTurnBackend::new()
            .with_data_dir(dir.path().to_path_buf())
            .with_store(store.clone())
            .with_allow_private_mcp_urls(true),
    );
    let state = AppState::new(
        ServerConfig::new("127.0.0.1:0".parse().unwrap(), true, ws_dir),
        store.clone(),
        backend,
    );
    let owner = store
        .ensure_user_with_id("local", "local@octos.local", "Owner", UserRole::Admin)
        .unwrap();
    let owner_id = AuthIdentity {
        user: owner,
        is_admin_token: false,
        raw_token: None,
    };

    // 2. Configure OASP route
    rpc::dispatch(
        &state,
        &owner_id,
        methods::PROFILE_LLM_UPSERT,
        json!({
            "provider": "oasp",
            "label": "Local OASP",
            "base_url": ws_url,
            "api_key": "ominix-local",
            "models": ["DeepSeek-V4.1-Flash"],
            "is_default": true
        }),
    )
    .await
    .unwrap();

    // 3. Open Notebook session
    let opened = rpc::dispatch(
        &state,
        &owner_id,
        methods::SESSION_OPEN,
        json!({ "work_mode": "notebook", "title": "OASP Notebook" }),
    )
    .await
    .unwrap();
    let sid = opened["session"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    // 4. Empty StrictSources turn short-circuits deterministically without invoking OASP!
    rpc::dispatch(
        &state,
        &owner_id,
        methods::TURN_START,
        json!({
            "session_id": sid,
            "input": "Anything before adding sources?",
            "grounding_mode": "strict_sources"
        }),
    )
    .await
    .unwrap();
    assert!(recorded_submits.lock().unwrap().is_empty());

    // Subscribe to Hub events to verify `cache_read_tokens` on `turn/completed`
    let mut hub_rx = state.hub.subscribe_events();

    let s1 = rpc::dispatch(
        &state,
        &owner_id,
        methods::NOTEBOOK_SOURCE_ADD,
        json!({
            "session_id": sid,
            "kind": "note",
            "title": "Q3.pdf",
            "pages": [{ "page": 2, "text": "Enterprise ARR reached $48.5M in Q3." }]
        }),
    )
    .await
    .unwrap();
    let src1_id = s1["source"]["id"].as_str().unwrap().to_string();

    let wait_assistant_count = |target: usize| {
        let st = store.clone();
        let sid_c = sid.clone();
        async move {
            for _ in 0..100 {
                let msgs = st.list_messages_after(&sid_c, 0).unwrap();
                let count = msgs.iter().filter(|m| m.role == "assistant").count();
                if count >= target {
                    return msgs;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            panic!("timed out waiting for {target} assistant messages");
        }
    };

    // Turn 1 (assistant #2 counting short-circuit refusal): invokes notebook_retrieve -> [1]
    rpc::dispatch(
        &state,
        &owner_id,
        methods::TURN_START,
        json!({
            "session_id": sid,
            "input": "What was Q3 ARR?",
            "grounding_mode": "strict_sources",
            "source_ids": [src1_id]
        }),
    )
    .await
    .unwrap();
    let msgs1 = wait_assistant_count(2).await;
    let a1 = msgs1.iter().rfind(|m| m.role == "assistant").unwrap();
    assert_eq!(a1.citations.len(), 1);
    assert_eq!(a1.citations[0].index, 1);
    assert_eq!(a1.citations[0].page, Some(2));
    assert_eq!(a1.usage.as_ref().unwrap().cache_read_tokens, 80);

    // Verify `notebook/source/chunks` around Turn 1's cited chunk
    let chunk_ctx = rpc::dispatch(
        &state,
        &owner_id,
        methods::NOTEBOOK_SOURCE_CHUNKS,
        json!({
            "session_id": sid,
            "around_chunk_id": a1.citations[0].chunk_id,
            "window": 1
        }),
    )
    .await
    .unwrap();
    assert_eq!(chunk_ctx["source_id"], src1_id);
    assert_eq!(chunk_ctx["chunks"].as_array().unwrap().len(), 1);

    // Turn 2: Re-cites [1] directly from history/KV cache -> MUST resolve to Turn 1's CitationRef!
    rpc::dispatch(
        &state,
        &owner_id,
        methods::TURN_START,
        json!({
            "session_id": sid,
            "input": "Summarize it in one sentence.",
            "grounding_mode": "strict_sources",
            "source_ids": [src1_id]
        }),
    )
    .await
    .unwrap();
    let msgs2 = wait_assistant_count(3).await;
    let a2 = msgs2.iter().rfind(|m| m.role == "assistant").unwrap();
    assert_eq!(a2.citations.len(), 1);
    assert_eq!(a2.citations[0].index, 1);
    assert_eq!(a2.citations[0].source_id, src1_id);
    assert_eq!(a2.usage.as_ref().unwrap().cache_read_tokens, 120);

    // Turn 3: Add Source #2 -> static system prompt PRESERVES OASP ctx_id AND new retrieval gets [2]!
    let s2 = rpc::dispatch(
        &state,
        &owner_id,
        methods::NOTEBOOK_SOURCE_ADD,
        json!({
            "session_id": sid,
            "kind": "note",
            "title": "Q4.md",
            "text": "Q4 target is $60M ARR."
        }),
    )
    .await
    .unwrap();
    let src2_id = s2["source"]["id"].as_str().unwrap().to_string();
    rpc::dispatch(
        &state,
        &owner_id,
        methods::TURN_START,
        json!({
            "session_id": sid,
            "input": "Compare Q3 and Q4.",
            "grounding_mode": "strict_sources",
            "source_ids": [src1_id, src2_id]
        }),
    )
    .await
    .unwrap();
    let msgs3 = wait_assistant_count(4).await;
    let a3 = msgs3.iter().rfind(|m| m.role == "assistant").unwrap();
    assert_eq!(a3.citations.len(), 2);
    assert_eq!(a3.citations[0].index, 1);
    assert_eq!(a3.citations[0].source_title, "Q3.pdf");
    assert_eq!(a3.citations[1].index, 2);
    assert_eq!(a3.citations[1].source_title, "Q4.md");

    // Verify `turn/completed` Hub events included `cache_read_tokens`
    let mut completed_cache_reads = Vec::new();
    while let Ok(ev) = hub_rx.try_recv() {
        if ev.session_id == sid
            && ev.notification.method == events::TURN_COMPLETED
            && let Some(cr) =
                ev.notification.params["payload"]["usage"]["cache_read_tokens"].as_u64()
        {
            completed_cache_reads.push(cr);
        }
    }
    assert!(completed_cache_reads.contains(&80));
    assert!(completed_cache_reads.contains(&120));

    let submits = recorded_submits.lock().unwrap().clone();
    assert_eq!(submits.len(), 5);
    // Submit 1: fresh context, ONLY notebook_retrieve, and ZERO workspace AGENTS.md leakage!
    assert!(submits[0].get("ctx_id").is_none() || submits[0]["ctx_id"].is_null());
    let inst = submits[0]["instructions"].as_str().unwrap();
    assert!(
        !inst.contains("SECRET_WORKSPACE_RULE_DO_NOT_LEAK_INTO_STRICT_NOTEBOOK"),
        "StrictSources must not leak workspace AGENTS.md"
    );
    let t1_tools = submits[0]["generation"]["tools"].as_array().unwrap();
    assert_eq!(t1_tools.len(), 1);
    assert_eq!(t1_tools[0]["name"], NOTEBOOK_RETRIEVE_TOOL);

    // Submit 2 (Turn 1 step 2): continues ctx_1
    assert_eq!(submits[1]["ctx_id"], "ctx_1");
    // Submit 3 (Turn 2): continues ctx_2 with NO resent instructions
    assert_eq!(submits[2]["ctx_id"], "ctx_2");
    assert!(submits[2].get("instructions").is_none() || submits[2]["instructions"].is_null());
    // Submit 4 (Turn 3 AFTER adding Q4.md!): STILL continues ctx_3 with warm OASP KV cache!
    assert_eq!(submits[3]["ctx_id"], "ctx_3");
    assert!(submits[3].get("instructions").is_none() || submits[3]["instructions"].is_null());
    // Submit 5 (Turn 3 step 2): continues ctx_4
    assert_eq!(submits[4]["ctx_id"], "ctx_4");

    oasp_server.abort();
}

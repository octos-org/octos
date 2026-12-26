//! End-to-end integration test verifying OASP (`Protocol::Oasp`, `OASP/1.0-draft`)
//! with Notebook mode (`notebook.v1`): catalog discovery, strict tool isolation,
//! citation persistence, multi-turn OASP server-side `ctx_id` KV-cache reuse, and
//! automatic KV invalidation when the selected notebook sources change.

use std::sync::{Arc, Mutex as StdMutex};

use futures::{SinkExt, StreamExt};
use octos_server::notebook::NOTEBOOK_RETRIEVE_TOOL;
use octos_server::{AppState, AuthIdentity, HarnessTurnBackend, ServerConfig, rpc};
use octos_store::Store;
use octos_ui_protocol::{UserRole, methods};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message as WsMsg;

#[tokio::test]
async fn oasp_notebook_strict_grounding_reuses_kv_context_and_invalidates_on_source_change() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let recorded_submits = Arc::new(StdMutex::new(Vec::<Value>::new()));
    let submits_for_srv = recorded_submits.clone();

    let oasp_server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let mut submit_count = 0usize;
        while let Some(Ok(frame)) = ws.next().await {
            let Ok(text) = frame.into_text() else {
                continue;
            };
            let msg: Value = serde_json::from_str(&text).unwrap();
            let id = msg.get("id").cloned().unwrap_or(json!(1));
            let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
            match method {
                "oasp/hello" => {
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocol": octos_llm::oasp::OASP_PROTOCOL_VERSION,
                            "engine_epoch_id": "ep_nb_1"
                        }
                    });
                    ws.send(WsMsg::Text(resp.to_string().into())).await.unwrap();
                }
                "task.submit" => {
                    submit_count += 1;
                    let params = msg.get("params").cloned().unwrap_or(json!({}));
                    submits_for_srv.lock().unwrap().push(params);
                    let task_id = format!("t_{submit_count}");
                    let ctx_id = format!("ctx_{submit_count}");
                    ws.send(WsMsg::Text(
                        json!({"jsonrpc": "2.0", "id": id, "result": {"task_id": task_id}})
                            .to_string()
                            .into(),
                    ))
                    .await
                    .unwrap();

                    if submit_count == 1 {
                        // Turn 1 step 1: invoke `notebook_retrieve`
                        ws.send(WsMsg::Text(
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
                        .await
                        .unwrap();
                    } else if submit_count == 2 {
                        // Turn 1 step 2: final grounded reply with [1]
                        ws.send(WsMsg::Text(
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
                        .await
                        .unwrap();
                        ws.send(WsMsg::Text(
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
                        .await
                        .unwrap();
                    } else {
                        // Turn 2 (KV cache hit!) and Turn 3 (after source change)
                        let reply = format!("OASP turn reply #{submit_count}.");
                        ws.send(WsMsg::Text(
                            json!({
                                "jsonrpc": "2.0",
                                "method": "task/event",
                                "params": {
                                    "type": "task.delta",
                                    "task_id": task_id,
                                    "seq": 1,
                                    "kind": "text",
                                    "delta": reply
                                }
                            })
                            .to_string()
                            .into(),
                        ))
                        .await
                        .unwrap();
                        ws.send(WsMsg::Text(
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
                                        "output_tokens": 8,
                                        "input_tokens_details": {"cached_tokens": 120}
                                    }
                                }
                            })
                            .to_string()
                            .into(),
                        ))
                        .await
                        .unwrap();
                        if submit_count >= 4 {
                            break;
                        }
                    }
                }
                "ctx.hint" | "ctx.drop" => {
                    ws.send(WsMsg::Text(
                        json!({"jsonrpc": "2.0", "id": id, "result": {"ok": true}})
                            .to_string()
                            .into(),
                    ))
                    .await
                    .unwrap();
                }
                _ => {}
            }
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let ws_dir = dir.path().join("ws");
    std::fs::create_dir_all(&ws_dir).unwrap();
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

    // 1. Catalog advertises `oasp`
    let catalog = rpc::dispatch(&state, &owner_id, methods::PROFILE_LLM_CATALOG, json!({}))
        .await
        .unwrap();
    assert!(
        catalog["providers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["provider"] == "oasp"),
        "profile/llm/catalog must advertise oasp"
    );

    // 2. Configure OASP route pointing at our local WS OASP server
    rpc::dispatch(
        &state,
        &owner_id,
        methods::PROFILE_LLM_UPSERT,
        json!({
            "provider": "oasp",
            "label": "Local OASP",
            "base_url": format!("ws://{addr}/v1/oasp/ws"),
            "models": ["oasp-notebook-model"],
            "is_default": true
        }),
    )
    .await
    .unwrap();

    // 3. Open Notebook session & add source #1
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

    // Turn 1: StrictSources over OASP -> invokes notebook_retrieve and persists page 2 citation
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
    let msgs1 = wait_assistant_count(1).await;
    let a1 = msgs1.iter().rfind(|m| m.role == "assistant").unwrap();
    assert_eq!(a1.citations.len(), 1);
    assert_eq!(a1.citations[0].page, Some(2));

    // Turn 2: Same sources -> MUST reuse OASP server `ctx_id` (KV cache continuation!)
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
    let _ = wait_assistant_count(2).await;

    // Turn 3: Add a second source -> system prompt changes -> MUST drop stale `ctx_id` & resend instructions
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
    let _ = wait_assistant_count(3).await;

    let submits = recorded_submits.lock().unwrap().clone();
    assert_eq!(submits.len(), 4);
    // Submit 1 (Turn 1 step 1): fresh context with ONLY notebook_retrieve tool
    assert!(submits[0].get("ctx_id").is_none() || submits[0]["ctx_id"].is_null());
    let t1_tools = submits[0]["generation"]["tools"].as_array().unwrap();
    assert_eq!(t1_tools.len(), 1);
    assert_eq!(t1_tools[0]["name"], NOTEBOOK_RETRIEVE_TOOL);
    // Submit 2 (Turn 1 step 2 after tool output): continues ctx_1!
    assert_eq!(submits[1]["ctx_id"], "ctx_1");
    // Submit 3 (Turn 2 with identical sources): continues ctx_2 with NO resent instructions!
    assert_eq!(submits[2]["ctx_id"], "ctx_2");
    assert!(submits[2].get("instructions").is_none() || submits[2]["instructions"].is_null());
    // Submit 4 (Turn 3 after source set changed): invalidates stale ctx_id and sends fresh instructions!
    assert!(submits[3].get("ctx_id").is_none() || submits[3]["ctx_id"].is_null());
    assert!(
        submits[3]["instructions"]
            .as_str()
            .unwrap()
            .contains("Q4.md")
    );

    oasp_server.abort();
}

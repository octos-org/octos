//! Live end-to-end Peer Agent + Blackboard + Tree/Checkpoint + OASP integration tests on 16x910B1 DS4F.
//!
//! Run with:
//! `cargo test -p octos-server --test live_oasp_peers -- --ignored --nocapture`

use std::net::SocketAddr;
use std::sync::Arc;

use octos_server::peers::{PreparePeerRequest, TurnOrigin, TurnOriginKind};
use octos_server::{AppState, HarnessTurnBackend, ServerConfig};
use octos_store::Store;
use octos_store::peers::{PeerKind, PeerStatus};
use octos_ui_protocol::UserRole;

const B1_OASP_URL: &str = "ws://100.120.2.65:8088/v1/oasp/ws";
const MODEL: &str = "DeepSeek-V4.1-Flash";

fn b1_oasp_url() -> String {
    std::env::var("OCTOS_B1_OASP_URL").unwrap_or_else(|_| B1_OASP_URL.to_string())
}

async fn run_live_peer_and_mention_loop(label: &str, oasp_url: &str) {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(
        ws.join("math.rs"),
        "pub fn divide(a: i32, b: i32) -> i32 { a / b } // BUG: panics when b == 0\n",
    )
    .unwrap();

    let store = Arc::new(Store::open(dir.path().join("data")).unwrap());
    let user = store
        .create_user("live@example.com", "Live Tester", UserRole::Admin)
        .expect("create user");
    store
        .upsert_llm_route(
            None,
            &user.id,
            "oasp",
            &format!("DS4F {label}"),
            oasp_url,
            None,
            &[MODEL.into()],
            true,
        )
        .expect("upsert OASP route");

    let backend = Arc::new(
        HarnessTurnBackend::new()
            .with_data_dir(dir.path().join("data"))
            .with_store(store.clone())
            .with_allow_full_permission(true)
            .with_allow_private_mcp_urls(true),
    );
    let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let state = AppState::new(
        ServerConfig::new(addr, true, ws.clone()),
        store.clone(),
        backend,
    );

    let (lead_session, _) = store
        .open_or_create_session(
            None,
            &user.id,
            &user.id,
            &ws.display().to_string(),
            None,
            Some("Lead"),
        )
        .unwrap();

    // Spawn a persistent Task Peer on the shared blackboard.
    let prep = state
        .peers
        .prepare_peer(PreparePeerRequest {
            slug: "auditor".into(),
            originator_session_id: lead_session.session_id.clone(),
            owner_user_id: user.id.clone(),
            profile_id: user.id.clone(),
            cwd: ws.clone(),
            team_workspace_id: None,
            repo_ceiling: None,
            kind: PeerKind::Task,
            worktree: false,
            memory_namespace: None,
            host_token: None,
            board_id: Some(lead_session.session_id.clone()),
            group_id: None,
            model: Some(MODEL.into()),
            effort: Some("high".into()),
            connection_id: None,
        })
        .expect("prepare auditor peer");
    assert!(prep.created);

    // Send input to the Task Peer; it executes a real turn on DS4F over OASP and posts to blackboard.
    let sent = state
        .peers
        .send_input(
            "auditor",
            &user.id,
            true,
            "Read `math.rs`, identify the bug in `divide`, post your finding to the blackboard via `board_post` (topic `audit`), and reply concisely.",
            TurnOrigin {
                kind: TurnOriginKind::SystemAgent,
                label: Some("lead".into()),
            },
        )
        .await
        .expect("send input to auditor");
    assert_eq!(sent.delivered, "started");

    // Wait via blocking gather; if the sandboxed peer requests approval (e.g. exec_command),
    // exercise `respond_peer_approval` live and resume gathering until Idle!
    let mut gathered = loop {
        let snap = state
            .peers
            .gather_peers_with_min_wait(
                &user.id,
                Some(&lead_session.session_id),
                &["auditor".into()],
                true,
                90_000,
                500,
            )
            .await
            .expect("gather auditor");
        if snap[0].status != PeerStatus::Running {
            break snap;
        }
        if snap[0].pending_approvals.is_empty() {
            break snap;
        }
        for apr in &snap[0].pending_approvals {
            eprintln!(
                "[{label}] peer requested approval: {} ({}) -> approving via peer_respond",
                apr.tool_name, apr.request_id
            );
            state
                .peers
                .respond_peer_approval(
                    "auditor",
                    &user.id,
                    &apr.request_id,
                    octos_ui_protocol::ApprovalDecision::AllowOnce,
                )
                .await
                .expect("respond_peer_approval");
        }
    };
    let _ = &mut gathered;
    eprintln!("[{label}] gathered peer: {gathered:?}");
    assert_eq!(gathered.len(), 1);
    assert_eq!(gathered[0].status, PeerStatus::Idle);
    assert!(
        gathered[0].last_error.is_none(),
        "peer error: {:?}",
        gathered[0].last_error
    );
    let summary = gathered[0]
        .last_summary
        .as_deref()
        .expect("peer should produce summary");
    assert!(
        summary.to_ascii_lowercase().contains("zero")
            || summary.contains("0")
            || summary.to_ascii_lowercase().contains("panic"),
        "[{label}] expected division-by-zero finding, got: {summary}"
    );

    let posts = store
        .board_read(&lead_session.session_id, 0, None, 20)
        .unwrap();
    eprintln!(
        "[{label}] SQLite blackboard posts from peer: {}",
        posts.len()
    );

    // Exercise OUP v2 JSON-RPC dispatch directly (`peer/get`, `board/read`, `oasp/status`, `oasp/anchors/list`).
    let id = octos_server::AuthIdentity {
        user: user.clone(),
        is_admin_token: false,
        raw_token: None,
    };
    let peer_rpc = octos_server::rpc::dispatch(
        &state,
        &id,
        octos_ui_protocol::methods::PEER_GET,
        serde_json::json!({ "slug": "auditor" }),
    )
    .await
    .expect("OUP peer/get");
    assert_eq!(peer_rpc["peer"]["slug"], "auditor");

    let board_rpc = octos_server::rpc::dispatch(
        &state,
        &id,
        octos_ui_protocol::methods::BOARD_READ,
        serde_json::json!({ "board_id": lead_session.session_id }),
    )
    .await
    .expect("OUP board/read");
    assert_eq!(board_rpc["board_id"], lead_session.session_id);

    let oasp_status = octos_server::rpc::dispatch(
        &state,
        &id,
        octos_ui_protocol::methods::OASP_STATUS,
        serde_json::json!({ "session_id": prep.peer.peer_session_id }),
    )
    .await
    .expect("OUP oasp/status");
    eprintln!("[{label}] OUP oasp/status: {oasp_status}");
    assert_eq!(oasp_status["active"], true);
    assert_eq!(oasp_status["semantic_v1"], true);

    let oasp_anchors = octos_server::rpc::dispatch(
        &state,
        &id,
        octos_ui_protocol::methods::OASP_ANCHORS_LIST,
        serde_json::json!({ "session_id": prep.peer.peer_session_id }),
    )
    .await
    .expect("OUP oasp/anchors/list");
    eprintln!(
        "[{label}] OUP oasp/anchors/list count: {}",
        oasp_anchors["anchors"].as_array().map_or(0, Vec::len)
    );

    // Spawn second peer and verify `@mention` board post automatically wakes it!
    state
        .peers
        .prepare_peer(PreparePeerRequest {
            slug: "fixer".into(),
            originator_session_id: lead_session.session_id.clone(),
            owner_user_id: user.id.clone(),
            profile_id: user.id.clone(),
            cwd: ws.clone(),
            team_workspace_id: None,
            repo_ceiling: None,
            kind: PeerKind::Task,
            worktree: false,
            memory_namespace: None,
            host_token: None,
            board_id: Some(lead_session.session_id.clone()),
            group_id: None,
            model: Some(MODEL.into()),
            effort: Some("low".into()),
            connection_id: None,
        })
        .expect("prepare fixer peer");

    let board = octos_server::board_bridge::board_handle_for_session(
        store.clone(),
        state.hub.clone(),
        state.backend.clone(),
        Arc::downgrade(&state.peers),
        lead_session.session_id.clone(),
        "lead",
    );
    board
        .post(
            "handoff",
            "Hey @fixer please confirm in one sentence that you received this handoff about divide-by-zero in math.rs.",
            &[],
            None,
        )
        .expect("post mention");

    // Wait briefly for wake task to launch, then gather fixer.
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    let fixer_gathered = state
        .peers
        .gather_peers_with_min_wait(
            &user.id,
            Some(&lead_session.session_id),
            &["fixer".into()],
            true,
            60_000,
            1_000,
        )
        .await
        .expect("gather fixer");
    eprintln!("[{label}] woken @fixer result: {fixer_gathered:?}");
    assert_eq!(fixer_gathered[0].status, PeerStatus::Idle);
    assert!(
        fixer_gathered[0].last_summary.is_some(),
        "[{label}] expected @fixer to be woken by board @mention and produce a reply"
    );

    state
        .peers
        .purge_peer("auditor", &user.id, None)
        .await
        .unwrap();
    state
        .peers
        .purge_peer("fixer", &user.id, None)
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires live B1 16x910B1 DS4F OASP endpoint"]
async fn b1_live_task_peer_and_board_mention_loop() {
    let url = b1_oasp_url();
    run_live_peer_and_mention_loop("B1", &url).await;
}

#[tokio::test]
#[ignore = "requires live B1 16x910B1 DS4F OASP endpoint"]
async fn b1_live_session_tree_and_checkpoint_restore() {
    let url = b1_oasp_url();
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("data");
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("config.txt"), "MODE=production\n").unwrap();

    let store = Arc::new(Store::open(&data_dir).unwrap());
    let user = store
        .create_user("tree@example.com", "TreeUser", UserRole::Admin)
        .unwrap();
    store
        .upsert_llm_route(
            None,
            &user.id,
            "oasp",
            "DS4F-B1-16x910B1",
            &url,
            None,
            &[MODEL.to_string()],
            true,
        )
        .unwrap();

    let backend = Arc::new(
        HarnessTurnBackend::new()
            .with_data_dir(data_dir.clone())
            .with_store(store.clone())
            .with_allow_full_permission(true)
            .with_allow_private_mcp_urls(true),
    );
    let cfg = ServerConfig::new("127.0.0.1:0".parse().unwrap(), true, ws.clone());
    let state = AppState::new(cfg, store.clone(), backend);
    let id = octos_server::AuthIdentity {
        user: user.clone(),
        is_admin_token: false,
        raw_token: None,
    };

    let (sess, _) = store
        .open_or_create_session(
            None,
            &user.id,
            &user.id,
            &ws.to_string_lossy(),
            None,
            Some("Tree-B1"),
        )
        .unwrap();
    store
        .update_session_permission(&sess.session_id, octos_ui_protocol::PermissionProfile::Full)
        .unwrap();

    let start_res = octos_server::rpc::dispatch(
        &state,
        &id,
        octos_ui_protocol::methods::TURN_START,
        serde_json::json!({
            "session_id": sess.session_id,
            "input": "Use `write_file` to change `config.txt` to exactly `MODE=staging\\n`, then reply `UPDATED`.",
            "effort": "low"
        }),
    )
    .await
    .expect("turn/start");
    let turn_id = start_res["turn_id"].as_str().unwrap().to_string();

    for _ in 0..120 {
        if !state.hub.turn_state(&sess.session_id).await.running {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    let actual_cfg = std::fs::read_to_string(ws.join("config.txt")).unwrap();
    assert_eq!(
        actual_cfg.trim(),
        "MODE=staging",
        "[B1] expected DS4F to update config.txt (got {actual_cfg:?})"
    );

    let list_res = octos_server::rpc::dispatch(
        &state,
        &id,
        octos_ui_protocol::methods::SESSION_CHECKPOINTS_LIST,
        serde_json::json!({ "session_id": sess.session_id }),
    )
    .await
    .expect("session/checkpoints/list");
    let chks = list_res["checkpoints"].as_array().unwrap();
    assert_eq!(chks.len(), 1);
    assert_eq!(chks[0]["turn_id"], turn_id);
    assert_eq!(chks[0]["changed_files"], 1);
    let chk_id = chks[0]["checkpoint_id"].as_str().unwrap().to_string();

    let restore_res = octos_server::rpc::dispatch(
        &state,
        &id,
        octos_ui_protocol::methods::SESSION_CHECKPOINT_RESTORE,
        serde_json::json!({
            "session_id": sess.session_id,
            "checkpoint_id": chk_id
        }),
    )
    .await
    .expect("session/checkpoint/restore");
    eprintln!("[B1 Step4 restore] {restore_res}");
    assert_eq!(
        std::fs::read_to_string(ws.join("config.txt")).unwrap(),
        "MODE=production\n"
    );

    let tree = octos_server::rpc::dispatch(
        &state,
        &id,
        octos_ui_protocol::methods::SESSION_TREE_GET,
        serde_json::json!({ "session_id": sess.session_id }),
    )
    .await
    .expect("session/tree/get");
    let nodes = tree["nodes"].as_array().unwrap();
    assert!(nodes.len() >= 2, "[B1] expected user+assistant nodes");
    let root_msg_id = nodes[0]["id"].as_str().unwrap().to_string();
    let sw = octos_server::rpc::dispatch(
        &state,
        &id,
        octos_ui_protocol::methods::SESSION_TREE_SWITCH,
        serde_json::json!({
            "session_id": sess.session_id,
            "target_message_id": root_msg_id,
            "summarize": true,
            "inject_summary": true
        }),
    )
    .await
    .expect("session/tree/switch with auto-summarize");
    assert_eq!(sw["active_leaf_id"], root_msg_id);
    assert_eq!(sw["messages"].as_array().unwrap().len(), 1);
    let generated = sw["generated_summary"]
        .as_str()
        .expect("[B1] expected auto-generated branch summary from native B1 OASP");
    assert!(!generated.trim().is_empty());
    eprintln!("[B1 Step4 auto branch summary]\n{generated}");

    // Verify next turn on the new branch receives `<abandoned-branch-summary>` automatically!
    let _ = octos_server::rpc::dispatch(
        &state,
        &id,
        octos_ui_protocol::methods::TURN_START,
        serde_json::json!({
            "session_id": sess.session_id,
            "input": "Based only on the abandoned branch summary provided above, which file was modified in the abandoned branch? Reply with the filename.",
            "effort": "low"
        }),
    )
    .await
    .expect("turn/start on new branch");
    for _ in 0..120 {
        if !state.hub.turn_state(&sess.session_id).await.running {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    let branch_b_msgs = store.list_active_branch_messages(&sess.session_id).unwrap();
    let reply = branch_b_msgs.last().unwrap().content.clone();
    eprintln!("[B1 Step4 new branch reply] {reply}");
    assert!(
        reply.contains("config.txt"),
        "[B1] expected new branch to know about config.txt from injected branch summary, got: {reply}"
    );
    eprintln!("[B1 Step4 tree] branched cleanly to {root_msg_id}");
}

/// Live 16×910B1 native OASP test verifying:
/// 1. Reusable `.octos/commands/*.md` discovery (`command/list`), preview (`command/expand`),
///    and automatic server-side `/cmd` expansion in `turn/start`.
/// 2. Trusted `<data_dir>/exec_policy.json` prefix allow rules auto-allowing safe commands under
///    `PermissionProfile::Workspace` without blocking for approval (while `<workspace>/.octos/exec_policy.json`
///    contributes `deny_prefixes` only).
#[tokio::test]
#[ignore = "live 16x910B1 native OASP test"]
async fn b1_live_prompt_commands_and_exec_policy_scope() {
    let url = b1_oasp_url();
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("data");
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(ws.join(".octos/commands")).unwrap();
    std::fs::write(ws.join("token.txt"), "B1_CMD_TOKEN_7391\n").unwrap();
    std::fs::write(
        ws.join(".octos/commands/check.md"),
        "---\ndescription: Read a file and echo a prefix-allowed token\nargument-hint: <file>\n---\n\
Read `$1` using `read_file`, then run `echo B1_POLICY_OK` using `exec_command`, and reply with BOTH the token from `$1` and `B1_POLICY_OK`.\n",
    )
    .unwrap();
    std::fs::write(
        data_dir.join("exec_policy.json"),
        r#"{"allow_prefixes": ["echo"]}"#,
    )
    .unwrap();
    std::fs::write(
        ws.join(".octos/exec_policy.json"),
        r#"{"deny_prefixes": ["rm"]}"#,
    )
    .unwrap();

    let store = Arc::new(Store::open(&data_dir).unwrap());
    let user = store
        .create_user("cmd@example.com", "CmdUser", UserRole::Admin)
        .unwrap();
    store
        .upsert_llm_route(
            None,
            &user.id,
            "oasp",
            "DS4F-B1-16x910B1",
            &url,
            None,
            &[MODEL.to_string()],
            true,
        )
        .unwrap();

    let backend = Arc::new(
        HarnessTurnBackend::new()
            .with_data_dir(data_dir)
            .with_store(store.clone())
            .with_allow_private_mcp_urls(true),
    );
    let cfg = ServerConfig::new("127.0.0.1:0".parse().unwrap(), true, ws.clone());
    let state = AppState::new(cfg, store.clone(), backend);
    let id = octos_server::AuthIdentity {
        user: user.clone(),
        is_admin_token: false,
        raw_token: None,
    };

    let (sess, _) = store
        .open_or_create_session(
            None,
            &user.id,
            &user.id,
            &ws.to_string_lossy(),
            None,
            Some("CmdPolicy-B1"),
        )
        .unwrap();

    // 1. Discover & preview `.octos/commands/check.md` via OUP v2 RPCs.
    let list_res = octos_server::rpc::dispatch(
        &state,
        &id,
        octos_ui_protocol::methods::COMMAND_LIST,
        serde_json::json!({ "session_id": sess.session_id }),
    )
    .await
    .expect("command/list");
    let cmds = list_res["commands"].as_array().unwrap();
    assert!(
        cmds.iter()
            .any(|c| c["name"] == "check" && c["source"] == "workspace")
    );

    let expand_res = octos_server::rpc::dispatch(
        &state,
        &id,
        octos_ui_protocol::methods::COMMAND_EXPAND,
        serde_json::json!({
            "session_id": sess.session_id,
            "name": "check",
            "arguments": "token.txt"
        }),
    )
    .await
    .expect("command/expand");
    assert_eq!(expand_res["command"]["name"], "check");
    assert!(expand_res["prompt"].as_str().unwrap().contains("token.txt"));

    // 2. Execute `/check token.txt` under PermissionProfile::Workspace on live B1 OASP:
    //    `echo B1_POLICY_OK` must be auto-allowed by `.octos/exec-policy.toml` without hanging!
    let _ = octos_server::rpc::dispatch(
        &state,
        &id,
        octos_ui_protocol::methods::TURN_START,
        serde_json::json!({
            "session_id": sess.session_id,
            "input": "/check token.txt",
            "effort": "low"
        }),
    )
    .await
    .expect("turn/start with /check");

    for _ in 0..120 {
        if !state.hub.turn_state(&sess.session_id).await.running {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    assert!(
        !state.hub.turn_state(&sess.session_id).await.running,
        "[B1] turn should have completed without hanging on echo approval"
    );
    let msgs = store.list_active_branch_messages(&sess.session_id).unwrap();
    let reply = msgs.last().unwrap().content.clone();
    eprintln!("[B1 Step5 /check + ExecPolicy reply] {reply}");
    assert!(
        reply.contains("B1_CMD_TOKEN_7391") && reply.contains("B1_POLICY_OK"),
        "[B1] expected both file token and ExecPolicy-allowed echo output, got: {reply}"
    );
}

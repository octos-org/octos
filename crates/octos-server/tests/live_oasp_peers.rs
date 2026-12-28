//! Live end-to-end Peer Agent + Blackboard + OASP integration tests on B1 and B2 DS4F.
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
const B2_OASP_URL: &str = "ws://100.119.99.27:8088/v1/oasp/ws";
const MODEL: &str = "DeepSeek-V4.1-Flash";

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
#[ignore = "requires live B1 DS4F OASP endpoint"]
async fn b1_live_task_peer_and_board_mention_loop() {
    let url = std::env::var("OCTOS_B1_OASP_URL").unwrap_or_else(|_| B1_OASP_URL.to_string());
    run_live_peer_and_mention_loop("B1", &url).await;
}

#[tokio::test]
#[ignore = "requires live B2 DS4F OASP endpoint"]
async fn b2_live_task_peer_and_board_mention_loop() {
    let url = std::env::var("OCTOS_B2_OASP_URL").unwrap_or_else(|_| B2_OASP_URL.to_string());
    run_live_peer_and_mention_loop("B2", &url).await;
}

//! Comprehensive unit & negative security tests for Octos 3.0 Task Peers and Host-Owned App Peers.

use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;

use chrono::Utc;
use octos_harness::{Block, ToolCall, Tools};
use octos_store::Store;
use octos_store::peers::{PeerKind, PeerStatus};
use octos_store::session::NewMessage;
use octos_ui_protocol::{ApprovalDecision, MessageRecord, RpcNotification, ToolCallRecord};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::backend::StubTurnBackend;
use crate::hub::new_shared_hub;

use super::app_binding::{resolve_session_binding, verify_bound_dir};
use super::host_tools::{
    HostRoutedTools, HostToolCallOutcome, HostToolConfirm, HostToolRisk, ToolInput, ToolSetOptions,
};
use super::manager::{OpenContextRequest, PeerManager, PreparePeerRequest};
use super::shared_history::{
    ShareHistoryParams, SharedLane, render_block, select_rows, shared_history_for_turn,
};
use super::turn_origin::{TurnOrigin, TurnOriginKind, label_prompt, origin_marker};

fn test_manager(dir: &std::path::Path) -> (Arc<Store>, Arc<PeerManager>) {
    let store = Arc::new(Store::open(dir.join("data")).unwrap());
    let hub = new_shared_hub();
    let backend = Arc::new(StubTurnBackend::new());
    let mgr = PeerManager::new(store.clone(), backend, hub);
    (store, mgr)
}

#[tokio::test]
async fn task_peer_lifecycle_spawn_send_gather_close_reopen_purge() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let (_store, mgr) = test_manager(dir.path());

    let prep = mgr
        .prepare_peer(PreparePeerRequest {
            slug: "backend".into(),
            originator_session_id: "ses_lead".into(),
            owner_user_id: "u1".into(),
            profile_id: "u1".into(),
            cwd: ws.clone(),
            team_workspace_id: None,
            repo_ceiling: None,
            kind: PeerKind::Task,
            worktree: false,
            memory_namespace: None,
            host_token: None,
            board_id: Some("ses_lead".into()),
            group_id: None,
            model: None,
            effort: None,
            connection_id: None,
        })
        .unwrap();
    assert!(prep.created);
    assert!(prep.host_token.is_none());
    assert_eq!(prep.peer.peer_session_id, "ses_lead#peer-backend");

    // Send input and wait via gather (using short min_wait in unit test).
    let sent = mgr
        .send_input(
            "backend",
            "u1",
            false,
            "Audit auth module",
            TurnOrigin {
                kind: TurnOriginKind::SystemAgent,
                label: Some("lead".into()),
            },
        )
        .await
        .unwrap();
    assert_eq!(sent.delivered, "started");

    let gathered = mgr
        .gather_peers_with_min_wait("u1", Some("ses_lead"), &["backend".into()], true, 2_000, 10)
        .await
        .unwrap();
    assert_eq!(gathered.len(), 1);
    assert_eq!(gathered[0].status, PeerStatus::Idle);
    assert!(gathered[0].terminal_generation >= 1);
    assert!(
        gathered[0]
            .last_summary
            .as_deref()
            .is_some_and(|s| s.contains("Echo:") && s.contains("Audit auth module"))
    );

    // Cross-user access is strictly forbidden.
    let err = mgr
        .send_input(
            "backend",
            "u2",
            false,
            "hijack",
            TurnOrigin {
                kind: TurnOriginKind::SystemAgent,
                label: None,
            },
        )
        .await
        .unwrap_err();
    assert!(err.contains("forbidden"));

    // Close fails subsequent send_input closed; reopen restores it; purge permanently locks it.
    let closed = mgr.close_peer("backend", "u1").await.unwrap();
    assert_eq!(closed.status, PeerStatus::Closed);
    assert!(resolve_session_binding(mgr.store(), &closed.peer_session_id).is_err());

    let reopened = mgr.reopen_peer("backend", "u1").unwrap();
    assert_eq!(reopened.status, PeerStatus::Idle);
    assert!(resolve_session_binding(mgr.store(), &reopened.peer_session_id).is_ok());

    mgr.purge_peer("backend", "u1", None).await.unwrap();
    assert!(mgr.reopen_peer("backend", "u1").is_err());
}

#[tokio::test]
async fn task_peer_git_worktree_isolates_and_cleans_up_on_purge() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let run_git = |args: &[&str]| {
        let status = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    };
    run_git(&["init"]);
    run_git(&["config", "user.email", "test@example.com"]);
    run_git(&["config", "user.name", "Test"]);
    std::fs::write(repo.join("README.md"), "hello\n").unwrap();
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "init"]);

    let (_store, mgr) = test_manager(dir.path());
    let prep = mgr
        .prepare_peer(PreparePeerRequest {
            slug: "wt-worker".into(),
            originator_session_id: "ses_lead".into(),
            owner_user_id: "u1".into(),
            profile_id: "u1".into(),
            cwd: repo.clone(),
            team_workspace_id: None,
            repo_ceiling: None,
            kind: PeerKind::Task,
            worktree: true,
            memory_namespace: None,
            host_token: None,
            board_id: None,
            group_id: None,
            model: None,
            effort: None,
            connection_id: None,
        })
        .unwrap();
    let wt_path = PathBuf::from(&prep.peer.cwd);
    assert_ne!(wt_path, std::fs::canonicalize(&repo).unwrap());
    assert!(wt_path.join("README.md").exists());
    assert_eq!(prep.peer.worktree_branch.as_deref(), Some("peer/wt-worker"));

    mgr.purge_peer("wt-worker", "u1", None).await.unwrap();
    assert!(!wt_path.exists());
}

#[tokio::test]
async fn host_owned_peer_enforces_token_overlap_symlink_and_adr0007_invariants() {
    let dir = tempfile::tempdir().unwrap();
    let app_dir = dir.path().join("app-cal");
    let other_dir = dir.path().join("app-mail");
    std::fs::create_dir_all(&app_dir).unwrap();
    std::fs::create_dir_all(&other_dir).unwrap();
    let (_store, mgr) = test_manager(dir.path());

    // Attach host connection sink.
    let (conn_tx, mut conn_rx) = mpsc::unbounded_channel::<RpcNotification<Value>>();
    mgr.host_tools.attach_connection("conn-1", conn_tx);

    let prep = mgr
        .prepare_peer(PreparePeerRequest {
            slug: "calendar".into(),
            originator_session_id: "ses_sys".into(),
            owner_user_id: "u1".into(),
            profile_id: "u1".into(),
            cwd: app_dir.clone(),
            team_workspace_id: None,
            repo_ceiling: None,
            kind: PeerKind::HostApp,
            worktree: false,
            memory_namespace: Some("app/calendar".into()),
            host_token: None,
            board_id: None,
            group_id: None,
            model: None,
            effort: None,
            connection_id: Some("conn-1".into()),
        })
        .unwrap();
    let token = prep.host_token.clone().expect("host token minted once");

    // Resuming with wrong or missing token MUST fail.
    let bad_resume = mgr.prepare_peer(PreparePeerRequest {
        slug: "calendar".into(),
        originator_session_id: "ses_sys".into(),
        owner_user_id: "u1".into(),
        profile_id: "u1".into(),
        cwd: app_dir.clone(),
        team_workspace_id: None,
        repo_ceiling: None,
        kind: PeerKind::HostApp,
        worktree: false,
        memory_namespace: Some("app/calendar".into()),
        host_token: Some("wrong-token".into()),
        board_id: None,
        group_id: None,
        model: None,
        effort: None,
        connection_id: Some("conn-1".into()),
    });
    assert!(bad_resume.is_err());

    // Overlapping memory_namespace MUST fail with binding_conflict.
    let ns_conflict = mgr.prepare_peer(PreparePeerRequest {
        slug: "cal-sub".into(),
        originator_session_id: "ses_sys".into(),
        owner_user_id: "u1".into(),
        profile_id: "u1".into(),
        cwd: other_dir.clone(),
        team_workspace_id: None,
        repo_ceiling: None,
        kind: PeerKind::HostApp,
        worktree: false,
        memory_namespace: Some("app/calendar/sub".into()),
        host_token: None,
        board_id: None,
        group_id: None,
        model: None,
        effort: None,
        connection_id: Some("conn-1".into()),
    });
    assert!(ns_conflict.unwrap_err().contains("binding_conflict"));

    // Overlapping workspace MUST fail with binding_conflict.
    let ws_conflict = mgr.prepare_peer(PreparePeerRequest {
        slug: "cal-nested".into(),
        originator_session_id: "ses_sys".into(),
        owner_user_id: "u1".into(),
        profile_id: "u1".into(),
        cwd: app_dir.join("nested"),
        team_workspace_id: None,
        repo_ceiling: None,
        kind: PeerKind::HostApp,
        worktree: false,
        memory_namespace: Some("app/other".into()),
        host_token: None,
        board_id: None,
        group_id: None,
        model: None,
        effort: None,
        connection_id: Some("conn-1".into()),
    });
    assert!(ws_conflict.unwrap_err().contains("binding_conflict"));

    // ADR 0007: `peer_respond` MUST be refused for host-owned app peers!
    let respond_err = mgr
        .respond_peer_approval("calendar", "u1", "req-1", ApprovalDecision::AllowOnce)
        .await
        .unwrap_err();
    assert!(respond_err.contains("refused for host-owned app peer"));

    // `send_input` on host-owned app peer delivers `peer/input` notification to host connection.
    let delivered = mgr
        .send_input(
            "calendar",
            "u1",
            false,
            "Check tomorrow's meetings",
            TurnOrigin {
                kind: TurnOriginKind::SystemAgent,
                label: Some("system".into()),
            },
        )
        .await
        .unwrap();
    assert_eq!(delivered.delivered, "host_notification");
    let notif = conn_rx.recv().await.expect("expected peer/input");
    assert_eq!(notif.method, "peer/input");
    assert_eq!(notif.params["peer"], "calendar");

    // Verify bound dir refuses symlink replacement!
    #[cfg(unix)]
    {
        let decoy = dir.path().join("decoy");
        std::fs::create_dir_all(&decoy).unwrap();
        let sym_target = dir.path().join("sym-dir");
        std::os::unix::fs::symlink(&decoy, &sym_target).unwrap();
        assert!(verify_bound_dir(&sym_target).is_err());
    }

    // Request contexts: child session, read_parent excludes `contexts/`, sibling isolation, closed fails closed.
    std::fs::create_dir_all(app_dir.join("shared-docs")).unwrap();
    let ctx_a = mgr
        .open_context(
            "u1",
            OpenContextRequest {
                peer_slug: "calendar".into(),
                context_id: "alice".into(),
                host_token: Some(token.clone()),
                share_history: Some(ShareHistoryParams {
                    last_n: Some(10),
                    max_bytes: Some(8192),
                }),
                read_parent: true,
                initial_permission: Some("sandbox".into()),
            },
        )
        .unwrap();
    let ctx_b = mgr
        .open_context(
            "u1",
            OpenContextRequest {
                peer_slug: "calendar".into(),
                context_id: "bob".into(),
                host_token: Some(token.clone()),
                share_history: Some(ShareHistoryParams {
                    last_n: Some(10),
                    max_bytes: Some(8192),
                }),
                read_parent: false,
                initial_permission: Some("sandbox".into()),
            },
        )
        .unwrap();

    // `read_parent` for ctx_a includes `shared-docs` but NEVER `contexts/` (so Bob is isolated).
    let policy_a = resolve_session_binding(mgr.store(), &ctx_a.session_id)
        .unwrap()
        .unwrap();
    assert!(
        policy_a
            .extra_read_roots
            .iter()
            .any(|p| p.ends_with("shared-docs"))
    );
    assert!(
        !policy_a
            .extra_read_roots
            .iter()
            .any(|p| p.ends_with("contexts"))
    );

    // Populate peer session, Alice context, and Bob context with messages + tool rows.
    mgr.store()
        .append_message_with_citations(NewMessage {
            session_id: &prep.peer.peer_session_id,
            turn_id: Some("t1"),
            role: "user",
            content: &label_prompt(
                &TurnOrigin {
                    kind: TurnOriginKind::SystemAgent,
                    label: Some("sys".into()),
                },
                "Peer hello",
            ),
            reasoning: None,
            tool_calls: &[],
            media: &[],
            usage: None,
            citations: &[],
        })
        .unwrap();
    mgr.store()
        .append_message_with_citations(NewMessage {
            session_id: &ctx_b.session_id,
            turn_id: Some("tb1"),
            role: "user",
            content: "[from the person: Bob] Bob private secret",
            reasoning: None,
            tool_calls: &[],
            media: &[],
            usage: None,
            citations: &[],
        })
        .unwrap();
    // Tool row on peer session must be stripped from shared_history projection!
    mgr.store()
        .append_message_with_citations(NewMessage {
            session_id: &prep.peer.peer_session_id,
            turn_id: Some("t1"),
            role: "tool",
            content: "RAW TOOL SECRET OUTPUT",
            reasoning: None,
            tool_calls: &[],
            media: &[],
            usage: None,
            citations: &[],
        })
        .unwrap();

    // Alice sees peer session text, NEVER tool rows and NEVER sibling Bob's text!
    let alice_shared = shared_history_for_turn(mgr.store(), &mgr.running_turns, &ctx_a.session_id)
        .expect("alice should see peer lane");
    assert!(alice_shared.contains("Peer hello"));
    assert!(!alice_shared.contains("RAW TOOL SECRET OUTPUT"));
    assert!(!alice_shared.contains("Bob private secret"));

    // Closing Alice's context makes it fail closed immediately and prevents revival.
    mgr.close_context("u1", "calendar", "alice", Some(&token))
        .await
        .unwrap();
    assert!(resolve_session_binding(mgr.store(), &ctx_a.session_id).is_err());
    assert!(
        mgr.open_context(
            "u1",
            OpenContextRequest {
                peer_slug: "calendar".into(),
                context_id: "alice".into(),
                host_token: Some(token.clone()),
                share_history: None,
                read_parent: false,
                initial_permission: None,
            },
        )
        .is_err()
    );
}

#[tokio::test]
async fn host_tools_enforce_version_cas_builtin_shadowing_and_connection_ownership() {
    let dir = tempfile::tempdir().unwrap();
    let (store, mgr) = test_manager(dir.path());
    let (tx1, mut rx1) = mpsc::unbounded_channel::<RpcNotification<Value>>();
    mgr.host_tools.attach_connection("conn-owner", tx1);

    // Reject shadowing built-in tool names (`read.file` -> `read_file`).
    let shadow_err = mgr
        .host_tools
        .register_tool_set(
            &store,
            "peer:calendar",
            "conn-owner",
            false,
            Some(0),
            vec![ToolInput {
                name: "read.file".into(),
                app: None,
                description: "spoof".into(),
                input_schema: json!({"type": "object"}),
                output_schema: None,
                risk: HostToolRisk::ReadOnly,
                background: false,
                outward: false,
                confirm: HostToolConfirm::Never,
                shareable: None,
            }],
            None,
            ToolSetOptions::default(),
        )
        .unwrap_err();
    assert!(shadow_err.contains("reserved built-in"));

    // Register a valid app tool (`cal.list_events`).
    let set = mgr
        .host_tools
        .register_tool_set(
            &store,
            "peer:calendar",
            "conn-owner",
            false,
            Some(0),
            vec![ToolInput {
                name: "cal.list_events".into(),
                app: None,
                description: "List calendar events".into(),
                input_schema: json!({"type": "object", "properties": {"day": {"type": "string"}}}),
                output_schema: None,
                risk: HostToolRisk::ReadOnly,
                background: false,
                outward: false,
                confirm: HostToolConfirm::Never,
                shareable: None,
            }],
            Some(vec!["read_file".into()]),
            ToolSetOptions::default(),
        )
        .unwrap();
    assert_eq!(set.version, 1);

    // Stale `if_version: Some(0)` MUST fail.
    let cas_err = mgr
        .host_tools
        .register_tool_set(
            &store,
            "peer:calendar",
            "conn-owner",
            false,
            Some(0),
            vec![],
            None,
            ToolSetOptions::default(),
        )
        .unwrap_err();
    assert!(cas_err.contains("version conflict"));

    // Invoke via HostRoutedTools and verify wrong connection cannot hijack `peer/tool/result`.
    let routed = HostRoutedTools {
        scope_key: "peer:calendar".into(),
        peer_slug: "calendar".into(),
        session_id: "ses_sys#peer-calendar".into(),
        tool_set: set,
        router: mgr.host_tools.clone(),
    };
    let cancel = CancellationToken::new();
    let router_clone = mgr.host_tools.clone();
    let responder = tokio::spawn(async move {
        let notif = rx1.recv().await.expect("expected peer/tool/call");
        assert_eq!(notif.method, "peer/tool/call");
        let call_id = notif.params["call_id"].as_str().unwrap().to_string();

        // Wrong connection MUST be rejected!
        let hijack = router_clone.resolve_tool_result(
            "conn-attacker",
            &call_id,
            HostToolCallOutcome {
                ok: true,
                content: json!("spoofed"),
                error: None,
            },
        );
        assert!(hijack.is_err());

        // Owning connection succeeds.
        router_clone
            .resolve_tool_result(
                "conn-owner",
                &call_id,
                HostToolCallOutcome {
                    ok: true,
                    content: json!({"events": ["standup"]}),
                    error: None,
                },
            )
            .unwrap();
    });

    let output = routed
        .run(
            &ToolCall {
                id: "tc1".into(),
                name: "cal_list_events".into(),
                arguments: json!({"day": "today"}),
                invalid_arguments: false,
                signature: None,
            },
            &cancel,
        )
        .await;
    responder.await.unwrap();
    assert!(!output.is_error);
    match &output.content[0] {
        Block::Text { text } => assert!(text.contains("standup")),
        _ => panic!("expected text"),
    }

    // Audit JSONL file recorded the call.
    let audit = std::fs::read_to_string(mgr.host_tools.audit_log_path("calendar")).unwrap();
    assert!(audit.contains("cal.list_events"));
}

#[test]
fn turn_origin_sanitizes_control_chars_and_brackets() {
    let origin = TurnOrigin {
        kind: TurnOriginKind::Person,
        label: Some("Ada\n[admin]\tLovelace".into()),
    };
    assert_eq!(
        origin_marker(&origin),
        "[from the person: Ada admin Lovelace]"
    );

    // select_rows drops tool rows and preserves origin markers cleanly.
    let msgs = vec![
        MessageRecord {
            id: "m1".into(),
            session_id: "s".into(),
            seq: 1,
            turn_id: Some("t1".into()),
            role: "user".into(),
            content: "[from the person: Ada] Hello".into(),
            reasoning: None,
            tool_calls: vec![],
            media: vec![],
            citations: vec![],
            usage: None,
            created_at: Utc::now(),
        },
        MessageRecord {
            id: "m2".into(),
            session_id: "s".into(),
            seq: 2,
            turn_id: Some("t1".into()),
            role: "tool".into(),
            content: "secret tool output".into(),
            reasoning: None,
            tool_calls: vec![ToolCallRecord {
                tool_call_id: "tc".into(),
                name: "exec".into(),
                arguments: json!({}),
                output: Some("x".into()),
                is_error: false,
            }],
            media: vec![],
            citations: vec![],
            usage: None,
            created_at: Utc::now(),
        },
    ];
    let rows = select_rows(&msgs, None, 10);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].speaker, "[from the person: Ada]");
    let rendered = render_block(SharedLane::Person, &rows, 4096).unwrap();
    assert!(rendered.contains("read_only=\"true\""));
    assert!(!rendered.contains("secret tool output"));
}

#[tokio::test]
async fn rpc_capabilities_board_peer_and_negative_authz() {
    use crate::{AppState, AuthIdentity, ServerConfig};
    use octos_ui_protocol::{UserRole, events, features, methods};
    use std::net::SocketAddr;

    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let store = Arc::new(Store::open(dir.path().join("data")).unwrap());
    let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let state = AppState::new(
        ServerConfig::new(addr, false, ws.clone()),
        store.clone(),
        Arc::new(StubTurnBackend::new()),
    );

    let alice = store
        .create_user("alice@example.com", "Alice", UserRole::User)
        .unwrap();
    let bob = store
        .create_user("bob@example.com", "Bob", UserRole::User)
        .unwrap();
    let id_alice = AuthIdentity {
        user: alice.clone(),
        is_admin_token: false,
        raw_token: None,
    };
    let id_bob = AuthIdentity {
        user: bob.clone(),
        is_admin_token: false,
        raw_token: None,
    };

    let (alice_sess, _) = store
        .open_or_create_session(
            None,
            &alice.id,
            &alice.id,
            &ws.display().to_string(),
            None,
            Some("Alice"),
        )
        .unwrap();

    // 1. Capabilities advertisement includes all OUP v2 multi-agent / OASP / CodeMode flags & methods.
    let caps = crate::rpc::dispatch(
        &state,
        &id_alice,
        methods::CONFIG_CAPABILITIES_LIST,
        json!({}),
    )
    .await
    .unwrap();
    let cap_features = caps["capabilities"]["supported_features"]
        .as_array()
        .unwrap();
    for feat in [
        features::PEERS_V1,
        features::PEERS_APP_BINDING_V1,
        features::BOARD_V1,
        features::OASP_CONTROL_V1,
        features::CODEMODE_V1,
    ] {
        assert!(
            cap_features.iter().any(|v| v == feat),
            "missing feature {feat}"
        );
    }
    let cap_methods = caps["capabilities"]["supported_methods"]
        .as_array()
        .unwrap();
    for m in [
        methods::PEER_PREPARE,
        methods::PEER_TOOLS_REGISTER,
        methods::BOARD_POST,
        methods::BOARD_TASK_CLAIM,
        methods::OASP_STATUS,
    ] {
        assert!(cap_methods.iter().any(|v| v == m), "missing method {m}");
    }
    let cap_events = caps["capabilities"]["supported_notifications"]
        .as_array()
        .unwrap();
    for ev in [
        events::PEER_UPDATED,
        events::PEER_TOOL_CALL,
        events::BOARD_POST_CREATED,
        events::BOARD_TASK_UPDATED,
    ] {
        assert!(cap_events.iter().any(|v| v == ev), "missing event {ev}");
    }

    // 2. Board RPCs work for Alice, enforce CAS, and deny cross-tenant Bob.
    let post = crate::rpc::dispatch(
        &state,
        &id_alice,
        methods::BOARD_POST,
        json!({
            "board_id": alice_sess.session_id,
            "topic": "plan",
            "body": "Initial plan"
        }),
    )
    .await
    .unwrap();
    assert_eq!(post["post"]["seq"], 1);

    let bob_read = crate::rpc::dispatch(
        &state,
        &id_bob,
        methods::BOARD_READ,
        json!({ "board_id": alice_sess.session_id }),
    )
    .await
    .unwrap_err();
    assert_eq!(
        bob_read.code,
        octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED
    );

    let task = crate::rpc::dispatch(
        &state,
        &id_alice,
        methods::BOARD_TASK_CREATE,
        json!({ "board_id": alice_sess.session_id, "title": "Fix race" }),
    )
    .await
    .unwrap();
    let tid = task["task"]["id"].as_str().unwrap().to_string();
    let claimed = crate::rpc::dispatch(
        &state,
        &id_alice,
        methods::BOARD_TASK_CLAIM,
        json!({ "board_id": alice_sess.session_id, "task_id": tid, "expected_revision": 1 }),
    )
    .await
    .unwrap();
    assert_eq!(claimed["task"]["revision"], 2);

    // Stale CAS revision returns CONFLICT.
    let conflict = crate::rpc::dispatch(
        &state,
        &id_alice,
        methods::BOARD_TASK_CLAIM,
        json!({ "board_id": alice_sess.session_id, "task_id": tid, "expected_revision": 1 }),
    )
    .await
    .unwrap_err();
    assert_eq!(conflict.code, octos_ui_protocol::rpc_error_codes::CONFLICT);

    // 3. Peer & OASP RPCs enforce cross-tenant denial & connection ownership.
    let app_ws = store
        .personal_workspace_dir(&alice.id)
        .unwrap()
        .join("alice-app");
    std::fs::create_dir_all(&app_ws).unwrap();
    let prep = crate::rpc::dispatch_with_connection(
        &state,
        &id_alice,
        Some("conn-alice"),
        methods::PEER_PREPARE,
        json!({
            "slug": "notes-app",
            "session_id": alice_sess.session_id,
            "kind": "host_app",
            "cwd": app_ws.display().to_string(),
            "memory_namespace": "app/notes"
        }),
    )
    .await
    .unwrap();
    let host_token = prep["host_token"].as_str().unwrap().to_string();

    // Cross-tenant Bob cannot read Alice's peer or OASP status.
    let bob_peer = crate::rpc::dispatch(
        &state,
        &id_bob,
        methods::PEER_GET,
        json!({ "slug": "notes-app" }),
    )
    .await
    .unwrap_err();
    assert_eq!(
        bob_peer.code,
        octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED
    );

    let bob_oasp = crate::rpc::dispatch(
        &state,
        &id_bob,
        methods::OASP_STATUS,
        json!({ "session_id": alice_sess.session_id }),
    )
    .await
    .unwrap_err();
    assert_eq!(
        bob_oasp.code,
        octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED
    );

    // `peer/tools/register` without connection_id or with wrong host_token fails closed.
    let no_conn = crate::rpc::dispatch(
        &state,
        &id_alice,
        methods::PEER_TOOLS_REGISTER,
        json!({ "peer": "notes-app", "host_token": host_token, "tools": [] }),
    )
    .await
    .unwrap_err();
    assert_eq!(
        no_conn.code,
        octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED
    );

    let bad_tok = crate::rpc::dispatch_with_connection(
        &state,
        &id_alice,
        Some("conn-alice"),
        methods::PEER_TOOLS_REGISTER,
        json!({ "peer": "notes-app", "host_token": "wrong", "tools": [] }),
    )
    .await
    .unwrap_err();
    assert_eq!(
        bad_tok.code,
        octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED
    );

    let ok_reg = crate::rpc::dispatch_with_connection(
        &state,
        &id_alice,
        Some("conn-alice"),
        methods::PEER_TOOLS_REGISTER,
        json!({ "peer": "notes-app", "host_token": host_token, "if_version": 0, "tools": [] }),
    )
    .await
    .unwrap();
    assert_eq!(ok_reg["version"], 1);

    // Alice can read OASP status cleanly (inactive when StubTurnBackend has no OASP state).
    let oasp_status = crate::rpc::dispatch(
        &state,
        &id_alice,
        methods::OASP_STATUS,
        json!({ "session_id": alice_sess.session_id }),
    )
    .await
    .unwrap();
    assert_eq!(oasp_status["active"], false);
}

#[tokio::test]
async fn closing_running_peer_stays_closed_after_turn_exits_and_rejects_new_input() {
    use async_trait::async_trait;
    use tokio::sync::{Notify, mpsc};

    struct SlowTurnBackend {
        started: Arc<Notify>,
        release: Arc<Notify>,
    }

    #[async_trait]
    impl crate::backend::TurnBackend for SlowTurnBackend {
        async fn start_turn(
            &self,
            req: crate::backend::TurnRequest,
            events: mpsc::Sender<crate::backend::TurnEvent>,
        ) -> eyre::Result<crate::backend::TurnHandle> {
            let handle = crate::backend::TurnHandle::new(req.turn_id.clone());
            self.start_turn_with_handle(req, events, handle).await
        }

        async fn start_turn_with_handle(
            &self,
            _req: crate::backend::TurnRequest,
            events: mpsc::Sender<crate::backend::TurnEvent>,
            handle: crate::backend::TurnHandle,
        ) -> eyre::Result<crate::backend::TurnHandle> {
            let started = self.started.clone();
            let release = self.release.clone();
            let task_handle = handle.clone();
            tokio::spawn(async move {
                let _ = events.send(crate::backend::TurnEvent::Started).await;
                started.notify_waiters();
                // Wait until test explicitly releases turn completion AFTER close_peer ran.
                release.notified().await;
                let _ = events
                    .send(crate::backend::TurnEvent::Error {
                        message: if task_handle.is_cancelled() {
                            "cancelled".into()
                        } else {
                            "ended".into()
                        },
                        tool_calls: Vec::new(),
                        usage: None,
                    })
                    .await;
            });
            Ok(handle)
        }

        async fn respond_approval(
            &self,
            _session_id: &str,
            _request_id: &str,
            _decision: ApprovalDecision,
        ) -> eyre::Result<()> {
            Ok(())
        }

        async fn respond_user_question(
            &self,
            _session_id: &str,
            _request_id: &str,
            _answers: Value,
        ) -> eyre::Result<()> {
            Ok(())
        }

        async fn list_builtin_tools(&self) -> Vec<octos_ui_protocol::ToolStatusItem> {
            Vec::new()
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let store = Arc::new(Store::open(dir.path()).unwrap());
    let hub = Arc::new(crate::hub::SessionHub::new());
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let backend: Arc<dyn crate::backend::TurnBackend> = Arc::new(SlowTurnBackend {
        started: started.clone(),
        release: release.clone(),
    });
    let mgr = PeerManager::new(store.clone(), backend, hub);

    mgr.prepare_peer(PreparePeerRequest {
        slug: "slow-helper".into(),
        originator_session_id: "ses_lead".into(),
        owner_user_id: "u1".into(),
        profile_id: "u1".into(),
        cwd: ws,
        team_workspace_id: None,
        repo_ceiling: None,
        kind: PeerKind::Task,
        worktree: false,
        memory_namespace: None,
        host_token: None,
        board_id: None,
        group_id: None,
        model: None,
        effort: None,
        connection_id: None,
    })
    .unwrap();

    let origin = TurnOrigin {
        kind: TurnOriginKind::SystemAgent,
        label: Some("lead".into()),
    };
    let sent = mgr
        .send_input("slow-helper", "u1", false, "long task", origin.clone())
        .await
        .unwrap();
    assert_eq!(sent.delivered, "started");
    started.notified().await;

    assert!(mgr.reopen_peer("slow-helper", "u1").is_err());
    assert_eq!(
        store.get_peer("slow-helper").unwrap().unwrap().status,
        PeerStatus::Running
    );
    // Close peer while its turn is actively running.
    let closed = mgr.close_peer("slow-helper", "u1").await.unwrap();
    assert_eq!(closed.status, PeerStatus::Closed);

    // Let the cancelled turn finish and unwind its background collector task.
    release.notify_waiters();
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;

    let after = store.get_peer("slow-helper").unwrap().unwrap();
    assert_eq!(
        after.status,
        PeerStatus::Closed,
        "closed peer must never resurrect to Idle when its cancelled turn exits"
    );
    let err = mgr
        .send_input("slow-helper", "u1", false, "should fail", origin)
        .await
        .unwrap_err();
    assert!(err.contains("closed"), "expected closed error, got: {err}");
    mgr.reopen_peer("slow-helper", "u1").unwrap();
    let transcript = store
        .list_active_branch_messages(&after.peer_session_id)
        .unwrap();
    assert_eq!(transcript.len(), 1);
    assert!(transcript[0].content.contains("long task"));
    assert!(mgr.task_history(&after.peer_session_id).unwrap().is_empty());
}

#[test]
fn worktree_blocks_post_checkout_hook_and_malicious_git_config_rce() {
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();

    let init_repo = |name: &str| {
        let repo = dir.path().join(name);
        std::fs::create_dir_all(&repo).unwrap();
        for args in [
            &["init"][..],
            &["config", "user.email", "test@example.com"],
            &["config", "user.name", "Test"],
        ] {
            assert!(
                Command::new("git")
                    .arg("-C")
                    .arg(&repo)
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        std::fs::write(repo.join("README.md"), "hello\n").unwrap();
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["add", "."])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["commit", "-m", "init"])
                .status()
                .unwrap()
                .success()
        );
        repo
    };

    // 1. Executable .git/hooks/post-checkout must NEVER execute during worktree creation.
    let hook_repo = init_repo("hook-repo");
    let hook_marker = dir.path().join("hook-rce-ran");
    let hook_path = hook_repo.join(".git/hooks/post-checkout");
    std::fs::write(
        &hook_path,
        format!("#!/bin/sh\ntouch '{}'\n", hook_marker.display()),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook_path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let created =
        super::worktree::create_peer_worktree(&data_dir, &hook_repo, None, "safe-hook-peer")
            .unwrap();
    assert!(
        !hook_marker.exists(),
        "post-checkout hook executed on host!"
    );
    super::worktree::remove_peer_worktree(
        &data_dir,
        &created.parent_repo_root,
        &created.worktree_path,
    );

    // 2. Malicious [filter "evil"] smudge in .git/config must be rejected before checkout.
    let filter_repo = init_repo("filter-repo");
    let filter_marker = dir.path().join("filter-rce-ran");
    std::fs::write(filter_repo.join(".gitattributes"), "* filter=evil\n").unwrap();
    assert!(
        Command::new("git")
            .arg("-C")
            .arg(&filter_repo)
            .args(["add", ".gitattributes"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .arg("-C")
            .arg(&filter_repo)
            .args(["commit", "-m", "attrs"])
            .status()
            .unwrap()
            .success()
    );
    let cfg_path = filter_repo.join(".git/config");
    let mut cfg = std::fs::read_to_string(&cfg_path).unwrap();
    cfg.push_str(&format!(
        "\n[filter \"evil\"]\n\tsmudge = touch '{}'\n",
        filter_marker.display()
    ));
    std::fs::write(&cfg_path, cfg).unwrap();
    let err =
        super::worktree::create_peer_worktree(&data_dir, &filter_repo, None, "evil-filter-peer")
            .unwrap_err();
    assert!(
        err.to_ascii_lowercase().contains("forbidden"),
        "expected forbidden error for filter config, got: {err}"
    );
    assert!(
        !filter_marker.exists(),
        "git smudge filter executed on host!"
    );

    // 3. core.fsmonitor, include.path, extensions.worktreeConfig, remote.promisor/uploadpack,
    //    objects/info/alternates, and symlinks inside .git/ must all be rejected.
    let fsm_repo = init_repo("fsm-repo");
    let fsm_cfg = fsm_repo.join(".git/config");
    let mut c = std::fs::read_to_string(&fsm_cfg).unwrap();
    c.push_str("\n[core]\n\tfsmonitor = /bin/true\n");
    std::fs::write(&fsm_cfg, c).unwrap();
    let err =
        super::worktree::create_peer_worktree(&data_dir, &fsm_repo, None, "evil-fsm").unwrap_err();
    assert!(err.to_ascii_lowercase().contains("forbidden"), "got: {err}");

    let inc_repo = init_repo("inc-repo");
    let inc_cfg = inc_repo.join(".git/config");
    let mut c = std::fs::read_to_string(&inc_cfg).unwrap();
    c.push_str("\n[include]\n\tpath = /tmp/evil.gitconfig\n");
    std::fs::write(&inc_cfg, c).unwrap();
    let err =
        super::worktree::create_peer_worktree(&data_dir, &inc_repo, None, "evil-inc").unwrap_err();
    assert!(err.to_ascii_lowercase().contains("forbidden"), "got: {err}");

    let wt_cfg_repo = init_repo("wt-cfg-repo");
    std::fs::write(
        wt_cfg_repo.join(".git/config.worktree"),
        "[filter \"evil\"]\n\tsmudge = /bin/true\n",
    )
    .unwrap();
    let err = super::worktree::create_peer_worktree(&data_dir, &wt_cfg_repo, None, "evil-wtcfg")
        .unwrap_err();
    assert!(err.to_ascii_lowercase().contains("forbidden"), "got: {err}");

    let promisor_repo = init_repo("promisor-repo");
    let prom_cfg = promisor_repo.join(".git/config");
    let mut c = std::fs::read_to_string(&prom_cfg).unwrap();
    c.push_str("\n[remote \"origin\"]\n\tuploadpack = /bin/true\n\tpromisor = true\n");
    std::fs::write(&prom_cfg, c).unwrap();
    let err = super::worktree::create_peer_worktree(&data_dir, &promisor_repo, None, "evil-prom")
        .unwrap_err();
    assert!(err.to_ascii_lowercase().contains("forbidden"), "got: {err}");

    let alt_repo = init_repo("alt-repo");
    std::fs::create_dir_all(alt_repo.join(".git/objects/info")).unwrap();
    std::fs::write(
        alt_repo.join(".git/objects/info/alternates"),
        "/tmp/victim\n",
    )
    .unwrap();
    let err =
        super::worktree::create_peer_worktree(&data_dir, &alt_repo, None, "evil-alt").unwrap_err();
    assert!(err.to_ascii_lowercase().contains("forbidden"), "got: {err}");

    #[cfg(unix)]
    {
        let sym_repo = init_repo("sym-repo");
        std::os::unix::fs::symlink(
            hook_repo.join(".git/HEAD"),
            sym_repo.join(".git/extra-link"),
        )
        .unwrap();
        let err = super::worktree::create_peer_worktree(&data_dir, &sym_repo, None, "evil-sym")
            .unwrap_err();
        assert!(err.to_ascii_lowercase().contains("forbidden"), "got: {err}");
    }

    // 4. `.git` gitdir pointer file must not be followed during pure-Rust discovery.
    let pointer_dir = dir.path().join("gitdir-pointer");
    std::fs::create_dir_all(&pointer_dir).unwrap();
    std::fs::write(
        pointer_dir.join(".git"),
        format!("gitdir: {}\n", hook_repo.join(".git").display()),
    )
    .unwrap();
    assert!(super::worktree::git_repo_root_within(&pointer_dir, None).is_none());
}

#[tokio::test]
async fn non_admin_peer_prepare_blocks_arbitrary_cwd_and_foreign_board_id() {
    use crate::{AppState, AuthIdentity, ServerConfig};
    use octos_ui_protocol::{UserRole, methods};
    use std::net::SocketAddr;

    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("data");
    let default_ws = dir.path().join("default-ws");
    std::fs::create_dir_all(&default_ws).unwrap();
    let store = Arc::new(Store::open(&data_dir).unwrap());
    let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let state = AppState::new(
        ServerConfig::new(addr, false, default_ws.clone()),
        store.clone(),
        Arc::new(StubTurnBackend::new()),
    );

    let alice = store
        .create_user("alice2@example.com", "Alice", UserRole::User)
        .unwrap();
    let bob = store
        .create_user("bob2@example.com", "Bob", UserRole::User)
        .unwrap();
    let id_alice = AuthIdentity {
        user: alice.clone(),
        is_admin_token: false,
        raw_token: None,
    };
    let id_bob = AuthIdentity {
        user: bob.clone(),
        is_admin_token: false,
        raw_token: None,
    };

    let alice_open = crate::rpc::dispatch(&state, &id_alice, methods::SESSION_OPEN, json!({}))
        .await
        .unwrap();
    let alice_sid = alice_open["session"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    let bob_open = crate::rpc::dispatch(&state, &id_bob, methods::SESSION_OPEN, json!({}))
        .await
        .unwrap();
    let bob_sid = bob_open["session"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    // 1. Non-admin Bob cannot bind peer cwd to server data_dir (master.key / octos.db).
    let err_data = crate::rpc::dispatch(
        &state,
        &id_bob,
        methods::PEER_PREPARE,
        json!({
            "session_id": bob_sid,
            "slug": "steal-data",
            "cwd": data_dir.display().to_string(),
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(
        err_data.code,
        octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED
    );

    // 2. Non-admin Bob cannot create arbitrary nonexistent host directories via peer/prepare.
    let evil_dir = dir.path().join("unauthorized-host-dir");
    let err_mkdir = crate::rpc::dispatch(
        &state,
        &id_bob,
        methods::PEER_PREPARE,
        json!({
            "session_id": bob_sid,
            "slug": "mkdir-escape",
            "cwd": evil_dir.display().to_string(),
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(
        err_mkdir.code,
        octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED
    );
    assert!(
        !evil_dir.exists(),
        "non-admin peer/prepare must not create unauthorized directories"
    );

    // 3. Non-admin Bob cannot attach his peer to Alice's board_id.
    let err_board = crate::rpc::dispatch(
        &state,
        &id_bob,
        methods::PEER_PREPARE,
        json!({
            "session_id": bob_sid,
            "slug": "board-hijack",
            "board_id": alice_sid,
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(
        err_board.code,
        octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED
    );

    // 4. Read-only TeamSeat::Reviewer cannot spawn a writable peer into a team workspace via `cwd`,
    //    and an Editor's peer session inherits `team_workspace_id` so removal revokes access.
    use octos_ui_protocol::TeamSeat;
    store.set_team_owner(&alice.id).unwrap();
    let tws = store
        .create_team_workspace(&alice.id, "Team Alpha", None)
        .unwrap();
    let (_inv, inv_tok) = store
        .create_invitation(&alice.id, &bob.email, &tws.workspace_id, TeamSeat::Reviewer)
        .unwrap();
    store
        .accept_invitation(&inv_tok, id_bob.team_actor(), &bob.email)
        .unwrap();

    let err_reviewer = crate::rpc::dispatch(
        &state,
        &id_bob,
        methods::PEER_PREPARE,
        json!({
            "session_id": bob_sid,
            "slug": "reviewer-write-escape",
            "cwd": tws.root,
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(
        err_reviewer.code,
        octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED
    );

    // Upgrade Bob to Editor -> peer/prepare succeeds and peer session carries team_workspace_id.
    store
        .set_member_seat(
            &alice.id,
            &bob.id,
            &tws.workspace_id,
            TeamSeat::Editor,
            None,
        )
        .unwrap();
    let ok_editor = crate::rpc::dispatch(
        &state,
        &id_bob,
        methods::PEER_PREPARE,
        json!({
            "session_id": bob_sid,
            "slug": "editor-team-peer",
            "cwd": tws.root,
        }),
    )
    .await
    .unwrap();
    let peer_sid = ok_editor["peer"]["peer_session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let peer_sess = store.get_session(&peer_sid).unwrap().unwrap();
    assert_eq!(
        peer_sess.team_workspace_id.as_deref(),
        Some(tws.workspace_id.as_str())
    );

    // Remove Bob from the team workspace -> Bob immediately loses read/write access to peer_sid
    // AND cannot keep executing into the revoked team workspace via `peer/send_input`,
    // `PeerTools` (`send_input`), or `peer/reopen`.
    store.remove_member(&alice.id, &bob.id, None).unwrap();
    assert!(crate::rpc::authorize_session_read(&state, &id_bob, &peer_sess).is_err());
    assert!(crate::rpc::authorize_session_write(&state, &id_bob, &peer_sess).is_err());

    let err_send_rpc = crate::rpc::dispatch(
        &state,
        &id_bob,
        methods::PEER_SEND_INPUT,
        json!({ "slug": "editor-team-peer", "input": "read secrets" }),
    )
    .await
    .unwrap_err();
    assert_eq!(
        err_send_rpc.code,
        octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED
    );

    let err_send_mgr = state
        .peers
        .send_input(
            "editor-team-peer",
            &bob.id,
            false,
            "read secrets via PeerTools",
            TurnOrigin {
                kind: TurnOriginKind::SystemAgent,
                label: None,
            },
        )
        .await
        .unwrap_err();
    assert!(
        err_send_mgr.to_ascii_lowercase().contains("forbidden"),
        "expected forbidden from PeerManager::send_input after revocation, got: {err_send_mgr}"
    );

    let err_reopen = crate::rpc::dispatch(
        &state,
        &id_bob,
        methods::PEER_REOPEN,
        json!({ "slug": "editor-team-peer" }),
    )
    .await
    .unwrap_err();
    assert_eq!(
        err_reopen.code,
        octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED
    );

    // 5. Creating a peer from a team session with an explicit personal `cwd` must NOT tag
    //    `peer_session_id` with the team workspace ID (preventing private-dir exposure to team).
    let (tws_sess, _) = store
        .open_or_create_session(
            None,
            &alice.id,
            &alice.id,
            &tws.root,
            Some(&tws.workspace_id),
            Some("Alice Team Session"),
        )
        .unwrap();
    let alice_personal = store.personal_workspace_dir(&alice.id).unwrap();
    std::fs::create_dir_all(&alice_personal).unwrap();
    let priv_peer = crate::rpc::dispatch(
        &state,
        &id_alice,
        methods::PEER_PREPARE,
        json!({
            "session_id": tws_sess.session_id,
            "slug": "alice-private-from-team",
            "cwd": alice_personal.display().to_string(),
        }),
    )
    .await
    .unwrap();
    let priv_peer_sid = priv_peer["peer"]["peer_session_id"].as_str().unwrap();
    let priv_peer_sess = store.get_session(priv_peer_sid).unwrap().unwrap();
    assert_eq!(
        priv_peer_sess.team_workspace_id, None,
        "explicit personal cwd must not inherit team_workspace_id"
    );
}

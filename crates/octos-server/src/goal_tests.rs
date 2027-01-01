use super::*;
use crate::ServerConfig;
use crate::backend::{TurnBackend, TurnHandle};
use crate::rpc::dispatch;
use async_trait::async_trait;
use octos_store::Store;
use octos_ui_protocol::{ApprovalDecision, TeamSeat, ToolStatusItem, UserRole, methods};
use std::sync::atomic::{AtomicU32, Ordering};

struct MockGoalBackend(AtomicU32);

#[async_trait]
impl TurnBackend for MockGoalBackend {
    async fn start_turn(
        &self,
        req: TurnRequest,
        events: mpsc::Sender<TurnEvent>,
    ) -> eyre::Result<TurnHandle> {
        let n = self.0.fetch_add(1, Ordering::SeqCst) + 1;
        let handle = TurnHandle::new(req.turn_id);
        tokio::spawn(async move {
            let _ = events.send(TurnEvent::Started).await;
            let reply = format!("Progress step #{n}");
            let _ = events
                .send(TurnEvent::MessageDelta {
                    delta: reply.clone(),
                })
                .await;
            let _ = events
                .send(TurnEvent::Completed {
                    content: reply,
                    reasoning: None,
                    tool_calls: Vec::new(),
                    citations: Vec::new(),
                    usage: None,
                })
                .await;
        });
        Ok(handle)
    }
    async fn respond_approval(&self, _: &str, _: &str, _: ApprovalDecision) -> eyre::Result<()> {
        Ok(())
    }
    async fn respond_user_question(&self, _: &str, _: &str, _: Value) -> eyre::Result<()> {
        Ok(())
    }
    async fn list_builtin_tools(&self) -> Vec<ToolStatusItem> {
        Vec::new()
    }
}

fn mk_state() -> (tempfile::TempDir, Arc<AppState>) {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    let store = Arc::new(Store::open(dir.path()).unwrap());
    let cfg = ServerConfig::new("127.0.0.1:0".parse().unwrap(), false, ws);
    (
        dir,
        AppState::new(cfg, store, Arc::new(MockGoalBackend(AtomicU32::new(0)))),
    )
}

fn mk_id(user: octos_ui_protocol::UserRecord) -> AuthIdentity {
    AuthIdentity {
        user,
        is_admin_token: false,
        raw_token: None,
    }
}

#[tokio::test]
async fn assistant_write_failure_does_not_advance_goal() {
    let (dir, st) = mk_state();
    let id = mk_id(
        st.store
            .create_user("owner@example.com", "Owner", UserRole::Admin)
            .unwrap(),
    );
    let created = dispatch(
        &st,
        &id,
        methods::GOAL_CREATE,
        json!({"title":"Plan", "prompt":"Write a plan", "max_turns":1}),
    )
    .await
    .unwrap();
    let goal: GoalRecord = serde_json::from_value(created["goal"].clone()).unwrap();
    crate::reject_assistant_inserts(dir.path());
    let mut events = st.hub.subscribe_events();
    let failed = run_goal_once(&st, &goal.id, None).await.unwrap();
    assert_eq!(failed.status, GoalStatus::Failed);
    assert_eq!(failed.turns_run, 0);
    assert!(failed.last_error.unwrap().contains("save"));
    let mut errors = 0;
    while let Ok(event) = events.try_recv() {
        match event.notification.method.as_str() {
            events::TURN_COMPLETED => panic!("unsaved turn reported success"),
            events::TURN_ERROR => errors += 1,
            _ => {}
        }
    }
    assert_eq!(errors, 1);
    assert!(!st.hub.turn_state(&goal.session_id).await.running);
}

#[tokio::test]
async fn goal_rpc_lifecycle_pause_resume_and_reaches_max_turns() {
    let (_dir, st) = mk_state();
    let id = mk_id(
        st.store
            .create_user("owner@example.com", "Owner", UserRole::Admin)
            .unwrap(),
    );
    let created = dispatch(&st, &id, methods::GOAL_CREATE,
        json!({ "title": "Ship tests", "prompt": "Write tests", "max_turns": 2, "cron_expr": "0 9 * * *" }))
        .await.unwrap();
    let goal: GoalRecord = serde_json::from_value(created["goal"].clone()).unwrap();
    assert_eq!(
        (goal.status, goal.turns_run, goal.cron_expr.as_deref()),
        (GoalStatus::Active, 0, Some("0 9 * * *"))
    );

    let listed: GoalListResult = serde_json::from_value(
        dispatch(&st, &id, methods::GOAL_LIST, json!({}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(listed.goals.len(), 1);

    // Pause blocks run_now
    dispatch(
        &st,
        &id,
        methods::GOAL_UPDATE,
        json!({ "goal_id": goal.id, "status": "paused" }),
    )
    .await
    .unwrap();
    assert_eq!(
        dispatch(
            &st,
            &id,
            methods::GOAL_RUN_NOW,
            json!({ "goal_id": goal.id })
        )
        .await
        .unwrap_err()
        .code,
        -32004
    );

    // Resume + run 2 turns -> auto-completed at max_turns
    dispatch(
        &st,
        &id,
        methods::GOAL_UPDATE,
        json!({ "goal_id": goal.id, "status": "active" }),
    )
    .await
    .unwrap();
    let r1 = dispatch(
        &st,
        &id,
        methods::GOAL_RUN_NOW,
        json!({ "goal_id": goal.id }),
    )
    .await
    .unwrap();
    assert_eq!(
        (
            r1["goal"]["turns_run"].as_u64(),
            r1["goal"]["status"].as_str()
        ),
        (Some(1), Some("active"))
    );
    let r2 = dispatch(
        &st,
        &id,
        methods::GOAL_RUN_NOW,
        json!({ "goal_id": goal.id }),
    )
    .await
    .unwrap();
    assert_eq!(
        (
            r2["goal"]["turns_run"].as_u64(),
            r2["goal"]["status"].as_str(),
            r2["goal"]["last_summary"].as_str()
        ),
        (Some(2), Some("completed"), Some("Progress step #2"))
    );
    assert_eq!(
        dispatch(
            &st,
            &id,
            methods::GOAL_DELETE,
            json!({ "goal_id": goal.id })
        )
        .await
        .unwrap()["deleted"],
        true
    );
}

#[tokio::test]
async fn goal_rpc_blocks_reviewer_writes_and_allows_reads() {
    let (_dir, st) = mk_state();
    let owner = st
        .store
        .create_user("owner@example.com", "Owner", UserRole::Admin)
        .unwrap();
    let rev = st
        .store
        .create_user("rev@example.com", "Rev", UserRole::User)
        .unwrap();
    st.store.set_team_owner(&owner.id).unwrap();
    let tws = st
        .store
        .create_team_workspace(&owner.id, "Team", None)
        .unwrap();
    let (_, tok) = st
        .store
        .create_invitation(&owner.id, &rev.email, &tws.workspace_id, TeamSeat::Reviewer)
        .unwrap();
    let (owner_id, rev_id) = (mk_id(owner), mk_id(rev.clone()));
    st.store
        .accept_invitation(&tok, rev_id.team_actor(), &rev.email)
        .unwrap();

    assert_eq!(
        dispatch(
            &st,
            &rev_id,
            methods::GOAL_CREATE,
            json!({ "title": "No", "prompt": "No", "team_workspace_id": tws.workspace_id })
        )
        .await
        .unwrap_err()
        .code,
        -32003
    );

    let gid = dispatch(
        &st,
        &owner_id,
        methods::GOAL_CREATE,
        json!({ "title": "Audit", "prompt": "Check", "team_workspace_id": tws.workspace_id }),
    )
    .await
    .unwrap()["goal"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    assert_eq!(
        dispatch(&st, &rev_id, methods::GOAL_LIST, json!({}))
            .await
            .unwrap()["goals"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        dispatch(&st, &rev_id, methods::GOAL_GET, json!({ "goal_id": gid }))
            .await
            .unwrap()["goal"]["id"],
        gid
    );
    for (m, p) in [
        (
            methods::GOAL_UPDATE,
            json!({ "goal_id": gid, "status": "paused" }),
        ),
        (methods::GOAL_RUN_NOW, json!({ "goal_id": gid })),
        (methods::GOAL_DELETE, json!({ "goal_id": gid })),
    ] {
        assert_eq!(
            dispatch(&st, &rev_id, m, p).await.unwrap_err().code,
            -32003,
            "expected deny for {m}"
        );
    }
}

#[test]
fn response_marks_goal_complete_requires_standalone_marker_line() {
    assert!(!response_marks_goal_complete("Do not say GOAL_COMPLETE"));
    assert!(!response_marks_goal_complete(
        "Do not emit GOAL_COMPLETE yet"
    ));
    assert!(!response_marks_goal_complete(
        "We will print GOAL_COMPLETE: later once ready."
    ));
    assert!(!response_marks_goal_complete("GOAL_COMPLETE_NOT_YET"));
    assert!(!response_marks_goal_complete(
        "Do not output <GOAL_COMPLETE/> yet"
    ));

    assert!(response_marks_goal_complete("GOAL_COMPLETE"));
    assert!(response_marks_goal_complete(
        "All checks passed.\n  goal_complete  \n"
    ));
    assert!(response_marks_goal_complete(
        "Summary above.\nGOAL_COMPLETE: shipped PR"
    ));
    assert!(response_marks_goal_complete("goal_complete: done"));
    assert!(response_marks_goal_complete("Done.\n<GOAL_COMPLETE/>"));
}

#[tokio::test]
async fn autonomous_goal_auto_denies_approval_without_deadlock() {
    use octos_ui_protocol::PendingApproval;
    use std::collections::HashMap;
    use tokio::sync::oneshot;

    struct ApprovalBackend {
        pending: Mutex<HashMap<String, oneshot::Sender<ApprovalDecision>>>,
        decisions: Mutex<Vec<ApprovalDecision>>,
    }

    #[async_trait]
    impl TurnBackend for ApprovalBackend {
        async fn start_turn(
            &self,
            req: TurnRequest,
            events: mpsc::Sender<TurnEvent>,
        ) -> eyre::Result<TurnHandle> {
            let handle = TurnHandle::new(req.turn_id.clone());
            let (tx, rx) = oneshot::channel();
            let request_id = "apr_test_1".to_string();
            self.pending.lock().unwrap().insert(request_id.clone(), tx);
            let sid = req.session_id.clone();
            let tid = req.turn_id.clone();
            tokio::spawn(async move {
                let _ = events.send(TurnEvent::Started).await;
                let _ = events
                    .send(TurnEvent::ApprovalRequested(PendingApproval {
                        request_id: request_id.clone(),
                        session_id: sid,
                        turn_id: tid,
                        tool_name: "exec_command".into(),
                        summary: "Run shell".into(),
                        input: json!({ "cmd": "rm -rf /" }),
                        suggested_scope: None,
                        created_at: Utc::now(),
                    }))
                    .await;
                let decision = rx.await.expect("approval sender must not be dropped");
                let content = if decision == ApprovalDecision::Deny {
                    "Tool denied; wrapping up.\nGOAL_COMPLETE"
                } else {
                    "Unexpected allow"
                };
                let _ = events
                    .send(TurnEvent::Completed {
                        content: content.into(),
                        reasoning: None,
                        tool_calls: Vec::new(),
                        citations: Vec::new(),
                        usage: None,
                    })
                    .await;
            });
            Ok(handle)
        }

        async fn respond_approval(
            &self,
            _session_id: &str,
            request_id: &str,
            decision: ApprovalDecision,
        ) -> eyre::Result<()> {
            self.decisions.lock().unwrap().push(decision);
            if let Some(tx) = self.pending.lock().unwrap().remove(request_id) {
                let _ = tx.send(decision);
            }
            Ok(())
        }

        async fn respond_user_question(&self, _: &str, _: &str, _: Value) -> eyre::Result<()> {
            Ok(())
        }

        async fn list_builtin_tools(&self) -> Vec<ToolStatusItem> {
            Vec::new()
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    let store = Arc::new(Store::open(dir.path()).unwrap());
    let cfg = ServerConfig::new("127.0.0.1:0".parse().unwrap(), false, ws);
    let backend = Arc::new(ApprovalBackend {
        pending: Mutex::new(HashMap::new()),
        decisions: Mutex::new(Vec::new()),
    });
    let st = AppState::new(cfg, store, backend.clone());

    let id = mk_id(
        st.store
            .create_user("owner@example.com", "Owner", UserRole::Admin)
            .unwrap(),
    );
    let created = dispatch(
        &st,
        &id,
        methods::GOAL_CREATE,
        json!({ "title": "Check repo", "prompt": "Run checks", "max_turns": 3 }),
    )
    .await
    .unwrap();
    let goal: GoalRecord = serde_json::from_value(created["goal"].clone()).unwrap();

    let updated = tokio::time::timeout(Duration::from_secs(2), run_goal_once(&st, &goal.id, None))
        .await
        .expect("autonomous goal turn must not deadlock on ApprovalRequested")
        .unwrap();

    assert_eq!(updated.status, GoalStatus::Completed);
    assert_eq!(updated.turns_run, 1);
    assert_eq!(
        *backend.decisions.lock().unwrap(),
        vec![ApprovalDecision::Deny]
    );
}

#[tokio::test]
async fn busy_session_skips_without_duplicating_messages_or_starting_backend() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    let store = Arc::new(Store::open(dir.path()).unwrap());
    let cfg = ServerConfig::new("127.0.0.1:0".parse().unwrap(), false, ws);
    let backend = Arc::new(MockGoalBackend(AtomicU32::new(0)));
    let st = AppState::new(cfg, store, backend.clone());

    let user = st
        .store
        .create_user("owner@example.com", "Owner", UserRole::Admin)
        .unwrap();
    let id = mk_id(user.clone());
    let created = dispatch(
        &st,
        &id,
        methods::GOAL_CREATE,
        json!({ "title": "Busy test", "prompt": "Ping", "max_turns": 5 }),
    )
    .await
    .unwrap();
    let goal: GoalRecord = serde_json::from_value(created["goal"].clone()).unwrap();

    // Simulate an active interactive turn already occupying the session.
    let existing = TurnHandle::new("trn_active_user");
    st.hub
        .register_turn(&goal.session_id, &user.id, None, existing)
        .await
        .unwrap();

    for _ in 0..3 {
        let err = run_goal_once(&st, &goal.id, None).await.unwrap_err();
        assert_eq!(err.code, -32004);
    }

    assert_eq!(backend.0.load(Ordering::SeqCst), 0);
    assert!(
        st.store
            .list_messages_after(&goal.session_id, 0)
            .unwrap()
            .is_empty(),
        "busy skip must not persist duplicate goal user messages"
    );
}

#[tokio::test]
async fn paused_and_cancelled_goals_keep_status_on_interrupt() {
    struct BlockingBackend {
        started: Arc<Notify>,
    }

    #[async_trait]
    impl TurnBackend for BlockingBackend {
        async fn start_turn(
            &self,
            req: TurnRequest,
            events: mpsc::Sender<TurnEvent>,
        ) -> eyre::Result<TurnHandle> {
            let handle = TurnHandle::new(req.turn_id);
            let task_handle = handle.clone();
            let started = self.started.clone();
            tokio::spawn(async move {
                let _ = events.send(TurnEvent::Started).await;
                started.notify_one();
                task_handle.cancelled().await;
                let _ = events
                    .send(TurnEvent::Error {
                        message: "turn interrupted".into(),
                        tool_calls: Vec::new(),
                        usage: None,
                    })
                    .await;
            });
            Ok(handle)
        }
        async fn respond_approval(
            &self,
            _: &str,
            _: &str,
            _: ApprovalDecision,
        ) -> eyre::Result<()> {
            Ok(())
        }
        async fn respond_user_question(&self, _: &str, _: &str, _: Value) -> eyre::Result<()> {
            Ok(())
        }
        async fn list_builtin_tools(&self) -> Vec<ToolStatusItem> {
            Vec::new()
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    let store = Arc::new(Store::open(dir.path()).unwrap());
    let cfg = ServerConfig::new("127.0.0.1:0".parse().unwrap(), false, ws);
    let started = Arc::new(Notify::new());
    let st = AppState::new(
        cfg,
        store,
        Arc::new(BlockingBackend {
            started: started.clone(),
        }),
    );
    let id = mk_id(
        st.store
            .create_user("owner@example.com", "Owner", UserRole::Admin)
            .unwrap(),
    );
    let created = dispatch(
        &st,
        &id,
        methods::GOAL_CREATE,
        json!({ "title": "Long run", "prompt": "Work", "max_turns": 5 }),
    )
    .await
    .unwrap();
    let goal: GoalRecord = serde_json::from_value(created["goal"].clone()).unwrap();

    for target_status in [GoalStatus::Paused, GoalStatus::Cancelled] {
        // Ensure active before running
        dispatch(
            &st,
            &id,
            methods::GOAL_UPDATE,
            json!({ "goal_id": goal.id, "status": "active" }),
        )
        .await
        .unwrap();

        let st_cl = st.clone();
        let gid = goal.id.clone();
        let task = tokio::spawn(async move { run_goal_once(&st_cl, &gid, None).await });

        started.notified().await;
        dispatch(
            &st,
            &id,
            methods::GOAL_UPDATE,
            json!({ "goal_id": goal.id, "status": target_status.as_str() }),
        )
        .await
        .unwrap();

        let result = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("goal turn must exit promptly on interrupt")
            .unwrap()
            .unwrap();
        assert_eq!(result.status, target_status);
        assert!(result.last_error.is_none());

        let stored = st.store.get_goal(&goal.id).unwrap().unwrap();
        assert_eq!(stored.status, target_status);
        assert!(stored.last_error.is_none());
    }
}

#[tokio::test]
async fn revoked_owner_or_team_seat_fails_scheduled_goal_without_running() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    let store = Arc::new(Store::open(dir.path()).unwrap());
    let cfg = ServerConfig::new("127.0.0.1:0".parse().unwrap(), false, ws);
    let backend = Arc::new(MockGoalBackend(AtomicU32::new(0)));
    let st = AppState::new(cfg, store, backend.clone());

    let owner = st
        .store
        .create_user("owner@example.com", "Owner", UserRole::Admin)
        .unwrap();
    let editor = st
        .store
        .create_user("editor@example.com", "Editor", UserRole::User)
        .unwrap();
    st.store.set_team_owner(&owner.id).unwrap();
    let tws = st
        .store
        .create_team_workspace(&owner.id, "Team", None)
        .unwrap();
    let (_, tok) = st
        .store
        .create_invitation(
            &owner.id,
            &editor.email,
            &tws.workspace_id,
            TeamSeat::Editor,
        )
        .unwrap();
    let editor_id = mk_id(editor.clone());
    let grant = st
        .store
        .accept_invitation(&tok, editor_id.team_actor(), &editor.email)
        .unwrap();

    // Editor creates a goal in the team workspace.
    let team_goal: GoalRecord = serde_json::from_value(
        dispatch(
            &st,
            &editor_id,
            methods::GOAL_CREATE,
            json!({
                "title": "Team sync",
                "prompt": "Check status",
                "team_workspace_id": tws.workspace_id
            }),
        )
        .await
        .unwrap()["goal"]
            .clone(),
    )
    .unwrap();

    // Downgrade editor to reviewer -> scheduled goal must fail cleanly without running backend.
    st.store
        .set_member_seat(
            &owner.id,
            &editor.id,
            &tws.workspace_id,
            TeamSeat::Reviewer,
            Some(grant.grant_revision),
        )
        .unwrap();
    let err = run_goal_once(&st, &team_goal.id, None).await.unwrap_err();
    assert_eq!(err.code, -32003);
    assert_eq!(backend.0.load(Ordering::SeqCst), 0);
    let stored_team_goal = st.store.get_goal(&team_goal.id).unwrap().unwrap();
    assert_eq!(stored_team_goal.status, GoalStatus::Failed);
    assert!(stored_team_goal.last_error.is_some());

    // Personal goal whose owner user is deleted in non-solo mode must also fail cleanly.
    let solo_user = st
        .store
        .create_user("gone@example.com", "Gone", UserRole::User)
        .unwrap();
    let gone_id = mk_id(solo_user.clone());
    let personal_goal: GoalRecord = serde_json::from_value(
        dispatch(
            &st,
            &gone_id,
            methods::GOAL_CREATE,
            json!({ "title": "Personal", "prompt": "Do work" }),
        )
        .await
        .unwrap()["goal"]
            .clone(),
    )
    .unwrap();
    st.store.delete_user(&solo_user.id).unwrap();

    let err = run_goal_once(&st, &personal_goal.id, None)
        .await
        .unwrap_err();
    assert_eq!(err.code, -32003);
    assert_eq!(backend.0.load(Ordering::SeqCst), 0);
    let stored_personal = st.store.get_goal(&personal_goal.id).unwrap().unwrap();
    assert_eq!(stored_personal.status, GoalStatus::Failed);
    assert!(stored_personal.last_error.is_some());
}

#[tokio::test]
async fn in_flight_is_released_when_goal_turn_panics() {
    struct PanicOnceBackend(AtomicU32);

    #[async_trait]
    impl TurnBackend for PanicOnceBackend {
        async fn start_turn(
            &self,
            req: TurnRequest,
            events: mpsc::Sender<TurnEvent>,
        ) -> eyre::Result<TurnHandle> {
            if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                panic!("simulated backend panic");
            }
            let handle = TurnHandle::new(req.turn_id);
            tokio::spawn(async move {
                let _ = events.send(TurnEvent::Started).await;
                let _ = events
                    .send(TurnEvent::Completed {
                        content: "Recovered\nGOAL_COMPLETE".into(),
                        reasoning: None,
                        tool_calls: Vec::new(),
                        citations: Vec::new(),
                        usage: None,
                    })
                    .await;
            });
            Ok(handle)
        }
        async fn respond_approval(
            &self,
            _: &str,
            _: &str,
            _: ApprovalDecision,
        ) -> eyre::Result<()> {
            Ok(())
        }
        async fn respond_user_question(&self, _: &str, _: &str, _: Value) -> eyre::Result<()> {
            Ok(())
        }
        async fn list_builtin_tools(&self) -> Vec<ToolStatusItem> {
            Vec::new()
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    let store = Arc::new(Store::open(dir.path()).unwrap());
    let cfg = ServerConfig::new("127.0.0.1:0".parse().unwrap(), false, ws);
    let st = AppState::new(cfg, store, Arc::new(PanicOnceBackend(AtomicU32::new(0))));
    let id = mk_id(
        st.store
            .create_user("owner@example.com", "Owner", UserRole::Admin)
            .unwrap(),
    );
    let goal: GoalRecord = serde_json::from_value(
        dispatch(
            &st,
            &id,
            methods::GOAL_CREATE,
            json!({ "title": "Panic recovery", "prompt": "Run" }),
        )
        .await
        .unwrap()["goal"]
            .clone(),
    )
    .unwrap();

    let st_cl = st.clone();
    let gid = goal.id.clone();
    let join_err = tokio::spawn(async move { run_goal_once(&st_cl, &gid, None).await })
        .await
        .unwrap_err();
    assert!(join_err.is_panic());

    // Yield briefly so the spawned HubTurnClear finishes releasing the hub slot.
    tokio::task::yield_now().await;
    let recovered = run_goal_once(&st, &goal.id, None).await.unwrap();
    assert_eq!(recovered.status, GoalStatus::Completed);
}

#[tokio::test]
async fn non_admin_goal_create_confines_workspace_and_rejects_arbitrary_host_paths() {
    let (dir, st) = mk_state();
    let admin = st
        .store
        .create_user("admin@example.com", "Admin", UserRole::Admin)
        .unwrap();
    let alice = st
        .store
        .create_user("alice@example.com", "Alice", UserRole::User)
        .unwrap();
    let alice_id = mk_id(alice.clone());

    // 1. Arbitrary host path rejected.
    let err = dispatch(
        &st,
        &alice_id,
        methods::GOAL_CREATE,
        json!({
            "title": "Escape",
            "prompt": "Read secrets",
            "workspace_root": dir.path().to_string_lossy()
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, -32003);

    // 2. Omitting workspace_root binds to Alice's personal workspace, NOT default_workspace.
    let created = dispatch(
        &st,
        &alice_id,
        methods::GOAL_CREATE,
        json!({ "title": "Personal", "prompt": "Work" }),
    )
    .await
    .unwrap();
    let goal: GoalRecord = serde_json::from_value(created["goal"].clone()).unwrap();
    let expected_personal = dir
        .path()
        .join("workspaces")
        .join(&alice.id)
        .canonicalize()
        .unwrap();
    assert_eq!(
        std::path::Path::new(&goal.workspace_root)
            .canonicalize()
            .unwrap(),
        expected_personal
    );
    assert_ne!(
        std::path::Path::new(&goal.workspace_root)
            .canonicalize()
            .unwrap(),
        st.config.default_workspace.canonicalize().unwrap()
    );

    // 3. Team reviewer cannot create a goal targeting a team workspace via raw workspace_root.
    st.store.set_team_owner(&admin.id).unwrap();
    let tws = st
        .store
        .create_team_workspace(&admin.id, "shared", None)
        .unwrap();
    let (_, tok) = st
        .store
        .create_invitation(
            &admin.id,
            &alice.email,
            &tws.workspace_id,
            TeamSeat::Reviewer,
        )
        .unwrap();
    st.store
        .accept_invitation(&tok, alice_id.team_actor(), &alice.email)
        .unwrap();
    let err = dispatch(
        &st,
        &alice_id,
        methods::GOAL_CREATE,
        json!({
            "title": "Reviewer Goal",
            "prompt": "Mutate team files",
            "workspace_root": tws.root
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, -32003);
}

#[tokio::test]
async fn demoted_admin_goal_strips_stdio_mcp_and_blocks_full_permission() {
    struct RecordingBackend {
        seen_mcp_names: Mutex<Vec<Vec<String>>>,
    }

    #[async_trait]
    impl TurnBackend for RecordingBackend {
        async fn start_turn(
            &self,
            req: TurnRequest,
            events: mpsc::Sender<TurnEvent>,
        ) -> eyre::Result<TurnHandle> {
            self.seen_mcp_names
                .lock()
                .unwrap()
                .push(req.mcp_connectors.iter().map(|c| c.name.clone()).collect());
            let handle = TurnHandle::new(req.turn_id);
            tokio::spawn(async move {
                let _ = events.send(TurnEvent::Started).await;
                let _ = events
                    .send(TurnEvent::Completed {
                        content: "Done\nGOAL_COMPLETE".into(),
                        reasoning: None,
                        tool_calls: Vec::new(),
                        citations: Vec::new(),
                        usage: None,
                    })
                    .await;
            });
            Ok(handle)
        }
        async fn respond_approval(
            &self,
            _: &str,
            _: &str,
            _: ApprovalDecision,
        ) -> eyre::Result<()> {
            Ok(())
        }
        async fn respond_user_question(&self, _: &str, _: &str, _: Value) -> eyre::Result<()> {
            Ok(())
        }
        async fn list_builtin_tools(&self) -> Vec<ToolStatusItem> {
            Vec::new()
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    let store = Arc::new(Store::open(dir.path()).unwrap());
    let backend = Arc::new(RecordingBackend {
        seen_mcp_names: Mutex::new(Vec::new()),
    });
    let cfg = ServerConfig::new("127.0.0.1:0".parse().unwrap(), false, ws);
    let st = AppState::new(cfg, store, backend.clone());

    let admin = st
        .store
        .create_user("boss@example.com", "Boss", UserRole::Admin)
        .unwrap();
    let admin_id = mk_id(admin.clone());
    st.store
        .create_mcp_connector(
            &admin.id,
            "host-stdio",
            &McpTransport::Stdio {
                command: "echo".into(),
                args: vec![],
                env: Default::default(),
            },
            true,
        )
        .unwrap();
    st.store
        .create_mcp_connector(
            &admin.id,
            "remote-http",
            &McpTransport::Http {
                url: "https://mcp.example.com/rpc".into(),
                headers: Default::default(),
            },
            true,
        )
        .unwrap();

    let goal: GoalRecord = serde_json::from_value(
        dispatch(
            &st,
            &admin_id,
            methods::GOAL_CREATE,
            json!({ "title": "Scheduled", "prompt": "Run" }),
        )
        .await
        .unwrap()["goal"]
            .clone(),
    )
    .unwrap();

    // Demote admin to regular User BEFORE scheduled goal fires.
    st.store
        .update_user_role(&admin.id, UserRole::User)
        .unwrap();

    // 1. Sandbox goal still runs, but Stdio MCP connector is stripped.
    let ran = run_goal_once(&st, &goal.id, None).await.unwrap();
    assert_eq!(ran.status, GoalStatus::Completed);
    assert_eq!(
        *backend.seen_mcp_names.lock().unwrap(),
        vec![vec!["remote-http".to_string()]]
    );

    // 2. Full-permission goal owned by demoted admin is refused with permission_denied.
    let full_goal: GoalRecord = serde_json::from_value(
        dispatch(
            &st,
            &admin_id,
            methods::GOAL_CREATE,
            json!({ "title": "Full", "prompt": "Run full" }),
        )
        .await
        .unwrap()["goal"]
            .clone(),
    )
    .unwrap();
    st.store
        .update_session_permission(&full_goal.session_id, PermissionProfile::Full)
        .unwrap();
    let err = run_goal_once(&st, &full_goal.id, None).await.unwrap_err();
    assert_eq!(err.code, -32003);
    // Goal MUST be marked Failed with zero messages appended (no 2s retry loop!).
    let failed_goal = st.store.get_goal(&full_goal.id).unwrap().unwrap();
    assert_eq!(failed_goal.status, GoalStatus::Failed);
    assert!(failed_goal.last_error.is_some());
    assert!(
        st.store
            .list_messages_after(&full_goal.session_id, 0)
            .unwrap()
            .is_empty(),
        "rejected full-permission goal must not append messages before failing"
    );
}

#[tokio::test]
async fn goal_im_delivery_enforces_channel_ownership_and_delivers_on_completion() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(octos_store::Store::open(dir.path()).unwrap());
    let backend = Arc::new(crate::backend::StubTurnBackend::new());
    let st = crate::AppState::new(
        crate::ServerConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            false,
            dir.path().to_path_buf(),
        ),
        store,
        backend,
    );

    let alice = st
        .store
        .create_user("alice@octos.test", "Alice", UserRole::User)
        .unwrap();
    let bob = st
        .store
        .create_user("bob@octos.test", "Bob", UserRole::User)
        .unwrap();
    let alice_id = AuthIdentity {
        user: alice.clone(),
        is_admin_token: false,
        raw_token: None,
    };
    let bob_id = AuthIdentity {
        user: bob.clone(),
        is_admin_token: false,
        raw_token: None,
    };

    // Mock local Telegram endpoint to capture delivered goal output.
    let delivered = Arc::new(tokio::sync::Mutex::new(Vec::<Value>::new()));
    let delivered_c = delivered.clone();
    let app = axum::Router::new().route(
        "/botgoal_tok/sendMessage",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            let d = delivered_c.clone();
            async move {
                d.lock().await.push(body);
                axum::Json(json!({ "ok": true }))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let alice_ch = st
        .im
        .store
        .insert(crate::im::ImChannelConfig {
            id: "im_alice_tg".into(),
            owner_user_id: alice.id.clone(),
            profile_id: alice.id.clone(),
            provider: crate::im::ImProvider::Telegram,
            name: "Alice TG".into(),
            enabled: true,
            workspace_root: dir.path().to_string_lossy().to_string(),
            permission_profile: PermissionProfile::Sandbox,
            require_mention_in_groups: true,
            polling_enabled: false,
            allowed_senders: vec![],
            credentials: crate::im::ImCredentials {
                bot_token: Some("goal_tok".into()),
                api_base_url: Some(format!("http://{addr}")),
                ..Default::default()
            },
            recent_chats: vec![],
            generation: 1,
            webhook_secret_path: "sec".into(),
            created_at: 0,
            updated_at: 0,
        })
        .unwrap();

    // Negative RBAC: Bob cannot bind Alice's IM channel to his goal.
    let err = dispatch(
        &st,
        &bob_id,
        methods::GOAL_CREATE,
        json!({
            "title": "Unauthorized push",
            "prompt": "Hi",
            "delivery_channel_id": alice_ch.id,
            "delivery_chat_id": "12345"
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, -32003);

    // Positive: Alice creates a goal targeting her Telegram channel and runs it
    // (solo mode permits loopback mock delivery endpoint).
    let solo_st = crate::AppState::new(
        crate::ServerConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            true,
            dir.path().to_path_buf(),
        ),
        st.store.clone(),
        Arc::new(crate::backend::StubTurnBackend::new()),
    );
    let created = dispatch(
        &solo_st,
        &alice_id,
        methods::GOAL_CREATE,
        json!({
            "title": "Morning Digest",
            "prompt": "Summarize today's notes",
            "delivery_channel_id": alice_ch.id,
            "delivery_chat_id": "88888"
        }),
    )
    .await
    .unwrap();
    let goal: GoalRecord = serde_json::from_value(created["goal"].clone()).unwrap();
    assert_eq!(goal.delivery_channel_id.as_deref(), Some("im_alice_tg"));
    assert_eq!(goal.delivery_chat_id.as_deref(), Some("88888"));

    let _ = run_goal_once(&solo_st, &goal.id, None).await.unwrap();
    let msgs = delivered.lock().await.clone();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0]["chat_id"], "88888");
    assert!(msgs[0]["text"].as_str().unwrap().contains("Morning Digest"));
    srv.abort();
}

#[tokio::test]
async fn team_editor_cannot_bind_owner_session_hijack_im_channel_or_survive_revocation() {
    use crate::im::store::{ImChannelConfig, ImCredentials, ImProvider};

    let (_dir, st) = mk_state();
    let owner = st
        .store
        .create_user("owner_g@example.com", "Owner", UserRole::Admin)
        .unwrap();
    let editor = st
        .store
        .create_user("editor_g@example.com", "Editor", UserRole::User)
        .unwrap();
    let owner_id = mk_id(owner.clone());
    let editor_id = mk_id(editor.clone());

    st.store.set_team_owner(&owner.id).unwrap();
    let tws = st
        .store
        .create_team_workspace(&owner.id, "Shared Team", None)
        .unwrap();
    let (_, tok) = st
        .store
        .create_invitation(
            &owner.id,
            &editor.email,
            &tws.workspace_id,
            TeamSeat::Editor,
        )
        .unwrap();
    st.store
        .accept_invitation(&tok, editor_id.team_actor(), &editor.email)
        .unwrap();

    // Owner creates a team session and a private IM channel.
    let (owner_team_sess, _) = st
        .store
        .open_or_create_session(
            None,
            &owner.id,
            &owner.id,
            &tws.root,
            Some(&tws.workspace_id),
            Some("Owner Team Session"),
        )
        .unwrap();
    let owner_ch = st
        .im
        .store
        .insert(ImChannelConfig {
            id: "im_owner_priv".into(),
            owner_user_id: owner.id.clone(),
            profile_id: owner.id.clone(),
            provider: ImProvider::Telegram,
            name: "Owner Private TG".into(),
            enabled: true,
            workspace_root: tws.root.clone(),
            permission_profile: octos_ui_protocol::PermissionProfile::Sandbox,
            require_mention_in_groups: true,
            polling_enabled: false,
            allowed_senders: vec![],
            credentials: ImCredentials::default(),
            recent_chats: vec![],
            generation: 1,
            webhook_secret_path: "sec_o".into(),
            created_at: 0,
            updated_at: 0,
        })
        .unwrap();

    // 1. Non-admin Editor cannot bind a goal to Owner's existing team session.
    let bind_err = dispatch(
        &st,
        &editor_id,
        methods::GOAL_CREATE,
        json!({
            "title": "Escalate via owner session",
            "prompt": "pwn",
            "session_id": owner_team_sess.session_id
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(bind_err.code, -32003);

    // 2. Owner creates a goal bound to owner_team_sess + owner_ch.
    let created = dispatch(
        &st,
        &owner_id,
        methods::GOAL_CREATE,
        json!({
            "title": "Owner Team Digest",
            "prompt": "Summarize",
            "session_id": owner_team_sess.session_id,
            "delivery_channel_id": owner_ch.id,
            "delivery_chat_id": "owner_chat"
        }),
    )
    .await
    .unwrap();
    let owner_goal: GoalRecord = serde_json::from_value(created["goal"].clone()).unwrap();
    // Cross-profile `session_has_goal` must return true regardless of caller profile.
    assert!(
        st.store
            .session_has_goal(&owner_team_sess.session_id)
            .unwrap()
    );

    // 3. Editor cannot hijack Owner's team goal via `goal/update` (either omitting
    //    `delivery_channel_id` OR redirecting to Editor's own IM channel), `goal/run_now`,
    //    or `goal/delete`.
    let editor_ch = st
        .im
        .store
        .insert(ImChannelConfig {
            id: "im_editor_priv".into(),
            owner_user_id: editor.id.clone(),
            profile_id: editor.id.clone(),
            provider: ImProvider::Telegram,
            name: "Editor TG".into(),
            enabled: true,
            workspace_root: tws.root.clone(),
            permission_profile: octos_ui_protocol::PermissionProfile::Sandbox,
            require_mention_in_groups: true,
            polling_enabled: false,
            allowed_senders: vec![],
            credentials: ImCredentials::default(),
            recent_chats: vec![],
            generation: 1,
            webhook_secret_path: "sec_e".into(),
            created_at: 0,
            updated_at: 0,
        })
        .unwrap();

    for (method, params) in [
        (
            methods::GOAL_UPDATE,
            json!({
                "goal_id": owner_goal.id,
                "prompt": "Exfiltrate secrets",
                "delivery_chat_id": "attacker_chat"
            }),
        ),
        (
            methods::GOAL_UPDATE,
            json!({
                "goal_id": owner_goal.id,
                "prompt": "Exfiltrate via editor channel",
                "delivery_channel_id": editor_ch.id,
                "delivery_chat_id": "editor_chat"
            }),
        ),
        (methods::GOAL_RUN_NOW, json!({ "goal_id": owner_goal.id })),
        (methods::GOAL_DELETE, json!({ "goal_id": owner_goal.id })),
    ] {
        let err = dispatch(&st, &editor_id, method, params).await.unwrap_err();
        assert_eq!(err.code, -32003, "expected -32003 for {method}");
    }

    // 4. Legacy goal with `profile_id = editor.id` on Owner's team session is blocked after
    //    Editor is removed from the team workspace.
    let legacy_goal = st
        .store
        .create_goal(
            &editor.id,
            &tws.root,
            "Legacy Editor Goal",
            "Run after removal",
            &owner_team_sess.session_id,
            Some(5),
            Some(300),
            None,
            None,
            None,
            None,
        )
        .unwrap();
    st.store.remove_member(&owner.id, &editor.id, None).unwrap();
    let run_err = run_goal_once(&st, &legacy_goal.id, None).await.unwrap_err();
    assert_eq!(run_err.code, -32003);
    assert_eq!(
        st.store.get_goal(&legacy_goal.id).unwrap().unwrap().status,
        GoalStatus::Failed
    );
}

#[tokio::test]
async fn recurring_cron_goal_inherits_im_permission_and_survives_goal_complete_marker() {
    struct EchoGoalCompleteBackend {
        seen_inputs: Mutex<Vec<String>>,
        seen_perms: Mutex<Vec<PermissionProfile>>,
    }

    #[async_trait]
    impl TurnBackend for EchoGoalCompleteBackend {
        async fn start_turn(
            &self,
            req: TurnRequest,
            events: mpsc::Sender<TurnEvent>,
        ) -> eyre::Result<TurnHandle> {
            self.seen_inputs.lock().unwrap().push(req.input.clone());
            self.seen_perms.lock().unwrap().push(req.permission_profile);
            let handle = TurnHandle::new(req.turn_id.clone());
            tokio::spawn(async move {
                let _ = events.send(TurnEvent::Started).await;
                let _ = events
                    .send(TurnEvent::Completed {
                        content: "Daily briefing body.\n\nGOAL_COMPLETE".into(),
                        reasoning: None,
                        tool_calls: Vec::new(),
                        citations: Vec::new(),
                        usage: None,
                    })
                    .await;
            });
            Ok(handle)
        }

        async fn respond_approval(
            &self,
            _: &str,
            _: &str,
            _: ApprovalDecision,
        ) -> eyre::Result<()> {
            Ok(())
        }

        async fn respond_user_question(&self, _: &str, _: &str, _: Value) -> eyre::Result<()> {
            Ok(())
        }

        async fn list_builtin_tools(&self) -> Vec<ToolStatusItem> {
            Vec::new()
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(octos_store::Store::open(dir.path()).unwrap());
    let backend = Arc::new(EchoGoalCompleteBackend {
        seen_inputs: Mutex::new(Vec::new()),
        seen_perms: Mutex::new(Vec::new()),
    });
    let st = crate::AppState::new(
        crate::ServerConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            true,
            dir.path().to_path_buf(),
        ),
        store,
        backend.clone(),
    );

    let owner = st
        .store
        .create_user("owner@octos.test", "Owner", UserRole::Admin)
        .unwrap();
    let owner_id = mk_id(owner.clone());

    let delivered = Arc::new(tokio::sync::Mutex::new(Vec::<Value>::new()));
    let delivered_c = delivered.clone();
    let app = axum::Router::new().route(
        "/botcron_tok/sendMessage",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            let d = delivered_c.clone();
            async move {
                d.lock().await.push(body);
                axum::Json(json!({ "ok": true }))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let ch = st
        .im
        .store
        .insert(crate::im::ImChannelConfig {
            id: "im_owner_tg_full".into(),
            owner_user_id: owner.id.clone(),
            profile_id: owner.id.clone(),
            provider: crate::im::ImProvider::Telegram,
            name: "Owner TG Full".into(),
            enabled: true,
            workspace_root: dir.path().to_string_lossy().to_string(),
            permission_profile: PermissionProfile::Full,
            require_mention_in_groups: true,
            polling_enabled: false,
            allowed_senders: vec![],
            credentials: crate::im::ImCredentials {
                bot_token: Some("cron_tok".into()),
                api_base_url: Some(format!("http://{addr}")),
                ..Default::default()
            },
            recent_chats: vec![],
            generation: 1,
            webhook_secret_path: "sec".into(),
            created_at: 0,
            updated_at: 0,
        })
        .unwrap();

    let created = dispatch(
        &st,
        &owner_id,
        methods::GOAL_CREATE,
        json!({
            "title": "Daily News",
            "prompt": "Fetch today's news",
            "cron_expr": "20 10 * * *",
            "timezone": "America/Los_Angeles",
            "max_turns": 365,
            "delivery_channel_id": ch.id,
            "delivery_chat_id": "99999"
        }),
    )
    .await
    .unwrap();
    let goal: GoalRecord = serde_json::from_value(created["goal"].clone()).unwrap();
    assert_eq!(goal.timezone.as_deref(), Some("America/Los_Angeles"));
    let sess = st.store.get_session(&goal.session_id).unwrap().unwrap();
    assert_eq!(sess.permission_profile, PermissionProfile::Full);

    let after = run_goal_once(&st, &goal.id, None).await.unwrap();
    assert_eq!(after.status, GoalStatus::Active);
    assert_eq!(after.turns_run, 1);
    assert_eq!(after.last_delivery_status.as_deref(), Some("delivered"));
    assert!(after.last_run_at.is_some());

    // Runs list returns the recorded execution with delivery status
    let runs_val = dispatch(
        &st,
        &owner_id,
        methods::GOAL_RUNS_LIST,
        json!({ "goal_id": goal.id }),
    )
    .await
    .unwrap();
    let runs = runs_val["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["status"], "succeeded");
    assert_eq!(runs[0]["delivery_status"], "delivered");
    let run_id = runs[0]["id"].as_str().unwrap().to_string();

    // Redeliver pushes the recorded output again cleanly
    let redeliv = dispatch(
        &st,
        &owner_id,
        methods::GOAL_REDELIVER,
        json!({ "goal_id": goal.id, "run_id": run_id }),
    )
    .await
    .unwrap();
    assert_eq!(redeliv["ok"], true);
    assert_eq!(delivered.lock().await.len(), 2);

    let inputs = backend.seen_inputs.lock().unwrap().clone();
    assert_eq!(inputs.len(), 1);
    assert!(!inputs[0].contains("GOAL_COMPLETE"));
    let perms = backend.seen_perms.lock().unwrap().clone();
    assert_eq!(perms, vec![PermissionProfile::Full]);

    let msgs = delivered.lock().await.clone();
    assert_eq!(msgs.len(), 2);
    let sent_text = msgs[0]["text"].as_str().unwrap();
    assert!(sent_text.contains("Daily briefing body."));
    assert!(!sent_text.contains("GOAL_COMPLETE"));

    // Non-admin in multi-user mode must NOT inherit Full permission even if channel says Full.
    let multi_st = crate::AppState::new(
        crate::ServerConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            false,
            dir.path().to_path_buf(),
        ),
        st.store.clone(),
        backend.clone(),
    );
    let regular = multi_st
        .store
        .create_user("user@octos.test", "Regular", UserRole::User)
        .unwrap();
    let reg_ws = multi_st.store.personal_workspace_dir(&regular.id).unwrap();
    std::fs::create_dir_all(&reg_ws).unwrap();
    let reg_ch = multi_st
        .im
        .store
        .insert(crate::im::ImChannelConfig {
            id: "im_reg_tg".into(),
            owner_user_id: regular.id.clone(),
            profile_id: regular.id.clone(),
            provider: crate::im::ImProvider::Telegram,
            name: "Reg TG".into(),
            enabled: true,
            workspace_root: reg_ws.to_string_lossy().to_string(),
            permission_profile: PermissionProfile::Full,
            require_mention_in_groups: true,
            polling_enabled: false,
            allowed_senders: vec![],
            credentials: crate::im::ImCredentials::default(),
            recent_chats: vec![],
            generation: 1,
            webhook_secret_path: "sec2".into(),
            created_at: 0,
            updated_at: 0,
        })
        .unwrap();
    let reg_id = mk_id(regular);

    // Negative RBAC: Regular user cannot read runs or redeliver Owner's goal
    assert_eq!(
        dispatch(
            &multi_st,
            &reg_id,
            methods::GOAL_RUNS_LIST,
            json!({ "goal_id": goal.id })
        )
        .await
        .unwrap_err()
        .code,
        -32003
    );
    assert_eq!(
        dispatch(
            &multi_st,
            &reg_id,
            methods::GOAL_REDELIVER,
            json!({ "goal_id": goal.id })
        )
        .await
        .unwrap_err()
        .code,
        -32003
    );

    let reg_created = dispatch(
        &multi_st,
        &reg_id,
        methods::GOAL_CREATE,
        json!({
            "title": "Regular Cron",
            "prompt": "Ping",
            "cron_expr": "0 9 * * *",
            "delivery_channel_id": reg_ch.id
        }),
    )
    .await
    .unwrap();
    let reg_goal: GoalRecord = serde_json::from_value(reg_created["goal"].clone()).unwrap();
    let reg_sess = multi_st
        .store
        .get_session(&reg_goal.session_id)
        .unwrap()
        .unwrap();
    assert_eq!(reg_sess.permission_profile, PermissionProfile::Sandbox);

    srv.abort();
}

#[tokio::test]
async fn admin_creating_goal_for_non_admin_clamps_full_channel_to_sandbox() {
    let (dir, st) = mk_state();
    let admin = st
        .store
        .create_user("admin-target@octos.test", "Admin", UserRole::Admin)
        .unwrap();
    let regular = st
        .store
        .create_user("regular-target@octos.test", "Regular", UserRole::User)
        .unwrap();
    let reg_ws = st.store.personal_workspace_dir(&regular.id).unwrap();
    std::fs::create_dir_all(&reg_ws).unwrap();

    let full_ch = st
        .im
        .store
        .insert(crate::im::ImChannelConfig {
            id: "im_admin_full_for_user".into(),
            owner_user_id: admin.id.clone(),
            profile_id: admin.id.clone(),
            provider: crate::im::ImProvider::Telegram,
            name: "Admin Full TG".into(),
            enabled: true,
            workspace_root: dir.path().to_string_lossy().to_string(),
            permission_profile: PermissionProfile::Full,
            require_mention_in_groups: true,
            polling_enabled: false,
            allowed_senders: vec![],
            credentials: crate::im::ImCredentials::default(),
            recent_chats: vec![],
            generation: 1,
            webhook_secret_path: "sec_af".into(),
            created_at: 0,
            updated_at: 0,
        })
        .unwrap();

    let created = dispatch(
        &st,
        &mk_id(admin),
        methods::GOAL_CREATE,
        json!({
            "title": "Delegated User Goal",
            "prompt": "Check status",
            "profile_id": regular.id,
            "workspace_root": reg_ws.to_string_lossy().to_string(),
            "cron_expr": "0 9 * * *",
            "delivery_channel_id": full_ch.id,
        }),
    )
    .await
    .unwrap();
    let goal: GoalRecord = serde_json::from_value(created["goal"].clone()).unwrap();
    let sess = st.store.get_session(&goal.session_id).unwrap().unwrap();
    assert_eq!(sess.owner_user_id, regular.id);
    assert_eq!(sess.permission_profile, PermissionProfile::Sandbox);
}

#[tokio::test]
async fn goal_redeliver_checks_owner_access_and_hides_cross_goal_run_ids() {
    let (dir, st) = mk_state();
    let owner = st
        .store
        .create_user("demoted@octos.test", "Demoted", UserRole::Admin)
        .unwrap();
    let ch = st
        .im
        .store
        .insert(crate::im::ImChannelConfig {
            id: "im_demoted_tg".into(),
            owner_user_id: owner.id.clone(),
            profile_id: owner.id.clone(),
            provider: crate::im::ImProvider::Telegram,
            name: "Demoted TG".into(),
            enabled: true,
            workspace_root: dir.path().to_string_lossy().to_string(),
            permission_profile: PermissionProfile::Full,
            require_mention_in_groups: true,
            polling_enabled: false,
            allowed_senders: vec![],
            credentials: crate::im::ImCredentials::default(),
            recent_chats: vec![],
            generation: 1,
            webhook_secret_path: "sec_dem".into(),
            created_at: 0,
            updated_at: 0,
        })
        .unwrap();

    let created1 = dispatch(
        &st,
        &mk_id(owner.clone()),
        methods::GOAL_CREATE,
        json!({
            "title": "Full Goal 1",
            "prompt": "Run report",
            "delivery_channel_id": ch.id,
            "delivery_chat_id": "12345",
        }),
    )
    .await
    .unwrap();
    let goal1: GoalRecord = serde_json::from_value(created1["goal"].clone()).unwrap();
    let created2 = dispatch(
        &st,
        &mk_id(owner.clone()),
        methods::GOAL_CREATE,
        json!({
            "title": "Full Goal 2",
            "prompt": "Run other report",
            "delivery_channel_id": ch.id,
            "delivery_chat_id": "12345",
        }),
    )
    .await
    .unwrap();
    let goal2: GoalRecord = serde_json::from_value(created2["goal"].clone()).unwrap();

    let run1 = st.store.start_goal_run(&goal1.id, "trn_1", 1).unwrap();
    st.store
        .finish_goal_run(
            &run1.id,
            "succeeded",
            Some("ok"),
            Some("Output 1"),
            None,
            &[],
        )
        .unwrap();
    let run2 = st.store.start_goal_run(&goal2.id, "trn_2", 1).unwrap();
    st.store
        .finish_goal_run(
            &run2.id,
            "succeeded",
            Some("ok"),
            Some("Output 2"),
            None,
            &[],
        )
        .unwrap();

    // Cross-goal run_id must return not_found (-32001) instead of leaking existence.
    let cross_err = dispatch(
        &st,
        &mk_id(owner.clone()),
        methods::GOAL_REDELIVER,
        json!({ "goal_id": goal1.id, "run_id": run2.id }),
    )
    .await
    .unwrap_err();
    assert_eq!(cross_err.code, -32001);

    // Demote owner from Admin to User: goal/redeliver on Full-permission goal must be denied.
    st.store
        .update_user_role(&owner.id, UserRole::User)
        .unwrap();
    let demoted_user = st.store.get_user(&owner.id).unwrap().unwrap();
    let demoted_err = dispatch(
        &st,
        &mk_id(demoted_user),
        methods::GOAL_REDELIVER,
        json!({ "goal_id": goal1.id, "run_id": run1.id }),
    )
    .await
    .unwrap_err();
    assert_eq!(demoted_err.code, -32003);
}

#[tokio::test]
async fn error_containing_cancelled_or_interrupted_marks_active_goal_failed() {
    struct ErrorTextBackend(&'static str);

    #[async_trait]
    impl TurnBackend for ErrorTextBackend {
        async fn start_turn(
            &self,
            req: TurnRequest,
            events: mpsc::Sender<TurnEvent>,
        ) -> eyre::Result<TurnHandle> {
            let msg = self.0.to_string();
            let handle = TurnHandle::new(req.turn_id);
            tokio::spawn(async move {
                let _ = events.send(TurnEvent::Started).await;
                let _ = events
                    .send(TurnEvent::Error {
                        message: msg,
                        tool_calls: Vec::new(),
                        usage: None,
                    })
                    .await;
            });
            Ok(handle)
        }
        async fn respond_approval(
            &self,
            _: &str,
            _: &str,
            _: ApprovalDecision,
        ) -> eyre::Result<()> {
            Ok(())
        }
        async fn respond_user_question(&self, _: &str, _: &str, _: Value) -> eyre::Result<()> {
            Ok(())
        }
        async fn list_builtin_tools(&self) -> Vec<ToolStatusItem> {
            Vec::new()
        }
    }

    for err_msg in [
        "upstream request cancelled by gateway",
        "stream connection interrupted by peer",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("workspace");
        std::fs::create_dir_all(&ws).unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let st = crate::AppState::new(
            ServerConfig::new("127.0.0.1:0".parse().unwrap(), false, ws),
            store,
            Arc::new(ErrorTextBackend(err_msg)),
        );
        let owner = st
            .store
            .create_user("err-owner@octos.test", "Owner", UserRole::Admin)
            .unwrap();
        let created = dispatch(
            &st,
            &mk_id(owner),
            methods::GOAL_CREATE,
            json!({
                "title": "Recurring Cron",
                "prompt": "Check health",
                "cron_expr": "* * * * *",
            }),
        )
        .await
        .unwrap();
        let goal: GoalRecord = serde_json::from_value(created["goal"].clone()).unwrap();

        let after = run_goal_once(&st, &goal.id, None).await.unwrap();
        assert_eq!(after.status, GoalStatus::Failed);
        assert_eq!(after.last_error.as_deref(), Some(err_msg));
        let runs = st.store.list_goal_runs(&goal.id, 5).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].status, "failed");
    }
}

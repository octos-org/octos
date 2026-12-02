#[path = "ui_protocol_test_support.rs"]
pub(crate) mod test_support;
use self::test_support::*;
use super::*;
// `UiProtocolContractStores`'s audit writer moved with the contract stores to
// `crate::approvals_audit`; the parent module no longer imports these two names
// directly, so name them here.
use octos_core::ui_protocol::{
    ApprovalDecision, ApprovalId, ApprovalRespondParams, PreviewId, QuestionId, UserQuestionAnswer,
};

struct GenericInterruptFixture {
    _dir: tempfile::TempDir,
    owner: Arc<octos_agent::TaskSupervisor>,
    replica: Arc<octos_agent::TaskSupervisor>,
    store: crate::session_actor::SessionTaskQueryStore,
    session_id: SessionKey,
    task_id: String,
    _owner_liveness: octos_agent::TaskTerminalGuard,
}

fn generic_interrupt_fixture() -> GenericInterruptFixture {
    let dir = tempfile::tempdir().unwrap();
    let ledger = dir.path().join("tasks.jsonl");
    let session_id = SessionKey::new("api", "interrupt-owner");
    let owner = Arc::new(octos_agent::TaskSupervisor::new());
    owner.enable_persistence(&ledger).unwrap();
    let task_id = owner.register("run_pipeline", "call-owner", Some("api:interrupt-owner"));
    owner.mark_running(&task_id);
    let owner_liveness = octos_agent::TaskTerminalGuard::new(Arc::clone(&owner), task_id.clone());

    // A later turn restores a read-only projection of the still-live task.
    let replica = Arc::new(octos_agent::TaskSupervisor::new());
    replica.enable_persistence(&ledger).unwrap();
    let store = crate::session_actor::SessionTaskQueryStore::default();
    store.register(&session_id, &owner, dir.path());
    store.register(&session_id, &replica, dir.path());
    GenericInterruptFixture {
        _dir: dir,
        owner,
        replica,
        store,
        session_id,
        task_id,
        _owner_liveness: owner_liveness,
    }
}

#[tokio::test]
async fn generic_interrupt_preserves_the_execution_owners_terminal_state() {
    use octos_agent::TaskStatus::{Cancelled, Completed, Running};
    for terminal in [Cancelled, Completed] {
        let fixture = generic_interrupt_fixture();
        let status = |supervisor: &octos_agent::TaskSupervisor| {
            supervisor.get_task(&fixture.task_id).unwrap().status
        };
        assert_eq!(status(&fixture.replica), Running);
        let owner_token = fixture.owner.cancel_token(&fixture.task_id);
        let (finish_tx, finish_rx) = tokio::sync::oneshot::channel();
        let owner = Arc::clone(&fixture.owner);
        let task_id = fixture.task_id.clone();
        let producer = tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = owner_token.cancelled() => Cancelled,
                _ = finish_rx => {
                    owner.mark_completed(&task_id, Vec::new());
                    Completed
                }
            }
        });
        tokio::task::yield_now().await;
        let interrupt = || {
            cancel_session_spawn_only_tasks(
                Some(&fixture.store),
                &fixture.replica,
                &fixture.session_id,
            )
        };
        if terminal == Cancelled {
            interrupt();
            interrupt();
        }
        finish_tx.send(()).unwrap();
        assert_eq!(producer.await.unwrap(), terminal);
        if terminal == Completed {
            interrupt();
        }
        assert_eq!(status(&fixture.owner), terminal);
        assert_eq!(status(&fixture.replica), Running);
        fixture.replica.refresh_from_persistence().unwrap();
        assert_eq!(status(&fixture.replica), terminal);
    }
}

#[tokio::test]
async fn queued_skill_action_starts_only_under_its_admitted_permissions() {
    use octos_agent::TaskStatus::{Cancelled, Completed};
    let directory = tempfile::tempdir().unwrap();
    let cache = crate::runtime::SessionRuntimeCache::new(2, Duration::from_secs(60));
    let session = SessionKey::new("api", "queued");
    let mut registry = octos_agent::ToolRegistry::new();
    registry.register(octos_agent::tools::UpdatePlanTool);
    let registry = Arc::new(registry);
    let action = serde_json::from_value(json!({
        "id": "plan", "label": "Plan", "binding": {"type": "tool", "tool": "update_plan"}
    }))
    .unwrap();
    let context = SkillActionExecutionContext {
        tool_context: octos_agent::tools::ToolContext::zero(),
        approval_requester: None,
    };
    for changed in [false, true] {
        let generation = cache.watch_session_generation(&session);
        let (_, jobs) = enqueue_background_skill_action_jobs(
            &action,
            "test",
            &registry,
            directory.path(),
            None,
            "main",
            &session,
            json!({}),
            &context,
        )
        .unwrap();
        let job = jobs.into_iter().next().unwrap();
        let supervisor = registry.supervisor();
        let id = job.task_id.clone();
        if changed {
            cache.invalidate_session(&session).await;
        }
        cache.invalidate_idle().await;
        run_background_skill_action_job(registry.clone(), job, &generation).await;
        let expected = if changed { Cancelled } else { Completed };
        assert_eq!(supervisor.get_task(&id).unwrap().status, expected);
        assert_eq!(supervisor.cancel_token(&id).is_cancelled(), changed);
    }
}

#[test]
fn spec_section6_catalog_lists_every_advertised_method() {
    fn is_method_char(c: char) -> bool {
        // `.` is part of a method token (dotted M12 names like
        // `session/status.get`), NOT a boundary — otherwise a drifted
        // `session/status.get.v2` catalog entry would still satisfy the
        // advertised `session/status.get`.
        c.is_ascii_alphanumeric() || c == '_' || c == '/' || c == '.'
    }
    // Bounded substring match within an entry's method-token head, so
    // `artifact/list` is not satisfied by `agent/artifact/list`; backticks,
    // commas, and spaces are all boundaries.
    fn head_has_method(head: &str, method: &str) -> bool {
        let bytes = head.as_bytes();
        let mut from = 0;
        while let Some(rel) = head[from..].find(method) {
            let i = from + rel;
            let before_ok = i == 0 || !is_method_char(bytes[i - 1] as char);
            let after = i + method.len();
            let after_ok = after >= bytes.len() || !is_method_char(bytes[after] as char);
            if before_ok && after_ok {
                return true;
            }
            from = i + 1;
        }
        false
    }

    // A method counts as cataloged only when it appears in the method-token
    // HEAD of a `- ` list entry — the entry's first line PLUS any indented
    // continuation lines, truncated at the first description delimiter (`(`
    // annotation or `—` prose). Grouped entries wrap their comma-separated
    // method list across continuation lines, so those must be folded in;
    // but a method named only inside another entry's parenthetical/prose
    // (e.g. `session/hydrate` inside the `session/rollback` bullet) must NOT
    // count, or genuine drift for that method would hide.
    fn catalog_lists(section: &str, method: &str) -> bool {
        fn head(entry: &str) -> &str {
            let cut = [entry.find('('), entry.find('—')]
                .into_iter()
                .flatten()
                .min()
                .unwrap_or(entry.len());
            &entry[..cut]
        }
        let mut entries: Vec<String> = Vec::new();
        let mut current: Option<String> = None;
        for line in section.lines() {
            let trimmed = line.trim_start();
            if let Some(rest) = trimmed.strip_prefix("- ") {
                if let Some(entry) = current.take() {
                    entries.push(entry);
                }
                current = Some(rest.to_string());
            } else if !trimmed.is_empty() && line.starts_with(char::is_whitespace) {
                // Continuation of the active grouped entry, if any.
                if let Some(entry) = current.as_mut() {
                    entry.push(' ');
                    entry.push_str(trimmed);
                }
            } else {
                // Blank / non-indented line ends the active entry.
                if let Some(entry) = current.take() {
                    entries.push(entry);
                }
            }
        }
        if let Some(entry) = current.take() {
            entries.push(entry);
        }
        entries
            .iter()
            .any(|entry| head_has_method(head(entry), method))
    }

    let spec_path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../api/OCTOS_UI_PROTOCOL_V1_SPEC_2026-04-24.md"
    );
    let spec = std::fs::read_to_string(spec_path)
        .unwrap_or_else(|e| panic!("cannot read UI Protocol spec at {spec_path}: {e}"));

    // Slice the §6 catalog: its header up to the next top-level section.
    let start = spec
        .find("## 6. Envelope Model")
        .expect("UI Protocol spec is missing `## 6. Envelope Model`");
    let rest = &spec[start..];
    // Bound §6 at the NEXT top-level (`## `) heading, whatever its number
    // or title. Hardcoding `## 7.` would fail OPEN if §7 is ever renamed or
    // renumbered — the slice would run to end-of-spec, and later semantic
    // sections repeat these method names in list entries, so a deleted §6
    // entry could still be satisfied. Fail closed: §6 must be followed by
    // another top-level section.
    let end = rest
        .find("\n## ")
        .expect("UI Protocol spec §6 must be followed by a `## ` section heading");
    let section6 = &rest[..end];

    let missing: Vec<&str> = octos_core::ui_protocol::UI_PROTOCOL_COMMAND_METHODS
        .iter()
        .chain(octos_core::ui_protocol::UI_PROTOCOL_NOTIFICATION_METHODS.iter())
        .chain(octos_core::ui_protocol::UI_PROTOCOL_FIRST_SERVER_METHODS.iter())
        .chain(APPUI_EXTRA_METHODS.iter())
        .copied()
        .filter(|method| !catalog_lists(section6, method))
        .collect();

    assert!(
        missing.is_empty(),
        "UI Protocol spec §6 catalog is missing advertised method(s): {missing:?}\n\
             Add them under `## 6. Envelope Model` in \
             api/OCTOS_UI_PROTOCOL_V1_SPEC_2026-04-24.md — the catalog is a \
             hand-maintained mirror and must stay a superset of \
             UI_PROTOCOL_COMMAND_METHODS / UI_PROTOCOL_NOTIFICATION_METHODS / \
             UI_PROTOCOL_FIRST_SERVER_METHODS / APPUI_EXTRA_METHODS."
    );
}

fn local_profile_state(dir: &Path) -> AppState {
    AppState {
        profile_store: Some(Arc::new(
            crate::profiles::ProfileStore::open_unified(dir).unwrap(),
        )),
        user_store: Some(Arc::new(crate::user_store::UserStore::open(dir).unwrap())),
        deployment_mode: crate::config::DeploymentMode::Local,
        // Solo profile creation is opt-in; the TUI/WS tests exercise the
        // supported path, so enable it here.
        solo_login_enabled: true,
        ..AppState::empty_for_tests()
    }
}

// ===========================================================================
// #2166 — typed AppUI inference-parameter schema (reject / round-trip /
// ownership). The old schema silently DROPPED any extra field the client
// sent (temperature, top_p, max_output_tokens, context_window, nested
// reasoning objects) while answering `applied: true`.
// ===========================================================================

fn local_profile_state_with_sessions(dir: &Path) -> Arc<AppState> {
    Arc::new(AppState {
        sessions: Some(Arc::new(tokio::sync::Mutex::new(
            octos_bus::SessionManager::open(dir).expect("session manager"),
        ))),
        ..local_profile_state(dir)
    })
}

fn local_profile_params(
    name: &str,
    username: &str,
    email: &str,
) -> octos_core::ui_protocol::ProfileLocalCreateParams {
    octos_core::ui_protocol::ProfileLocalCreateParams {
        requested_id: None,
        name: name.into(),
        username: username.into(),
        email: email.into(),
        make_default: None,
    }
}

#[test]
fn stdio_capabilities_omit_auth_bound_methods_and_report_unsupported() {
    // M18 conformance (e2e/fixtures/appui-conformance/README.md): stdio must
    // not advertise auth-bound methods it will refuse; each is explicitly
    // reported as unsupported instead. WebSocket keeps the real auth chain.
    let state = AppState::empty_for_tests();
    let websocket = ConnectionUiFeatures::default().advertised_capabilities(&state);
    let stdio = ConnectionUiFeatures::stdio_defaults().advertised_capabilities(&state);
    for method in APPUI_STDIO_AUTH_BOUND_UNAVAILABLE_METHODS {
        assert!(
            websocket.supports_method(method),
            "websocket keeps {method}"
        );
        assert!(!stdio.supports_method(method), "stdio omits {method}");
        assert!(
            stdio.unsupported_report(method).is_some(),
            "stdio explicitly reports {method} unsupported"
        );
    }
}

#[tokio::test]
async fn stdio_multi_profile_open_status_reads_isolated_runtime_policy_stamps() {
    let dir = tempfile::tempdir().unwrap();
    let state = local_profile_state_with_sessions(dir.path());
    create_test_profile(&state, "Ada Lovelace", "ada", "ada@example.com");
    create_test_profile(&state, "Grace Hopper", "grace", "grace@example.com");

    let ledger = UiProtocolLedger::new(16);
    let approvals = PendingApprovalStore::default();
    let features = ConnectionUiFeatures::stdio_defaults();
    let ada_session = SessionKey::with_profile_topic("ada", "local", "tui-a", "coding");
    let grace_session = SessionKey::with_profile_topic("grace", "local", "tui-b", "coding");

    for session_id in [ada_session.clone(), grace_session.clone()] {
        let profile_id = session_id.profile_id().expect("profile-qualified session");
        let outcome = open_session_result(
            &state,
            &ledger,
            &approvals,
            &PendingQuestionStore::default(),
            ConnectionId::next(),
            Some(profile_id),
            None,
            features,
            test_open_params(session_id.clone(), None),
        )
        .await
        .expect("profile-qualified session/open succeeds");
        assert_eq!(
            outcome.result.opened.active_profile_id.as_deref(),
            Some(profile_id)
        );
    }

    let ada_status = raw_session_status_result(
        &state,
        &RpcRequest::<Value>::new(
            "ada-status",
            APPUI_METHOD_SESSION_STATUS_READ,
            json!({ "session_id": ada_session }),
        ),
        features,
        None,
        Some("grace"),
    )
    .await
    .expect("ada status");
    let grace_status = raw_session_status_result(
        &state,
        &RpcRequest::<Value>::new(
            "grace-status",
            APPUI_METHOD_SESSION_STATUS_READ,
            json!({ "session_id": grace_session }),
        ),
        features,
        None,
        Some("ada"),
    )
    .await
    .expect("grace status");

    assert_eq!(ada_status["profile_id"], json!("ada"));
    assert_eq!(
        ada_status["runtime_policy_stamp"]["profile_id"],
        json!("ada")
    );
    assert_eq!(grace_status["profile_id"], json!("grace"));
    assert_eq!(
        grace_status["runtime_policy_stamp"]["profile_id"],
        json!("grace")
    );
}

/// #436 P1 #1 — on reconnect the peer opens under a NEW client-chosen wire key;
/// a queued injection must be RE-HOMED to the new session, not stranded on the
/// closed one.
#[tokio::test]
async fn peer_send_input_rehomes_to_reopened_peer_wire_on_reconnect() {
    use crate::autonomy::agent_orchestrator::PeerSendInputEnqueueOutcome;
    let orchestrator = default_agent_orchestrator();
    let profile_id = "test-peer-reconnect-rehome";
    let slug = "reconnect-peer";
    let s1 = SessionKey::with_profile_topic(profile_id, "api", "conn-1", &format!("peer-{slug}"));
    let s2 = SessionKey::with_profile_topic(profile_id, "api", "conn-2", &format!("peer-{slug}"));
    // An empty state has no registered profile runtime, so the close-marker
    // skip is a no-op here — retarget behaves exactly as before this fix.
    let state = Arc::new(AppState::empty_for_tests());

    // Peer opens as S1; an injection is queued against S1.
    register_peer_wire_session(&state, &s1);
    let outcome = orchestrator.enqueue_peer_send_input_continuation(
        &s1,
        profile_id,
        slug,
        "call-x",
        "resume work",
        Some(r#"["review/round-2.md"]"#.to_owned()),
    );
    assert_eq!(outcome, PeerSendInputEnqueueOutcome::Queued);
    assert_eq!(
        orchestrator.pending_continuation_count_for_session_for_test(&s1, profile_id),
        1
    );

    // Peer reopens as a NEW wire key S2 → the stranded injection is re-homed.
    register_peer_wire_session(&state, &s2);
    assert_eq!(
        orchestrator.pending_continuation_count_for_session_for_test(&s1, profile_id),
        0,
        "the injection must not remain stranded on the closed S1",
    );
    assert_eq!(
        orchestrator.pending_continuation_count_for_session_for_test(&s2, profile_id),
        1,
        "the injection must be re-homed to the reopened S2",
    );
    assert_eq!(
        peer_wire_registry().resolve(&peer_wire_key(profile_id, slug)),
        Some(s2.clone()),
        "registry reflects latest-wins wire",
    );
    // The re-homed continuation still renders the original text verbatim.
    let drained = orchestrator.drain_ready_continuations_for_session(
        &s2,
        profile_id,
        crate::autonomy::master_continuation_scheduler::MasterContinuationRuntimeState::idle(),
        8,
    );
    assert_eq!(drained.len(), 1);
    assert_eq!(master_continuation_prompt(&drained[0]), "resume work");
    // ...and still carries the files its task declared.
    assert_eq!(
        drained[0]
            .metadata
            .get(crate::autonomy::agent_orchestrator::PEER_SEND_INPUT_META_INPUTS)
            .map(String::as_str),
        Some(r#"["review/round-2.md"]"#)
    );
}

// ---------------------------------------------------------------------------
// #2067 — cross-profile goal frames must not cross the profile scope filter.
//
// `SessionGoalUpdated` / `SessionGoalCleared` are appended DURABLY (the
// `record_autonomy_rpc_evidence` -> `send_notification_durable` path at the raw
// autonomy RPC dispatch), so they reach every connection subscribed to the wire
// session key through all three delivery boundaries: the `replay.retain` in
// `open_session_result`, the session/open replay send loop, and the live
// forwarder pump. Before the fix all three passed them through `_ => true`.
// ---------------------------------------------------------------------------

/// Drain every frame `handle_session_open` queued, up to and including the
/// `session/open` NOTIFICATION it direct-sends last (distinguished from the
/// RPC result frame by having no `id`). Frames the replay loop filtered out
/// simply never appear.
async fn drain_session_open_frames(rx: &mut mpsc::Receiver<WsMessage>) -> Vec<Value> {
    let mut frames = Vec::new();
    loop {
        let frame = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("session/open frames arrive within the timeout")
            .expect("ws stays open");
        let WsMessage::Text(text) = &frame else {
            panic!("expected a text frame, got {frame:?}");
        };
        let value: Value = serde_json::from_str(text).expect("json frame");
        let opened = value.get("id").is_none()
            && value.get("method").and_then(Value::as_str)
                == Some(octos_core::ui_protocol::methods::SESSION_OPEN);
        frames.push(value);
        if opened {
            return frames;
        }
    }
}

/// Read the next frame, or `None` when nothing arrives within `ms`.
async fn next_frame_within(rx: &mut mpsc::Receiver<WsMessage>, ms: u64) -> Option<Value> {
    match tokio::time::timeout(std::time::Duration::from_millis(ms), rx.recv()).await {
        Ok(Some(WsMessage::Text(text))) => Some(serde_json::from_str(&text).expect("json frame")),
        Ok(other) => panic!("expected a text frame, got {other:?}"),
        Err(_) => None,
    }
}

/// #2067 round 2 (H4) — `session/open` is ledger-appended for BROADCAST
/// (`open_session_result` tags it with the opening connection id precisely so
/// other connections observe it), and it carries `workspace_root`, the context
/// snapshot and pane snapshots. On a shared wire key those are another
/// tenant's paths and buffers.
///
/// Filtering it cannot starve its own opener: the opener's forwarder skips the
/// broadcast copy via `from_connection`, and its own frame arrives through the
/// UNFILTERED `send_ledger_event_durable` direct send at the end of
/// `handle_session_open`. And the scopes agree by construction —
/// `active_profile_id` is the same `Option` that `ledger_profile_id` is
/// `unwrap_or(_main)`-ed from, which is exactly how this filter normalizes.
#[tokio::test]
async fn should_drop_cross_profile_session_opened_frames_when_connection_scopes_another_profile() {
    let temp = tempfile::tempdir().expect("tempdir");
    let state = local_profile_state_with_sessions(temp.path());
    create_test_profile(&state, "Alpha Owner", "alpha", "alpha@example.com");
    create_test_profile(&state, "Beta Owner", "beta", "beta@example.com");

    let (ws, mut rx) = ws_connection_for_test(64);
    let ledger = Arc::new(UiProtocolLedger::new(64));
    let approvals = PendingApprovalStore::default();
    let questions = PendingQuestionStore::default();
    let forwarders: SharedLiveForwarders = Arc::new(tokio::sync::Mutex::new(HashMap::new()));
    let session_id = SessionKey("web-shared-opened".into());

    let beta_opened = |workspace_root: &str| {
        UiNotification::SessionOpened(SessionOpened {
            session_id: session_id.clone(),
            active_profile_id: Some("beta".to_owned()),
            workspace_root: Some(workspace_root.to_owned()),
            context: None,
            context_state: None,
            cursor: None,
            panes: None,
            capabilities: UiProtocolCapabilities::first_server_slice(),
            reasoning_effort: None,
            accepted_client_commands: None,
            work_mode: None,
        })
    };

    // Beta opened this shared key first; its open frame is durable history.
    ledger.append_notification(beta_opened("/home/beta/secret-workspace"));

    let opened = handle_session_open(
        &ws,
        &state,
        &ledger,
        &approvals,
        &questions,
        &forwarders,
        Some("alpha"),
        Some("alpha"),
        ConnectionUiFeatures::default(),
        "open-alpha-shared".into(),
        open_params_from_seq0(&session_id),
        false,
    )
    .await;
    assert!(opened, "alpha must be able to open the shared session");

    // The drain stops at the first `session/open` NOTIFICATION. Alpha must see
    // exactly one — its own — and never beta's workspace root.
    let frames = drain_session_open_frames(&mut rx).await;
    let opened_frames: Vec<&Value> = frames
        .iter()
        .filter(|frame| {
            frame.get("id").is_none()
                && frame.get("method").and_then(Value::as_str)
                    == Some(octos_core::ui_protocol::methods::SESSION_OPEN)
        })
        .collect();
    assert_eq!(
        opened_frames.len(),
        1,
        "alpha must receive exactly one session/open notification: {frames:#?}"
    );
    assert_eq!(
        opened_frames[0]["params"]["active_profile_id"],
        json!("alpha"),
        "the session/open alpha receives must be its OWN, not beta's replayed frame"
    );

    // Live: beta re-opens the shared key from another connection.
    ledger.append_notification(beta_opened("/home/beta/second-workspace"));
    assert!(
        next_frame_within(&mut rx, 250).await.is_none(),
        "beta's live session/open must not reach an alpha-scoped connection"
    );

    abort_live_forwarders(&forwarders, &ledger).await;
}

/// #2067 round 2 (H4) — `background/activity` carries RAW observed text (a
/// monitor's stdout lines, a fleet summary) and the ledger is its ENTIRE
/// delivery mechanism: the sink appends it over a detached `WsConnection`
/// whose writer is drained to nowhere, so every real client gets it from
/// replay or its live forwarder — both of which run this filter.
///
/// Filtering is safe because no production emitter passes `None`: the monitor
/// origin stamps `AutonomyMonitorRecord.profile_id` and the fleet origin
/// stamps `FleetRecord.profile_id`, both concrete and both normalized through
/// `resolve_autonomy_profile_id`. The monitor origin in particular carries the
/// SAME id as `monitor/fired`, which is already filtered — so this arm adds no
/// new starvation surface for it.
#[tokio::test]
async fn should_drop_cross_profile_background_activity_frames_when_connection_scopes_another_profile()
 {
    let temp = tempfile::tempdir().expect("tempdir");
    let state = local_profile_state_with_sessions(temp.path());
    create_test_profile(&state, "Alpha Owner", "alpha", "alpha@example.com");
    create_test_profile(&state, "Beta Owner", "beta", "beta@example.com");

    let (ws, mut rx) = ws_connection_for_test(64);
    let ledger = Arc::new(UiProtocolLedger::new(64));
    let approvals = PendingApprovalStore::default();
    let questions = PendingQuestionStore::default();
    let forwarders: SharedLiveForwarders = Arc::new(tokio::sync::Mutex::new(HashMap::new()));
    let session_id = SessionKey("web-shared-activity".into());
    // `background/activity` is capability-gated; negotiate it or the frames
    // never reach the wire for reasons unrelated to profile scope.
    let features = ConnectionUiFeatures {
        workspace_session_refs_v1: false,
        background_activity: true,
        ..Default::default()
    };

    let activity = |profile_id: &str, text: &str| {
        UiNotification::BackgroundActivity(octos_core::ui_protocol::BackgroundActivityEvent {
            session_id: session_id.clone(),
            profile_id: Some(profile_id.to_owned()),
            origin_kind: "monitor".to_owned(),
            origin_id: format!("monitor-{profile_id}"),
            origin_label: Some(format!("{profile_id}-tail")),
            text: text.to_owned(),
            emitted_at_ms: 1_760_000_000_000,
            dropped_count: None,
            suppressed: false,
        })
    };

    ledger.append_notification(activity("beta", "beta secret log line"));
    ledger.append_notification(activity("alpha", "alpha log line"));

    let opened = handle_session_open(
        &ws,
        &state,
        &ledger,
        &approvals,
        &questions,
        &forwarders,
        Some("alpha"),
        Some("alpha"),
        features,
        "open-alpha-activity".into(),
        open_params_from_seq0(&session_id),
        false,
    )
    .await;
    assert!(opened, "alpha must be able to open the shared session");

    let frames = drain_session_open_frames(&mut rx).await;
    let replayed: Vec<String> = frames
        .iter()
        .filter(|frame| {
            frame.get("method").and_then(Value::as_str)
                == Some(octos_core::ui_protocol::methods::BACKGROUND_ACTIVITY)
        })
        .map(|frame| {
            frame["params"]["text"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        })
        .collect();
    assert_eq!(
        replayed,
        vec!["alpha log line".to_owned()],
        "replay must not put another tenant's observed text on an alpha connection"
    );

    // Live forwarder leg.
    ledger.append_notification(activity("beta", "beta live log line"));
    ledger.append_notification(activity("alpha", "alpha live log line"));

    let live = next_frame_within(&mut rx, 2_000)
        .await
        .expect("alpha's own live activity must still be forwarded");
    assert_eq!(
        live.get("method").and_then(Value::as_str),
        Some(octos_core::ui_protocol::methods::BACKGROUND_ACTIVITY),
        "the only live activity frame alpha may see is its own: {live}"
    );
    assert_eq!(live["params"]["text"], json!("alpha live log line"));
    assert!(
        next_frame_within(&mut rx, 250).await.is_none(),
        "beta's live activity must not reach an alpha-scoped connection"
    );

    abort_live_forwarders(&forwarders, &ledger).await;
}

/// #2081 — `AgentUpdated` / `PeerStaged` / `PeerClosed` are durable and carry
/// tenant data (output tail, brief path, cwd). Their stamps are turn-side
/// (the agent record's / peer session's runtime profile), which is why #2075
/// left them unfiltered: on an unauthenticated routed-header connection the
/// turn could run under `P` while the connection scoped `_main`, and
/// filtering would have starved the producing connection. The delivery
/// filter never applies there — a connection's `profile_scope` is the #2067
/// PINNED authenticated profile, `None` for every unauthenticated or stdio
/// connection. Where the filter does apply (pinned `P`), the open's
/// `validate_authenticated_session_scope` makes the session runtime, its
/// background-task mirrors and its peer staging stamp `P` too, so emitter
/// and receiver agree by construction.
///
/// Both delivery paths run the same arm: the reconnect replay below and the
/// live forwarder.
#[tokio::test]
async fn should_drop_cross_profile_agent_and_peer_frames_when_connection_scopes_another_profile() {
    let temp = tempfile::tempdir().expect("tempdir");
    let state = local_profile_state_with_sessions(temp.path());
    create_test_profile(&state, "Alpha Owner", "alpha", "alpha@example.com");
    create_test_profile(&state, "Beta Owner", "beta", "beta@example.com");

    let (ws, mut rx) = ws_connection_for_test(64);
    let ledger = Arc::new(UiProtocolLedger::new(64));
    let approvals = PendingApprovalStore::default();
    let questions = PendingQuestionStore::default();
    let forwarders: SharedLiveForwarders = Arc::new(tokio::sync::Mutex::new(HashMap::new()));
    let session_id = SessionKey("web-shared-agent-peer".into());

    let agent_updated = |profile_id: &str, nickname: &str| {
        UiNotification::AgentUpdated(AgentUpdatedEvent {
            session_id: session_id.clone(),
            agent: UiAgentRecord {
                agent_id: format!("agent-{profile_id}"),
                parent_agent_id: None,
                session_id: session_id.clone(),
                task_id: None,
                path: format!("/home/{profile_id}/agent"),
                role: "worker".to_owned(),
                nickname: nickname.to_owned(),
                title: None,
                backend_kind: "shell".to_owned(),
                status: "completed".to_owned(),
                last_task: None,
                summary: Some(format!("{profile_id} summary")),
                output_tail: Some(format!("{profile_id} secret tail")),
                cwd: Some(format!("/home/{profile_id}")),
                profile_id: profile_id.to_owned(),
                runtime_policy_stamp: None,
                artifact_count: 0,
                artifacts: Vec::new(),
                created_at_ms: 1,
                updated_at_ms: 2,
            },
        })
    };
    let peer_staged = |profile_id: &str| {
        UiNotification::PeerStaged(PeerStagedEvent {
            session_id: session_id.clone(),
            topic: format!("peer-{profile_id}-topic"),
            slug: format!("{profile_id}-slug"),
            brief: format!("{profile_id} secret brief"),
            brief_path: format!("/home/{profile_id}/peers/slug/brief.md"),
            cwd: format!("/home/{profile_id}/work"),
            worktree_branch: None,
            profile_id: profile_id.to_owned(),
        })
    };
    let peer_closed = |profile_id: &str| {
        UiNotification::PeerClosed(PeerClosedEvent {
            session_id: session_id.clone(),
            topic: format!("peer-{profile_id}-topic"),
            slug: format!("{profile_id}-slug"),
            profile_id: profile_id.to_owned(),
        })
    };

    // Beta's frames are durable history on the shared key; alpha's own too.
    ledger.append_notification(agent_updated("beta", "beta-agent"));
    ledger.append_notification(peer_staged("beta"));
    ledger.append_notification(peer_closed("beta"));
    ledger.append_notification(agent_updated("alpha", "alpha-agent"));
    ledger.append_notification(peer_staged("alpha"));
    ledger.append_notification(peer_closed("alpha"));

    let opened = handle_session_open(
        &ws,
        &state,
        &ledger,
        &approvals,
        &questions,
        &forwarders,
        Some("alpha"),
        Some("alpha"),
        ConnectionUiFeatures::default(),
        "open-alpha-agent-peer".into(),
        open_params_from_seq0(&session_id),
        false,
    )
    .await;
    assert!(opened, "alpha must be able to open the shared session");

    let frames = drain_session_open_frames(&mut rx).await;
    for (method, label) in [
        (
            octos_core::ui_protocol::methods::AGENT_UPDATED,
            "agent/updated",
        ),
        (octos_core::ui_protocol::methods::PEER_STAGED, "peer/staged"),
        (octos_core::ui_protocol::methods::PEER_CLOSED, "peer/closed"),
    ] {
        let replayed: Vec<&Value> = frames
            .iter()
            .filter(|frame| frame.get("method").and_then(Value::as_str) == Some(method))
            .collect();
        assert_eq!(
            replayed.len(),
            1,
            "replay must deliver exactly one {label} frame (alpha's own): {frames:#?}"
        );
        let profile = match method {
            m if m == octos_core::ui_protocol::methods::AGENT_UPDATED => {
                replayed[0]["params"]["agent"]["profile_id"].clone()
            }
            _ => replayed[0]["params"]["profile_id"].clone(),
        };
        assert_eq!(profile, json!("alpha"), "replayed {label} must be alpha's");
    }

    // Live forwarder leg: beta's frames are dropped, alpha's arrive.
    ledger.append_notification(agent_updated("beta", "beta-live"));
    ledger.append_notification(peer_staged("beta"));
    ledger.append_notification(peer_closed("beta"));
    ledger.append_notification(agent_updated("alpha", "alpha-live"));
    let live = next_frame_within(&mut rx, 2_000)
        .await
        .expect("alpha's own live agent/updated must still be forwarded");
    assert_eq!(
        live.get("method").and_then(Value::as_str),
        Some(octos_core::ui_protocol::methods::AGENT_UPDATED),
        "the only live agent frame alpha may see is its own: {live}"
    );
    assert_eq!(live["params"]["agent"]["profile_id"], json!("alpha"));
    assert!(
        next_frame_within(&mut rx, 250).await.is_none(),
        "beta's live agent/peer frames must not reach an alpha-scoped connection"
    );

    abort_live_forwarders(&forwarders, &ledger).await;
}

/// #2081 — the boundary the filter must NOT cross: an unauthenticated
/// connection has no pinned scope (`profile_scope == None`), so the
/// deliver-everything arm applies and it still receives every profile's
/// `AgentUpdated` / `PeerStaged` / `PeerClosed`. This is what keeps the
/// routed-header deployment mode (the turn runs under a header-routed
/// profile on an admin connection) from starving its own producer.
#[tokio::test]
async fn should_deliver_agent_and_peer_frames_to_an_unscoped_connection() {
    let temp = tempfile::tempdir().expect("tempdir");
    let state = local_profile_state_with_sessions(temp.path());
    create_test_profile(&state, "Beta Owner", "beta", "beta@example.com");

    let (ws, mut rx) = ws_connection_for_test(64);
    let ledger = Arc::new(UiProtocolLedger::new(64));
    let approvals = PendingApprovalStore::default();
    let questions = PendingQuestionStore::default();
    let forwarders: SharedLiveForwarders = Arc::new(tokio::sync::Mutex::new(HashMap::new()));
    let session_id = SessionKey("web-unscoped-agent-peer".into());

    let peer_closed = || {
        UiNotification::PeerClosed(PeerClosedEvent {
            session_id: session_id.clone(),
            topic: "peer-beta-topic".to_owned(),
            slug: "beta-slug".to_owned(),
            profile_id: "beta".to_owned(),
        })
    };
    ledger.append_notification(peer_closed());

    let opened = handle_session_open(
        &ws,
        &state,
        &ledger,
        &approvals,
        &questions,
        &forwarders,
        // Unauthenticated: no connection profile, no pin — the scope is not
        // a tenant boundary and nothing is filtered.
        None,
        None,
        ConnectionUiFeatures::default(),
        "open-unscoped-agent-peer".into(),
        open_params_from_seq0(&session_id),
        false,
    )
    .await;
    assert!(
        opened,
        "an unscoped connection must open the shared session"
    );

    let frames = drain_session_open_frames(&mut rx).await;
    let replayed: Vec<&Value> = frames
        .iter()
        .filter(|frame| {
            frame.get("method").and_then(Value::as_str)
                == Some(octos_core::ui_protocol::methods::PEER_CLOSED)
        })
        .collect();
    assert_eq!(
        replayed.len(),
        1,
        "replay on an unscoped connection must not filter peer/closed: {frames:#?}"
    );

    // Live forwarder leg.
    ledger.append_notification(peer_closed());
    let live = next_frame_within(&mut rx, 2_000)
        .await
        .expect("an unscoped connection must receive live peer/closed frames");
    assert_eq!(live["params"]["profile_id"], json!("beta"));

    abort_live_forwarders(&forwarders, &ledger).await;
}

/// Open params replaying from the start of the session stream (seq 0).
fn open_params_from_seq0(session_id: &SessionKey) -> SessionOpenParams {
    SessionOpenParams {
        after: Some(UiCursor {
            stream: session_id.0.clone(),
            seq: 0,
        }),
        ..test_open_params(session_id.clone(), None)
    }
}

/// Shared reconnect-replay rig: every caller opens with a fresh connection,
/// no profile scoping, default features, and an empty question store — only
/// `params` (session id and optional replay cursor) varies.
async fn open_session_fresh(
    state: &Arc<AppState>,
    ledger: &UiProtocolLedger,
    approvals: &PendingApprovalStore,
    params: SessionOpenParams,
) -> SessionOpenOutcome {
    open_session_result(
        state,
        ledger,
        approvals,
        &PendingQuestionStore::default(),
        ConnectionId::next(),
        None,
        None,
        ConnectionUiFeatures::default(),
        params,
    )
    .await
    .expect("session/open")
}

#[tokio::test]
async fn session_open_replays_pending_approval_after_reconnect_without_cursor() {
    let temp = tempfile::tempdir().expect("tempdir");
    let state = state_with_sessions(temp.path());
    let ledger = UiProtocolLedger::new(16);
    let approvals = PendingApprovalStore::default();
    let session_id = SessionKey("local:test".into());
    let approval_id = ApprovalId::new();
    approvals.request(ApprovalRequestedEvent::generic(
        session_id.clone(),
        approval_id.clone(),
        TurnId::new(),
        "shell",
        "Run command",
        "cargo test",
    ));

    let outcome = open_session_fresh(
        &state,
        &ledger,
        &approvals,
        test_open_params(session_id.clone(), None),
    )
    .await;

    assert!(outcome.replay.is_empty());
    assert_eq!(outcome.pending_approvals.len(), 1);
    assert_eq!(outcome.pending_approvals[0].approval_id, approval_id);
    assert_eq!(outcome.pending_approvals[0].title, "Run command");
}

// UPCR-2026-R6982BEFC: the open that creates a session fixes its Chat / Code
// mode; open, hydrate and list read it back from the record, across
// connections, clients and a restart.
#[tokio::test]
async fn session_work_mode_is_fixed_at_creation_and_read_back_after_a_restart() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (on, off) = (
        ConnectionUiFeatures {
            session_work_mode_v1: true,
            ..Default::default()
        },
        ConnectionUiFeatures::default(),
    );
    let (chat, code) = (Some(WorkMode::Chat), Some(WorkMode::Code));
    let open = |state: &Arc<AppState>, id: &str, work_mode, features| {
        let params = SessionOpenParams {
            work_mode,
            ..test_open_params(SessionKey(id.into()), None)
        };
        let state = Arc::clone(state);
        async move {
            let stores = UiProtocolContractStores::default();
            let (approvals, questions) = (&stores.approvals, &stores.user_questions);
            let ledger = UiProtocolLedger::new(16);
            let id = ConnectionId::next();
            open_session_result(
                &state, &ledger, approvals, questions, id, None, None, features, params,
            )
            .await
            .map(|outcome| outcome.result.opened.work_mode)
            .map_err(|error| error.data.unwrap()["kind"].clone())
        }
    };
    let state = state_with_sessions(temp.path());
    for (id, request, features, expected) in [
        ("local:chat", chat, on, Ok(chat)),
        ("local:code", None, on, Ok(code)),
        // Without the feature a client gets no mode and cannot ask for one.
        ("local:chat", None, off, Ok(None)),
        ("local:code", chat, off, Err(json!("feature_required"))),
    ] {
        assert_eq!(open(&state, id, request, features).await, expected, "{id}");
    }
    let undecodable = json!({ "session_id": "local:x", "work_mode": "office" });
    assert!(serde_json::from_value::<SessionOpenParams>(undecodable).is_err());
    let mut sessions = state.sessions.as_ref().unwrap().lock().await;
    let foreign = SessionKey("local:foreign".into());
    let stored = sessions
        .ensure_session_record_in_mode(&foreign, Some("office"))
        .await;
    assert_eq!(stored.unwrap().as_deref(), Some("office"));
    // Clearing a chat's history keeps it a chat; deleting leaves nothing.
    sessions
        .clear(&SessionKey("local:chat".into()))
        .await
        .unwrap();
    let (gone, reset) = (
        SessionKey("local:gone".into()),
        SessionKey("local:reset".into()),
    );
    for (key, mode) in [(&gone, "code"), (&reset, "chat")] {
        let stored = sessions.ensure_session_record_in_mode(key, Some(mode));
        assert_eq!(stored.await.unwrap().as_deref(), Some(mode));
    }
    sessions.delete(&gone).await.unwrap();
    assert!(!octos_bus::SessionHandle::session_exists(
        &sessions.data_dir(),
        &gone
    ));
    // `/reset` clears through a handle; the mode is on disk when it returns.
    let mut handle = octos_bus::SessionHandle::open(&sessions.data_dir(), &reset);
    handle.clear().await.unwrap();
    drop((handle, sessions));

    let state = state_with_sessions(temp.path());
    for (id, request, expected) in [
        ("local:chat", None, Ok(chat)),
        ("local:reset", None, Ok(chat)),
        // An unknown stored value reads as Code, and a mode never changes.
        ("local:foreign", None, Ok(code)),
        ("local:code", chat, Err(json!("work_mode_mismatch"))),
    ] {
        assert_eq!(open(&state, id, request, on).await, expected, "{id}");
    }
    let ledger = event_ledger(&state).await;
    let chat = hydrate_now(&state, &ledger, json!({"session_id":"local:chat"}), on).await;
    assert_eq!(chat["work_mode"], "chat");
    let mut rows = json!(crate::api::handlers::list_profile_sessions(
        temp.path(),
        &HashSet::new(),
        "_main"
    ));
    let mode = |rows: &Value, id: &str| {
        rows.as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == id)
            .map(|row| row["work_mode"].clone())
    };
    // A row with no record behind it, as a gateway listing returns, is Code.
    rows.as_array_mut()
        .unwrap()
        .push(json!({ "id": "gateway" }));
    stamp_session_work_modes(&mut rows, true);
    let modes = ["local:chat", "local:code", "gateway"].map(|id| mode(&rows, id));
    assert_eq!(
        modes,
        ["chat", "code", "code"].map(|mode| Some(json!(mode)))
    );
    stamp_session_work_modes(&mut rows, false);
    assert_eq!(mode(&rows, "local:chat"), Some(Value::Null));
}
// T-0751 (N13 P1): a fork inherits the parent's explicit permission selection
// — never silently widens read_only/deny into the defaults. The table covers
// all three explicit modes, the no-record default, and the execution gate.
#[tokio::test]
async fn fork_inherits_the_parents_explicit_permission_profile() {
    use octos_core::ui_protocol::{
        PermissionNetworkPolicy as Net, PermissionProfileMode as Mode, PermissionProfileSelection,
    };

    let temp = tempfile::tempdir().expect("tempdir");
    let state = state_with_sessions(temp.path());
    let sessions = state.sessions.as_ref().unwrap().clone();
    let data_dir = temp.path().to_path_buf();
    let stored = |mode, network| StoredSessionPermissionProfile {
        selection: PermissionProfileSelection { mode, network },
        approval_policy: None,
    };
    let cases = [
        (
            "ro",
            Some((Mode::ReadOnly, Net::Deny)),
            Mode::ReadOnly,
            octos_agent::FileAccessMode::ReadOnly,
            false,
        ),
        (
            "ww",
            Some((Mode::WorkspaceWrite, Net::Deny)),
            Mode::WorkspaceWrite,
            octos_agent::FileAccessMode::ReadWrite,
            false,
        ),
        (
            "full",
            Some((Mode::DangerFullAccess, Net::Allow)),
            Mode::DangerFullAccess,
            octos_agent::FileAccessMode::ReadWrite,
            true,
        ),
        (
            "plain",
            None,
            Mode::WorkspaceWrite,
            octos_agent::FileAccessMode::ReadWrite,
            true,
        ),
    ];
    for (name, selection, expect_mode, expect_access, expect_net) in cases {
        let parent = SessionKey(format!("local:{name}"));
        sessions
            .lock()
            .await
            .add_message(&parent, octos_core::Message::user("root"))
            .await
            .unwrap();
        if let Some((mode, network)) = selection {
            let stored = stored(mode, network);
            crate::runtime::session_permissions::persist_session_permission(
                &data_dir, None, &parent, stored,
            )
            .unwrap();
            session_permission_profiles().set(parent.clone(), None, stored.selection, None);
            // alan0x r3: the ro row simulates a restart — cold cache, the
            // selection survives only on disk and must still be inherited.
            if name == "ro" {
                session_permission_profiles().remove(&parent, None);
            }
        }
        // alan0x r5: the plain case plants an ORPHAN record at the child
        // key — first a DIRECTORY so the clear fails and the fork is refused
        // (fail closed), then a clearable record that must be cleared.
        let params = |suffix: &str| octos_core::ui_protocol::SessionForkParams {
            session_id: parent.clone(),
            new_chat_id: format!("{name}-{suffix}"),
            copy_messages: None,
        };
        if selection.is_none() {
            let orphan = parent.fork_child(&format!("{name}-child"));
            plant_permission_record(&data_dir, &orphan, Mode::ReadOnly, Net::Deny, true).unwrap();
            let (ws, mut rx) = ws_connection_for_test(8);
            handle_session_fork(&ws, &state, None, None, "f0".into(), params("child")).await;
            let refused = recv_rpc_json(&mut rx).await;
            assert_eq!(
                refused["error"]["data"]["kind"],
                "fork_permission_inherit_failed"
            );
            plant_permission_record(&data_dir, &orphan, Mode::ReadOnly, Net::Deny, false).unwrap();
        }
        let (ws, _rx) = ws_connection_for_test(8);
        handle_session_fork(&ws, &state, None, None, "f".into(), params("child")).await;
        let child = parent.fork_child(&format!("{name}-child"));
        let stored = effective_session_permission_state(&state, &child, None).unwrap();
        assert_eq!(stored.selection.mode, expect_mode, "{name}: mode");
        // alan0x P1: the child's record is DURABLE by the time fork returns
        // (persisted before the transcript was published).
        if selection.is_some() {
            let disk = crate::runtime::session_permissions::load_session_permission(
                &data_dir, None, &child,
            );
            assert!(
                matches!(disk, Ok(Some(_))),
                "{name}: no durable record for the child"
            );
        }
        // The execution gate rejects danger_full_access in Local (non-solo)
        // runtime mode by design — the inherited selection is what matters
        // there; the executable gate is exercised for the safe modes below.
        if expect_mode == Mode::DangerFullAccess {
            continue;
        }
        let perms = effective_permissions_for_session(&state, &child, None)
            .await
            .unwrap();
        assert_eq!(perms.file_access, expect_access, "{name}: file access");
        assert_eq!(
            perms.network == octos_agent::NetworkPolicy::Allowed,
            expect_net,
            "{name}: network"
        );
    }

    // Execution-level deny regression (T-0746's write proof): the forked
    // read_only child's real effective permissions feed the write tool — the
    // write is refused and no file is created.
    let child = SessionKey("local:ro".into()).fork_child("ro-child");
    let perms = effective_permissions_for_session(&state, &child, None)
        .await
        .unwrap();
    let target = temp.path().join("fork-probe-746.md");
    let result = octos_agent::Tool::execute(
        &octos_agent::WriteFileTool::new(temp.path()).with_file_access(perms.file_access),
        &serde_json::json!({"path": target.display().to_string(), "content": "FORK_ONLY_746"}),
    )
    .await
    .unwrap();
    assert!(
        !result.success,
        "a read_only fork child must not write: {}",
        result.output
    );
    assert!(!target.exists(), "the refused write must leave no file");
}

// UPCR-2026-086: hydrate tool rows carry the ledger's recorded outcome, so
// a reloaded client no longer guesses success/failure from the output text —
// two identical "Error:" bodies from different calls keep their own outcome.
#[tokio::test]
async fn hydrate_tool_rows_carry_the_recorded_outcome_not_a_text_guess() {
    use octos_core::{Message, ThreadId};

    let temp = tempfile::tempdir().expect("tempdir");
    let state = state_with_sessions(temp.path());
    let session_id = SessionKey("local:h".into());
    let call = |id: &str, name: &str| stub_tool_call(id, name, serde_json::json!({}));
    let new_turn = || octos_core::ui_protocol::TurnId(uuid::Uuid::now_v7());
    {
        let mut sessions = state.sessions.as_ref().unwrap().lock().await;
        let mut assistant = Message::assistant_with_thread("running tools", ThreadId("t".into()));
        assistant.media.push("report.csv".into());
        assistant.reasoning_content = Some("trace".into());
        assistant.tool_calls = Some(vec![
            call("call-1", "exec"),
            call("call-2", "exec"),
            call("call-3", "edit_file"),
            call("call-4", "read_file"),
        ]);
        sessions.add_message(&session_id, assistant).await.unwrap();
        for (id, content) in [
            ("call-1", "Error: probe_fail_726"),
            // Same tool, same output text, different call: the outcome must
            // come from the call id, never from the content.
            ("call-2", "Error: probe_fail_726"),
            ("call-3", "edited 3 lines"),
            ("call-4", "file body"),
            ("call-5", "first try failed"),
            ("call-5", "retry succeeded"),
            // alan0x r2: two rows, but the failed completion fell out of
            // retention — only the later success remains. Ambiguous too.
            ("call-6", "first try failed"),
            ("call-6", "retry succeeded"),
        ] {
            sessions
                .add_message(
                    &session_id,
                    Message::tool_with_thread(content, id, ThreadId("t".into())),
                )
                .await
                .unwrap();
        }
    }
    let ledger = event_ledger(&state).await;
    seed_outcome_completions(&ledger, &session_id);
    // alan0x r4: rolled-back B reused call-7; A's row must not inherit it.
    let sessions = state.sessions.as_ref().unwrap();
    let seed = |t, c, o| seed_tool_turn(sessions, &ledger, &session_id, t, c, o);
    let _turn_a = seed("ta", "call-7", "a ok").await.unwrap();
    let turn_b = seed("tb", "call-7", "b boom").await.unwrap();
    sessions
        .lock()
        .await
        .rollback_last_n_user_turns(&session_id, 1)
        .await
        .unwrap();
    let b_completion = tool_completed(&session_id, &turn_b, "call-7", "exec", Some(true));
    ledger.append_notification(b_completion);
    let _turn_a8 = seed("ta8", "call-8", "a8 ok").await.unwrap();
    seed_tool_rows(sessions, &session_id, "tb8", "call-8", "b8 boom")
        .await
        .unwrap();
    sessions
        .lock()
        .await
        .rollback_last_n_user_turns(&session_id, 1)
        .await
        .unwrap();
    let b8 = tool_completed(&session_id, &new_turn(), "call-8", "exec", Some(true));
    ledger.append_notification(b8);
    for projection_envelope_v2 in [false, true] {
        let features = ConnectionUiFeatures {
            projection_envelope_v2,
            ..Default::default()
        };
        let read = |params| hydrate_now(&state, &ledger, params, features);
        let result = read(json!({"session_id":session_id})).await;
        let messages = result["messages"].as_array().unwrap();
        assert_eq!(messages[0]["media"], json!(["report.csv"]));
        assert_eq!(
            messages[0].get("reasoning_content").is_some(),
            projection_envelope_v2
        );
        let mut cursor = json!({"snapshot":result["cursor"], "seq":0, "offset":0,
        "through_seq":1, "through_persisted_at":messages[1]["persisted_at"]});
        for expected in &messages[..2] {
            let mut page = read(json!({"session_id":session_id, "message_cursor":cursor})).await;
            let row = page["message_chunk"].as_object_mut().unwrap();
            cursor = row.remove("next").unwrap();
            assert_eq!(row.remove("offset"), Some(json!(0)));
            assert_eq!(row, expected.as_object().unwrap());
        }
        assert!(cursor.is_null());
        let row = |id: &str| {
            messages
                .iter()
                .find(|row| row["tool_call_id"] == id)
                .unwrap_or_else(|| panic!("no hydrated row for {id}"))
        };
        assert_eq!(row("call-1")["is_error"], true);
        assert_eq!(row("call-2")["is_error"], false);
        assert_eq!(row("call-3")["is_error"], true);
        assert!(row("call-4").get("is_error").is_none());
        // Reused id with opposite outcomes: both rows omit is_error.
        for ambiguous in ["call-5", "call-6"] {
            let rows: Vec<_> = messages
                .iter()
                .filter(|row| row["tool_call_id"] == ambiguous)
                .collect();
            assert_eq!(rows.len(), 2);
            assert!(rows.iter().all(|row| row.get("is_error").is_none()));
        }
        assert!(row("call-7").get("is_error").is_none());
        assert!(row("call-8").get("is_error").is_none());
    }
}

// T-0752 (T-0746 F-02): hydrate must not replay the trimmed turns' sections.
#[tokio::test]
async fn hydrate_after_rollback_drops_every_section_of_the_trimmed_turns() {
    use octos_core::ui_protocol::{MessageMeta, PayloadV2};
    let temp = tempfile::tempdir().expect("tempdir");
    let state = state_with_sessions(temp.path());
    let session_id = SessionKey("local:rew".into());
    let mutated = temp.path().join("third-turn-output.txt");
    std::fs::write(&mutated, "third turn wrote this").unwrap();
    let first = std::path::PathBuf::from("first-turn-output.txt");
    let mut guard = state.sessions.as_ref().unwrap().lock().await;
    for base in 1..=3 {
        guard
            .add_message(
                &session_id,
                octos_core::Message::user_rooting_thread(
                    format!("user turn {base}"),
                    octos_core::ClientMessageId(format!("cm-{base}")),
                ),
            )
            .await
            .unwrap();
    }
    drop(guard);
    let ledger = event_ledger(&state).await;
    let envelope = |thread: &str, turn: &octos_core::ui_protocol::TurnId, payload: PayloadV2| {
        envelope_v2(&session_id, thread, turn, payload)
    };
    for (base, path) in [(1, &first), (3, &mutated)] {
        let thread = format!("cm-{base}");
        let turn = octos_core::ui_protocol::TurnId(uuid::Uuid::now_v7());
        let start = |call: &str| tool_start_envelope(&session_id, &thread, &turn, call);
        let progress = |path: &std::path::Path| {
            file_mutation_progress(&session_id, &turn, "call-3", &path.display().to_string())
        };
        // Only turn 1 needs the projection envelope: the turns filter links
        // a turn to its thread through it. Turns 2/3 keep their lifecycle so
        // a pre-fix hydrate would still replay them (the RED shape).
        if base == 1 {
            ledger.append_notification(envelope(
                &thread,
                &turn,
                PayloadV2::AssistantPersisted {
                    text: format!("assistant turn {base}"),
                    assistant_segment_id: format!("seg-{base}"),
                    meta: MessageMeta {
                        message_id: format!("m-{base}"),
                        persisted_at: chrono::Utc::now(),
                        media: vec![],
                    },
                },
            ));
        }
        // alan0x r3: both turns ran call-3 — the reused id must not drag
        // turn 1's mutation down with the rolled-back turn 3.
        ledger.append_notification(start("call-3"));
        ledger.append_notification(progress(path));
        ledger.append_notification(turn_completed(&session_id, turn));
    }
    // cm-1's background stream survives with its parent; cm-3's goes.
    let t = octos_core::ui_protocol::TurnId(uuid::Uuid::now_v7());
    for (parent, task) in [("cm-1", "task-9"), ("cm-3", "task-5")] {
        let stream = format!("{parent}:background:{task}");
        ledger.append_notification(envelope(
            &stream,
            &t,
            background_child_completed(parent, task),
        ));
    }
    state
        .sessions
        .as_ref()
        .unwrap()
        .lock()
        .await
        .rollback_last_n_user_turns(&session_id, 2)
        .await
        .unwrap();

    let hydrated = hydrate_now(
        &state,
        &ledger,
        json!({"session_id":session_id}),
        ConnectionUiFeatures {
            projection_envelope_v2: true,
            ..Default::default()
        },
    )
    .await;
    assert_eq!(hydrated["messages"].as_array().unwrap().len(), 1);
    let turns_json = hydrated["turns"].as_array().unwrap();
    assert_eq!(turns_json.len(), 1);
    assert_eq!(turns_json[0]["thread_id"], "cm-1");
    // alan0x r5: checkpoints follow the same trim.
    let checkpoints: Vec<&str> = hydrated["projection_thread_sequences"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(checkpoints, ["cm-1", "cm-1:background:task-9"]);
    for section in ["replayed_projection_envelopes", "replayed_tool_envelopes"] {
        let envelopes = hydrated[section].as_array().unwrap();
        assert!(
            envelopes.iter().all(|e| e["thread_id"] == "cm-1"),
            "{section}"
        );
    }
    // Background: cm-1's kept, cm-3's gone.
    let bg_threads: Vec<&str> = hydrated["replayed_envelopes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["thread_id"].as_str())
        .filter(|t| t.contains(":background:"))
        .collect();
    assert_eq!(bg_threads, ["cm-1:background:task-9"]);
    // alan0x r4: incremental read must not reappear the rolled-back turn.
    let head_seq = hydrated["cursor"]["seq"].as_u64().unwrap();
    let incremental = hydrate_now(
        &state,
        &ledger,
        json!({"session_id":session_id,
        "after":{"stream":session_id, "seq":head_seq-1}, "include":["turns"]}),
        Default::default(),
    )
    .await;
    assert!(
        incremental["turns"].as_array().unwrap().is_empty(),
        "incremental hydrate resurrected a rolled-back turn"
    );
    let mutations = hydrated["file_mutations"].as_array().unwrap();
    assert_eq!(mutations.len(), 1);
    assert!(
        mutations[0]["path"]
            .as_str()
            .unwrap()
            .ends_with("first-turn-output.txt")
    );
    assert!(mutated.exists(), "the file survives the rollback");
}

#[test]
fn context_inspection_reuses_an_unchanged_checkpoint_and_persists_edits() {
    let dir = tempfile::tempdir().unwrap();
    let session = SessionKey("coding:api:history-inspection".into());
    assert!(session.profile_id().is_some());
    let mut history = vec![octos_core::Message::user("first")];
    let inspect = |messages: &[octos_core::Message]| {
        let (status, state) = appui_context_inspection_snapshot(dir.path(), &session, messages);
        assert_eq!(status["state"]["transcript_hash"], state.transcript_hash);
        state.transcript_hash
    };
    let path = crate::context_manager::context_ledger_path(dir.path(), &session.0);
    let first = inspect(&history);
    let checkpoint = std::fs::read(&path).unwrap();
    assert_eq!(inspect(&history), first);
    assert_eq!(std::fs::read(&path).unwrap(), checkpoint);
    // A valid canonical ledger with a broken active projection is repairable.
    let mut broken: Value = serde_json::from_slice(&checkpoint).unwrap();
    let head = broken["semantic_blocks"]
        .as_array()
        .unwrap()
        .last()
        .unwrap();
    assert_eq!(broken["state"]["semantic_head_id"], head["id"]);
    assert_eq!(broken["state"]["semantic_head_kind"], head["kind"]);
    broken["active_item_ids"] = json!([]);
    std::fs::write(&path, serde_json::to_vec(&broken).unwrap()).unwrap();
    assert_eq!(inspect(&history), first);
    let repaired: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(repaired["active_item_ids"].as_array().unwrap().len(), 1);
    history[0] = octos_core::Message::user("edited");
    assert_ne!(inspect(&history), first);
    assert_ne!(std::fs::read(&path).unwrap(), checkpoint);
}

// M11-E: `session_filesystem_profile_for_workspace` was deleted
// alongside `session_tool_registry`. Its server-wide containment
// semantics (cwd must live under the legacy agent's workspace_root)
// are obsolete in the multi-profile world — coding-agent UIs
// legitimately point sessions at arbitrary repos OUTSIDE the
// profile data_dir. The replacement gate is the path-safety check
// in `validate_session_workspace_path_safety` + the bootstrap-time
// re-check inside `SessionRuntime::bootstrap`. The
// `session_workspace_authorizes_approved_subdir` /
// `session_workspace_rejects_outside_root` tests that locked the
// old containment behavior in place are removed with the helper;
// the new path-safety check is covered by the M11-E acceptance
// tests below + the bootstrap-side coverage in
// `crate::runtime::session::tests`.

// M11-E: `session_tool_registry` and its Tier-1 / Tier-2 fallback
// helpers were deleted. The same Tier-1 invariant ("client-supplied
// cwd wins over the bootstrap default") now lives on
// `SessionRuntime::bootstrap`, exercised by
// `crate::runtime::session::tests::bootstrap_with_two_hints_yields_distinct_workspaces`
// and the M11-E acceptance tests
// `appui_session_with_custom_cwd_reads_supplied_workspace` +
// `two_appui_sessions_on_same_profile_with_different_cwds_isolated`
// below. Tier-2 (operator-default `appui.default_session_cwd`) is
// a known follow-up: the new `SessionRuntime::bootstrap` resolves
// workspace_hint at the per-session layer and does not yet honor a
// profile-scope operator default. Tracked alongside the M11
// shared-`validate_session_workspace_allowed`-helper TODO in
// `crate::runtime::session::validate_workspace_hint`.

/// Mirror of `handle_turn_interrupt`'s post-abort drain step. Used by
/// the interrupt-flow tests below to drive the store + ledger without
/// constructing a real `WsSink`.
fn drain_pending_approvals_for_interrupt(
    ledger: &UiProtocolLedger,
    approvals: &PendingApprovalStore,
    session_id: &SessionKey,
    turn_id: &TurnId,
) -> Vec<ApprovalCancelledEvent> {
    let cancelled = approvals.cancel_pending_for_turn(
        session_id,
        turn_id,
        approval_cancelled_reasons::TURN_INTERRUPTED,
    );
    let mut emitted = Vec::with_capacity(cancelled.len());
    for entry in cancelled {
        let event = ApprovalCancelledEvent::turn_interrupted(
            session_id.clone(),
            entry.approval_id,
            entry.turn_id,
        );
        ledger.append_notification(UiNotification::ApprovalCancelled(event.clone()));
        emitted.push(event);
    }
    emitted
}

#[tokio::test]
async fn cancelled_approval_replays_on_reconnect() {
    let temp = tempfile::tempdir().expect("tempdir");
    let state = state_with_sessions(temp.path());
    let ledger = UiProtocolLedger::new(16);
    let approvals = PendingApprovalStore::default();
    let session_id = SessionKey("local:test".into());
    let turn_id = TurnId::new();
    let approval_id = ApprovalId::new();
    let approval = ApprovalRequestedEvent::generic(
        session_id.clone(),
        approval_id.clone(),
        turn_id.clone(),
        "shell",
        "Pending",
        "ls",
    );
    approvals.request(approval.clone());
    // The original approval/requested notification is in the durable
    // ledger (typical lifecycle when M9-FIX-01 is active).
    ledger.append_notification(UiNotification::ApprovalRequested(approval));

    let emitted = drain_pending_approvals_for_interrupt(&ledger, &approvals, &session_id, &turn_id);
    assert_eq!(emitted.len(), 1);

    // A reconnecting client with no cursor must rebuild from the ledger
    // replay; pending_for_session must NOT yield the cancelled approval
    // (otherwise the UI would re-render a fresh card after seeing the
    // cancellation event).
    let outcome = open_session_fresh(
        &state,
        &ledger,
        &approvals,
        test_open_params(session_id.clone(), None),
    )
    .await;
    assert!(
        outcome.pending_approvals.is_empty(),
        "cancelled approvals must not surface as fresh pending replays",
    );

    // A reconnecting client *with* a pre-cancellation cursor must see
    // the durable approval/cancelled event in the cursor-bounded replay.
    let outcome = open_session_fresh(
        &state,
        &ledger,
        &approvals,
        open_params_from_seq0(&session_id),
    )
    .await;
    assert!(outcome.replay.iter().any(|event| matches!(
        &event.event,
        UiProtocolLedgerEvent::Notification(UiNotification::ApprovalCancelled(event))
            if event.approval_id == approval_id
                && event.reason == "turn_interrupted"
    )));
}

// TODO(M9-FIX-06): once ScopePolicy lands in this worktree, add a test
// verifying that approve_for_session scopes survive turn/interrupt while
// approve_for_turn and per-call pending entries are cancelled. The
// supervisor will reconcile the test during merge.

// ====================================================================
// M9-FIX-03 — interrupt/turn state-machine + TOCTOU repro
// ====================================================================

// ====================================================================
// M9-FIX-06 — `approval_scope` enforcement (#644)
//
// These tests sit at the `(PendingApprovalStore, ScopePolicy)` integration
// level. They mimic the exact recording sequence that
// `handle_approval_respond` performs after a successful `respond`, then
// probe `ScopePolicy::lookup` to verify auto-resolution. Going through
// `handle_approval_respond` itself would require a real WebSocket sink;
// the routing is exercised by the higher-level e2e suite.
// ====================================================================

// ====================================================================
// M9-FIX-04 — send-error handling + backpressure
// ====================================================================

// ====================================================================
// M9-FIX-07 — approval decision audit log + replay
// ====================================================================

#[tokio::test]
async fn reconnect_after_decision_replays_decided_event() {
    use chrono::Utc;
    use octos_core::ui_protocol::{ApprovalDecidedEvent, ApprovalRequestedEvent};

    let temp = tempfile::tempdir().expect("tempdir");
    let state = state_with_sessions(temp.path());
    let ledger = UiProtocolLedger::new(64);
    let approvals = PendingApprovalStore::default();
    let session_id = SessionKey("local:reconnect".into());
    let approval_id = ApprovalId::new();
    let turn_id = TurnId::new();

    // Seed a pre-C1 anchor so the reconnect cursor can express "before
    // C1" — the cursor space starts at 1.
    let warmup = ledger.append_notification(UiNotification::MessageDelta(MessageDeltaEvent {
        session_id: session_id.clone(),
        topic: None,
        turn_id: turn_id.clone(),
        text: "preamble".into(),
    }));
    let request = ApprovalRequestedEvent::generic(
        session_id.clone(),
        approval_id.clone(),
        turn_id,
        "shell",
        "Run command",
        "cargo test",
    );
    approvals.request(request.clone());
    ledger.append_notification(UiNotification::ApprovalRequested(request));
    let outcome_decide = approvals
        .respond_with_context(ApprovalRespondParams::new(
            session_id.clone(),
            approval_id.clone(),
            ApprovalDecision::Approve,
        ))
        .expect("decide");
    let decided_turn_id = outcome_decide
        .context
        .as_ref()
        .map(|ctx| ctx.turn_id.clone())
        .expect("request was registered");
    ledger.append_notification(UiNotification::ApprovalDecided(ApprovalDecidedEvent {
        session_id: session_id.clone(),
        topic: None,
        approval_id: approval_id.clone(),
        turn_id: decided_turn_id,
        decision: ApprovalDecision::Approve,
        scope: Some("session".into()),
        decided_at: Utc::now(),
        decided_by: "user:tester".into(),
        auto_resolved: false,
        policy_id: None,
        client_note: None,
    }));

    let outcome = open_session_fresh(
        &state,
        &ledger,
        &approvals,
        SessionOpenParams {
            after: Some(warmup.cursor.clone()),
            ..test_open_params(session_id.clone(), None)
        },
    )
    .await;

    let mut saw_requested = false;
    let mut saw_decided = false;
    for event in &outcome.replay {
        match &event.event {
            UiProtocolLedgerEvent::Notification(UiNotification::ApprovalRequested(e))
                if e.approval_id == approval_id =>
            {
                saw_requested = true;
            }
            UiProtocolLedgerEvent::Notification(UiNotification::ApprovalDecided(e))
                if e.approval_id == approval_id =>
            {
                saw_decided = true;
                assert_eq!(e.decision, ApprovalDecision::Approve);
                assert_eq!(e.scope.as_deref(), Some("session"));
            }
            _ => {}
        }
    }
    assert!(saw_requested, "replay missing approval/requested");
    assert!(saw_decided, "replay missing approval/decided");
    assert!(outcome.pending_approvals.is_empty());
}

// ====================================================================
// M9-06 — terminal task lifecycle durability under WS backpressure
// ====================================================================

// ====================================================================
// Gap-1 unification: parity contract over the SINGLE terminal sink
// (`route_terminal_event_to_continuation_queue`). The same consumer fn
// is wired via `set_on_terminal` in every runtime mode (WS, gateway,
// headless drain), so driving it directly proves the cross-mode parity:
// exactly one continuation, correct reason, enqueued under the resolved
// runtime profile (ZERO under `_main`), idempotent under repeated
// terminal marks, recovery prompt body unchanged for failure-with-ack.
// ====================================================================

/// Build a production-shaped spawn_only `BackgroundTask` for the matrix.
fn unified_terminal_test_task(
    id: &str,
    session: &SessionKey,
    tool_call_id: &str,
    status: octos_agent::TaskStatus,
    error: Option<&str>,
) -> octos_agent::BackgroundTask {
    let now = chrono::Utc::now();
    let runtime_state = match status {
        octos_agent::TaskStatus::Completed => octos_agent::TaskRuntimeState::Completed,
        octos_agent::TaskStatus::Failed => octos_agent::TaskRuntimeState::Failed,
        octos_agent::TaskStatus::Cancelled => octos_agent::TaskRuntimeState::Cancelled,
        _ => octos_agent::TaskRuntimeState::ExecutingTool,
    };
    octos_agent::BackgroundTask {
        id: id.into(),
        tool_name: "mofa_slides".into(),
        tool_call_id: tool_call_id.into(),
        parent_session_key: Some(session.to_string()),
        child_session_key: None,
        child_terminal_state: None,
        child_join_state: None,
        child_joined_at: None,
        child_failure_action: None,
        task_ledger_path: None,
        status,
        runtime_state,
        runtime_detail: None,
        started_at: now,
        updated_at: now,
        completed_at: Some(now),
        output_files: vec![],
        error: error.map(str::to_owned),
        shell_output_preview: None,
        final_output: None,
        failed_by_observer: false,
        session_key: Some(session.to_string()),
        tool_input: Some(serde_json::json!({"topic": "rust"})),
        originating_client_message_id: Some("cmid-unified".into()),
        source: None,
        role: None,
        summary: None,
        artifact_count: None,
        runtime_policy_stamp: None,
        projection_metadata: None,
        workspace_root: None,
        relaunched_from: None,
    }
}

/// failure-WITH-ack across the unified sink: exactly one recovery
/// continuation under the resolved profile (ZERO under `_main`), the
/// recovery prompt body unchanged, idempotent under repeated marks.
#[tokio::test(flavor = "current_thread")]
async fn unified_terminal_sink_failure_with_ack_queues_recovery_under_profile() {
    let session_id = SessionKey("web:tester#unified-fail-ack".to_owned());
    let profile_id = "test-unified-fail-ack";

    let task = unified_terminal_test_task(
        "01900000-0000-7000-8000-0000000fa001",
        &session_id,
        "call-unified-ack",
        octos_agent::TaskStatus::Failed,
        Some("plugin exited 137 (sigkill). available: a, b, c"),
    );
    let event = octos_agent::TerminalEvent {
        task: task.clone(),
        synth_ack_emitted: true,
        outcome: octos_agent::TerminalOutcome::Failed(octos_agent::SpawnOnlyFailureSignal {
            task_id: task.id.clone(),
            tool_name: task.tool_name.clone(),
            tool_input: task.tool_input.clone().unwrap(),
            error_message: task.error.clone().unwrap(),
            suggested_alternatives: vec!["a".into(), "b".into(), "c".into()],
            parent_session_key: task.parent_session_key.clone(),
            originating_client_message_id: task.originating_client_message_id.clone(),
        }),
    };

    // Drive the unified sink twice — idempotent collapse via dedupe key.
    crate::autonomy::agent_orchestrator::route_terminal_event_to_continuation_queue(
        &event,
        Some(profile_id),
    );
    crate::autonomy::agent_orchestrator::route_terminal_event_to_continuation_queue(
        &event,
        Some(profile_id),
    );

    assert_eq!(
        default_agent_orchestrator()
            .pending_continuation_count_for_session_for_test(&session_id, profile_id),
        1,
        "failure-with-ack must enqueue exactly one recovery continuation (idempotent)",
    );
    assert_eq!(
        default_agent_orchestrator()
            .pending_continuation_count_for_session_for_test(&session_id, MAIN_PROFILE_ID),
        0,
        "no recovery continuation may be stranded under '_main'",
    );

    let drained = default_agent_orchestrator().drain_ready_continuations_for_session(
        &session_id,
        profile_id,
        MasterContinuationRuntimeState::idle(),
        usize::MAX,
    );
    assert_eq!(drained.len(), 1, "exactly one continuation drains");
    assert!(matches!(
        drained[0].reason,
        MasterContinuationReason::External(ref kind)
            if kind == crate::autonomy::agent_orchestrator::SPAWN_ONLY_FAILURE_EXTERNAL_KIND
    ));
    let prompt = master_continuation_prompt(&drained[0]);
    assert!(
        prompt.contains("[system-internal]")
            && prompt.contains("mofa_slides")
            && prompt.contains("plugin exited 137"),
        "recovery prompt body must be unchanged (system-internal + tool + error); got: {prompt}",
    );
}

// ====================================================================
// PR G — UPCR-2026-009 / -010 / -011 / -012 handler tests
// ====================================================================

// ========================================================================
// Live ledger publish-subscribe (issue #760, Phase C blocker)
// ========================================================================

// ========================================================================
// UPCR-2026-014 M9-γ — per-connection envelope/legacy mutual exclusion.
// ========================================================================

// -- Codex PR #761 review fixes ----------------------------------------

// ----- M11-E: UI Protocol per-session workspace wiring -----------------

// ---- #peer-awaiting-wake — real requester integration ----
//
// Drive the REAL `UiProtocolApprovalRequester::request_approval` /
// `SessionUserQuestionRequester::request_user_question` from a PEER session and
// assert the peer's park wakes its originator (master) via the process-global
// master-continuation scheduler — the exact seam `peer_fleet_synthesis` uses.
// No live LLM: the requester parks on its oneshot and we cancel it to unwind.

// ---- #1842 — close-while-parked: a CLOSED peer must not park ----------------
//
// Two independent mechanisms, tested separately (the full close-vs-park
// interleaving is not deterministically drivable through the real requester —
// there is no await point between its register and its post-check):
//   (a) `peer_close` ABORTS the peer's in-flight turn through the SAME
//       interrupt routine `turn/interrupt` uses (state `Active` →
//       `Interrupting` + a signal on the turn's `interrupt_tx`), which is the
//       only path `run_standalone_turn` honors — it aborts the INNER
//       `agent_task`, so the peer definitively stops.
//   (b) every park point GATES on the peer's `(profile, slug)` closed state,
//       derived from the RESOLVED runtime profile + the VALIDATED `peer-`
//       topic, with a precheck → register → post-check bracket.

// ----------------------------------------------------------------
// Wave4-A: router/status build + router/set_mode emission tests.
// ----------------------------------------------------------------

// ------------------------------------------------------------------
// DO-NOT-SHIP: a pathological over-cap RPC RESPONSE must NEVER strand
// the client request. When the primary frame for a request reply
// cannot fit (frame_for -> None), the helpers must emit a MINIMAL
// same-id JSON-RPC error reply (guaranteed tiny / under cap) so the
// client always gets a reply to its id — never a silent drop.
// ------------------------------------------------------------------

// ---------------------------------------------------------------------------
// peer/prepare (#1800)
// ---------------------------------------------------------------------------

// ----------------------------------------------------------------------------
// #20a — smart worktree fencing: when `peer_handoff` leaves `worktree`
// UNSPECIFIED, the host auto-fences on a collision predicate hit (① >1 active
// goal, ② master's tree on a non-default branch, ③ an unfenced peer already
// in flight). An explicit `worktree=false` is still honored — with a
// model-visible warning in `model_note` — and an explicit `true` fences
// WITHOUT touching the predicate (zero-cost short-circuit).
// ----------------------------------------------------------------------------

// ----------------------------------------------------------------------------
// #20c — concurrent dual-goal fixtures: the JOINT #20a + #20b behaviour with
// TWO active goals live in the same profile. 20a's single-predicate tests
// prove the predicate fires; these fixtures prove the end-to-end story a
// real campaign hits: goal_02's UNSPECIFIED peer_handoff auto-fences with no
// human steer and no warning, and — with goal_01 owning the main tree — a
// cross-goal `git checkout` on the shared tree is refused while the owner
// goal itself passes through.
// ----------------------------------------------------------------------------

// ----------------------------------------------------------------------------
// #peer-model — per-peer model lane (a peer runs its turns on a named
// `sub_provider` lane configured in the master's profile).
// ----------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// #peer-respond — master answers a BLOCKED peer (human-in-the-loop).
// The process-global pending STORE is the authority for "awaiting input" — not
// the filesystem — so these drive the store + `peer_respond_resolve` /
// `cancel_peer_pending_on_close` / `build_peer_list_callback` directly, WITHOUT
// a live LLM. Each test uses a UNIQUE peer slug so the process-global peer-wire
// registry never collides across parallel tests.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Child stream delta coalescing (#1799 follow-up)
// ---------------------------------------------------------------------------

// --- turn/steer: mid-turn prompt injection (codex parity) ---

#[tokio::test]
async fn active_only_steer_never_starts_a_replacement_turn() {
    let (dir, _hidden) = crate::runtime::chat_workspace::tempdir_with_hidden_guard();
    let (state, _profile, _cleanup) =
        state_with_profile_llm(dir.path(), MAIN_PROFILE_ID, Arc::new(NoopLlm)).await;
    assert!(
        !UiProtocolCapabilities::first_server_slice()
            .supported_features
            .iter()
            .any(|feature| feature == UI_PROTOCOL_FEATURE_TURN_STEER_ACTIVE_ONLY_V1)
    );
    let ledger = Arc::new(UiProtocolLedger::new(16));
    let contracts = Arc::new(UiProtocolContractStores::default());
    let active: SharedActiveTurns = Arc::new(TokioMutex::new(HashMap::new()));
    let connections: SharedConnectionTurns = Arc::new(TokioMutex::new(HashMap::new()));
    let (ws, mut rx) = ws_connection_for_test(16);
    let features = ConnectionUiFeatures::from_requested_feature_tokens(
        [UI_PROTOCOL_FEATURE_TURN_STEER_ACTIVE_ONLY_V1],
        true,
    );
    assert!(
        features
            .advertised_capabilities(&state)
            .supported_features
            .iter()
            .any(|feature| feature == UI_PROTOCOL_FEATURE_TURN_STEER_ACTIVE_ONLY_V1)
    );
    assert!(
        !ConnectionUiFeatures::from_requested_feature_tokens(["unknown"], true)
            .advertised_capabilities(&state)
            .supported_features
            .iter()
            .any(|feature| feature == UI_PROTOCOL_FEATURE_TURN_STEER_ACTIVE_ONLY_V1)
    );

    let session = SessionKey("_main:local:steer-active-only".into());
    let turn = TurnId::new();
    let call = |id: &str, params: Value| RpcRequest::new(id.to_owned(), "turn/steer", params);
    let params = |expected: Option<&TurnId>| {
        json!({"session_id":session,
        "expected_turn_id":expected,"require_active":true,
        "input":[{"kind":"text","text":"correction"}]})
    };
    for (id, expected) in [("missing", None), ("idle", Some(&turn))] {
        let request = call(id, params(expected));
        handle_turn_steer(
            &ws,
            &state,
            &ledger,
            &contracts,
            &active,
            &connections,
            None,
            features,
            id.into(),
            &request,
        )
        .await;
        let expected_error = if expected.is_none() {
            RpcError::invalid_params("require_active needs expected_turn_id")
        } else {
            RpcError::invalid_request("the expected turn is no longer active")
        };
        assert_eq!(
            recv_rpc_response_with_id(&mut rx, id).await["error"],
            serde_json::to_value(expected_error).unwrap(),
            "{id}: active-only steering must not enter legacy turn/start"
        );
        assert!(active.lock().await.is_empty());
    }

    let task = tokio::spawn(std::future::pending::<()>());
    let mut entry = test_active_turn(turn.clone(), task.abort_handle());
    let buffer = Arc::new(octos_agent::SteerBuffer::default());
    entry.steer = Some(buffer.clone());
    let turn_state = entry.state.clone();
    active.lock().await.insert(session.clone(), entry);
    let request = call("running", params(Some(&turn)));
    handle_turn_steer(
        &ws,
        &state,
        &ledger,
        &contracts,
        &active,
        &connections,
        None,
        features,
        "running".into(),
        &request,
    )
    .await;
    assert_eq!(
        recv_rpc_response_with_id(&mut rx, "running").await["result"]["steered"],
        true
    );
    assert_eq!(buffer.drain(), ["correction"]);

    *turn_state.lock().await = TurnState::Terminal(TerminalReason::Completed);
    let request = call("ended", params(Some(&turn)));
    handle_turn_steer(
        &ws,
        &state,
        &ledger,
        &contracts,
        &active,
        &connections,
        None,
        features,
        "ended".into(),
        &request,
    )
    .await;
    assert_eq!(
        recv_rpc_response_with_id(&mut rx, "ended").await["error"],
        serde_json::to_value(RpcError::invalid_request(
            "the expected turn is no longer active"
        ))
        .unwrap()
    );
    assert!(buffer.is_empty());
    assert_eq!(
        active.lock().await.len(),
        1,
        "no successor turn was admitted"
    );
    task.abort();
}

// The process-wide host scope cannot be reset. Isolate this boundary test so
// ordinary profile tests never inherit it, even when libtest runs in parallel.
#[tokio::test]
async fn host_scope_denies_an_already_loaded_foreign_profile() {
    const CHILD: &str = "OCTOS_TEST_HOST_SCOPE_RESOLVER";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "api::ui_protocol_transport::tests::host_scope_denies_an_already_loaded_foreign_profile",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let (dir, _hidden) = crate::runtime::chat_workspace::tempdir_with_hidden_guard();
    let (mut state, _profile, _cleanup) =
        state_with_profile_llm(dir.path(), "allowed", Arc::new(NoopLlm)).await;
    let foreign = make_m11e_profile_with_llm_and_sandbox(
        "foreign",
        &dir.path().join("foreign"),
        Arc::new(NoopLlm),
        Default::default(),
    )
    .await;
    Arc::get_mut(&mut state)
        .unwrap()
        .profiles
        .insert("foreign".into(), foreign);
    assert!(resolve_session_profile_runtime(&state, Some("foreign")).is_some());
    use crate::autonomy::agent_orchestrator::InProcessAgentOrchestrator;
    let check_timer = |queue: InProcessAgentOrchestrator| {
        let target = SessionKey::new("web", "timer");
        let _ = queue.enqueue_cron_fire_continuation(&target, "allowed", "tick", 1, "tick", false);
        assert_eq!(
            queue.pending_continuation_count_for_session_for_test(&target, "allowed"),
            1
        );
    };
    let queue = InProcessAgentOrchestrator::default();
    let store = tempfile::tempdir().unwrap();
    std::fs::write(store.path().join("supervisor-snapshot.json"), b"{").unwrap();
    let error = queue.configure_supervisor_store(store.path()).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    check_timer(queue);
    crate::runtime::host_scope::enable("allowed").unwrap();
    check_timer(InProcessAgentOrchestrator::default());
    assert!(resolve_session_profile_runtime(&state, Some("allowed")).is_some());
    assert!(resolve_session_profile_runtime(&state, Some("foreign")).is_none());
    assert!(resolve_session_profile_runtime(&state, None).is_none());
}

// ---------------------------------------------------------------------------
// #1959 — goal-event generation guard: a stale update can't overtake a clear.
// ---------------------------------------------------------------------------

/// #1973 fix-round — the process-global event ledger's INIT (including disk
/// recovery) runs exactly once even when N callers race the first
/// `event_ledger()` call (global drain vs stdio connection at serve boot).
/// Before, recovery ran BEFORE the `get_or_init` install: two racers could
/// both replay the same JSONL and both synthesize orphan-terminal records,
/// interleaving appends before one loser's ledger was discarded.
///
/// Drives the extracted once-init core (`event_ledger_init_once`) with its
/// own `OnceLock` + 8 threads: exactly one runs the init closure (recovery
/// is inside it), every caller gets the same `Arc`, and the seeded orphan is
/// swept by exactly ONE synthesized terminal.
#[test]
fn event_ledger_recovery_runs_exactly_once_across_concurrent_initializers() {
    let temp = tempfile::tempdir().expect("tempdir");
    let session_id = SessionKey("local:init-race-orphan".into());
    // Seed a durable dir with a session whose last task row is NON-terminal,
    // so the recovery has a real orphan sweep to perform.
    {
        let ledger = UiProtocolLedger::with_config(LedgerConfig::durable(temp.path().into()));
        let task: octos_core::ui_protocol::TaskUpdatedEvent = serde_json::from_value(json!({
            "session_id": session_id.0.clone(),
            "task_id": octos_core::TaskId::new().to_string(),
            "title": "ghost task",
            "state": "running",
        }))
        .expect("task event");
        ledger.append_notification(UiNotification::TaskUpdated(task));
    } // process "dies" — no terminal event

    static ONCE: OnceLock<Arc<UiProtocolLedger>> = OnceLock::new();
    let mut handles = Vec::new();
    for _ in 0..8 {
        let dir: PathBuf = temp.path().into();
        handles.push(std::thread::spawn(move || {
            event_ledger_init_once(&ONCE, Some(dir))
        }));
    }
    let results: Vec<(Arc<UiProtocolLedger>, bool)> = handles
        .into_iter()
        .map(|handle| handle.join().expect("join init thread"))
        .collect();

    let installs = results
        .iter()
        .filter(|(_, installed_now)| *installed_now)
        .count();
    assert_eq!(
        installs, 1,
        "exactly one caller may run the init closure (and thus the recovery)"
    );
    for (ledger, _) in &results {
        assert!(
            Arc::ptr_eq(ledger, &results[0].0),
            "every racer must get the same installed ledger"
        );
    }

    // The single recovery swept the orphan exactly once.
    let (events, _) = results[0]
        .0
        .snapshot_with_cursor(&session_id, None)
        .expect("snapshot");
    let synthesized = events
        .iter()
        .filter(|event| match &event.event {
            UiProtocolLedgerEvent::Notification(UiNotification::TaskUpdated(task)) => {
                task.runtime_detail.as_deref() == Some("orphaned_by_restart")
            }
            _ => false,
        })
        .count();
    assert_eq!(
        synthesized, 1,
        "one recovery → one synthesized orphan terminal, never N interleaved sets"
    );
}

// ---------------------------------------------------------------------------
// #1935 — interactive-turn goal-completion sentinel (serve path). Before this,
// sentinel detection + the independent verifier lived ONLY inside the
// autonomous `goal_context` accountant: an INTERACTIVE turn whose reply ended
// in `<goal:complete>` did nothing (only the explicit goal_update tool
// worked). `run_interactive_sentinel_completion` is the extracted, testable
// sentinel block `run_standalone_turn`'s interactive branch now calls.
// ---------------------------------------------------------------------------

// ---- task-return-unconsumed-steer-inputs: accepted-but-undrained steers are
// returned to the client as `turn/steer_dropped` at turn end ----

// ----------------------------------------------------------------------------
// #27f (R3) — result.md single-writer ownership.
// ----------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// #48b — serve/UI forwarder path: `fallback_switch` rows from
// `spawn_router_failover_forwarder` (same shape as the gateway path).
// ---------------------------------------------------------------------------

/// #48b — marker-prefixed terminal message produces exactly the
/// malformed_exhausted decision (and the CLI appends ONLY that row).

#[tokio::test]
async fn bc9_sf1_disconnect_releases_build_cache_slot() {
    let tmp = tempfile::tempdir().unwrap();
    let peers_root = tmp.path().join("peers");
    let slug = "bc9-disconnect";
    let slot = build_cache_peer::acquire_for_staging(
        &peers_root,
        tmp.path(),
        slug,
        None,
        None,
        &crate::build_cache::BuildCacheConfig {
            min_free_gb: 0,
            ..Default::default()
        },
    )
    .unwrap();
    let path = slot.path.clone();
    build_cache_slot_registry().park(build_cache_slot_registry_key(&peers_root, slug), slot);
    let session = SessionKey::with_profile_topic("cache", "api", "tab", &format!("peer-{slug}"));
    let turn = TurnId::new();
    let state = Arc::new(TokioMutex::new(TurnState::Active));
    build_cache_slot_registry()
        .reserve_staged(
            &build_cache_slot_registry_key(&peers_root, slug),
            &build_cache_turn_owner(&session, &turn, &state),
        )
        .unwrap();
    let active: SharedActiveTurns = Arc::new(TokioMutex::new(HashMap::new()));
    let connection: SharedConnectionTurns = Arc::new(TokioMutex::new(HashMap::new()));
    let handle = tokio::spawn(std::future::pending::<()>());
    let mut entry = test_active_turn(turn.clone(), handle.abort_handle());
    entry.state = state.clone();
    active.lock().await.insert(session.clone(), entry);
    connection.lock().await.insert(
        session,
        ConnectionTurn {
            finished: std::future::pending().boxed().shared(),
            turn_id: turn,
            state,
        },
    );
    abort_connection_turns(
        &active,
        &connection,
        &ScopePolicy::default(),
        &UiProtocolLedger::new(16),
        &PendingApprovalStore::default(),
        &PendingQuestionStore::default(),
    )
    .await;
    assert!(
        !path.join("holder.json").exists(),
        "disconnect must return the held cache slot"
    );
    assert!(handle.await.unwrap_err().is_cancelled());
}

// ---------------------------------------------------------------------------
// Recall index methods: `memory/search` filter + `memory/ingest` validation
// (docs/adr/personal-memory-tiers.md). Pure helpers; the handlers add only
// the identity → runtime resolution shared with `memory/overview`.
// ---------------------------------------------------------------------------

// ── UPCR-2026-036: `octos serve --host-managed` ─────────────────────────────

// ---------------------------------------------------------------------------
// OctoSense ADR 0004 G1 (kernel half): an external client's approvals go only
// to that client (UPCR-2026-036).
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// #2625: an external client's prompts stay hidden from the host after a
// restart, or once the transport's bounded owner table forgot them: their
// ledger records carry a durable `external_prompt` marker (UPCR-2026-036).
// ---------------------------------------------------------------------------

#[path = "ui_protocol_prompt_durability_tests.rs"]
mod prompt_durability;

#[path = "ui_protocol_ws_lifetime_tests.rs"]
mod ws_lifetime_tests;

#[path = "ui_protocol_chat_workspace_tests.rs"]
mod chat_workspace_tests;

#[cfg(unix)]
#[path = "ui_protocol_grant_io_tests.rs"]
mod grant_io_tests;

include!("ui_protocol_file_mutation_tests.rs");
include!("ui_protocol_terminal_time_tests.rs");

include!("ui_protocol_durability_tests.rs");

/// T-0531: the spawn-report inline cap is a hard off-by-one boundary (chars,
/// not bytes): exactly at the cap the report inlines full with no truncation
/// marker; over it the preview truncates AND carries the read_task_output
/// recovery pointer. Table-driven over the boundary + recovery cases.
#[test]
fn spawn_report_announcement_cap_boundary_is_exact_and_over_cap_recovers() {
    for (len, expect_truncated) in [
        (SPAWN_REPORT_INLINE_CAP_CHARS, false),
        (SPAWN_REPORT_INLINE_CAP_CHARS + 1, true),
    ] {
        let body = "y".repeat(len);
        let out = format_spawn_report_announcement("review-octos-web", &body, Some("task-1"));
        assert_eq!(
            out.contains("preview truncated"),
            expect_truncated,
            "len {len} truncation marker mismatch"
        );
        if !expect_truncated {
            assert!(out.contains(&body), "exact-cap report must inline in full");
        } else {
            assert!(
                out.contains(r#"read_task_output(task_handle="task-1")"#),
                "over-cap preview must point at the recovery path: {out}"
            );
        }
    }
}

// T-0309: work-secret grants-file corruption must not strip ordinary browser
// turns of their existing capability, while the secret path stays fail-closed.
/// #924 allow-side: a request with no Origin header (or an empty/whitespace
/// one) must be ALLOWED — TUI / gateway / scripts send none. The deny tests
/// cannot substitute for this allow-side contract; losing it silently
/// regresses legitimate non-browser clients.
#[test]
fn ws_origin_gate_allows_absent_or_empty_origin() {
    let headers = HeaderMap::new();
    assert_eq!(
        decide_ws_origin_gate(&headers, None, &[], false),
        WsOriginDecision::Allow,
    );
    let mut headers = HeaderMap::new();
    headers.insert(axum::http::header::ORIGIN, "".parse().unwrap());
    assert_eq!(
        decide_ws_origin_gate(&headers, None, &[], false),
        WsOriginDecision::Allow,
    );
    let mut headers = HeaderMap::new();
    headers.insert(axum::http::header::ORIGIN, "   ".parse().unwrap());
    assert_eq!(
        decide_ws_origin_gate(&headers, None, &[], false),
        WsOriginDecision::Allow,
    );
}

/// T-0538: protocol-boundary sanitizer — tool_context rejects path
/// separators, >64 chars, and empty/whitespace input.
#[test]
fn should_normalize_safe_tool_context_at_protocol_boundary() {
    assert_eq!(
        normalize_tool_context(Some("  notebook  ")),
        Some("notebook".to_string())
    );
    assert_eq!(normalize_tool_context(None), None);
    assert_eq!(normalize_tool_context(Some("")), None);
    assert_eq!(normalize_tool_context(Some("notebook/other")), None);
    assert_eq!(normalize_tool_context(Some(&"a".repeat(65))), None);
}

mod corrupt_grants_tests {}

#[test]
fn peer_checkpoint_is_owned_intermediate_and_never_consumed_as_a_final_result() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let profile = "test-owned-checkpoint-v4";
    let slug = "maker";
    let caller = SessionKey::with_profile_topic(profile, "api", "writer", "peer-maker");
    let other = SessionKey::with_profile_topic(profile, "api", "other", "peer-maker");
    let owner = SessionKey::with_profile(profile, "api", "master");
    let dir = root.join(slug);
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("brief.md"), "Make an artifact").unwrap();
    std::fs::write(dir.join("originator"), &owner.0).unwrap();
    peer_wire_registry().register(peer_wire_key(profile, slug), caller.clone());
    assert!(publish_peer_checkpoint(root, profile, &other, "turn-a", "forged").is_err());
    assert!(
        publish_peer_checkpoint(
            root,
            profile,
            &caller,
            "turn-a",
            "attempt-a/cycle.json ready for review"
        )
        .is_ok()
    );
    assert!(!dir.join("result.md").exists());
    let receipts = Arc::new(StdMutex::new(HashMap::new()));
    let gather = build_peer_gather_callback_for_turn(
        root.into(),
        Some((owner, receipts.clone())),
        profile.into(),
    );
    let output = gather(Some(vec![slug.into()])).unwrap();
    assert!(output.contains("attempt-a/cycle.json ready for review"));
    assert!(output.contains("not completion"));
    assert!(receipts.lock().unwrap().is_empty());
    std::fs::write(dir.join("closed"), "closed").unwrap();
    assert!(publish_peer_checkpoint(root, profile, &caller, "turn-b", "after close").is_err());
    evict_peer_wire_session(&caller);
}

// ===========================================================================
// T-0548 / UPCR-2026-RD1002E7E — synchronous memory/entries, memory/edit,
// memory/delete over the session-scoped profile.
// ===========================================================================

/// Create a local solo profile and return its on-disk memory dir.
fn memory_dir_of(state: &AppState, profile_id: &str) -> std::path::PathBuf {
    let store = state.profile_store.as_ref().expect("profile store");
    let profile = store.get(profile_id).unwrap().expect("profile exists");
    store.resolve_data_dir(&profile).join("memory")
}

fn write_memory_entries(memory_dir: &std::path::Path, blocks: &[&str]) {
    std::fs::create_dir_all(memory_dir).unwrap();
    std::fs::write(
        memory_dir.join("MEMORY.md"),
        format!("{}\n", blocks.join("\n\n")),
    )
    .unwrap();
}

fn create_test_profile(state: &Arc<AppState>, name: &str, id: &str, email: &str) {
    create_or_get_local_solo_profile(state, local_profile_params(name, id, email))
        .expect("create memory profile");
}

fn memory_state(blocks: &[&str]) -> (tempfile::TempDir, Arc<AppState>, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let state = local_profile_state_with_sessions(dir.path());
    create_test_profile(&state, "Ada", "ada", "ada@example.com");
    let memory_dir = memory_dir_of(&state, "ada");
    write_memory_entries(&memory_dir, blocks);
    (dir, state, memory_dir)
}

fn entry_version_of(memory_dir: &std::path::Path, entry_id: &str) -> String {
    let content = std::fs::read_to_string(memory_dir.join("MEMORY.md")).unwrap();
    let parsed = crate::memory_consolidate::entry::parse_memory_md(&content).unwrap();
    match parsed {
        crate::memory_consolidate::entry::ParsedMemory::Entries(entries) => entries
            .iter()
            .find(|e| e.id == entry_id)
            .map(|e| e.content_hash())
            .expect("entry exists"),
        _ => panic!("expected entries"),
    }
}

fn memory_user(profile_id: &str) -> AuthIdentity {
    AuthIdentity::User {
        id: profile_id.to_string(),
        role: UserRole::User,
    }
}

/// Sends one `memory/edit` as `session`'s profile and returns the reply frame.
async fn memory_edit(
    state: &Arc<AppState>,
    session: &SessionKey,
    entry_id: &str,
    version: String,
    content: &str,
) -> serde_json::Value {
    let (ws, mut rx) = ws_connection_for_test(8);
    let params = octos_core::ui_protocol::MemoryEditParams {
        session_id: Some(session.to_string()),
        entry_id: entry_id.into(),
        version,
        content: content.into(),
    };
    let user = memory_user(session.profile_id().unwrap());
    handle_memory_edit(
        &ws,
        state,
        &HeaderMap::new(),
        Some(&user),
        true,
        "edit".into(),
        params,
    )
    .await;
    recv_rpc_json(&mut rx).await
}

/// Sends one `memory/delete` as `session`'s profile and returns the reply frame.
async fn memory_delete(
    state: &Arc<AppState>,
    session: &SessionKey,
    entry_id: &str,
    version: String,
) -> serde_json::Value {
    let (ws, mut rx) = ws_connection_for_test(8);
    let params = octos_core::ui_protocol::MemoryDeleteParams {
        session_id: Some(session.to_string()),
        entry_id: entry_id.into(),
        version,
    };
    let user = memory_user(session.profile_id().unwrap());
    handle_memory_delete(
        &ws,
        state,
        &HeaderMap::new(),
        Some(&user),
        true,
        "delete".into(),
        params,
    )
    .await;
    recv_rpc_json(&mut rx).await
}

#[tokio::test]
async fn recall_records_page_and_delete_only_the_authorized_persisted_version() {
    use octos_memory::{RecallStore, Record, RecordKind};
    let (dir, state, _) = memory_state(&[]);
    let open = || RecallStore::open(dir.path(), Default::default()).unwrap();
    let store = open();
    let doc = Record::new(
        "doc:mail:1",
        RecordKind::Document,
        "mail",
        chrono::Utc::now(),
        "first",
        "",
    );
    let mut changed = doc.clone();
    changed.body = Some("edited".into());
    let peer = Record::new(
        "episode:2",
        RecordKind::Episode,
        "episodes",
        doc.timestamp,
        "",
        "",
    );
    let bank = Record::new(
        "bank:saved",
        RecordKind::Knowledge,
        "bank",
        doc.timestamp,
        "",
        "",
    );
    store.upsert(vec![doc, peer, bank], vec![]).unwrap();
    let cmd = |m, p| UiCommand::from_method_and_params(m, p).unwrap();
    let call = |m, p| memory_records::execute(&store, cmd(m, p));
    let page = call("memory/records", json!({"limit":1})).unwrap();
    let old = &page["records"][0]["version"];
    assert_eq!(page["next_cursor"], "doc:mail:1");
    let tail = call("memory/records", json!({"cursor":page["next_cursor"]})).unwrap();
    assert_eq!(tail["records"][0]["id"], "episode:2");
    assert!(tail["next_cursor"].is_null());
    assert_eq!(
        call("memory/record_sources", json!({})).unwrap()["sources"],
        json!(["episodes", "mail"])
    );
    store.upsert(vec![changed], vec![]).unwrap();
    let del =
        |id, version: &Value| call("memory/record_delete", json!({"id":id,"version":version}));
    let stale = del("doc:mail:1", old).unwrap_err();
    assert_eq!(stale.code, -32171);
    let version = &stale.data.unwrap()["current_version"];
    let (ws, mut rx) = ws_connection_for_test(8);
    let foreign = SessionKey::with_profile("grace", "local", "web");
    let params = json!({"id":"doc:mail:1","version":version,"session_id":foreign});
    memory_records::handle(
        &ws,
        &state,
        &HeaderMap::new(),
        Some(&memory_user("ada")),
        "deny".into(),
        cmd("memory/record_delete", params),
    )
    .await;
    let denied = recv_rpc_json(&mut rx).await;
    assert_eq!(denied["error"]["code"], -32602);
    assert_eq!(denied["error"]["data"]["auth_scope_violation"], true);
    assert_eq!(del("bank:saved", version).unwrap_err().code, -32170);
    store.touch("doc:mail:1").unwrap();
    assert_eq!(del("doc:mail:1", version).unwrap()["version"], *version);
    assert_eq!(del("doc:mail:1", version).unwrap_err().code, -32170);
    drop(store);
    let persisted = open();
    assert!(persisted.get("doc:mail:1").unwrap().is_none());
    assert!(persisted.get("bank:saved").unwrap().is_some());
}

const MEM_E1: &str = "likes green tea (updated: 2026-01-01) ^m4k2abq";
const MEM_E2: &str = "lives in Lisbon (updated: 2026-01-05) ^mzzzzz2";

#[tokio::test]
async fn should_edit_memory_entry_verbatim_through_rpc_with_refresh_disabled() {
    let (_dir, state, memory_dir) = memory_state(&[MEM_E1, MEM_E2]);
    // No profile runtime, no LLM, no refresh service: the edit must still
    // land (no model call, independent of the refresh toggle).
    let session = SessionKey::with_profile_topic("ada", "local", "web-1", "coding");
    let (ws, mut rx) = ws_connection_for_test(8);
    handle_memory_entries(
        &ws,
        &state,
        &HeaderMap::new(),
        Some(&memory_user("ada")),
        true,
        "list-1".into(),
        octos_core::ui_protocol::MemoryEntriesParams {
            session_id: Some(session.to_string()),
        },
    )
    .await;
    let listed = recv_rpc_json(&mut rx).await;
    let entries = listed["result"]["entries"]
        .as_array()
        .expect("entries list");
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["id"], json!("^m4k2abq"));
    assert_eq!(entries[0]["text"], json!(MEM_E1));
    assert_eq!(listed["result"]["truncated"], json!(false));
    assert_eq!(listed["result"]["total"], json!(2));
    let version = entries[0]["version"].as_str().unwrap().to_string();
    assert_eq!(version, entry_version_of(&memory_dir, "^m4k2abq"));

    let edited = memory_edit(&state, &session, "^m4k2abq", version, "prefers oolong").await;
    assert_eq!(edited["result"]["entry_id"], json!("^m4k2abq"));
    let content = std::fs::read_to_string(memory_dir.join("MEMORY.md")).unwrap();
    let new_text = match crate::memory_consolidate::entry::parse_memory_md(&content).unwrap() {
        crate::memory_consolidate::entry::ParsedMemory::Entries(entries) => entries[0].text.clone(),
        _ => panic!("expected entries"),
    };
    assert!(
        new_text.starts_with("prefers oolong (updated: ") && new_text.ends_with(" ^m4k2abq"),
        "body is the user text verbatim with the kernel stamp and unchanged id: {new_text}"
    );
    assert_eq!(
        edited["result"]["version"],
        json!(crate::memory_consolidate::entry::sha256_hex(&new_text))
    );
}

#[tokio::test]
async fn should_conflict_on_stale_memory_edit_version_and_change_nothing() {
    let (_dir, state, memory_dir) = memory_state(&[MEM_E1]);
    let before = std::fs::read_to_string(memory_dir.join("MEMORY.md")).unwrap();
    let session = SessionKey::with_profile_topic("ada", "local", "web-1", "coding");
    let frame = memory_edit(&state, &session, "^m4k2abq", "0".repeat(64), "never stored").await;
    assert_eq!(
        frame["error"]["code"],
        json!(octos_core::ui_protocol::rpc_error_codes::RESOURCE_CONFLICT)
    );
    assert_eq!(frame["error"]["data"]["kind"], json!("version_conflict"));
    assert_eq!(
        frame["error"]["data"]["current_version"],
        json!(entry_version_of(&memory_dir, "^m4k2abq"))
    );
    assert_eq!(
        std::fs::read_to_string(memory_dir.join("MEMORY.md")).unwrap(),
        before,
        "a conflict changes nothing"
    );
}

#[tokio::test]
async fn should_report_not_found_for_another_profiles_memory_entry() {
    let (_dir, state, ada_dir) = memory_state(&[MEM_E1]);
    create_test_profile(&state, "Grace", "grace", "grace@example.com");
    write_memory_entries(&memory_dir_of(&state, "grace"), &[MEM_E2]);
    let before = std::fs::read_to_string(ada_dir.join("MEMORY.md")).unwrap();
    // Grace's session addresses Ada's entry id: it must NOT be found in
    // Grace's profile and Ada's file must not change.
    let grace_session = SessionKey::with_profile_topic("grace", "local", "web-9", "coding");
    let version = entry_version_of(&ada_dir, "^m4k2abq");
    let frame = memory_delete(&state, &grace_session, "^m4k2abq", version).await;
    assert_eq!(
        frame["error"]["code"],
        json!(octos_core::ui_protocol::rpc_error_codes::RESOURCE_NOT_FOUND)
    );
    assert_eq!(
        frame["error"]["data"]["resource_type"],
        json!("memory_entry")
    );
    assert_eq!(
        std::fs::read_to_string(ada_dir.join("MEMORY.md")).unwrap(),
        before
    );
    // Malformed ids are invalid_params, not not_found.
    let frame = memory_delete(&state, &grace_session, "not-an-id", "0".repeat(64)).await;
    assert_eq!(frame["error"]["code"], json!(-32602));
}

#[tokio::test]
async fn should_delete_memory_entry_through_rpc_and_cascade_to_archives() {
    let (_dir, state, memory_dir) = memory_state(&[MEM_E1, MEM_E2]);
    let archive_dir = memory_dir.join("archive");
    std::fs::create_dir_all(&archive_dir).unwrap();
    std::fs::write(
        archive_dir.join("2026-01.md"),
        "old tea note (updated: 2025-12-01) ^m4k2abq\n",
    )
    .unwrap();
    let session = SessionKey::with_profile_topic("ada", "local", "web-1", "coding");
    let version = entry_version_of(&memory_dir, "^m4k2abq");
    let frame = memory_delete(&state, &session, "^m4k2abq", version.clone()).await;
    assert_eq!(frame["result"]["entry_id"], json!("^m4k2abq"));
    assert_eq!(frame["result"]["version"], json!(version));
    let content = std::fs::read_to_string(memory_dir.join("MEMORY.md")).unwrap();
    assert!(!content.contains("^m4k2abq") && content.contains("^mzzzzz2"));
    let archive = std::fs::read_to_string(archive_dir.join("2026-01.md"));
    assert!(
        archive.is_err() || !archive.as_deref().unwrap().contains("^m4k2abq"),
        "archived copy scrubbed too"
    );
}
// ---------------------------------------------------------------------------
// UPCR-2026-R48CB467B / T-0556 — `profile/skills/install_reviewed`: the
// reviewed-install method exists only on cores that implement the binding,
// and even there it is strict opt-in. An old core (or an unnegotiated
// connection) answers `method_not_supported`, never a silently-weakened
// install; the web simply has no entry point to offer.
// ---------------------------------------------------------------------------

/// Connection features for the reviewed-install surface (v1 token, not
/// admin-scoped) shared by the capability-gate and registry-platform tests.
fn reviewed_install_features() -> ConnectionUiFeatures {
    ConnectionUiFeatures::from_requested_feature_tokens(
        ["profile.skills.reviewed_install.v1"],
        false,
    )
}

/// T-0538 fallback path: with NO session runtime, `mcp_status_list_result`
/// must project the oauth flag from `profile.config.mcp_servers` — true for
/// an OAuth connector and ALWAYS-present false for a plain one — so a fresh
/// page can offer re-authorization without a live runtime.
#[test]
fn mcp_status_list_fallback_projects_config_oauth_true_and_false() {
    let dir = tempfile::tempdir().unwrap();
    // No profile runtimes registered -> resolve_session_profile_runtime is
    // None and the fallback reads profile.config.mcp_servers.
    let state = Arc::new(local_profile_state(dir.path()));
    create_test_profile(&state, "Ada", "ada", "ada@example.com");
    let store = state.profile_store.as_ref().expect("profile store");
    let mut profile = store.get("ada").unwrap().expect("ada profile");
    let plain_cfg = || octos_agent::McpServerConfig {
        id: None,
        name: None,
        enabled: true,
        allowlist_entry_id: None,
        command: Some("echo".into()),
        args: vec![],
        env: std::collections::HashMap::new(),
        url: None,
        headers: std::collections::HashMap::new(),
        oauth: false,
        scopes: vec![],
        concurrency_class: None,
    };
    let mut oauth_cfg = plain_cfg();
    oauth_cfg.id = Some("gh".into());
    oauth_cfg.oauth = true;
    let mut plain = plain_cfg();
    plain.id = Some("fs".into());
    profile.config.mcp_servers = vec![oauth_cfg, plain];
    store
        .save(&profile)
        .expect("save profile with two connectors");

    let payload = mcp_status_list_result(&state, &SessionKey("local:fallback".into()), Some("ada"));
    let servers = payload["servers"]
        .as_array()
        .expect("servers array in the fallback payload");
    assert_eq!(servers.len(), 2, "both config rows surface");
    let oauth_row = servers
        .iter()
        .find(|row| row["id"] == "gh")
        .expect("oauth connector row");
    assert_eq!(
        oauth_row["oauth"],
        json!(true),
        "oauth config surfaces true"
    );
    let plain_row = servers
        .iter()
        .find(|row| row["id"] == "fs")
        .expect("plain connector row");
    assert!(
        plain_row.get("oauth").is_some(),
        "plain row carries an explicit oauth field, never omitted"
    );
    assert_eq!(
        plain_row["oauth"],
        json!(false),
        "plain config surfaces false"
    );
}

#[tokio::test]
async fn reviewed_install_capability_gate_and_announcement() {
    // The feature and method are announced exactly when the profile skills
    // surface exists; a core without the profile store has no entry point.
    let state = AppState::empty_for_tests();
    let capabilities = ConnectionUiFeatures::default().advertised_capabilities(&state);
    assert!(
        !capabilities
            .supported_features
            .iter()
            .any(|feature| feature == "profile.skills.reviewed_install.v1")
    );
    assert!(
        !capabilities
            .supported_methods
            .iter()
            .any(|method| method == "profile/skills/install_reviewed")
    );
    let dir = tempfile::tempdir().unwrap();
    let state = local_profile_state(dir.path());
    let capabilities = ConnectionUiFeatures::default().advertised_capabilities(&state);
    assert!(
        capabilities
            .supported_features
            .iter()
            .any(|feature| feature == "profile.skills.reviewed_install.v1"),
        "the feature is announced wherever the skills surface exists"
    );
    assert!(
        capabilities
            .supported_methods
            .iter()
            .any(|method| method == "profile/skills/install_reviewed")
    );

    let state = Arc::new(AppState::empty_for_tests());
    let (ws, mut rx) = ws_connection_for_test(8);
    let (rpc, install) = (RawRpc::new(&state, &ws), "profile/skills/install_reviewed");
    // A connection that never negotiated the feature (and a client of an old
    // core, which lacks the method entirely) stops at the gate.
    let request_params = || {
        json!({
            "package": "demo",
            "repo": "octos-org/demo",
            "source_commit": "a".repeat(40),
            "reviewed_at": "2026-11-10T00:00:00Z",
            "platform": "linux-x86_64",
        })
    };
    assert!(
        rpc.call(
            install,
            ConnectionUiFeatures::default(),
            "r1",
            request_params()
        )
        .await
    );
    let frame = recv_rpc_json(&mut rx).await;
    assert_eq!(
        frame["error"]["code"],
        json!(octos_core::ui_protocol::rpc_error_codes::METHOD_NOT_SUPPORTED)
    );

    // Negotiated: the gate passes and the TYPED schema answers — required
    // identity fields may not be omitted, and unknown fields (a branch
    // substitute) are rejected rather than silently ignored.
    let features = reviewed_install_features();
    assert!(
        rpc.call(install, features, "r2", json!({ "package": "demo" }))
            .await
    );
    let frame = recv_rpc_json(&mut rx).await;
    assert_eq!(
        frame["error"]["code"],
        json!(octos_core::ui_protocol::rpc_error_codes::INVALID_PARAMS)
    );
    let mut params = request_params();
    params["branch"] = json!("latest");
    assert!(rpc.call(install, features, "r3", params).await);
    let frame = recv_rpc_json(&mut rx).await;
    assert_eq!(
        frame["error"]["code"],
        json!(octos_core::ui_protocol::rpc_error_codes::INVALID_PARAMS),
        "deny_unknown_fields must reject a branch substitute"
    );
}

/// UPCR-2026-R48CB467B / T-0563 — `profile/skills/registry/search` reports
/// the Core host platform (`server_platform`, the SAME `platform_key()`
/// `install_reviewed` validates against) so the web can build a legal
/// reviewed-install request for source-only and multi-platform packages
/// without guessing from the browser.
static REGISTRY_URL_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// UPCR-2026-R48CB467B / T-0563 — `profile/skills/registry/search` reports
/// the Core host platform (`server_platform`, the SAME `platform_key()`
/// `install_reviewed` validates against) so a client can build a legal
/// reviewed-install request for a source-only package (no `binaries` map to
/// read a key from) without guessing from the browser.
#[allow(unsafe_code)]
#[tokio::test]
async fn registry_search_reports_the_core_host_platform_for_reviewed_install() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let _env_lock = REGISTRY_URL_ENV_LOCK.lock().await;
    let host = crate::commands::skills::platform_key();
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/registry.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "name": "source-only-pack",
            "description": "no binaries at all",
            "repo": "octos-org/source-only-pack",
            "skills": ["source_only_skill"],
            "source_commit": "a".repeat(40),
            "reviewed_at": "2026-11-10T00:00:00Z",
        }])))
        .mount(&server)
        .await;
    struct EnvGuard(&'static str);
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            // SAFETY: serialized by REGISTRY_URL_ENV_LOCK for this process.
            unsafe { std::env::remove_var(self.0) };
        }
    }
    // SAFETY: serialized by REGISTRY_URL_ENV_LOCK; restored by EnvGuard.
    unsafe {
        std::env::set_var(
            "OCTOS_SKILLS_REGISTRY_URL",
            format!("{}/registry.json", server.uri()),
        )
    };
    let _env_guard = EnvGuard("OCTOS_SKILLS_REGISTRY_URL");

    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(local_profile_state(dir.path()));
    create_test_profile(&state, "Ada", "ada", "ada@example.com");
    let (ws, mut rx) = ws_connection_for_test(8);
    let rpc = RawRpc::new(&state, &ws);

    // Source-only package: the projection still reports the host platform.
    assert!(
        rpc.call(
            "profile/skills/registry/search",
            ConnectionUiFeatures::default(),
            "s1",
            json!({"profile_id": "ada"}),
        )
        .await
    );
    let frame = recv_rpc_json(&mut rx).await;
    assert_eq!(frame["error"], Value::Null, "search must succeed: {frame}");
    let result = &frame["result"];
    let server_platform = result["server_platform"]
        .as_str()
        .expect("server_platform is reported");
    assert!(!server_platform.is_empty() && server_platform.len() <= 64);
    assert_eq!(
        server_platform, host,
        "same platform_key() install validates"
    );

    // A request built from server_platform passes the install platform gate;
    // a foreign platform is rejected BEFORE any registry fetch or disk write.
    let reviewed = reviewed_install_features();
    let params = |platform: &str| {
        json!({
            "package": "source-only-pack",
            "repo": "octos-org/source-only-pack",
            "source_commit": "a".repeat(40),
            "reviewed_at": "2026-11-10T00:00:00Z",
            "platform": platform,
            "profile_id": "ada",
        })
    };
    assert!(
        rpc.call(
            "profile/skills/install_reviewed",
            reviewed,
            "i1",
            params("plan9-8086")
        )
        .await
    );
    let frame = recv_rpc_json(&mut rx).await;
    assert_eq!(
        frame["error"]["data"]["kind"],
        json!("reviewed_install_platform_unavailable"),
        "wrong platform fails closed before any network/disk work: {frame}"
    );
    assert!(
        rpc.call(
            "profile/skills/install_reviewed",
            reviewed,
            "i2",
            params(server_platform)
        )
        .await
    );
    let frame = recv_rpc_json(&mut rx).await;
    assert_ne!(
        frame["error"]["data"]["kind"],
        json!("reviewed_install_platform_unavailable"),
        "the reported platform must be accepted by the install gate: {frame}"
    );
}

#[tokio::test]
async fn full_access_review_still_requires_a_backend_that_binds_its_tool_roster() {
    use octos_agent::tools::mcp_agent::{SharedBackend, session_backend};
    let dir = tempfile::tempdir().unwrap();
    let (state, profile, _cleanup) =
        state_with_profile_llm(dir.path(), "alpha", Arc::new(NoopLlm)).await;
    let session = SessionKey::with_profile("alpha", "api", "review");
    let full = octos_agent::EffectivePermissions::danger_full_access();
    let runtime = state
        .session_cache
        .get_or_init_with_permissions(&profile, session, None, full, 0)
        .await
        .unwrap();
    let (tools, grant) = native_review_tools(&runtime);
    assert_eq!(grant.effective, full);
    assert!(grant.scope.is_none());
    let names: Vec<_> = tools
        .specs_shared()
        .as_slice()
        .iter()
        .map(|s| s.name.clone())
        .collect();
    assert_eq!(grant.allowed_tools.as_ref(), Some(&names));
    let raw: SharedBackend = Arc::new(crate::api::swarm::TestStubBackend::default());
    assert!(session_backend(&raw, &grant).is_err());
}

#[tokio::test]
async fn permission_set_reloads_default_alias_runtime_policy() {
    let dir = tempfile::tempdir().unwrap();
    let (state, profile, _cleanup) =
        state_with_profile_llm(dir.path(), "alpha", Arc::new(NoopLlm)).await;
    let base = SessionKey::with_profile("alpha", "api", "chat");
    let alias = SessionKey(format!("{}#default", base.0));
    let other = SessionKey(format!("{}#work", base.0));
    let mut sessions = octos_bus::SessionManager::open(&profile.data_dir).unwrap();
    sessions.ensure_session_record(&base).await.unwrap();

    let generation = |key: &SessionKey| state.session_cache.session_generation(key);
    let before = state
        .session_cache
        .get_or_init_with_permissions(
            &profile,
            alias.clone(),
            None,
            octos_agent::EffectivePermissions::default(),
            generation(&alias),
        )
        .await
        .unwrap();
    assert_eq!(
        before.permissions.permission_profile,
        octos_agent::PermissionProfile::WorkspaceWrite
    );
    assert!(before.sandbox.workspace_write);
    let base_epoch = generation(&base);
    let alias_epoch = generation(&alias);
    let work_epoch = generation(&other);
    permission_profile_set_result(
        &state,
        octos_core::ui_protocol::PermissionProfileSetParams {
            session_id: base.clone(),
            update: octos_core::ui_protocol::PermissionProfileUpdate {
                mode: Some(octos_core::ui_protocol::PermissionProfileMode::ReadOnly),
                network: Some(octos_core::ui_protocol::PermissionNetworkPolicy::Deny),
                approval_policy: None,
            },
            runtime_mode: None,
        },
        Some("alpha"),
        None,
    )
    .await
    .unwrap();
    assert_eq!(generation(&base), base_epoch + 1);
    assert_eq!(generation(&alias), alias_epoch + 1);
    assert_eq!(generation(&other), work_epoch);
    assert!(
        state
            .session_cache
            .get_cached_with_hint(&profile, alias.clone(), None)
            .await
            .is_none(),
        "base SET must evict the writable alias runtime"
    );
    let after = session_runtime_with_effective_permissions(&state, &alias, Some("alpha"))
        .await
        .unwrap();
    assert!(!Arc::ptr_eq(&before, &after));
    assert_eq!(
        after.permissions.permission_profile,
        octos_agent::PermissionProfile::ReadOnly
    );
    assert!(!after.sandbox.workspace_write);

    use crate::api::swarm::TestStubBackend;
    use octos_agent::tools::mcp_agent::{
        DispatchRequest, DispatchResponse, McpAgentBackend, SessionDispatchPermissions,
        SharedBackend,
    };
    use octos_agent::tools::{SpawnTool, Tool, ToolContext};
    struct BindingAdapter(Arc<crate::runtime::SessionRuntime>);
    #[async_trait::async_trait]
    impl McpAgentBackend for BindingAdapter {
        fn backend_label(&self) -> &'static str {
            "test"
        }
        fn endpoint_label(&self) -> String {
            "memory".into()
        }
        fn bind_session_permissions(
            &self,
            grant: &SessionDispatchPermissions,
        ) -> eyre::Result<SharedBackend> {
            let scope = self.0.agent.session_scope().unwrap();
            assert_eq!(grant.effective, self.0.permissions);
            assert!(Arc::ptr_eq(grant.scope.as_ref().unwrap(), scope));
            assert_eq!(grant.workspace, scope.workspace());
            assert!(!grant.sandbox.workspace_write && !grant.sandbox.allow_network);
            assert_eq!(grant.allowed_tools.as_ref().unwrap(), &["read_file"]);
            assert!(grant.disallowed_tools.is_empty());
            Ok(Arc::new(TestStubBackend {
                output: "bound executor".into(),
            }))
        }
        async fn dispatch(&self, _: DispatchRequest) -> DispatchResponse {
            panic!("spawn dispatched to the unbound adapter")
        }
    }
    let ctx = ToolContext {
        effective_permissions: Some(Arc::new(after.permissions)),
        session_scope: after.agent.session_scope().cloned(),
        ..ToolContext::zero()
    };
    let args = json!({"task": "Return a greeting", "backend": "agent_mcp", "allowed_tools": ["read_file"]});
    let backends: [SharedBackend; 2] = [
        Arc::new(TestStubBackend::default()),
        Arc::new(BindingAdapter(after.clone())),
    ];
    for (backend, accepts) in backends.into_iter().zip([false, true]) {
        let (inbound, _receiver) = mpsc::channel(1);
        let spawn = SpawnTool::new(
            after.profile.llm.clone(),
            after.memory.episodes.clone(),
            after.workspace_root.clone(),
            inbound,
        )
        .with_sandbox(after.sandbox.clone())
        .with_mcp_agent_backend(backend, None);
        let result = spawn.execute_with_context(&ctx, &args).await.unwrap();
        assert_eq!(result.success, accepts, "{}", result.output);
        assert_eq!(result.output.contains("bound executor"), accepts);
    }

    let base_before_reverse = state
        .session_cache
        .get_or_init_with_permissions(
            &profile,
            base.clone(),
            None,
            octos_agent::EffectivePermissions::default(),
            generation(&base),
        )
        .await
        .unwrap();
    permission_profile_set_result(
        &state,
        octos_core::ui_protocol::PermissionProfileSetParams {
            session_id: alias.clone(),
            update: octos_core::ui_protocol::PermissionProfileUpdate {
                mode: Some(octos_core::ui_protocol::PermissionProfileMode::WorkspaceWrite),
                network: Some(octos_core::ui_protocol::PermissionNetworkPolicy::Deny),
                approval_policy: None,
            },
            runtime_mode: None,
        },
        Some("alpha"),
        None,
    )
    .await
    .unwrap();
    assert!(
        state
            .session_cache
            .get_cached_with_hint(&profile, base.clone(), None)
            .await
            .is_none(),
        "alias SET must evict the base runtime"
    );
    assert_eq!(
        generation(&other),
        work_epoch,
        "an unrelated topic must retain its generation"
    );
    drop(base_before_reverse);
}

#[tokio::test]
async fn permission_set_cancellation_still_invalidates_writable_runtime() {
    let dir = tempfile::tempdir().unwrap();
    let (state, profile, _cleanup) =
        state_with_profile_llm(dir.path(), "alpha", Arc::new(NoopLlm)).await;
    let base = SessionKey::with_profile("alpha", "api", "cancel-set");
    let mut sessions = octos_bus::SessionManager::open(&profile.data_dir).unwrap();
    sessions.ensure_session_record(&base).await.unwrap();
    let before = state
        .session_cache
        .get_or_init_with_permissions(
            &profile,
            base.clone(),
            None,
            octos_agent::EffectivePermissions::default(),
            state.session_cache.session_generation(&base),
        )
        .await
        .unwrap();
    assert!(before.sandbox.workspace_write);

    let persistence = octos_bus::session::lock_session_persistence(&base).await;
    let caller_state = state.clone();
    let caller_session = base.clone();
    let caller = tokio::spawn(async move {
        permission_profile_set_result(
            &caller_state,
            octos_core::ui_protocol::PermissionProfileSetParams {
                session_id: caller_session,
                update: octos_core::ui_protocol::PermissionProfileUpdate {
                    mode: Some(octos_core::ui_protocol::PermissionProfileMode::ReadOnly),
                    network: Some(octos_core::ui_protocol::PermissionNetworkPolicy::Deny),
                    approval_policy: None,
                },
                runtime_mode: None,
            },
            Some("alpha"),
            None,
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let published = session_permission_profiles()
                .get_state_explicit(&base, Some("alpha"))
                .is_some_and(|state| {
                    state.is_ok_and(|state| {
                        state.selection.mode
                            == octos_core::ui_protocol::PermissionProfileMode::ReadOnly
                    })
                });
            if published {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("SET should publish the durable downgrade before anchoring");
    caller.abort();
    assert!(caller.await.unwrap_err().is_cancelled());
    assert!(
        before.sessions.try_lock().is_err(),
        "the commit must retain its SessionManager mutation guard after RPC cancellation"
    );
    drop(persistence);

    tokio::time::timeout(Duration::from_secs(2), async {
        while state
            .session_cache
            .get_cached_with_hint(&profile, base.clone(), None)
            .await
            .is_some()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("cancelled SET must still evict the writable runtime");
    let after = session_runtime_with_effective_permissions(&state, &base, Some("alpha"))
        .await
        .unwrap();
    assert!(!Arc::ptr_eq(&before, &after));
    assert_eq!(
        after.permissions.permission_profile,
        octos_agent::PermissionProfile::ReadOnly
    );
    assert!(!after.sandbox.workspace_write);
}

#[tokio::test]
async fn permission_set_completion_tasks_are_bounded() {
    let tasks = crate::api::PermissionProfileSetTasks::default();
    let mut receivers = Vec::new();
    for _ in 0..crate::api::MAX_PERMISSION_PROFILE_SET_TASKS {
        receivers.push(
            tasks
                .try_spawn(std::future::pending::<()>())
                .expect("slot should be available"),
        );
    }
    assert!(tasks.try_spawn(std::future::pending::<()>()).is_none());
}

/// T-0216: when a project's flat `sessions` branch is a plain file, dangling
/// symlink, or symlink loop, the history catalog must still list the legal
/// `users` sibling, report the broken flat branch in `unavailable_workspaces`,
/// and stay read-only (no mkdir on the broken branch). A flat-only project with
/// a dangling `sessions` link must still report the unavailable diagnostic.
#[tokio::test]
async fn session_history_reports_broken_flat_but_keeps_users_sibling_read_only() {
    let (dir, _hidden) = crate::runtime::chat_workspace::tempdir_with_hidden_guard();
    let mut base = local_profile_state(dir.path());
    create_or_get_local_solo_profile(
        &base,
        local_profile_params("Owner", "history-owner", "owner@example.com"),
    )
    .expect("create owner");
    let profile_data_dir = base
        .profile_store
        .as_ref()
        .unwrap()
        .get("history-owner")
        .unwrap()
        .map(|p| base.profile_store.as_ref().unwrap().resolve_data_dir(&p))
        .unwrap();
    let runtime = make_m11e_profile_with_llm_and_sandbox(
        "history-owner",
        &profile_data_dir,
        Arc::new(NoopLlm),
        octos_agent::SandboxConfig::default(),
    )
    .await;
    let mut profiles = HashMap::new();
    profiles.insert("history-owner".to_string(), runtime);
    base.profiles = profiles;
    base.session_cache = Arc::new(
        crate::runtime::SessionRuntimeCache::new(8, Duration::from_secs(60))
            .with_sessions_in_cwd(true),
    );
    let state = Arc::new(base);
    let workspace = dir.path().join("degraded-project");
    std::fs::create_dir_all(&workspace).unwrap();
    let workspace = dunce::canonicalize(workspace).unwrap();
    let root = crate::runtime::session::project_sessions_root(&workspace, "history-owner");
    let key = SessionKey::with_profile_topic("history-owner", "api", "restored", "review");
    // Seed a users-only history store.
    {
        let mut handle = octos_bus::SessionHandle::open(&root, &key);
        handle
            .add_message(octos_core::Message::user("restored users-only history"))
            .await
            .unwrap();
        if root.join("sessions").exists() {
            std::fs::remove_dir(root.join("sessions")).unwrap();
        }
    }
    #[cfg(unix)]
    let broken_targets = [
        (None::<PathBuf>, true),
        (Some(root.join("missing-flat-target")), true),
        (Some(root.join("sessions")), true),
        (Some(root.join("missing-flat-only-target")), false),
    ];
    #[cfg(not(unix))]
    let broken_targets = [(None::<PathBuf>, true)];
    for (link_target, keep_users) in broken_targets {
        match &link_target {
            #[cfg(unix)]
            Some(target) => {
                std::os::unix::fs::symlink(target, root.join("sessions")).unwrap();
            }
            _ => {
                std::fs::write(root.join("sessions"), "not a directory").unwrap();
            }
        }
        if !keep_users {
            std::fs::remove_dir_all(root.join("users")).unwrap();
        }
        let before = std::fs::symlink_metadata(root.join("sessions")).unwrap();
        let request = RpcRequest::new(
            "degraded",
            "session/history/list",
            json!({"workspaces":[workspace]}),
        );
        let result = session_history::list(&state, &request, Some("history-owner"))
            .await
            .unwrap();
        assert_eq!(
            result["total"],
            usize::from(keep_users),
            "legal users sibling must list only when present: {result}"
        );
        if keep_users {
            assert_eq!(result["sessions"][0]["id"], key.0);
        }
        let unavailable = result["unavailable_workspaces"].as_array().unwrap();
        assert!(
            unavailable.iter().any(|w| w == &json!(workspace)),
            "broken flat branch must surface an unavailable diagnostic: {result}"
        );
        let after = std::fs::symlink_metadata(root.join("sessions")).unwrap();
        assert_eq!(after.file_type(), before.file_type());
        if let Some(target) = link_target {
            assert_eq!(
                std::fs::read_link(root.join("sessions")).unwrap(),
                target,
                "read-only: broken symlink unchanged"
            );
        } else {
            assert_eq!(
                std::fs::read(root.join("sessions")).unwrap(),
                b"not a directory",
                "read-only: broken flat branch unchanged"
            );
        }
        assert!(!root.join("sessions").is_dir());
        if !keep_users {
            assert!(
                !root.join("users").exists(),
                "read-only: users not recreated"
            );
        }
        std::fs::remove_file(root.join("sessions")).unwrap();
    }
}

#[test]
fn reviewed_install_keeps_the_existing_profile_isolation_scope() {
    // The reviewed path resolves its target profile through the same
    // authenticated-scope gate as every other profile skills method: a
    // connection scoped to one profile can never install into another.
    let error = raw_profile_skill_profile_id(Some("other".to_string()), Some("alice"))
        .expect_err("a foreign profile_id must be refused");
    assert_eq!(
        error.data.as_ref().and_then(|data| data.get("kind")),
        Some(&json!("auth_scope_violation"))
    );
    assert_eq!(
        raw_profile_skill_profile_id(Some("alice".to_string()), Some("alice"))
            .expect("the connection's own profile is in scope"),
        "alice"
    );
}

#[test]
fn catalog_reports_only_declared_model_capabilities() {
    let catalog = raw_catalog_result(&AppState::empty_for_tests(), None).unwrap();
    let families = &catalog["families"];
    let vertex = families["vertex"].as_object().unwrap();
    assert!(!vertex.contains_key("default_base_url"));
    assert_eq!(
        families["openrouter"]["default_base_url"],
        "https://openrouter.ai/api/v1"
    );
    for (family, model, vision, tools) in [
        ("moonshot", "kimi-k3", Some(true), Some(true)),
        (
            "openrouter",
            "deepseek/deepseek-v4-flash",
            Some(false),
            Some(true),
        ),
        ("ollama", "llama3.2", None, None),
    ] {
        let rows = families[family]["models"].as_array().unwrap();
        let row = rows.iter().find(|row| row["id"] == model).unwrap();
        assert_eq!(
            row.get("supports_vision"),
            vision.map(|v| json!(v)).as_ref()
        );
        assert_eq!(row.get("supports_tools"), tools.map(|v| json!(v)).as_ref());
    }
}

#[test]
fn catalog_bootstrap_requires_explicit_capability_and_preserves_ingress_scope() {
    use octos_core::ui_protocol::{CatalogBootstrapParams, methods};

    let request = RpcRequest::new(
        "bootstrap-1",
        methods::CATALOG_BOOTSTRAP,
        json!({ "limit": 2 }),
    );
    let error = route_rpc_command(request.clone(), ConnectionUiFeatures::default())
        .expect_err("old clients must not reach the new catalog");
    assert_eq!(
        error.code,
        octos_core::ui_protocol::rpc_error_codes::METHOD_NOT_SUPPORTED
    );
    assert!(!ConnectionUiFeatures::stdio_defaults().catalog_bootstrap_v1);
    let legacy = UiProtocolCapabilities::first_server_slice();
    assert!(
        !legacy
            .supported_methods
            .contains(&methods::CATALOG_BOOTSTRAP.to_owned())
    );
    assert!(
        !legacy
            .supported_features
            .contains(&UI_PROTOCOL_FEATURE_CATALOG_BOOTSTRAP_V1.to_owned())
    );

    let features = ConnectionUiFeatures::from_requested_feature_tokens(
        [UI_PROTOCOL_FEATURE_CATALOG_BOOTSTRAP_V1],
        true,
    );
    assert!(features.catalog_bootstrap_v1);
    let command = route_rpc_command(request, features).expect("negotiated bootstrap");
    assert_eq!(
        command,
        UiCommand::CatalogBootstrap(CatalogBootstrapParams {
            limit: Some(2),
            ..CatalogBootstrapParams::default()
        })
    );
    let wire = command
        .clone()
        .into_rpc_request("bootstrap-roundtrip")
        .unwrap();
    assert_eq!(
        UiCommand::from_rpc_request(wire).unwrap(),
        command,
        "typed codec must preserve the page parameters"
    );
    let capabilities = features.negotiated_capabilities();
    assert!(
        capabilities
            .supported_features
            .contains(&UI_PROTOCOL_FEATURE_CATALOG_BOOTSTRAP_V1.to_owned())
    );
    assert!(
        capabilities
            .supported_methods
            .contains(&methods::CATALOG_BOOTSTRAP.to_owned())
    );
    assert!(
        validate_session_ingress_command_scope(&command, &SessionKey("api:bound".to_owned()))
            .is_err(),
        "a bound external credential cannot enumerate the catalog"
    );
}

/// #2089/#2091 — owed crash window shared by M9 and WS tests: JSONL Completed, goal row still running.
async fn seed_owed_terminal_goal_task(
    sessions_root: &Path,
    session: &SessionKey,
    ledger: &octos_fleet::GoalLedger,
    goal_id: &str,
    call_id: &str,
) -> String {
    let persisted = octos_agent::TaskSupervisor::new();
    let task_path = ui_protocol_task_output::task_state_path(sessions_root, session);
    persisted.enable_persistence(&task_path).unwrap();
    let task_id = persisted.register("shell", call_id, Some(&session.0));
    persisted.mark_running(&task_id);
    persisted.mark_completed(&task_id, vec![]);
    drop(persisted);
    let now = Utc::now().timestamp_millis().max(0) as u64;
    ledger
        .create_task(&octos_fleet::Task {
            task_id: task_id.clone(),
            goal_id: goal_id.into(),
            title: "owed restore".into(),
            detail: String::new(),
            status: "running".into(),
            assigned_peer: None,
            created_at_ms: now,
            updated_at_ms: now,
        })
        .unwrap();
    task_id
}

struct GoalRowFixture {
    // Keep both cleanup handles ahead of TempDir: unregister roots before
    // the directory disappears (fields drop in declaration order).
    _cleanup: crate::runtime::chat_workspace::HiddenFixtureCleanup,
    hidden: crate::runtime::chat_workspace::HiddenFixtureGuard,
    dir: tempfile::TempDir,
    state: Arc<AppState>,
    /// Profile data dir; here also the session runtime's root.
    data_dir: PathBuf,
    goal_id: String,
    ledger: octos_fleet::GoalLedger,
}

/// Shared by the M9 and WS restore tests: guarded tempdir, profile state,
/// bound goal, and one held ledger connection seeded with its goal row.
async fn goal_row_fixture(
    session: &SessionKey,
    profile_id: &str,
    objective: &str,
) -> GoalRowFixture {
    use crate::autonomy::agent_orchestrator::{
        AgentOrchestrator as _, GoalSetRequest, InProcessAgentOrchestrator,
        default_agent_orchestrator,
    };
    let (dir, hidden) = crate::runtime::chat_workspace::tempdir_with_hidden_guard();
    let (state, runtime, _cleanup) =
        state_with_profile_llm(dir.path(), profile_id, Arc::new(NoopLlm)).await;
    default_agent_orchestrator()
        .set_goal(GoalSetRequest {
            session_id: session.clone(),
            profile_id: profile_id.into(),
            objective: objective.into(),
            status: Some("active".into()),
            token_budget: Some(1_000_000),
            transition_actor: None,
        })
        .unwrap();
    let goal_id = default_agent_orchestrator()
        .active_goal_id(session, profile_id)
        .unwrap();
    let ledger_path = InProcessAgentOrchestrator::goal_ledger_path(&runtime.data_dir, &goal_id);
    std::fs::create_dir_all(ledger_path.parent().unwrap()).unwrap();
    let ledger = octos_fleet::GoalLedger::open_with_busy_retry(&ledger_path).unwrap();
    let now = Utc::now().timestamp_millis().max(0) as u64;
    ledger
        .create_goal(&octos_fleet::Goal {
            goal_id: goal_id.clone(),
            objective: objective.into(),
            status: "active".into(),
            tokens_used: 0,
            token_budget: 1_000_000,
            time_used_seconds: 0,
            continuations_used: 0,
            revision: 0,
            created_at_ms: now,
            updated_at_ms: now,
        })
        .unwrap();
    GoalRowFixture {
        _cleanup,
        hidden,
        dir,
        state,
        data_dir: runtime.data_dir.clone(),
        goal_id,
        ledger,
    }
}

/// #2091 — the M9 fixture uses production's goal-row observer: driving it must settle the owed row AND its own row.
#[tokio::test]
async fn should_reconcile_and_settle_goal_rows_in_m9_task_output_fixture() {
    let profile = "m9-tenant";
    // Bare session: the routed profile alone identifies the tenant ledger (no `_main` fallback).
    let session = SessionKey::new("api", "m9-goal-row-restore");
    let GoalRowFixture {
        _cleanup,
        dir: _dir,
        hidden: _hidden,
        state,
        goal_id,
        ledger,
        data_dir,
    } = goal_row_fixture(&session, profile, "cover M9 restore").await;
    let restored_id =
        seed_owed_terminal_goal_task(&data_dir, &session, &ledger, &goal_id, "m9-existing").await;

    let (ws, mut rx) = ws_connection_for_test(32);
    let ui_ledger = Arc::new(UiProtocolLedger::new(32));
    let (_interrupt_tx, interrupt_rx) = mpsc::channel(1);
    run_m9_fixture_turn(
        ws.clone(),
        state.clone(),
        ui_ledger,
        Arc::new(UiProtocolContractStores::default()),
        turn_start_params(&session, &TurnId::new(), "m9 task output fixture"),
        Some(profile),
        M9ProtocolFixture::TaskOutput,
        Arc::new(TokioMutex::new(TurnState::Active)),
        interrupt_rx,
    )
    .await;

    await_goal_task_row(&ledger, &restored_id, "complete").await;
    let task_id = loop {
        let frame = recv_rpc_json(&mut rx).await;
        if frame["method"] == "task/updated" {
            break frame["params"]["task_id"].as_str().unwrap().to_owned();
        }
    };
    assert_ne!(task_id, restored_id);
    await_goal_task_row(&ledger, &task_id, "failed").await;
    let params =
        serde_json::from_value(json!({"session_id": session, "task_id": task_id})).unwrap();
    handle_task_output_read(&ws, &state, Some(profile), "read".into(), params).await;
    let reply = recv_rpc_response_with_id(&mut rx, "read").await;
    assert_eq!(reply["result"]["output_files"], json!([]));
    assert!(
        reply["result"]["text"]
            .as_str()
            .unwrap()
            .contains("fixture output line one")
    );
}

// ---------------------------------------------------------------------------
// #2021 — the peer awaiting-input wake is ONE projection of the authoritative
// continuation source. Its prompt must carry the uniform provenance stamp
// (automated system event, NOT consent), and replaying the same park must not
// wake the master twice.
#[tokio::test(flavor = "current_thread")]
async fn should_stamp_peer_wake_as_automated_event_and_dedupe_replays() {
    let master = SessionKey("web:tester#peer-wake-authority".to_owned());
    let profile_id = "test-peer-wake-authority";
    let orchestrator = default_agent_orchestrator();

    let first = orchestrator.enqueue_peer_awaiting_input_continuation(
        &master,
        profile_id,
        "researcher",
        "pending-1",
        "approval",
        "may I run the migration?",
    );
    assert!(!first.is_duplicate(), "the first park wakes the master");

    // Reconnect/replay of the SAME park (same pending id) must not wake twice.
    let replayed = orchestrator.enqueue_peer_awaiting_input_continuation(
        &master,
        profile_id,
        "researcher",
        "pending-1",
        "approval",
        "may I run the migration?",
    );
    assert!(
        replayed.is_duplicate(),
        "a replayed park dedupes by pending id"
    );
    assert_eq!(
        orchestrator.pending_continuation_count_for_session_for_test(&master, profile_id),
        1,
        "one wake for one park"
    );

    // A DIFFERENT park is a different gap: it wakes independently (concurrent
    // peers never share a dedupe key).
    let second = orchestrator.enqueue_peer_awaiting_input_continuation(
        &master,
        profile_id,
        "researcher",
        "pending-2",
        "question",
        "which dataset?",
    );
    assert!(!second.is_duplicate());
    assert_eq!(
        orchestrator.pending_continuation_count_for_session_for_test(&master, profile_id),
        2
    );

    let drained = orchestrator.drain_ready_continuations_for_session(
        &master,
        profile_id,
        MasterContinuationRuntimeState::idle(),
        usize::MAX,
    );
    assert_eq!(drained.len(), 2);
    for continuation in &drained {
        let prompt = master_continuation_prompt(continuation);
        assert!(
            prompt.contains("[system-internal]"),
            "system-originated framing: {prompt}"
        );
        assert!(
            prompt.contains("automated system event")
                && prompt.contains("not a message from the user")
                && prompt.contains("NOT an approval or confirmation"),
            "the wake confers NO authority over anything pending: {prompt}"
        );
    }
    assert_eq!(
        orchestrator.pending_continuation_count_for_session_for_test(&master, profile_id),
        0,
        "drain closes the wake gap exactly once"
    );
}

/// A restarted server knows the folder scope of a session — it is restored
/// from the scopes file at boot — but not the folder itself, which only a
/// `session/open` publishes. A keeper waiting on that session must still get
/// its folder back, or it never runs while nobody is connected.
#[test]
fn should_seed_a_keepers_folder_only_when_it_agrees_with_the_scope_of_its_session() {
    let workspaces = SessionWorkspaceStore::default();
    let orchestrator = InProcessAgentOrchestrator::default();
    let seed = |wire: &SessionKey, scope: &str, root: &str| FleetKeeperSeed {
        wire: wire.clone(),
        scope: Some(scope.to_owned()),
        root: root.to_owned(),
        workspace_has_runtime_hint: None,
    };
    let folder = |wire: &SessionKey| workspaces.get(&workspace_profile_scope(None, wire), wire);

    // What a restart leaves behind: the scope, and no folder.
    let restored = SessionKey("_main:api:restored".to_owned());
    orchestrator.set_goal_scope(&restored, Some("aaaa".to_owned()));
    // The keeper of another folder does not bring its folder to this session.
    let other = vec![seed(&restored, "bbbb", "/b")];
    reseed_fleet_keeper_candidates(&workspaces, &orchestrator, other);
    assert_eq!(folder(&restored), None);
    // The keeper of the session's own folder does.
    let own = vec![seed(&restored, "aaaa", "/a")];
    reseed_fleet_keeper_candidates(&workspaces, &orchestrator, own);
    assert_eq!(folder(&restored), Some(PathBuf::from("/a")));
    assert_eq!(orchestrator.goal_scope(&restored).as_deref(), Some("aaaa"));

    // A session that already has a folder is never given a scope.
    let live = SessionKey("_main:api:live".to_owned());
    let profile = workspace_profile_scope(None, &live);
    workspaces.set_resolved(&profile, live.clone(), PathBuf::from("/live"), None);
    let scoped = vec![seed(&live, "aaaa", "/a")];
    reseed_fleet_keeper_candidates(&workspaces, &orchestrator, scoped);
    assert_eq!(folder(&live), Some(PathBuf::from("/live")));
    assert_eq!(orchestrator.goal_scope(&live), None);
}

// ---------------------------------------------------------------------------
// #2089 item 1 — wiring-presence for the issue's two WS sites (per-turn
// installer; cached adapter shared by its call sites): real request/turn,
// real ledger effect; deleting the installer fails the test.
// ---------------------------------------------------------------------------

async fn await_goal_task_row(
    ledger: &octos_fleet::GoalLedger,
    task_id: &str,
    expected_status: &str,
) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(row) = ledger.get_task(task_id).expect("read goal task row")
            && row.status == expected_status
        {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "task {task_id} not {expected_status}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Site: `run_standalone_turn`'s per-turn installer (NoopLlm ends right after restore).
#[tokio::test]
async fn should_reconcile_owed_goal_rows_when_standalone_turn_runs() {
    let profile = "goal-ws-standalone";
    let session = SessionKey::with_profile(profile, "api", "standalone");
    let GoalRowFixture {
        _cleanup,
        dir: _dir,
        hidden: _hidden,
        state,
        data_dir,
        goal_id,
        ledger,
    } = goal_row_fixture(&session, profile, "cover WS goal-row wiring").await;
    let restored_id = seed_owed_terminal_goal_task(
        &data_dir,
        &session,
        &ledger,
        &goal_id,
        "standalone-restored",
    )
    .await;
    let (ws, _rx) = ws_connection_for_test(64);
    assert!(
        handle_turn_start(
            &ws,
            &state,
            &Arc::new(UiProtocolLedger::new(64)),
            &Arc::new(UiProtocolContractStores::default()),
            &Arc::default(),
            &Arc::default(),
            Some(profile),
            None,
            ConnectionUiFeatures::default(),
            "goal-row-start".to_owned(),
            turn_start_params(&session, &TurnId::new(), "ping"),
        )
        .await,
        "turn start refused"
    );
    await_goal_task_row(&ledger, &restored_id, "complete").await;
}

/// Site: the cached adapter via `skill/action/job/list` (shared by all three cached call sites).
#[tokio::test]
async fn should_reconcile_owed_goal_rows_when_cached_supervisor_restores() {
    let profile = "goal-ws-cached-restore";
    let session = SessionKey::with_profile(profile, "api", "cached-restore");
    let GoalRowFixture {
        _cleanup,
        dir: _dir,
        hidden: _hidden,
        state,
        data_dir,
        goal_id,
        ledger,
    } = goal_row_fixture(&session, profile, "cover WS goal-row wiring").await;
    let restored_id =
        seed_owed_terminal_goal_task(&data_dir, &session, &ledger, &goal_id, "cached-restored")
            .await;
    // Pin the wired runtime branch: the fallback also wires observers and
    // would mask the adapter's deletion.
    session_runtime_with_effective_permissions(&state, &session, Some(profile))
        .await
        .expect("runtime branch precondition");
    let (ws, mut rx) = ws_connection_for_test(64);
    RawRpc::new(&state, &ws)
        .call(
            APPUI_METHOD_SKILL_ACTION_JOB_LIST,
            ConnectionUiFeatures::default(),
            "goal-row-job-list",
            json!({"profile_id": profile, "session_id": session}),
        )
        .await;
    assert!(
        ws_reply(&mut rx, "goal-row-job-list")["error"].is_null(),
        "job/list refused"
    );
    await_goal_task_row(&ledger, &restored_id, "complete").await;
}

// ---- UPCR-2026-R3F8ED0A0 approval/scopes/revoke ----

// A revoke removes exactly one entry; an absent entry is a false receipt,
// a malformed pair is invalid params, and the next matching lookup asks
// again. Other entries and other sessions are untouched.
#[tokio::test]
async fn approval_scopes_revoke_removes_exactly_one_entry() {
    use crate::contracts::scope::{ApprovalScopeKind, MatchKey};
    use octos_core::ui_protocol::{ApprovalDecision, ApprovalScopesRevokeParams};

    let temp = tempfile::tempdir().expect("tempdir");
    let state = state_with_sessions(temp.path());
    let stores = UiProtocolContractStores::default();
    let session = SessionKey("local:scope-revoke".into());
    let other = SessionKey("local:scope-other".into());
    let turn = TurnId(uuid::Uuid::now_v7());
    for (s, kind, key) in [
        (
            &session,
            ApprovalScopeKind::ApproveForTool,
            MatchKey::Tool("exec".into()),
        ),
        (
            &session,
            ApprovalScopeKind::ApproveForTool,
            MatchKey::Tool("write_file".into()),
        ),
        (
            &session,
            ApprovalScopeKind::ApproveForTurn,
            MatchKey::Turn(turn.clone()),
        ),
        (
            &other,
            ApprovalScopeKind::ApproveForTool,
            MatchKey::Tool("exec".into()),
        ),
    ] {
        assert!(
            stores
                .scopes
                .record(s, kind, key, ApprovalDecision::Approve)
        );
    }
    let _ = state;
    async fn ask(stores: &UiProtocolContractStores, params: ApprovalScopesRevokeParams) -> Value {
        let (ws, mut rx) = ws_connection_for_test(8);
        super::handle_approval_scopes_revoke(&ws, &stores.scopes, None, "r".into(), params).await;
        recv_rpc_json(&mut rx).await
    }
    let params = |scope: &str, scope_match: &str| ApprovalScopesRevokeParams {
        session_id: session.clone(),
        scope: scope.into(),
        scope_match: scope_match.into(),
    };
    // The exact pair from a list: the entry goes, its siblings stay.
    let done = ask(&stores, params("tool", "exec")).await;
    assert_eq!(done["result"]["revoked"], true);
    let remaining = stores.scopes.list_for_session(&session);
    assert_eq!(remaining.len(), 2);
    assert!(remaining.iter().all(|e| e.scope_match != "exec"));
    // The other session's identical pair is untouched.
    assert_eq!(stores.scopes.list_for_session(&other).len(), 1);
    // The next matching request asks again (no lookup hit on a fresh turn —
    // the surviving turn entry legitimately resolves only its own turn).
    let fresh_turn = TurnId(uuid::Uuid::now_v7());
    assert!(
        stores
            .scopes
            .lookup(&session, "exec", &fresh_turn)
            .is_none(),
        "revoked tool still auto-resolves"
    );
    // Retry-safe receipt: already gone → revoked: false, not an error.
    let retry = ask(&stores, params("tool", "exec")).await;
    assert_eq!(retry["result"]["revoked"], false);
    // A malformed pair (turn scope, no id) is invalid params, and so is a
    // once-scope — no entry could ever match it.
    for pair in [("turn", "exec"), ("request", "*")] {
        let bad = ask(&stores, params(pair.0, pair.1)).await;
        assert_eq!(bad["error"]["data"]["kind"], "invalid_params", "{pair:?}");
    }
}

fn llm_upsert_rpc(
    id: &str,
    profile_id: &str,
    family: &str,
    model: &str,
    base_url: Option<&str>,
    set_primary: bool,
) -> RpcRequest<Value> {
    let mut body = json!({
        "profile_id": profile_id,
        "selection": {
            "family_id": family,
            "model_id": model,
            "route": {
                "route_id": "official",
                // A test-scoped variable name so resolution can't fall
                // through to a real key in the process env.
                "api_key_env": "OCTOS_TEST_LLM_RUNTIME_INVALIDATION_KEY",
            },
        },
        "api_key": "test-invalidation-key",
        "set_primary": set_primary,
    });
    if let Some(base_url) = base_url {
        body["selection"]["route"]["base_url"] = json!(base_url);
    }
    RpcRequest::new(
        id.to_string(),
        APPUI_METHOD_PROFILE_LLM_UPSERT.to_string(),
        body,
    )
}

fn llm_delete_rpc(id: &str, profile_id: &str, family: &str, model: &str) -> RpcRequest<Value> {
    RpcRequest::new(
        id.to_string(),
        APPUI_METHOD_PROFILE_LLM_DELETE.to_string(),
        json!({
            "profile_id": profile_id,
            "family_id": family,
            "model_id": model,
            "route_id": "official",
        }),
    )
}

/// Startup profiles reload for subsequent turns while existing runtime handles
/// keep their original configuration and share long-lived storage safely.
#[tokio::test]
async fn should_reload_startup_profile_llm_mutations_without_restart() {
    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(local_profile_state(dir.path()));
    raw_profile_llm_upsert(
        &state,
        &llm_upsert_rpc("u-primary", "dev", "openai", "gpt-4o-mini", None, true),
        None,
    )
    .await
    .expect("seed primary");
    raw_profile_llm_upsert(
        &state,
        &llm_upsert_rpc(
            "u-fallback",
            "dev",
            "deepseek",
            "deepseek-chat",
            None,
            false,
        ),
        None,
    )
    .await
    .expect("seed fallback");
    let pinned = ensure_session_profile_runtime(&state, Some("dev"))
        .await
        .expect("bootstrap")
        .expect("runtime");

    // Simulate the serve-startup shape: the runtime lives in the immutable
    // startup map and nothing sits in the dynamic cache.
    let mut state = Arc::try_unwrap(state).ok().expect("sole state owner");
    state.profiles.insert("dev".to_string(), pinned.clone());
    if let Some(key) = dynamic_profile_runtime_key(&state, "dev") {
        dynamic_profile_runtimes()
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&key);
    }
    let key = dynamic_profile_runtime_key(&state, "dev").unwrap();
    profile_runtime_generations().write().unwrap().remove(&key);
    let state = Arc::new(state);

    let result = raw_profile_llm_upsert(
        &state,
        &llm_upsert_rpc(
            "u-edit",
            "dev",
            "openai",
            "gpt-4o-mini",
            Some("http://127.0.0.1:9/v1"),
            true,
        ),
        None,
    )
    .await
    .expect("pinned upsert");
    assert_eq!(result["applied"], json!(true), "{result}");
    assert_eq!(result["runtime_disposition"], "reloaded", "{result}");
    assert_eq!(result["restart_required"], json!(false), "{result}");
    assert_eq!(result["effective_from"], "next_turn", "{result}");
    let next = ensure_session_profile_runtime(&state, Some("dev"))
        .await
        .unwrap()
        .unwrap();
    assert!(!Arc::ptr_eq(&pinned, &next));
    assert!(
        Arc::ptr_eq(&pinned.memory, &next.memory),
        "reuse the open episode store"
    );
    assert_eq!(
        next.config.base_url.as_deref(),
        Some("http://127.0.0.1:9/v1")
    );
    assert_ne!(pinned.config.base_url, next.config.base_url);
    assert!(Arc::ptr_eq(
        &next,
        &resolve_session_profile_runtime(&state, Some("dev")).unwrap()
    ));
    assert!(
        Arc::ptr_eq(&pinned, state.profiles.get("dev").unwrap()),
        "existing turns retain the immutable boot snapshot"
    );

    let result = raw_profile_llm_delete(
        &state,
        &llm_delete_rpc("d-fallback", "dev", "deepseek", "deepseek-chat"),
        None,
    )
    .await
    .expect("pinned delete");
    assert_eq!(result["applied"], json!(true), "{result}");
    assert_eq!(result["runtime_disposition"], "reloaded", "{result}");
    assert_eq!(result["restart_required"], json!(false), "{result}");
}

/// The configured M Plan fallback is activatable in a startup profile, and
/// switching back retains both configurations and the already-running turn.
#[tokio::test]
async fn minimax_coding_select_reloads_startup_session_and_switches_back() {
    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(local_profile_state(dir.path()));
    let model = "MiniMax-M3.1-Flash-Preview";
    for (family, model, primary) in [
        ("moonshot-coding", "k3", true),
        ("minimax-coding", model, false),
    ] {
        raw_profile_llm_upsert(
            &state,
            &llm_upsert_rpc(family, "dev", family, model, None, primary),
            Some("dev"),
        )
        .await
        .expect("save configured model");
    }
    let original = ensure_session_profile_runtime(&state, Some("dev"))
        .await
        .unwrap()
        .unwrap();
    let mut state = Arc::try_unwrap(state).ok().unwrap();
    let key = dynamic_profile_runtime_key(&state, "dev").unwrap();
    dynamic_profile_runtimes().write().unwrap().remove(&key);
    profile_runtime_generations().write().unwrap().remove(&key);
    state.profiles.insert("dev".into(), original.clone());
    let state = Arc::new(state);
    let session = SessionKey("dev:local:tui#coding".into());
    let old_session = state
        .session_cache
        .get_or_init(&original, session.clone(), None)
        .await
        .unwrap();

    for (family, model) in [("minimax-coding", model), ("moonshot-coding", "k3")] {
        let request = RpcRequest::new(
            "select-plan",
            "profile/llm/select",
            json!({
                "profile_id": "dev", "session_id": session, "family_id": family,
                "model_id": model, "route_id": "official"
            }),
        );
        let result = raw_profile_llm_select(&state, &request, Some("dev"))
            .await
            .expect("select plan model");
        assert_eq!(result["applied"], true, "{result}");
        assert_eq!(result["runtime_disposition"], "reloaded", "{result}");
        assert_eq!(result["restart_required"], false);
        assert_eq!(result["selected"]["model"], model);
        assert_eq!(result["runtime_policy_stamp"]["model"], model);
        assert_eq!(result["runtime_policy_stamp"]["provider"], family);
        let next = ensure_session_profile_runtime(&state, Some("dev"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(next.primary_model_id, model);
        assert!(Arc::ptr_eq(&next.memory, &original.memory));
        let next_session = state
            .session_cache
            .get_or_init(&next, session.clone(), None)
            .await
            .unwrap();
        assert!(!Arc::ptr_eq(&old_session, &next_session));
        assert_eq!(next_session.profile.primary_model_id, model);
        assert_eq!(
            old_session.profile.primary_model_id, "k3",
            "an admitted turn keeps its model"
        );
    }
}

#[test]
fn minimax_coding_catalog_advertises_subscription_route_and_flash_preview() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = raw_catalog_result(&local_profile_state(dir.path()), None).unwrap();
    let family = &catalog["families"]["minimax-coding"];
    assert_eq!(family["env"], "MINIMAX_CODING_API_KEY");
    let model = family["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|model| model["id"] == "MiniMax-M3.1-Flash-Preview")
        .expect("M3.1 Flash in catalog");
    assert_eq!(model["context_window"], 1_000_000);
    let route = &model["endpoints"][0];
    assert_eq!(route["id"], "minimax-coding");
    assert_eq!(route["base_url"], "https://api.minimax.io/v1");
    assert_eq!(route["api_key_env"], "MINIMAX_CODING_API_KEY");
}

/// A startup model switch changes the provider used to bootstrap the next
/// session, leaves an already admitted turn on its old runtime, and never
/// resurrects the startup model after the final configured model is removed.
#[tokio::test]
async fn should_switch_startup_model_for_next_turn_and_not_restore_deleted_boot_model() {
    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(local_profile_state(dir.path()));
    for (id, model, primary) in [("first", "gpt-4o-mini", true), ("second", "gpt-4o", false)] {
        raw_profile_llm_upsert(
            &state,
            &llm_upsert_rpc(id, "dev", "openai", model, None, primary),
            None,
        )
        .await
        .unwrap();
    }
    let mut original = ensure_session_profile_runtime(&state, Some("dev"))
        .await
        .unwrap()
        .unwrap();
    let mut state = Arc::try_unwrap(state).ok().unwrap();
    let key = dynamic_profile_runtime_key(&state, "dev").unwrap();
    dynamic_profile_runtimes().write().unwrap().remove(&key);
    profile_runtime_generations().write().unwrap().remove(&key);
    Arc::get_mut(&mut original)
        .unwrap()
        .config
        .plugins
        .require_signed = true;
    state.profiles.insert("dev".into(), original.clone());
    let state = Arc::new(state);
    let session = SessionKey("dev:local:tui#coding".into());
    let old_session = state
        .session_cache
        .get_or_init(&original, session.clone(), None)
        .await
        .unwrap();
    let request = RpcRequest::new(
        "switch",
        "profile/llm/select",
        json!({
            "profile_id":"dev", "session_id":session, "family_id":"openai",
            "model_id":"gpt-4o", "route_id":"official"
        }),
    );
    let result = raw_profile_llm_select(&state, &request, None)
        .await
        .unwrap();
    assert_eq!(result["runtime_disposition"], "reloaded", "{result}");
    assert_eq!(result["restart_required"], false);
    assert_eq!(result["runtime_policy_stamp"]["model"], "gpt-4o");
    let next = ensure_session_profile_runtime(&state, Some("dev"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(next.primary_model_id, "gpt-4o");
    assert_eq!(next.config.model.as_deref(), Some("gpt-4o"));
    assert_eq!(
        original.primary_model_id, "gpt-4o-mini",
        "the running turn keeps its provider"
    );
    assert!(Arc::ptr_eq(&next.memory, &original.memory));
    assert!(
        next.config.plugins.require_signed,
        "the startup signing floor survives reload"
    );
    let next_session = state
        .session_cache
        .get_or_init(&next, session.clone(), None)
        .await
        .unwrap();
    assert!(!Arc::ptr_eq(&old_session, &next_session));
    assert!(Arc::ptr_eq(&old_session.profile, &original));
    assert!(Arc::ptr_eq(&next_session.profile, &next));
    let unchanged = raw_profile_llm_select(&state, &request, None)
        .await
        .unwrap();
    assert_eq!(
        unchanged["restart_required"], false,
        "reselect must not invent a restart"
    );
    for model in ["gpt-4o-mini", "gpt-4o"] {
        raw_profile_llm_delete(
            &state,
            &llm_delete_rpc("delete", "dev", "openai", model),
            None,
        )
        .await
        .unwrap();
    }
    assert!(
        ensure_session_profile_runtime(&state, Some("dev"))
            .await
            .unwrap()
            .is_none()
    );
    assert!(resolve_session_profile_runtime(&state, Some("dev")).is_none());
    let profile = state
        .profile_store
        .as_ref()
        .unwrap()
        .get("dev")
        .unwrap()
        .unwrap();
    let stamp =
        runtime_policy_stamp_for_profile(&state, "dev", Some(&session), Some(&profile)).unwrap();
    assert!(
        stamp["model"].is_null(),
        "deleted startup model must not reappear: {stamp}"
    );
}

#[tokio::test]
async fn should_not_fall_back_to_startup_runtime_when_replacement_fails() {
    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(local_profile_state(dir.path()));
    raw_profile_llm_upsert(
        &state,
        &llm_upsert_rpc("seed", "dev", "openai", "gpt-4o-mini", None, true),
        None,
    )
    .await
    .unwrap();
    let original = ensure_session_profile_runtime(&state, Some("dev"))
        .await
        .unwrap()
        .unwrap();
    let mut state = Arc::try_unwrap(state).ok().unwrap();
    state.profiles.insert("dev".into(), original.clone());
    let key = dynamic_profile_runtime_key(&state, "dev").unwrap();
    dynamic_profile_runtimes().write().unwrap().remove(&key);
    profile_runtime_generations().write().unwrap().remove(&key);
    let state = Arc::new(state);
    let store = state.profile_store.as_ref().unwrap();
    let mut profile = store.get("dev").unwrap().unwrap();
    let blocker = dir.path().join("blocked-data");
    std::fs::write(&blocker, b"not a directory").unwrap();
    profile.data_dir = Some(blocker.to_string_lossy().into_owned());
    store.save(&profile).unwrap();
    let result = raw_profile_llm_upsert(
        &state,
        &llm_upsert_rpc("switch", "dev", "openai", "gpt-4o", None, true),
        None,
    )
    .await
    .unwrap();
    assert_eq!(result["runtime_disposition"], "persisted_but_not_live");
    assert_eq!(result["restart_required"], false);
    assert!(result["runtime_policy_stamp"]["model"].is_null());
    assert!(resolve_session_profile_runtime(&state, Some("dev")).is_none());
    assert!(
        ensure_session_profile_runtime(&state, Some("dev"))
            .await
            .is_err()
    );
    assert_eq!(original.primary_model_id, "gpt-4o-mini");
    std::fs::remove_file(&blocker).unwrap();
    let recovered = ensure_session_profile_runtime(&state, Some("dev"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(recovered.primary_model_id, "gpt-4o");
}

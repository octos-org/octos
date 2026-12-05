use super::*;

/// r11 F-01: same profile, same bare session id opened in two workspaces —
/// `session/append_message` must follow the binding THIS connection opened,
/// never the last-opened workspace.
#[tokio::test]
async fn append_message_lands_on_the_connections_own_workspace_binding() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir_a = tmp.path().join("ws-a");
    let dir_b = tmp.path().join("ws-b");
    std::fs::create_dir_all(&dir_a).unwrap();
    std::fs::create_dir_all(&dir_b).unwrap();
    let state = Arc::new(AppState::without_services(tmp.path()));
    let wire = SessionKey("dup-workspace-session".to_string());
    let store_for = |dir: &std::path::Path| {
        let ledger = Arc::new(UiProtocolLedger::with_config(
            crate::api::ui_protocol_ledger::LedgerConfig::ephemeral(64),
        ));
        let sessions = Arc::new(TokioMutex::new(
            octos_bus::SessionManager::open(dir).unwrap(),
        ));
        OpenedStore {
            wire_id: wire.clone(),
            profile: MAIN_PROFILE_ID.to_string(),
            reference: None,
            workspace: Some(connection::SessionWorkspaceBinding {
                root: dir.to_path_buf(),
                runtime_hint: Some(dir.to_path_buf()),
            }),
            ledger,
            sessions,
        }
    };
    let (tx_a, mut rx_a) = mpsc::channel(16);
    let ws_a = WsConnection::new_with_runtime(tx_a, state.server_runtime().clone());
    let (tx_b, mut rx_b) = mpsc::channel(16);
    let ws_b = WsConnection::new_with_runtime(tx_b, state.server_runtime().clone());
    let _reg_a = ws_a.register_live_forwarder(store_for(&dir_a));
    let _reg_b = ws_b.register_live_forwarder(store_for(&dir_b));
    // Last-opened global binding points at B — the pre-fix sink for a bare id.
    state
        .server_runtime()
        .session_workspaces
        .set_resolved(
            MAIN_PROFILE_ID,
            wire.clone(),
            dir_b.clone(),
            Some(dir_b.clone()),
            false,
        )
        .unwrap();

    // Driver-only command: call the handler directly with the same plumbing
    // the driver provides (the dispatch layer adds nothing here).
    let ledger = Arc::new(UiProtocolLedger::with_config(
        crate::api::ui_protocol_ledger::LedgerConfig::ephemeral(64),
    ));
    rpc_history_append::handle_session_append_message(
        &ws_a,
        &state,
        &ledger,
        None,
        None,
        "req-1".to_string(),
        SessionAppendMessageParams {
            session_id: wire.clone(),
            role: "user".to_string(),
            content: "marker-A".to_string(),
            media: Vec::new(),
            source: "external_record:probe".to_string(),
            client_message_id: None,
            thread_id: None,
            participant: None,
            session_ref: None,
        },
    )
    .await;
    let frame = rx_a.recv().await.expect("append response frame");
    let text = match frame {
        WsMessage::Text(text) => text.to_string(),
        other => panic!("unexpected ws frame: {other:?}"),
    };
    let append: Value = serde_json::from_str(&text).expect("valid json-rpc response");
    assert!(append.get("result").is_some(), "append from A: {append}");
    let sessions_a = ws_a.live_forwarder_sessions.lock().unwrap()[&wire]
        .store
        .sessions
        .clone();
    let sessions_b = ws_b.live_forwarder_sessions.lock().unwrap()[&wire]
        .store
        .sessions
        .clone();
    let list_a = sessions_a.lock().await.list_sessions();
    let list_b = sessions_b.lock().await.list_sessions();
    assert_eq!(list_a.len(), 1, "A owns the appended row: {list_a:?}");
    assert!(
        list_b.is_empty(),
        "B must not receive A's write: {list_b:?}"
    );
    let _ = rx_b;
}

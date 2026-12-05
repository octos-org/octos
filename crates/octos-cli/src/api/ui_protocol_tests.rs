#[path = "ui_protocol_test_support.rs"]
pub(crate) mod test_support;
use super::*;

#[tokio::test(start_paused = true)]
async fn busy_writer_sends_due_ping_before_more_queued_data() {
    let (tx, rx) = mpsc::channel(2);
    tx.try_send(WsMessage::text("first")).unwrap();
    tx.try_send(WsMessage::text("second")).unwrap();
    drop(tx);
    let (_frames, frame_rx) = tokio::sync::watch::channel(None);
    let mut sent = Vec::new();
    let sink = futures::sink::unfold(&mut sent, |sent, frame| async move {
        if sent.is_empty() {
            tokio::time::sleep(ws_liveness_ping_interval()).await;
        }
        sent.push(frame);
        Ok::<_, std::convert::Infallible>(sent)
    });
    writer::run(Box::pin(sink), rx, frame_rx).await;
    assert_eq!(sent.len(), 4, "{sent:?}");
    assert_eq!(sent[0], WsMessage::text("first"));
    assert!(matches!(sent[1], WsMessage::Ping(_)));
    assert!(matches!(&sent[2], WsMessage::Text(text) if text.contains("server/heartbeat")));
    assert_eq!(sent[3], WsMessage::text("second"));
}

#[test]
fn workspace_events_keep_their_committing_store() {
    let ledger = UiProtocolLedger::with_config(LedgerConfig::ephemeral(8));
    let wire = SessionKey("fixture:api:shared".into());
    let open = |scope: &str| {
        ledger.set_session_scope(&wire, Some(scope.to_owned()));
        let bound = ledger.bound(&wire, Some(scope.to_owned()));
        let receiver = ledger.subscribe(&bound.storage_session_id(&wire));
        (bound, receiver)
    };
    let (alpha, mut first) = open("alpha");
    let (beta, second) = open("beta");
    let payload = PayloadV2::UserMessage {
        text: "alpha marker".into(),
        files: vec![],
    };
    let event = alpha
        .try_emit_envelope_v2(&wire, "thread".into(), payload, None)
        .unwrap()
        .unwrap();
    assert_eq!(first.try_recv().unwrap(), event);
    assert_eq!(alpha.snapshot_with_cursor(&wire, None).unwrap().0, [event]);
    assert!(second.is_empty());
    assert!(beta.snapshot_with_cursor(&wire, None).unwrap().0.is_empty());
}

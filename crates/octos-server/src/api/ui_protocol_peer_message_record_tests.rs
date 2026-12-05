//! UPCR-2026-RF506E103: a delivered workspace peer message is recorded in the
//! recipient's history as a row attributed to the sending agent. The delivery
//! path, the capability gate and hydrate are covered against a real server in
//! `tests/serve_workspace_team.rs`; these are the cases that test cannot reach.
use super::*;

use octos_ui_protocol::ui_protocol::PeerMessageRecord;
use postturn_context_batch::PromptAttribution;

const SENDER: &str = "workspace-1";

fn envelope(message: &str, assignment: bool) -> String {
    json!({
        "from_agent": SENDER,
        "assignment": assignment,
        "message": message,
    })
    .to_string()
}

#[tokio::test]
async fn should_keep_record_attributed_when_interrupted_prompt_is_recovered() {
    let dir = tempfile::tempdir().unwrap();
    let session = SessionKey("local:record-recovery".into());
    let ledger = Arc::new(UiProtocolLedger::with_config(LedgerConfig::ephemeral(16)));
    let observer = message_commit_observer(ledger.clone());
    octos_bus::session::set_scoped_message_commit_observer(dir.path(), &observer);
    let open_sessions = || octos_bus::SessionManager::open(dir.path()).unwrap();
    let sessions = Arc::new(TokioMutex::new(open_sessions()));
    let manager = ContextManager::new(session.to_string(), None);
    let context = Arc::new(StdMutex::new(manager));
    let envelope = envelope("Rebase onto main first.", false);
    let prompt = workspace_team::message_prompt(&envelope);
    let attribution = PromptAttribution::workspace_peer_message(&envelope);
    let thread = TurnId::new().0.to_string();

    let server_runtime = ServerRuntime::new();
    for _ in 0..2 {
        postturn_context_batch::persist_interrupted_turn_prompt(
            &server_runtime,
            &sessions,
            &session,
            &thread,
            &prompt,
            Some(&attribution),
            dir.path(),
            &context,
        )
        .await;
    }

    let mut durable = open_sessions();
    let history = &durable.get_or_create(&session).await.messages;
    assert_eq!(history.len(), 1, "recovery never duplicates the record");
    assert_eq!(
        history[0].source.as_deref(),
        Some(workspace_team::MESSAGE_SOURCE)
    );
    assert_eq!(history[0].participant.as_deref(), Some(SENDER));
    let (projected, _) = ledger.snapshot_with_cursor(&session, None).unwrap();
    let mut records = 0;
    for row in projected {
        match row.event {
            UiProtocolLedgerEvent::Notification(UiNotification::PeerTeamMessageReceived(_)) => {
                records += 1
            }
            UiProtocolLedgerEvent::Notification(UiNotification::EnvelopeV2(envelope)) => {
                assert!(!matches!(
                    envelope.envelope.payload,
                    PayloadV2::UserMessage { .. }
                ));
            }
            _ => {}
        }
    }
    assert_eq!(records, 1);
}

#[test]
fn should_read_sender_and_body_back_when_prompt_wording_changes() {
    let body = "line one\nline two with {braces} and \"quotes\"";
    let envelope = envelope(body, true);
    let attribution = PromptAttribution::workspace_peer_message(&envelope);
    let current = workspace_team::message_prompt(&envelope);
    let reworded = format!("[workspace-peer-message]\nOther guidance.\n{envelope}");
    let damaged = "[workspace-peer-message]\nnot json";
    for (prompt, text, assignment) in [
        (current.as_str(), body, true),
        (reworded.as_str(), body, true),
        (damaged, damaged, false),
    ] {
        let row = attribution.stamp(Message::user(prompt));
        let expected = PeerMessageRecord {
            from_agent: SENDER.into(),
            text: text.into(),
            assignment,
        };
        assert_eq!(workspace_team::message_record(&row), Some(expected));
    }
    assert_eq!(
        workspace_team::message_record(&Message::user(current)),
        None
    );
}

#[test]
fn should_drop_sender_label_when_envelope_names_an_unusable_one() {
    let named = |agent: &str| {
        workspace_team::envelope_participant(&json!({ "from_agent": agent }).to_string())
    };
    assert_eq!(named("workspace-12").as_deref(), Some("workspace-12"));
    assert_eq!(named("  workspace-2 ").as_deref(), Some("workspace-2"));
    for unusable in [
        "",
        "   ",
        "workspace-[2]",
        "workspace (2)",
        "two\nlines",
        &"w".repeat(octos_core::MESSAGE_PARTICIPANT_MAX_BYTES + 1),
    ] {
        assert_eq!(named(unusable), None, "{unusable:?}");
    }
    assert_eq!(workspace_team::envelope_participant("not json"), None);
    assert_eq!(workspace_team::envelope_participant("{}"), None);

    // The row is still recorded and still marked as a peer message.
    let attribution = PromptAttribution::workspace_peer_message("not json");
    assert_eq!(attribution.source, workspace_team::MESSAGE_SOURCE);
    assert_eq!(attribution.participant, None);
}

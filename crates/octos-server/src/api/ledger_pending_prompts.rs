use super::ui_protocol_ledger::{LedgerError, UiProtocolLedger, UiProtocolLedgerEvent};
use octos_core::SessionKey;
use octos_ui_protocol::ui_protocol::UiNotification;

/// Issue #3494: durable pending prompt tracking for the cold-open sweep.
/// A restarted process never restores the runtime oneshot waiter, so a
/// still-pending approval/question must not keep projecting as answerable.
/// The tracker mirrors `track_external_prompt`'s generation rule: a reused
/// id opens a fresh generation and only a settle after it closes it.
#[derive(Default)]
pub(crate) struct PendingPrompts {
    approvals:
        std::collections::HashMap<String, octos_ui_protocol::ui_protocol::ApprovalCancelledEvent>,
    questions: std::collections::HashMap<
        String,
        octos_ui_protocol::ui_protocol::UserQuestionCancelledEvent,
    >,
}

/// Insert/remove one notification against the pending set.
pub(crate) fn track(pending: &mut PendingPrompts, notification: &UiNotification) {
    match notification {
        UiNotification::ApprovalRequested(prompt) => {
            pending.approvals.insert(
                prompt.approval_id.0.to_string(),
                octos_ui_protocol::ui_protocol::ApprovalCancelledEvent {
                    session_id: prompt.session_id.clone(),
                    topic: prompt.topic.clone(),
                    approval_id: prompt.approval_id.clone(),
                    turn_id: prompt.turn_id.clone(),
                    reason: "runtime_restarted".to_owned(),
                },
            );
        }
        UiNotification::ApprovalDecided(prompt) => {
            pending.approvals.remove(&prompt.approval_id.0.to_string());
        }
        UiNotification::ApprovalCancelled(prompt) => {
            pending.approvals.remove(&prompt.approval_id.0.to_string());
        }
        UiNotification::ApprovalAutoResolved(prompt) => {
            pending.approvals.remove(&prompt.approval_id.0.to_string());
        }
        UiNotification::UserQuestionRequested(prompt) => {
            pending.questions.insert(
                prompt.question_id.0.to_string(),
                octos_ui_protocol::ui_protocol::UserQuestionCancelledEvent {
                    session_id: prompt.session_id.clone(),
                    topic: prompt.topic.clone(),
                    question_id: prompt.question_id.clone(),
                    turn_id: prompt.turn_id.clone(),
                    reason: "runtime_restarted".to_owned(),
                },
            );
        }
        UiNotification::UserQuestionCancelled(prompt) => {
            pending.questions.remove(&prompt.question_id.0.to_string());
        }
        _ => {}
    }
}

/// Append ONE durable cancel per stranded prompt (issue #3494). Storage-id
/// append lands in the same (possibly scoped) ring as the request row.
pub(crate) fn sweep(
    ledger: &UiProtocolLedger,
    session_id: &SessionKey,
    pending: PendingPrompts,
) -> Result<usize, LedgerError> {
    let mut swept = 0usize;
    for (_, cancelled) in pending.approvals {
        ledger.append_with_storage_id(
            session_id.clone(),
            UiProtocolLedgerEvent::Notification(UiNotification::ApprovalCancelled(cancelled)),
            None,
        )?;
        swept += 1;
    }
    for (_, cancelled) in pending.questions {
        ledger.append_with_storage_id(
            session_id.clone(),
            UiProtocolLedgerEvent::Notification(UiNotification::UserQuestionCancelled(cancelled)),
            None,
        )?;
        swept += 1;
    }
    Ok(swept)
}

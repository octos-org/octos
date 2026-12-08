//! Turn reporter decorator that mirrors `ProgressEvent::ToolProgress` onto
//! the UiProtocolLedger so the tool-status bubble refreshes for long-running
//! spawn_only tools. Moved here from the retired alpha2 bridge module
//! (SLIM R9, T-1184); kept as its own small module so the 1500-line
//! ledger file does not grow past the CI file-size budget.

use std::sync::Arc;

use octos_agent::ProgressReporter;
use octos_core::SessionKey;
use octos_ui_protocol::ui_protocol::{ToolProgressEvent, TurnId, UiNotification};

use super::ui_protocol_ledger::UiProtocolLedger;

/// Turn reporter decorator that mirrors `ProgressEvent::ToolProgress` onto
/// the ledger as a `tool/progress.v1` notification while delegating every
/// event to its `inner` reporter. Without this mirror the heartbeat of
/// long-running spawn_only tools (podcast_generate, mofa_slides, ...) stays
/// on the channel-only path and the tool-status bubble never refreshes.
pub(crate) struct LedgerToolProgressReporter {
    inner: std::sync::Arc<dyn octos_agent::ProgressReporter>,
    ledger: std::sync::Arc<UiProtocolLedger>,
    session_id: octos_core::SessionKey,
    turn_id: octos_ui_protocol::ui_protocol::TurnId,
    write_sink: Option<std::sync::Arc<dyn octos_agent::progress::TurnWriteSink>>,
}

impl LedgerToolProgressReporter {
    pub(crate) fn new(
        inner: std::sync::Arc<dyn octos_agent::ProgressReporter>,
        ledger: std::sync::Arc<UiProtocolLedger>,
        session_id: octos_core::SessionKey,
        turn_id: octos_ui_protocol::ui_protocol::TurnId,
    ) -> Self {
        Self {
            inner,
            ledger,
            session_id,
            turn_id,
            write_sink: None,
        }
    }

    pub(crate) fn with_write_sink(
        mut self,
        sink: Option<std::sync::Arc<dyn octos_agent::progress::TurnWriteSink>>,
    ) -> Self {
        self.write_sink = sink;
        self
    }
}

impl octos_agent::ProgressReporter for LedgerToolProgressReporter {
    fn turn_write_sink(&self) -> Option<&dyn octos_agent::progress::TurnWriteSink> {
        self.write_sink.as_deref()
    }

    fn report(&self, event: octos_agent::ProgressEvent) {
        // Mirror to the ledger BEFORE delegating to the inner reporter so a
        // backpressured channel cannot delay WS subscribers; a durable
        // failure must not fan out a row that restart would lose.
        if let octos_agent::ProgressEvent::ToolProgress {
            tool_id, message, ..
        } = &event
        {
            let notification = octos_ui_protocol::ui_protocol::UiNotification::ToolProgress(
                octos_ui_protocol::ui_protocol::ToolProgressEvent {
                    session_id: self.session_id.clone(),
                    topic: self.session_id.topic().map(ToOwned::to_owned),
                    turn_id: self.turn_id.clone(),
                    tool_call_id: tool_id.clone(),
                    message: Some(message.clone()),
                    progress_pct: None,
                },
            );
            if let Err(error) = self.ledger.try_append_notification(notification) {
                tracing::warn!(%error, "failed to persist tool progress");
            }
        }
        self.inner.report(event);
    }
}

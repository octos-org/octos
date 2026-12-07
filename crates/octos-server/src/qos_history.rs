//! Bridge adaptive dispatch observations into the existing profile redb ledger.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use octos_llm::{QosAttemptEvent as LlmQosAttemptEvent, QosHistoryRecorder};
use octos_store::usage_ledger::{PersistentUsageLedger, QosAttemptEvent, QosAttemptKind};
use tokio::sync::mpsc;

const QOS_HISTORY_QUEUE_CAPACITY: usize = 256;

pub struct PersistentQosHistoryRecorder {
    profile_id: String,
    sender: mpsc::Sender<QosAttemptEvent>,
    dropped: AtomicU64,
}

impl PersistentQosHistoryRecorder {
    pub fn new(profile_id: impl Into<String>, ledger: Arc<PersistentUsageLedger>) -> Self {
        let profile_id = profile_id.into();
        let (sender, mut receiver) = mpsc::channel(QOS_HISTORY_QUEUE_CAPACITY);
        let writer_profile = profile_id.clone();
        tokio::spawn(async move {
            while let Some(event) = receiver.recv().await {
                if let Err(error) = ledger.record_qos_attempt(event).await {
                    tracing::warn!(profile = %writer_profile, %error, "failed to persist QoS attempt");
                }
            }
        });
        Self {
            profile_id,
            sender,
            dropped: AtomicU64::new(0),
        }
    }

    fn note_drop(&self, reason: &str) {
        let dropped = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
        if dropped == 1 || dropped.is_power_of_two() {
            tracing::warn!(
                profile = %self.profile_id,
                dropped,
                reason,
                "QoS history queue is not accepting attempts"
            );
        }
    }
}

fn into_stored(profile_id: &str, event: LlmQosAttemptEvent) -> QosAttemptEvent {
    let mut stored = QosAttemptEvent::new(
        profile_id,
        event.session_id,
        event.run_id,
        event.provider,
        event.model,
        event.success,
        event.latency_us,
        match event.kind {
            octos_llm::QosAttemptKind::Initial => QosAttemptKind::Initial,
            octos_llm::QosAttemptKind::Retry => QosAttemptKind::Retry,
            octos_llm::QosAttemptKind::HedgePrimary => QosAttemptKind::HedgePrimary,
            octos_llm::QosAttemptKind::HedgeAlternate => QosAttemptKind::HedgeAlternate,
        },
    );
    stored.timestamp = event.timestamp;
    stored
}

impl QosHistoryRecorder for PersistentQosHistoryRecorder {
    fn record_attempt(&self, event: LlmQosAttemptEvent) {
        match self.sender.try_send(into_stored(&self.profile_id, event)) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => self.note_drop("full"),
            Err(mpsc::error::TrySendError::Closed(_)) => self.note_drop("closed"),
        }
    }
}

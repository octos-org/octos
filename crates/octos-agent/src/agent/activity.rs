//! Loop activity tracking for idle-timeout enforcement.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::progress::{ProgressEvent, ProgressReporter};

/// Default time without any progress before the loop is considered wedged.
///
/// This is intentionally distinct from the wall-clock timeout. The loop may
/// run for longer overall, but if it stops making observable progress for this
/// long, we treat it as idle.
pub(crate) const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 300;

#[derive(Debug)]
pub(crate) struct LoopActivityState {
    last_activity_at: Mutex<Instant>,
}

impl LoopActivityState {
    pub(crate) fn new(started_at: Instant) -> Self {
        Self {
            last_activity_at: Mutex::new(started_at),
        }
    }

    pub(crate) fn mark_activity(&self) {
        *self
            .last_activity_at
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Instant::now();
    }

    pub(crate) fn idle_elapsed(&self) -> Duration {
        let last_activity_at = *self
            .last_activity_at
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Instant::now().saturating_duration_since(last_activity_at)
    }

    pub(crate) fn has_timed_out(&self, limit: Duration) -> bool {
        self.idle_elapsed() >= limit
    }

    /// Returns `true` when the loop has reported progress within `limit`.
    pub(crate) fn recently_active_within(&self, limit: Duration) -> bool {
        self.idle_elapsed() < limit
    }
}

/// Reporter wrapper that records loop activity before delegating progress
/// events to the actual reporter.
#[derive(Clone)]
pub(crate) struct ActivityTrackingReporter {
    activity: Arc<LoopActivityState>,
    delegate: Arc<dyn ProgressReporter>,
}

impl ActivityTrackingReporter {
    pub(crate) fn new(
        activity: Arc<LoopActivityState>,
        delegate: Arc<dyn ProgressReporter>,
    ) -> Self {
        Self { activity, delegate }
    }
}

impl ProgressReporter for ActivityTrackingReporter {
    fn report(&self, event: ProgressEvent) {
        if !matches!(
            &event,
            ProgressEvent::StreamChunk { text, .. } | ProgressEvent::ReasoningChunk { text, .. }
                if text.is_empty()
        ) {
            self.activity.mark_activity();
        }
        self.delegate.report(event);
    }

    fn turn_write_sink(&self) -> Option<&dyn crate::progress::TurnWriteSink> {
        self.delegate.turn_write_sink()
    }

    /// Issue #960 fix: forward the inner reporter's bound `thread_id`
    /// (typically the per-turn `TurnId` / `client_message_id`) so the
    /// spawn_only intercept in `agent/execution.rs` can capture it as
    /// `bg_originating_client_message_id` for `BackgroundResultPayload`.
    /// `ActivityTrackingReporter` is installed as `TASK_REPORTER` for
    /// every loop iteration (`agent/loop_runner.rs::scope`), so the
    /// activity decorator sits between every reporter consumer and the
    /// underlying channel-bound reporter. Without this forward, the
    /// default `None` would strip the thread binding at the top of the
    /// stack and `turn/spawn_complete`'s
    /// `response_to_client_message_id` would always serialise as
    /// absent.
    fn thread_id(&self) -> Option<&str> {
        self.delegate.thread_id()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_ignore_empty_chunks_for_stream_activity() {
        let old = Instant::now() - Duration::from_secs(301);
        let activity = Arc::new(LoopActivityState::new(old));
        let reporter = ActivityTrackingReporter::new(
            activity.clone(),
            Arc::new(crate::progress::SilentReporter),
        );
        for event in [
            ProgressEvent::StreamChunk {
                text: String::new(),
                iteration: 1,
            },
            ProgressEvent::ReasoningChunk {
                text: String::new(),
                iteration: 1,
            },
        ] {
            reporter.report(event);
            assert!(
                activity.has_timed_out(Duration::from_secs(300)),
                "empty chunks cannot keep a stalled loop alive"
            );
        }
        reporter.report(ProgressEvent::ReasoningChunk {
            text: "real reasoning".into(),
            iteration: 1,
        });
        assert!(!activity.has_timed_out(Duration::from_secs(300)));
    }
}

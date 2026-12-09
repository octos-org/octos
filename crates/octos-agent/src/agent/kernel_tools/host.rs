//! Hooks that connect a kernel run to the host: user input that arrives
//! mid-turn, and the progress line at the start of each turn. Each works on
//! its own; a run without one simply lacks that behaviour.

use std::sync::atomic::{AtomicU32, Ordering};

use async_trait::async_trait;
use octos_core::Message;
use octos_kernel::{Event, Hook};

use crate::agent::Agent;
use crate::progress::ProgressEvent;

/// Hands the run the user input that arrived while the turn was running.
pub(super) struct SteerInput<'a>(pub &'a Agent);

#[async_trait]
impl Hook for SteerInput<'_> {
    async fn steering(&self) -> Vec<Message> {
        let Some(buffer) = self.0.steer_buffer.as_ref() else {
            return Vec::new();
        };
        let drained = buffer.drain();
        if drained.is_empty() {
            return Vec::new();
        }
        tracing::info!(count = drained.len(), "taking mid-turn user input");
        let messages = drained.iter().cloned().map(Message::user).collect();
        if let Some(callback) = self.0.steer_drained_callback.as_ref() {
            callback(drained).await;
        }
        messages
    }
}

/// Reports the start of each turn. Streamed text is reported by the model
/// step and tool progress by the executor.
pub(super) struct ThinkingProgress<'a> {
    agent: &'a Agent,
    /// The kernel turn in progress, numbered from 1.
    iteration: AtomicU32,
}

impl<'a> ThinkingProgress<'a> {
    pub fn new(agent: &'a Agent) -> Self {
        let iteration = AtomicU32::new(0);
        Self { agent, iteration }
    }
}

impl Hook for ThinkingProgress<'_> {
    fn on_event(&self, event: &Event) {
        if matches!(event, Event::TurnStart) {
            let iteration = self.iteration.fetch_add(1, Ordering::Relaxed) + 1;
            self.agent
                .reporter()
                .report(ProgressEvent::Thinking { iteration });
        }
    }
}

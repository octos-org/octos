//! Publish-subscribe event bus for agent lifecycle events.
//!
//! Wraps `ProgressEvent` in a multi-subscriber dispatch pattern.
//! Backward-compatible: `ProgressReporter` implementations can be
//! registered as subscribers via `EventBus::add_reporter()`.

use std::sync::Arc;

use crate::progress::{ProgressEvent, ProgressReporter};

/// Subscriber trait for receiving agent events.
pub trait EventSubscriber: Send + Sync {
    /// Called when an event is published.
    fn on_event(&self, event: &ProgressEvent);

    /// Optional filter — return false to skip events you don't care about.
    fn accepts(&self, _event: &ProgressEvent) -> bool {
        true
    }
}

/// Multi-subscriber event bus that dispatches `ProgressEvent`s.
///
/// Note: `EventBus` is `Send` but not `Sync`. For use across async tasks,
/// wrap in `Arc<Mutex<EventBus>>` or configure subscribers before sharing
/// an immutable reference (subscribers are `Arc<dyn EventSubscriber>`).
pub struct EventBus {
    subscribers: Vec<Arc<dyn EventSubscriber>>,
}

impl EventBus {
    pub fn new() -> Self {
        Self {
            subscribers: Vec::new(),
        }
    }

    /// Add a subscriber.
    pub fn subscribe(&mut self, subscriber: Arc<dyn EventSubscriber>) {
        self.subscribers.push(subscriber);
    }

    /// Publish an event to all subscribers.
    pub fn publish(&self, event: &ProgressEvent) {
        for sub in &self.subscribers {
            if sub.accepts(event) {
                sub.on_event(event);
            }
        }
    }
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

/// Implement ProgressReporter so EventBus can be used as a drop-in replacement.
impl ProgressReporter for EventBus {
    fn report(&self, event: ProgressEvent) {
        self.publish(&event);
    }
}

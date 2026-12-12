//! Stops a model that keeps making the same call.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::{Hook, ToolCall, ToolOutput, Turn, TurnDecision, async_trait};

/// Of the last twelve calls, the fourth and fifth identical one is answered
/// without running, with a note to change approach; the sixth ends the run.
/// A successful call to one of `resets` (the tools that change files) makes
/// earlier calls worth repeating, so it clears the record.
pub struct Repeats {
    resets: &'static [&'static str],
    recent: Mutex<VecDeque<(String, String)>>,
    stopped: AtomicBool,
}

impl Repeats {
    pub fn new(resets: &'static [&'static str]) -> Self {
        Self {
            resets,
            recent: Mutex::default(),
            stopped: AtomicBool::new(false),
        }
    }

    /// Whether this hook ended the run just finished. Asking resets it.
    pub fn take_stopped(&self) -> bool {
        self.recent.lock().unwrap().clear();
        self.stopped.swap(false, Ordering::Relaxed)
    }
}

#[async_trait]
impl Hook for Repeats {
    async fn before_tool_call(&self, call: &ToolCall) -> Option<ToolOutput> {
        if self.stopped.load(Ordering::Relaxed) {
            return Some(ToolOutput::error(
                "run stopped after repeated identical calls",
            ));
        }
        let key = (call.name.clone(), call.arguments.to_string());
        let mut recent = self.recent.lock().unwrap();
        let seen = recent.iter().filter(|past| **past == key).count();
        recent.push_back(key);
        if recent.len() > 12 {
            recent.pop_front();
        }
        match seen {
            0..=2 => None,
            3 | 4 => Some(ToolOutput::error(
                "repeated identical tool call skipped; use the previous result and change your approach",
            )),
            _ => {
                self.stopped.store(true, Ordering::Relaxed);
                Some(ToolOutput::error("too many identical tool calls"))
            }
        }
    }

    async fn after_tool_call(&self, call: &ToolCall, output: ToolOutput) -> ToolOutput {
        if !output.is_error && self.resets.contains(&call.name.as_str()) {
            self.recent.lock().unwrap().clear();
        }
        output
    }

    async fn after_turn(&self, _turn: &Turn<'_>) -> TurnDecision {
        if self.stopped.load(Ordering::Relaxed) {
            TurnDecision::End
        } else {
            TurnDecision::Natural
        }
    }
}

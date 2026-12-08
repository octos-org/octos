//! Loop detection for the agent tool execution loop.
//!
//! Default feedback compares executed tool calls and their text results.
//! Repetition hints accompany tool results; they do not terminate a turn or
//! prove a lack of semantic progress.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

/// Soft repetition hint appended after three identical executed
/// (name, args, text result) triples. It does not claim semantic failure,
/// terminate the turn, or add a separate LLM request. Default execution
/// relies on configured budgets and explicit tool contracts for hard limits.
pub(crate) const NO_PROGRESS_HINT: &str = "\n\n[NO PROGRESS] The last 3 tool calls had identical names, arguments and returned text. This is a repetition signal, not proof of failure or that future results cannot change. If waiting for asynchronous work, use an available bounded wait or do independent work before checking again. If changing state, verify the actual effect before repeating; otherwise choose an evidence-based next action. Claim completion only from actual task evidence.";

const PEER_POLLING_HINT: &str = "\n\n[PEER POLLING] Three consecutive reads returned the same peer snapshot. Peer work is asynchronous: this does not prove failure or that a later read cannot change. Do not busy-wait. Reflect on the reported peer state, do independent work or use an available bounded wait, and gather fresh evidence before claiming completion.";

fn is_peer_polling_tool(tool_name: &str) -> bool {
    matches!(tool_name, "peer_gather" | "peer_list")
}

/// Tracks executed tool calls and their results to detect repetition.
pub struct LoopDetector {
    /// Ring buffer of recent (name + args + result) signatures.
    /// Used by `record_result()` for the OpenClaw-style "no progress"
    /// soft hint, which only fires when both args AND result repeat —
    /// distinguishing stuck loops from legitimate polling.
    result_signatures: Vec<u64>,
    /// Maximum window size to check for patterns.
    window: usize,
}

impl LoopDetector {
    /// Create a new detector with the given window size.
    pub fn new(window: usize) -> Self {
        Self {
            result_signatures: Vec::with_capacity(window * 2),
            window,
        }
    }

    /// Compute a signature hash for a tool call AND its result.
    fn signature_with_result(name: &str, args: &serde_json::Value, result: &str) -> u64 {
        let mut hasher = DefaultHasher::new();
        name.hash(&mut hasher);
        let args_str = args.to_string();
        args_str.hash(&mut hasher);
        result.hash(&mut hasher);
        hasher.finish()
    }

    /// Record a tool call's RESULT after the tool has executed.
    ///
    /// Returns a soft hint when a one-, two- or three-step pattern of
    /// `(name, args, text result)` repeats three times. Changing results
    /// break the pattern. This is textual evidence, not a semantic verdict.
    ///
    /// Fires at most once per "burst" — after firing, the result
    /// signature ring is cleared so a fourth identical call does not
    /// re-fire. Another hint needs a fresh repeated pattern.
    ///
    /// Callers should append the returned hint to the tool result
    /// message's content so the LLM sees it as part of its next-turn
    /// context. Does not terminate the turn.
    pub fn record_result(
        &mut self,
        tool_name: &str,
        args: &serde_json::Value,
        result: &str,
    ) -> Option<String> {
        let sig = Self::signature_with_result(tool_name, args, result);
        self.result_signatures.push(sig);

        // Bound the ring buffer
        if self.result_signatures.len() > self.window * 2 {
            let drain_to = self.result_signatures.len() - self.window;
            self.result_signatures.drain(..drain_to);
        }

        let len = self.result_signatures.len();
        if len < 3 {
            return None;
        }
        for cycle_len in 1..=3 {
            if !Self::is_repeating(&self.result_signatures, cycle_len) {
                continue;
            }
            // Fire once per burst. The next warning requires fresh evidence;
            // a fourth identical call alone does not re-fire.
            self.result_signatures.clear();
            if cycle_len == 1 && is_peer_polling_tool(tool_name) {
                return Some(PEER_POLLING_HINT.to_owned());
            }
            return Some(if cycle_len == 1 {
                NO_PROGRESS_HINT.to_string()
            } else {
                format!(
                    "\n\n[NO PROGRESS] The last {} tool results repeat a {cycle_len}-step pattern 3 times, including identical names, arguments and returned text. Repetition alone does not prove task failure or completion. Check whether state is changing; for asynchronous work use an available bounded wait or independent work. Otherwise choose an evidence-based next action instead of repeating the cycle blindly.",
                    cycle_len * 3
                )
            });
        }
        None
    }

    /// Check if the window contains a repeating pattern of the given cycle length.
    /// Requires at least 3 full repetitions of the cycle.
    fn is_repeating(window: &[u64], cycle_len: usize) -> bool {
        if window.len() < cycle_len * 3 {
            return false;
        }
        let tail = &window[window.len() - cycle_len * 3..];
        let pattern = &tail[..cycle_len];
        tail[cycle_len..cycle_len * 2] == *pattern && tail[cycle_len * 2..] == *pattern
    }
}

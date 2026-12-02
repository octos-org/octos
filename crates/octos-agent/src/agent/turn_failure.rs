//! Voice-turn failure projection. Additive: does NOT replace the agent
//! loop's original `eyre::Report` — the text path still returns/relies on it.

use crate::harness_errors::HarnessError;

/// Cloneable projection sent to the voice closeout (via a typed oneshot).
#[derive(Clone, Debug)]
pub enum TurnFailure {
    /// A classified LLM call error. `raw_detail` carries the original
    /// rendered message for the voice template's raw-string fallback.
    LlmError {
        error: HarnessError,
        raw_detail: String,
    },
    /// Model returned no visible content and no tool calls (not an error).
    EmptyResponse,
}

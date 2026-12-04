//! Keeping long tool loops on the direct route.
//!
//! - [`APPROACH`] is fixed system-prompt text, the same bytes on every request.
//! - Every [`INTERVAL`] model calls the conversation loop appends a short
//!   progress check to the newest tool result: how many calls and minutes the
//!   turn has used (and its call limit, when one is set), and a reminder to
//!   take the simplest route to a verified result. The note becomes part of
//!   that transcript row, both in the request history and in the turn's stored
//!   log, so every later request resends the same bytes. Nothing before the
//!   newest row changes, and the provider's cached prefix keeps matching.

use std::time::Duration;

use octos_core::{Message, MessageRole};

/// Appended once to the system prompt, after the tool-use discipline.
pub(super) const APPROACH: &str = "\n\n\
## Working approach\n\n\
Start with the simplest approach that could meet the requirements. Build \
elaborate tooling (search harnesses, parameter sweeps, custom frameworks) only \
after the direct route has failed.\n\n\
When a test or check reports defects, fix every reported defect before running \
it again.";

/// Completed model calls between progress checks.
pub(super) const INTERVAL: u32 = 25;

/// Before model call number `iteration` (1-based), add the check to the
/// trailing tool row when a multiple of [`INTERVAL`] calls has completed.
/// `log` is the turn's stored copy of the same rows. Returns whether a check
/// was added.
pub(super) fn append(
    messages: &mut [Message],
    log: Option<&mut [Message]>,
    iteration: u32,
    elapsed: Duration,
    max_iterations: u32,
) -> bool {
    let done = iteration.saturating_sub(1);
    if done == 0 || done % INTERVAL != 0 {
        return false;
    }
    let Some(row) = messages.last_mut().filter(|m| m.role == MessageRole::Tool) else {
        return false;
    };
    let limit = if max_iterations > 0 {
        format!(" of {max_iterations}")
    } else {
        String::new()
    };
    let note = format!(
        "\n\n[progress check: {done}{limit} model calls and {} min so far. If the current \
         approach is not clearly converging, switch to the simplest one that can meet the \
         requirements. When a check reports defects, fix all of them before checking again. \
         Once the requirements are met and verified, stop.]",
        elapsed.as_secs() / 60
    );
    row.content.push_str(&note);
    let id = row.tool_call_id.clone();
    if let Some(stored) = log.and_then(|log| {
        log.iter_mut()
            .rev()
            .find(|m| m.role == MessageRole::Tool && m.tool_call_id == id)
    }) {
        stored.content.push_str(&note);
    }
    true
}

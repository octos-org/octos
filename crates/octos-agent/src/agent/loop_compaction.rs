//! Message preparation pipeline for long-turn loop calls.
//!
//! The loop runner previously inlined a fixed sequence of trimming, repair,
//! and normalization steps before each model call.  Keeping that sequence in a
//! dedicated helper makes the behavior easier to exercise in isolation without
//! booting the full agent loop.

use octos_core::Message;

use super::Agent;
use super::message_repair::{
    normalize_system_messages, normalize_tool_call_ids, repair_message_order, repair_tool_pairs,
    synthesize_missing_tool_results, truncate_old_tool_results,
};
use super::turn_state::{LoopRepairReason, LoopTurnState};

/// Prepare a conversation turn for the next model call.
///
/// This keeps the existing behavior stable while centralizing the order of the
/// cleanup passes:
/// 1. trim to the context window
/// 2. normalize system messages
/// 3. repair tool ordering/pairs
/// 4. synthesize missing tool results as a last resort
/// 5. truncate old tool outputs
/// 6. normalize tool call IDs
pub(crate) fn prepare_conversation_messages(
    agent: &Agent,
    messages: &mut Vec<Message>,
    turn: &mut LoopTurnState,
) {
    let visible_tool_results = agent.cached_tool_result_visibility(messages);
    if agent.trim_to_context_window(messages) {
        turn.record_repair(LoopRepairReason::ContextTrimmed);
    }
    if normalize_system_messages(messages) {
        turn.record_repair(LoopRepairReason::SystemMessagesNormalized);
    }
    if repair_message_order(messages) {
        turn.record_repair(LoopRepairReason::MessageOrderRepaired);
    }
    if repair_tool_pairs(messages) {
        turn.record_repair(LoopRepairReason::ToolPairsRepaired);
    }
    if synthesize_missing_tool_results(messages) {
        turn.record_repair(LoopRepairReason::MissingToolResultsSynthesized);
    }
    // With a caller-owned ContextManager the bridge replaces the vector with
    // its canonical frame before the model call, so this truncation cannot
    // affect the final prompt — but it mutates frame-derived rows (the
    // envelope retains bounded tool pages, above the 800-char cut here)
    // and breaks the bridge's contiguous coverage match,
    // which then re-records the whole conversation as duplicates. Tool-output
    // bounding is the ContextManager's job there (ToolOutputPolicy).
    if agent.prompt_context_manager.is_none() && truncate_old_tool_results(messages) {
        turn.record_repair(LoopRepairReason::OldToolResultsTruncated);
    }
    if normalize_tool_call_ids(messages) {
        turn.record_repair(LoopRepairReason::ToolCallIdsNormalized);
    }
    agent.invalidate_removed_tool_results(visible_tool_results, messages);
}

/// Prepare a task turn for the next model call.
///
/// Task loops need context trimming, system-message normalization, and
/// tool-call ID normalization. The system-message pass matters once the
/// opt-in verifier is enabled (#1365): the verifier appends a mid-transcript
/// `System` note after assistant/tool rows, and providers that require a
/// single leading system prompt would reject the next task request without
/// this normalization (codex pre-merge P2). The chat path already runs it via
/// `prepare_conversation_messages`; mirror it here.
pub(crate) fn prepare_task_messages(
    agent: &Agent,
    messages: &mut Vec<Message>,
    turn: &mut LoopTurnState,
) {
    if agent.trim_to_context_window(messages) {
        turn.record_repair(LoopRepairReason::ContextTrimmed);
    }
    if normalize_system_messages(messages) {
        turn.record_repair(LoopRepairReason::SystemMessagesNormalized);
    }
    if normalize_tool_call_ids(messages) {
        turn.record_repair(LoopRepairReason::ToolCallIdsNormalized);
    }
}

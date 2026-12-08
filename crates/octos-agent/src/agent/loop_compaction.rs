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
    synthesize_missing_tool_results,
};
use super::turn_state::{LoopRepairReason, LoopTurnState};

/// Prepare a conversation turn for the next model call.
///
/// Cleanup passes, in order: normalize system messages, repair tool
/// ordering/pairs, synthesize missing tool results as a last resort,
/// normalize tool call IDs. Compaction and tool-output aging happen later, in
/// `Agent::prepare_prompt_with_context_manager`.
pub(crate) fn prepare_conversation_messages(
    agent: &Agent,
    messages: &mut Vec<Message>,
    turn: &mut LoopTurnState,
) {
    let visible_tool_results = agent.cached_tool_result_visibility(messages);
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
    if normalize_tool_call_ids(messages) {
        turn.record_repair(LoopRepairReason::ToolCallIdsNormalized);
    }
    agent.invalidate_removed_tool_results(visible_tool_results, messages);
}

/// Prepare a task turn for the next model call.
///
/// Task loops need system-message normalization and tool-call ID
/// normalization. The system-message pass matters once the
/// opt-in verifier is enabled (#1365): the verifier appends a mid-transcript
/// `System` note after assistant/tool rows, and providers that require a
/// single leading system prompt would reject the next task request without
/// this normalization (codex pre-merge P2). The chat path already runs it via
/// `prepare_conversation_messages`; mirror it here.
pub(crate) fn prepare_task_messages(
    _agent: &Agent,
    messages: &mut Vec<Message>,
    turn: &mut LoopTurnState,
) {
    if normalize_system_messages(messages) {
        turn.record_repair(LoopRepairReason::SystemMessagesNormalized);
    }
    if normalize_tool_call_ids(messages) {
        turn.record_repair(LoopRepairReason::ToolCallIdsNormalized);
    }
}

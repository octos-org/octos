//! Replies cut off at the output limit. A task asks the model to go on and
//! joins the parts; a conversation asks again when the reply was empty.
//! What is still cut off after that fails the turn, carrying what was
//! produced. Without these a cut-off reply is taken as it is.

use octos_core::Message;
use octos_llm::{ChatResponse, StopReason};

use super::{StepState, Stop, ToolSteps, is_empty};
use crate::agent::loop_runner::{
    MAX_TOKENS_CONTINUATION_LIMIT, MAX_TOKENS_EMPTY_EXHAUSTED_MESSAGE,
    MAX_TOKENS_EMPTY_RECOVERY_PROMPT, push_max_tokens_continuation,
    response_with_max_token_fragments,
};

impl ToolSteps<'_> {
    /// Whether to call the model again after this cut-off reply. When so,
    /// the reply's usage is counted and the prompt says how to go on.
    pub(super) fn ask_again_after_cut_off(
        &self,
        state: &mut StepState,
        response: &mut ChatResponse,
        cost: Option<f64>,
        iteration: u32,
    ) -> bool {
        let limit = MAX_TOKENS_CONTINUATION_LIMIT;
        if !self.has("cut-off") {
            return false;
        }
        if self.task {
            // A task goes on from where the reply was cut off.
            if state.continuations >= limit {
                return false;
            }
            state.continuations += 1;
            let text = response.content.clone().unwrap_or_default();
            if !text.trim().is_empty() {
                state.fragments.push(text);
            }
            push_max_tokens_continuation(&mut state.prompt, response);
            tracing::warn!(iteration, "task output hit max_tokens; continuing");
        } else {
            // A reply cut off with nothing in it: ask again, a bounded
            // number of times.
            if !is_empty(response) || state.empty_replies >= limit {
                return false;
            }
            state.empty_replies += 1;
            let mut assistant = Message::assistant(String::new());
            assistant.reasoning_content = response.reasoning_content.take();
            state.prompt.push(assistant);
            let again = Message::user(MAX_TOKENS_EMPTY_RECOVERY_PROMPT);
            state.prompt.push(again);
            tracing::warn!(iteration, "empty reply at the output limit; asking again");
        }
        let usage = &response.usage;
        state.turn.record_llm_usage(usage, self.tracker, cost);
        true
    }

    /// A task's reply with the parts cut off before it put in front.
    pub(super) fn join_cut_off_parts(
        &self,
        state: &StepState,
        reply: ChatResponse,
    ) -> ChatResponse {
        let joins = matches!(
            reply.stop_reason,
            StopReason::EndTurn | StopReason::StopSequence | StopReason::MaxTokens
        );
        match self.task && joins && self.has("cut-off") {
            true => response_with_max_token_fragments(&reply, &state.fragments),
            false => reply,
        }
    }

    /// End the turn on a reply that is still cut off. Returns the error the
    /// model step fails with.
    pub(super) fn fail_cut_off(&self, state: &mut StepState, reply: ChatResponse) -> eyre::Report {
        let empty = !self.task && is_empty(&reply);
        state.stop = Some(Stop::CutOff {
            reply: match empty {
                true => MAX_TOKENS_EMPTY_EXHAUSTED_MESSAGE.to_string(),
                false => reply.content.unwrap_or_default(),
            },
            reasoning: reply.reasoning_content,
            provider: reply.provider_index,
        });
        eyre::eyre!("the model's output was cut off at the output limit")
    }
}

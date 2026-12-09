//! A conversation turn on the kernel loop: run it, then put together what the
//! agent's own loop returns for a turn, an answer cut off or failed included.

use std::time::Instant;

use eyre::Result;
use octos_core::{Message, MessageRole};
use octos_kernel::RunEnd;
use octos_llm::{ChatResponse, StopReason};

use super::{Stop, is_blank_answer};
use crate::agent::activity::LoopActivityState;
use crate::agent::loop_runner::TaskPromptHistory;
use crate::agent::turn_state::attach_partial_usage;
use crate::agent::{
    Agent, AssistantSegmentProvenance, ConversationResponse, FailedConversationProgress,
    IncompleteResponseError, TokenTracker,
};

impl Agent {
    /// Run the turn whose request is `messages` (system prompt, history and
    /// the current user message `user`, already assembled) on the kernel loop.
    pub(in crate::agent) async fn run_turn_on_kernel(
        &self,
        mut messages: Vec<Message>,
        user: Message,
        tracker: Option<&TokenTracker>,
        activity: &LoopActivityState,
    ) -> Result<ConversationResponse> {
        let base = messages.len();
        let saved = TaskPromptHistory {
            messages: Vec::new(),
            saved: None,
        };
        let run = self.run_kernel(
            &mut messages,
            tracker,
            activity,
            Instant::now(),
            None,
            saved,
        );
        let (out, done) = run.await?;
        let usage = done.turn.total_usage().clone();
        let failed = matches!(
            (&done.stop, &out.error),
            (Some(Stop::Fail(_)), _) | (None, Some(_))
        );
        // The model that gave the turn's last reply, as the agent loop reports.
        let last_reply = done.last_reply.as_ref().filter(|_| !failed);
        let answered_by = last_reply.map(|reply| self.llm.provider_metadata_for_index(reply.1));
        // One cost update per turn, for the reply that ended it.
        if let Some((usage, provider_index, cost)) = done.last_reply.filter(|_| !failed) {
            let reply = ChatResponse {
                content: None,
                reasoning_content: None,
                tool_calls: Vec::new(),
                stop_reason: StopReason::EndTurn,
                usage,
                provider_index,
            };
            self.emit_cost_update(&done.turn, &reply, cost);
        }
        // A stop the adapter asked for ends the kernel run with an error of
        // its own making; the stop says how the turn really ended.
        let mut cut_off = None;
        let mut model_error = None;
        let stopped_with = match (done.stop, out.error) {
            (Some(Stop::Fail(error)), _) => return Err(error),
            (None, Some(error)) => {
                model_error = Some(error);
                None
            }
            (Some(Stop::Reply(reply)), _) => Some(reply),
            (
                Some(Stop::CutOff {
                    reply,
                    reasoning,
                    provider,
                }),
                _,
            ) => {
                cut_off = Some((reasoning, self.llm.provider_metadata_for_index(provider)));
                Some(reply)
            }
            (None, None) => None,
        };

        // A turn the model ended itself answers with its last message, and
        // reports that message's reasoning.
        let mut reasoning = None;
        let content = stopped_with.unwrap_or_else(|| {
            let last = out
                .messages
                .iter()
                .rev()
                .find(|message| message.role == MessageRole::Assistant);
            reasoning = last.and_then(|message| message.reasoning_content.clone());
            last.map(|message| message.content.clone())
                .unwrap_or_default()
        });
        // The response lists this turn's rows, starting with the user message.
        let mut rows = vec![user];
        rows.extend(out.messages);
        for (place, note) in done.progress_checks {
            // The session held `base` rows before this turn's own.
            if let Some(row) = place.checked_sub(base).and_then(|i| rows.get_mut(i + 1)) {
                row.content.push_str(&note);
            }
        }
        // The kernel keeps a reply with nothing in it, and an answer the
        // verifier rejected; the agent loop keeps neither.
        let mut place = base.wrapping_sub(1);
        rows.retain(|row| {
            let keep = !is_blank_answer(row) && !done.rejected.contains(&place);
            place = place.wrapping_add(1);
            keep
        });
        // One iteration per kernel turn, numbered from 1 like the agent's own
        // loop; every assistant row belongs to the iteration that produced it.
        let mut assistant_segments = AssistantSegmentProvenance::default();
        for (index, row) in rows.iter().enumerate() {
            if row.role == MessageRole::Assistant {
                assistant_segments.final_iteration += 1;
                let iteration = assistant_segments.final_iteration;
                assistant_segments
                    .message_iterations
                    .push((index, iteration));
            }
        }
        let mut response = ConversationResponse {
            content,
            reasoning_content: reasoning,
            provider_metadata: answered_by,
            token_usage: octos_core::TokenUsage {
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
                reasoning_tokens: usage.reasoning_tokens,
                cache_read_tokens: usage.cache_read_tokens,
                cache_write_tokens: usage.cache_write_tokens,
            },
            estimated_spend_usd: done.turn.priced_spend(),
            files_modified: done.files_modified,
            files_to_send: done.files_to_send,
            streamed: out.end != RunEnd::Cancelled,
            messages: rows,
            assistant_segments,
            tool_results: done.tool_results,
            synthesized_from_spawn_only: done.spawn_ack,
            pending_approval: done.pending_approval,
        };
        // A failed model call ends the turn with an error that carries the
        // rows produced so far, for the host to keep.
        if let Some(error) = model_error {
            let message = error.to_string();
            let partial = ConversationResponse {
                content: String::new(),
                reasoning_content: None,
                files_modified: Vec::new(),
                files_to_send: Vec::new(),
                tool_results: Vec::new(),
                streamed: false,
                ..response
            };
            let total = partial.token_usage.clone();
            return Err(attach_partial_usage(error, total)
                .wrap_err(FailedConversationProgress { partial, message }));
        }
        // A reply cut off at the output limit is an error that carries what
        // was produced, as it is under the agent's own loop.
        let Some((reasoning, provider)) = cut_off else {
            return Ok(response);
        };
        response.reasoning_content = reasoning;
        response.provider_metadata = Some(provider);
        let total = response.token_usage.clone();
        let error = IncompleteResponseError { partial: response };
        Err(attach_partial_usage(error.into(), total))
    }
}

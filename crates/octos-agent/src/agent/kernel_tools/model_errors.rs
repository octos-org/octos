//! What to do about a failed model call: one more try after an empty
//! response, feedback for a tool call that cannot be parsed, and the agent's
//! retry rules. Without these the first failed call fails the turn.

use eyre::Result;
use octos_core::Message;

use super::{StepState, Stop, ToolSteps};
use crate::agent::loop_runner::{LoopErrorAction, MALFORMED_TOOLCALL_FEEDBACK_LIMIT};
use crate::agent::turn_state::{LoopRetryReason, attach_partial_usage};
use crate::progress::ProgressEvent;

/// Whether a model call failed on a tool call with unparseable arguments.
fn is_malformed_call(error: &eyre::Report) -> bool {
    error.chain().any(|cause| {
        let cause = cause.downcast_ref::<octos_llm::StreamError>();
        matches!(cause, Some(octos_llm::StreamError::MalformedArgs { .. }))
    })
}

impl ToolSteps<'_> {
    /// Decide about a failed model call. An error fails the turn; otherwise
    /// the model is called again, and the value says whether that call is
    /// the second try after an empty response. `second_try` is whether the
    /// failed call was one.
    pub(super) fn recover_from_model_error(
        &self,
        state: &mut StepState,
        error: eyre::Report,
        iteration: u32,
        second_try: bool,
    ) -> Result<bool> {
        let agent = self.agent;
        if !self.has("retries") {
            return Err(error);
        }
        let first_in_conversation = !self.task && !second_try;
        if first_in_conversation && error.to_string().contains("empty response after") {
            // A voice turn fails at once; otherwise one more try, on which
            // the router may pick another provider.
            let policy = octos_llm::current_llm_call_policy();
            if policy == octos_llm::LlmCallPolicy::FailFast {
                if let Some(sink) = &agent.voice_failure_sink {
                    let _ = sink.send(crate::TurnFailure::EmptyResponse);
                }
                return Err(error);
            }
            state.turn.record_retry(LoopRetryReason::ProviderFailover {
                reason: "adaptive failover after empty response".to_string(),
            });
            tracing::warn!(error = %error, "retrying LLM call for adaptive failover");
            agent.reporter().report(ProgressEvent::LlmStatus {
                message: "Switching provider...".to_string(),
                iteration,
            });
            return Ok(true);
        }
        if first_in_conversation && is_malformed_call(&error) {
            // Tell the model where its tool call broke, a bounded number of
            // times per turn.
            state.malformed += 1;
            let (used, limit) = (state.malformed, MALFORMED_TOOLCALL_FEEDBACK_LIMIT);
            if used > limit {
                let marker = crate::MALFORMED_TOOLCALL_EXHAUSTED_MARKER;
                let error = eyre::eyre!(
                    "{marker} feedback_limit={limit} observed_malformed={used}: {error:#}"
                );
                let total = state.turn.total_usage().clone();
                state.stop = Some(Stop::Fail(attach_partial_usage(error, total)));
                eyre::bail!("the model kept sending tool calls that cannot be parsed");
            }
            state.prompt.push(Message::user(format!(
                "Your previous tool call was REJECTED because its \
                 arguments could not be parsed. Fix the JSON and call \
                 the tool again. Diagnostic (attempt {used}/{limit}): {error:#}"
            )));
            state.turn.record_retry(LoopRetryReason::ProviderFailover {
                reason: "malformed tool-call feedback".to_string(),
            });
            tracing::warn!(attempt = used, limit, error = %error, "malformed tool call fed back");
            return Ok(false);
        }
        if agent.failfast_llm_bail(&error) {
            return Err(error);
        }
        let retry = &mut state.retry;
        let action =
            agent.handle_loop_error_with_dispatch(&error, retry, iteration, &mut state.prompt);
        match action {
            LoopErrorAction::Bail => Err(error),
            _ => Ok(false),
        }
    }
}

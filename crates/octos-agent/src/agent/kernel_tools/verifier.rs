//! The verifier's say on the model's answer, as a hook of its own. Without
//! it every answer ends the turn.

use std::sync::Arc;

use async_trait::async_trait;
use octos_kernel::{Hook, Turn, TurnDecision};

use super::{Stop, ToolSteps};
use crate::agent::loop_runner::LoopErrorAction;

/// Lets the verifier look at each tool batch once it has run. Its notes
/// reach the model with the next request.
pub(super) struct BatchVerifier<'a>(pub Arc<ToolSteps<'a>>);

#[async_trait]
impl Hook for BatchVerifier<'_> {
    async fn after_turn(&self, _turn: &Turn<'_>) -> TurnDecision {
        let steps = &*self.0;
        let mut state = steps.state.lock().await;
        let state = &mut *state;
        if state.batch.is_none() || state.ending() {
            return TurnDecision::Natural;
        }
        let at = state.turn.iteration();
        let check = steps.agent.maybe_run_verifier_after_tool_batch(
            &mut state.notes,
            state.ledger.as_mut(),
            at,
            &mut state.turn,
            steps.tracker.filter(|_| !steps.task),
        );
        let Err(error) = check.await else {
            return TurnDecision::Natural;
        };
        // The agent loop lets its retry rules decide about a failed verifier
        // call; so does this.
        state.batch.iter_mut().for_each(|b| b.unverified = true);
        let retry = &mut state.retry;
        let prompt = &mut state.prompt;
        let action = steps
            .agent
            .handle_loop_error_with_dispatch(&error, retry, at, prompt);
        if matches!(action, LoopErrorAction::Bail) {
            state.stop = Some(Stop::Fail(error));
            return TurnDecision::End;
        }
        TurnDecision::Natural
    }
}

/// Asks the verifier whether the model's answer may end the turn, and sends
/// the model back to work when it may not.
pub(super) struct AnswerVerifier<'a>(pub Arc<ToolSteps<'a>>);

#[async_trait]
impl Hook for AnswerVerifier<'_> {
    async fn after_turn(&self, turn: &Turn<'_>) -> TurnDecision {
        let steps = &*self.0;
        let mut state = steps.state.lock().await;
        let state = &mut *state;
        let asked_for_tools = turn
            .assistant
            .tool_calls
            .as_ref()
            .is_some_and(|c| !c.is_empty());
        // New user input comes first: the kernel takes it and runs on.
        if state.ending() || asked_for_tools || steps.agent.steer_input_pending() {
            return TurnDecision::Natural;
        }
        let at = state.turn.iteration();
        let verdict = steps.agent.verifier_allows_termination(
            &mut state.notes,
            state.ledger.as_mut(),
            &turn.assistant.content,
            at,
            &mut state.turn,
            steps.tracker.filter(|_| !steps.task),
        );
        match verdict.await {
            Ok(true) => TurnDecision::Natural,
            Ok(false) => {
                // The rejected answer is the session's last row. The agent
                // loop drops it: the model is sent the verifier's note alone.
                state.rejected.push(turn.session.len().saturating_sub(1));
                TurnDecision::Continue
            }
            Err(error) => {
                state.stop = Some(Stop::Fail(error));
                TurnDecision::End
            }
        }
    }
}

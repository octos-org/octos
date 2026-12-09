//! Ends the turn with an acknowledgement once a tool batch has started
//! background work. Without this hook the model goes on and answers itself.

use std::sync::Arc;

use async_trait::async_trait;
use octos_kernel::{Hook, Turn, TurnDecision};

use super::{Stop, ToolSteps};
use crate::agent::loop_runner::spawn_only_ack;
use crate::agent::verifier::TurnLedger;

pub(super) struct BackgroundAck<'a>(pub Arc<ToolSteps<'a>>);

#[async_trait]
impl Hook for BackgroundAck<'_> {
    async fn after_turn(&self, _turn: &Turn<'_>) -> TurnDecision {
        let steps = &*self.0;
        let agent = steps.agent;
        let tools = &agent.tools;
        let mut state = steps.state.lock().await;
        let state = &mut *state;
        // Not for a task, a batch with a failed call, or one the verifier
        // could not be asked about.
        let Some(batch) = state.batch.as_ref().filter(|_| !steps.task) else {
            return TurnDecision::Natural;
        };
        let started = |call| tools.is_spawn_only(&agent.effective_tool_call(call).name);
        if state.ending() || batch.errored || batch.unverified || !batch.calls.iter().any(started) {
            return TurnDecision::Natural;
        }
        let ran = agent.effective_tool_response(&batch.ran);
        let gated = state
            .ledger
            .as_ref()
            .is_some_and(TurnLedger::ready_gate_active)
            // Left out, the verifier is not asked here either.
            && steps.has("verifier");
        let at = state.turn.iteration();
        let allowed = match gated {
            false => Ok(true),
            true => {
                let verdict = agent.verifier_allows_termination(
                    &mut state.notes,
                    state.ledger.as_mut(),
                    "Background work started.",
                    at,
                    &mut state.turn,
                    steps.tracker,
                );
                verdict.await
            }
        };
        match allowed {
            Ok(true) => {
                let background = ran.tool_calls.iter();
                let background = background.filter(|call| tools.is_spawn_only(&call.name));
                let supervisor = tools.supervisor();
                let mut names = Vec::new();
                for call in background {
                    supervisor.mark_synth_ack_emitted(&call.id);
                    names.push(call.name.as_str());
                }
                state.stop = Some(Stop::Reply(spawn_only_ack(&names)));
                state.spawn_ack = true;
            }
            Ok(false) => return TurnDecision::Natural,
            Err(error) => state.stop = Some(Stop::Fail(error)),
        }
        TurnDecision::End
    }
}

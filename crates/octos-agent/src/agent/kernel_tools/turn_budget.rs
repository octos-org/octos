//! The turn's budget on the model step: the stop when it runs out, the one
//! call allowed past it, and the notes that tell the model where it stands.
//! Without these a turn runs until the model stops by itself.

use eyre::Result;
use octos_core::Message;
use octos_llm::{ChatResponse, StopReason};

use super::{StepState, Stop, TaskEnd, ToolSteps, is_empty};
use crate::agent::loop_runner::{
    GRACE_FINAL_ITERATION_NOTICE, PARTIAL_OUTPUT_MARKER, budget_reminder,
};
use crate::agent::{budget, progress_check};

impl ToolSteps<'_> {
    /// Before a model call. Out of budget, the turn ends with the budget's
    /// message (an error here), or, once per turn, goes on to one last call
    /// that may not use tools: then this is the text to answer with if that
    /// call says nothing.
    pub(super) fn check_budget(&self, state: &mut StepState) -> Result<Option<String>> {
        let agent = self.agent;
        let stop = state.turn.check_budget(agent, self.activity);
        let Some(stop) = stop.filter(|_| self.has("budget")) else {
            return Ok(None);
        };
        let at = state.turn.iteration();
        if agent.try_budget_grace_call(&stop, &mut state.turn, &mut state.retry, at) {
            state
                .prompt
                .push(Message::user(GRACE_FINAL_ITERATION_NOTICE));
            return Ok(Some(stop.message()));
        }
        state.turn.record_budget_stop(&stop);
        let mut output = stop.message();
        if self.task {
            // The task loop reports the stop and checkpoints a dirty
            // worktree before it ends.
            agent.report_budget_stop(&stop, at);
            let root = agent.tools.workspace_root();
            if let Some(marker) = budget::checkpoint_budget_exhaustion(root, &stop, at) {
                output = format!("{output}\n{marker}");
            }
        }
        state.stop = Some(Stop::Reply(output));
        state.last_reply = None;
        eyre::bail!("the turn is out of budget");
    }

    /// Conversation only: the periodic progress check, added to the newest
    /// tool result (the session row at `place`), and, once per turn, the
    /// reminder that the iteration cap is near.
    pub(super) fn note_progress(&self, state: &mut StepState, iteration: u32, place: usize) {
        if self.task || !self.has("budget") {
            return;
        }
        let limit = self.agent.config.max_iterations;
        let before = state.prompt.last().map_or(0, |row| row.content.len());
        let elapsed = self.started.elapsed();
        if progress_check::append(&mut state.prompt, None, iteration, elapsed, limit) {
            let row = state.prompt.last();
            let note = row.map(|row| row.content[before..].to_string());
            state
                .progress_checks
                .push((place, note.unwrap_or_default()));
        }
        let near = limit > 0 && iteration.saturating_mul(5) >= limit.saturating_mul(4);
        if near && !state.reminded {
            state.prompt.push(budget_reminder(iteration, limit));
            state.reminded = true;
        }
    }

    /// The reply to the one call past the budget is the answer: it cannot
    /// ask for tools, and `fallback` stands in when it says nothing.
    pub(super) fn end_on_last_call(
        &self,
        state: &mut StepState,
        response: &mut ChatResponse,
        fallback: String,
    ) {
        let truncated = response.stop_reason == StopReason::MaxTokens;
        response.stop_reason = StopReason::EndTurn;
        response.tool_calls.clear();
        if self.task && truncated {
            // A task marks an answer the provider cut off.
            let text = response.content.take();
            let text = text.filter(|text| !text.trim().is_empty());
            let text = text.or(Some(fallback).filter(|text| !text.is_empty()));
            response.content = Some(match text {
                Some(text) => format!("{PARTIAL_OUTPUT_MARKER}\n\n{text}"),
                None => PARTIAL_OUTPUT_MARKER.to_string(),
            });
        } else if is_empty(response) {
            response.content = Some(fallback);
        }
        if self.task {
            state.task_end = TaskEnd::Grace { truncated };
        } else {
            state.stop = Some(Stop::Reply(response.content.clone().unwrap_or_default()));
        }
    }
}

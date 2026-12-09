//! A task on the kernel loop: run it, then wrap it up as the task loop does
//! (the result, the completion report, the contract checks).

use std::time::Instant;

use eyre::Result;
use octos_core::{MessageRole, Task, TaskResult};
use octos_kernel::RunEnd;
use octos_llm::{ChatResponse, StopReason};

use super::{Stop, TaskEnd};
use crate::agent::activity::LoopActivityState;
use crate::agent::loop_runner::TaskPromptHistory;
use crate::agent::turn_state::attach_partial_usage;
use crate::agent::{Agent, TokenTracker};
use crate::progress::ProgressEvent;

impl Agent {
    /// Run `task` on the kernel loop, as the task loop would.
    pub(in crate::agent) async fn run_task_on_kernel(
        &self,
        task: &Task,
        tracker: Option<&TokenTracker>,
        activity: &LoopActivityState,
        started: Instant,
    ) -> Result<TaskResult> {
        let history = self.task_history.as_ref();
        let saved = history.map(|saved| saved.lock().unwrap_or_else(|e| e.into_inner()).clone());
        let mut messages = match saved.filter(|saved| !saved.is_empty()) {
            Some(saved) => saved,
            None => self.build_initial_messages(task).await,
        };
        // The transcript is kept for the next run of this task on every
        // exit, a dropped run included.
        let prompt = TaskPromptHistory {
            messages: Vec::new(),
            saved: self.task_history.clone(),
        };
        let run = self.run_kernel(
            &mut messages,
            tracker,
            activity,
            started,
            Some(task),
            prompt,
        );
        let (out, done) = run.await?;
        let usage = done.turn.total_usage().clone();
        let iteration = done.turn.iteration();
        let files = (done.files_modified, done.files_to_send);
        let failed = |output: String, files: (Vec<_>, Vec<_>)| TaskResult {
            schema_version: octos_core::TASK_RESULT_SCHEMA_VERSION,
            success: false,
            output,
            files_modified: files.0,
            files_to_send: files.1,
            subtasks: Vec::new(),
            token_usage: usage.clone(),
        };
        let (reply_usage, provider_index, cost) = done.last_reply.unwrap_or_default();
        let last = |content: String, reasoning, stop_reason| ChatResponse {
            content: Some(content),
            reasoning_content: reasoning,
            tool_calls: Vec::new(),
            stop_reason,
            usage: reply_usage.clone(),
            provider_index,
        };
        let completed = |success| {
            self.reporter().report(ProgressEvent::TaskCompleted {
                success,
                iterations: iteration,
                duration: started.elapsed(),
            });
        };
        match (done.stop, out.error) {
            (Some(Stop::Fail(error)), _) | (None, Some(error)) => {
                return Err(attach_partial_usage(error, usage));
            }
            // Out of budget.
            (Some(Stop::Reply(output)), _) => return Ok(failed(output, files)),
            (
                Some(Stop::CutOff {
                    reply, reasoning, ..
                }),
                _,
            ) => {
                let reply = last(reply, reasoning, StopReason::MaxTokens);
                self.emit_cost_update(&done.turn, &reply, cost);
                completed(false);
                return Ok(self.build_result(&reply, usage, files.0, files.1));
            }
            (None, None) => {}
        }
        if out.end == RunEnd::Cancelled {
            return Ok(failed(String::new(), files));
        }
        let mut rows = out.messages.iter().rev();
        let answer = rows.find(|row| row.role == MessageRole::Assistant);
        let text = answer.map(|row| row.content.clone()).unwrap_or_default();
        let reasoning = answer.and_then(|row| row.reasoning_content.clone());
        let reply = last(text, reasoning, StopReason::EndTurn);
        if done.task_end == TaskEnd::Filtered {
            self.emit_cost_update(&done.turn, &reply, cost);
            completed(false);
            let mut result = self.build_result(&reply, usage, files.0, files.1);
            if result.output.is_empty() {
                result.output = "[Content was blocked by the model's safety filter.]".to_string();
            }
            return Ok(result);
        }
        let finish = self.finish_task(task, &reply, &done.turn, cost, started, files);
        let mut result = finish.await;
        // An answer the provider cut off on the last call fails the task.
        if done.task_end == (TaskEnd::Grace { truncated: true }) {
            result.success = false;
        }
        Ok(result)
    }
}

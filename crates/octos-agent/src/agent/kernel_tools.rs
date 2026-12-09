//! Runs a conversation turn on the `octos-kernel` loop, behind
//! [`KERNEL_LOOP_ENV`].
//!
//! The kernel owns the loop: it streams the model, runs the tool batch and
//! compacts the request when it would not fit. A tool call still goes through
//! this agent's existing executor, so approval, sandboxing, hooks and progress
//! reporting behave as they do under the agent's own loop.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;

use async_trait::async_trait;
use eyre::Result;
use octos_core::{Message, MessageRole, Task, TaskResult, ToolCall};
use octos_kernel::{
    CancellationToken, Event, Hook, Model, ModelStream, RunEnd, StreamEvent, Tool, ToolOutput,
    Turn, TurnDecision,
};
use octos_llm::{ChatConfig, ChatResponse, StopReason, ToolSpec};

use super::activity::LoopActivityState;
use super::loop_runner::{
    GRACE_FINAL_ITERATION_NOTICE, LoopErrorAction, MALFORMED_TOOLCALL_FEEDBACK_LIMIT,
    MAX_TOKENS_CONTINUATION_LIMIT, MAX_TOKENS_EMPTY_EXHAUSTED_MESSAGE,
    MAX_TOKENS_EMPTY_RECOVERY_PROMPT, PARTIAL_OUTPUT_MARKER, PersistentRetryStateGuard,
    TaskPromptHistory, any_tool_invocation_errored, budget_reminder, push_max_tokens_continuation,
    response_with_max_token_fragments, spawn_only_ack, terminal_tool_retry_message,
};
use super::message_repair::sanitize_tool_call_id;
use super::tool_failures::ToolFailures;
use super::turn_state::{LoopRetryReason, LoopTurnState, attach_partial_usage};
use super::verifier::TurnLedger;
use super::{
    Agent, AssistantSegmentProvenance, ConversationResponse, FailedConversationProgress,
    IncompleteResponseError, TokenTracker,
};
use crate::loop_detect::LoopDetector;
use crate::progress::ProgressEvent;

/// Set to `1` to run conversation turns on the `octos-kernel` loop instead of
/// this agent's own loop. Off by default.
const KERNEL_LOOP_ENV: &str = "OCTOS_KERNEL_LOOP";

pub(super) fn enabled() -> bool {
    std::env::var_os(KERNEL_LOOP_ENV).is_some_and(|value| value == "1")
}

impl Agent {
    /// Run the turn whose request is `messages` (system prompt, history and
    /// the current user message `user`, already assembled) on the kernel loop.
    pub(super) async fn run_turn_on_kernel(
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

    /// Run `task` on the kernel loop, as the task loop would.
    pub(super) async fn run_task_on_kernel(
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

    /// Run `messages` on the kernel loop with the agent loop's own steps.
    /// With `task` the steps are those of the task loop. Returns what the
    /// kernel produced and what the steps kept.
    async fn run_kernel(
        &self,
        messages: &mut Vec<Message>,
        tracker: Option<&TokenTracker>,
        activity: &LoopActivityState,
        started: Instant,
        task: Option<&Task>,
        prompt: TaskPromptHistory,
    ) -> Result<(octos_kernel::RunOutcome, StepState)> {
        let provider = self.llm_provider();
        let retry = PersistentRetryStateGuard::new(self.persistent_retry_state.clone());
        let tool_execution_limit = retry.limits.tool_execution;
        let steps = Arc::new(ToolSteps {
            agent: self,
            tracker,
            activity,
            started,
            task: task.is_some(),
            iteration: AtomicU32::new(0),
            state: tokio::sync::Mutex::new(StepState {
                turn: LoopTurnState::new_with_budget(started, &self.config),
                retry,
                detector: LoopDetector::new(12),
                ledger: self.new_turn_ledger(),
                terminal_tools: HashSet::new(),
                files_modified: Vec::new(),
                files_to_send: Vec::new(),
                tool_results: Vec::new(),
                pending_approval: None,
                failures: (task.is_none() && self.interactive_failure_budget).then(|| {
                    ToolFailures::new(
                        tool_execution_limit,
                        self.config.default_interactive_tool_timeout_secs,
                    )
                }),
                stop: None,
                prompt,
                seen: 0,
                reminded: false,
                empty_replies: 0,
                last_reply: None,
                notes: Vec::new(),
                malformed: 0,
                spawn_ack: false,
                progress_checks: Vec::new(),
                fragments: Vec::new(),
                continuations: 0,
                task_end: TaskEnd::Answer,
                rejected: Vec::new(),
            }),
        });
        let mut kernel = octos_kernel::Agent::new(Arc::new(AgentModel(steps.clone())));
        kernel.chat = self.chat_config();
        // The prompt is aged and compacted by the agent's prompt context
        // manager before every model call (see `AgentModel`), which is also
        // what persists a compaction. The kernel's own compaction stays off
        // so the session is not summarised twice.
        kernel.compaction.context_tokens = u32::MAX;
        for spec in self.tools.specs() {
            kernel.tools.push(Arc::new(AgentTool(spec)));
        }
        kernel.hooks.push(steps.clone());
        let task = task.is_some();
        tracing::info!(model = %provider.model_id(), task, "running the turn on octos-kernel");

        let out = kernel.run(messages, Vec::new(), &self.turn_cancel).await;
        drop(kernel);
        let Some(steps) = Arc::into_inner(steps) else {
            eyre::bail!("the kernel run still holds the turn's tool state");
        };
        let mut done = steps.state.into_inner();
        // Rows the kernel appended after the last model call.
        let new = unsent_rows(messages, done.seen, &done.rejected);
        done.prompt.extend(new);
        Ok((out, done))
    }
}

/// A tool as the kernel sees it: its declaration. Calls reach the agent's
/// loop's tool step as whole batches through [`ToolSteps`], never one by one.
struct AgentTool(ToolSpec);

#[async_trait]
impl Tool for AgentTool {
    fn spec(&self) -> ToolSpec {
        self.0.clone()
    }

    async fn execute(&self, call: &ToolCall, _cancel: &CancellationToken) -> ToolOutput {
        ToolOutput::error(format!("Tool {} was not run", call.name))
    }
}

/// Whether a model call failed on a tool call with unparseable arguments.
fn is_malformed_call(error: &eyre::Report) -> bool {
    error.chain().any(|cause| {
        let cause = cause.downcast_ref::<octos_llm::StreamError>();
        matches!(cause, Some(octos_llm::StreamError::MalformedArgs { .. }))
    })
}

/// The session rows from `seen` on that belong in the prompt: all but blank
/// answers and the answers at the `rejected` places.
fn unsent_rows(session: &[Message], seen: usize, rejected: &[usize]) -> Vec<Message> {
    let rows = session.iter().enumerate().skip(seen);
    let kept = rows.filter(|(place, row)| !is_blank_answer(row) && !rejected.contains(place));
    kept.map(|(_, row)| row.clone()).collect()
}

/// Whether a session row is an assistant message with neither text nor a
/// tool call.
fn is_blank_answer(row: &Message) -> bool {
    let calls = row
        .tool_calls
        .as_ref()
        .is_some_and(|calls| !calls.is_empty());
    row.role == MessageRole::Assistant && !calls && row.content.trim().is_empty()
}

/// Whether a response has neither text nor a tool call.
fn is_empty(response: &ChatResponse) -> bool {
    let text = response.content.as_deref();
    text.is_none_or(|text| text.trim().is_empty()) && response.tool_calls.is_empty()
}

/// What the agent's own loop keeps for the tool steps of one turn.
struct StepState {
    turn: LoopTurnState,
    /// Retry counters; a session's carry over from its earlier turns.
    retry: PersistentRetryStateGuard,
    detector: LoopDetector,
    ledger: Option<TurnLedger>,
    terminal_tools: HashSet<String>,
    files_modified: Vec<std::path::PathBuf>,
    files_to_send: Vec<std::path::PathBuf>,
    tool_results: Vec<(String, serde_json::Value)>,
    pending_approval: Option<crate::approval::PendingApprovalDraft>,
    failures: Option<ToolFailures>,
    /// Set when the turn has to end after the current batch.
    stop: Option<Stop>,
    /// What the model is sent: the kernel's session after the agent's prompt
    /// preparation. Kept across the calls of a turn, as the agent's loop keeps
    /// its own message list, so a compaction is done once.
    prompt: TaskPromptHistory,
    /// How many messages of the kernel's session are already in `prompt`.
    seen: usize,
    /// Whether the model has been told the iteration cap is near.
    reminded: bool,
    /// Replies cut off at the output limit with nothing in them, so far.
    empty_replies: usize,
    /// Usage, provider and cost of the latest model reply, for the cost
    /// update sent once when the turn ends.
    last_reply: Option<(octos_llm::TokenUsage, Option<usize>, Option<f64>)>,
    /// Verifier notes for the model. They go into `prompt` after the rows
    /// they comment on, and never into the session.
    notes: Vec<Message>,
    /// Tool calls with unparseable arguments reported back to the model.
    malformed: u32,
    /// Whether the turn ended on the acknowledgement of background work.
    spawn_ack: bool,
    /// Progress checks added to tool results in `prompt`: the result's place
    /// in the session and the text, so the stored row gets the same text.
    progress_checks: Vec<(usize, String)>,
    /// Task loop: text of replies cut off at the output limit, to be joined
    /// with the final answer, and how many times the model was asked to go on.
    fragments: Vec<String>,
    continuations: usize,
    task_end: TaskEnd,
    /// Places in the session of the answers the verifier rejected.
    rejected: Vec<usize>,
}

/// How a task's last model call ended it.
#[derive(Clone, Copy, PartialEq)]
enum TaskEnd {
    /// The model gave its answer.
    Answer,
    /// The answer came from the one call allowed past the budget.
    Grace { truncated: bool },
    /// The provider's filter blocked the reply.
    Filtered,
}

/// Why the turn ends before the model stops asking for tools.
enum Stop {
    Fail(eyre::Report),
    /// End the turn with this reply.
    Reply(String),
    /// The reply was cut off at the output limit: the turn fails, carrying
    /// what was produced.
    CutOff {
        reply: String,
        reasoning: Option<String>,
        provider: Option<usize>,
    },
}

/// Runs every tool batch through the agent loop's own tool step, so approval
/// rules, duplicate-call removal, the per-batch call cap, repeat detection
/// and usage accounting are the ones the agent's loop applies.
struct ToolSteps<'a> {
    agent: &'a Agent,
    tracker: Option<&'a TokenTracker>,
    activity: &'a LoopActivityState,
    started: Instant,
    /// Whether the steps are those of the task loop.
    task: bool,
    /// The kernel turn in progress, numbered from 1.
    iteration: AtomicU32,
    state: tokio::sync::Mutex<StepState>,
}

/// The kernel's model: one call of the agent loop's own model step, so its
/// hooks, retries, provider failover, progress reporting and usage accounting
/// are the ones the agent's loop applies. The finished response is replayed to
/// the kernel as a stream.
struct AgentModel<'a>(Arc<ToolSteps<'a>>);

#[async_trait]
impl Model for AgentModel<'_> {
    async fn stream(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        config: &ChatConfig,
    ) -> Result<ModelStream> {
        let steps = &*self.0;
        let agent = steps.agent;
        let mut state = steps.state.lock().await;
        let state = &mut *state;
        let new = unsent_rows(messages, state.seen, &state.rejected);
        state.prompt.extend(new);
        state.seen = messages.len();
        state.prompt.append(&mut state.notes);
        // Out of budget: the turn ends with the budget's message, or, once
        // per turn, with one last call that may not use tools.
        let mut last_call = None;
        if let Some(stop) = state.turn.check_budget(agent, steps.activity) {
            let at = state.turn.iteration();
            if !agent.try_budget_grace_call(&stop, &mut state.turn, &mut state.retry, at) {
                state.turn.record_budget_stop(&stop);
                let mut output = stop.message();
                if steps.task {
                    // The task loop reports the stop and checkpoints a dirty
                    // worktree before it ends.
                    agent.report_budget_stop(&stop, at);
                    let root = agent.tools.workspace_root();
                    let marker = super::budget::checkpoint_budget_exhaustion(root, &stop, at);
                    if let Some(marker) = marker {
                        output = format!("{output}\n{marker}");
                    }
                }
                state.stop = Some(Stop::Reply(output));
                state.last_reply = None;
                eyre::bail!("the turn is out of budget");
            }
            state
                .prompt
                .push(Message::user(GRACE_FINAL_ITERATION_NOTICE));
            last_call = Some(stop.message());
        }
        let tools = if last_call.is_some() { &[] } else { tools };
        let iteration = state.turn.advance_iteration();
        let limit = agent.config.max_iterations;
        // The periodic progress check goes onto the newest tool result.
        let before = state.prompt.last().map_or(0, |row| row.content.len());
        let elapsed = steps.started.elapsed();
        let conversation = !steps.task;
        if conversation
            && super::progress_check::append(&mut state.prompt, None, iteration, elapsed, limit)
        {
            let note = state
                .prompt
                .last()
                .map(|row| row.content[before..].to_string());
            state
                .progress_checks
                .push((messages.len() - 1, note.unwrap_or_default()));
        }
        let near = limit > 0 && iteration.saturating_mul(5) >= limit.saturating_mul(4);
        if conversation && near && !state.reminded {
            state.prompt.push(budget_reminder(iteration, limit));
            state.reminded = true;
        }
        agent
            .prepare_model_prompt(
                &mut state.prompt,
                &mut state.turn,
                iteration,
                steps.task,
                steps.tracker,
            )
            .await;
        let fail_fast = octos_llm::current_llm_call_policy() == octos_llm::LlmCallPolicy::FailFast;
        // Set while the call in flight is the second try after an empty reply.
        let mut second_try = false;
        let (mut response, cost) = loop {
            let spent = state.turn.total_usage().clone();
            let call = agent.call_llm_with_hooks(
                &state.prompt,
                tools,
                config,
                iteration,
                &spent,
                &mut state.turn,
                steps.tracker,
            );
            let result = call.await;
            let was_second_try = std::mem::take(&mut second_try);
            let error = match result {
                Ok((mut response, _, cost)) => {
                    Agent::normalize_inline_invokes(&mut response);
                    // A reply cut off with nothing in it: ask again, a
                    // bounded number of times.
                    let cut_off =
                        last_call.is_none() && response.stop_reason == StopReason::MaxTokens;
                    if steps.task && cut_off && state.continuations < MAX_TOKENS_CONTINUATION_LIMIT
                    {
                        // A task goes on from where the reply was cut off.
                        state.continuations += 1;
                        state
                            .turn
                            .record_llm_usage(&response.usage, steps.tracker, cost);
                        let text = response.content.clone().unwrap_or_default();
                        if !text.trim().is_empty() {
                            state.fragments.push(text);
                        }
                        push_max_tokens_continuation(&mut state.prompt, &response);
                        tracing::warn!(iteration, "task output hit max_tokens; continuing");
                        continue;
                    }
                    let retry = conversation
                        && cut_off
                        && is_empty(&response)
                        && state.empty_replies < MAX_TOKENS_CONTINUATION_LIMIT;
                    if !retry {
                        break (response, cost);
                    }
                    state.empty_replies += 1;
                    state
                        .turn
                        .record_llm_usage(&response.usage, steps.tracker, cost);
                    let mut assistant = Message::assistant(String::new());
                    assistant.reasoning_content = response.reasoning_content;
                    state.prompt.push(assistant);
                    state
                        .prompt
                        .push(Message::user(MAX_TOKENS_EMPTY_RECOVERY_PROMPT));
                    tracing::warn!(iteration, "empty reply at the output limit; asking again");
                    continue;
                }
                Err(error) => error,
            };
            if conversation && !was_second_try && error.to_string().contains("empty response after")
            {
                // A voice turn fails at once; otherwise one more try, on
                // which the router may pick another provider.
                if fail_fast {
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
                second_try = true;
                continue;
            }
            if conversation && !was_second_try && is_malformed_call(&error) {
                // Tell the model where its tool call broke, a bounded number
                // of times per turn.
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
                continue;
            }
            if agent.failfast_llm_bail(&error) {
                return Err(error);
            }
            let action = agent.handle_loop_error_with_dispatch(
                &error,
                &mut state.retry,
                iteration,
                &mut state.prompt,
            );
            if matches!(action, LoopErrorAction::Bail) {
                return Err(error);
            }
        };
        state
            .turn
            .record_llm_usage(&response.usage, steps.tracker, cost);
        state.last_reply = Some((response.usage.clone(), response.provider_index, cost));
        if let Some(message) = last_call {
            // The last call's text is the answer; it cannot ask for tools.
            let truncated = response.stop_reason == StopReason::MaxTokens;
            response.stop_reason = StopReason::EndTurn;
            response.tool_calls.clear();
            if steps.task && truncated {
                // A task marks an answer the provider cut off.
                let text = response
                    .content
                    .take()
                    .filter(|text| !text.trim().is_empty());
                let text = text.or(Some(message).filter(|message| !message.is_empty()));
                response.content = Some(match text {
                    Some(text) => format!("{PARTIAL_OUTPUT_MARKER}\n\n{text}"),
                    None => PARTIAL_OUTPUT_MARKER.to_string(),
                });
            } else if is_empty(&response) {
                response.content = Some(message);
            }
            if steps.task {
                state.task_end = TaskEnd::Grace { truncated };
            } else {
                state.stop = Some(Stop::Reply(response.content.clone().unwrap_or_default()));
            }
        }
        if steps.task {
            match response.stop_reason {
                StopReason::EndTurn | StopReason::StopSequence => {
                    response = response_with_max_token_fragments(&response, &state.fragments);
                }
                StopReason::MaxTokens => {
                    response = response_with_max_token_fragments(&response, &state.fragments);
                }
                StopReason::ContentFiltered => {
                    tracing::warn!("content filtered by provider safety/moderation in task");
                    response.tool_calls.clear();
                    state.task_end = TaskEnd::Filtered;
                }
                StopReason::ToolUse => {}
            }
            let text = response.content.as_deref().unwrap_or_default();
            if !text.trim().is_empty() {
                agent.reporter().report(ProgressEvent::Response {
                    content: text.to_string(),
                    iteration,
                });
            }
        }
        match response.stop_reason {
            StopReason::ContentFiltered if steps.task => {}
            StopReason::MaxTokens => {
                let reply = if steps.task {
                    response.content.unwrap_or_default()
                } else if is_empty(&response) {
                    MAX_TOKENS_EMPTY_EXHAUSTED_MESSAGE.to_string()
                } else {
                    response.content.unwrap_or_default()
                };
                state.stop = Some(Stop::CutOff {
                    reply,
                    reasoning: response.reasoning_content,
                    provider: response.provider_index,
                });
                eyre::bail!("the model's output was cut off at the output limit");
            }
            StopReason::ContentFiltered => {
                tracing::warn!("content filtered by provider safety/moderation after retries");
                response.tool_calls.clear();
                response.content.get_or_insert_with(|| {
                    "[Content was blocked by the model's safety filter. \
                     Please rephrase your request.]"
                        .to_string()
                });
            }
            _ => {}
        }

        let mut events = Vec::with_capacity(response.tool_calls.len() + 4);
        if let Some(reasoning) = response.reasoning_content {
            events.push(StreamEvent::ReasoningDelta(reasoning));
        }
        if let Some(text) = response.content {
            events.push(StreamEvent::TextDelta(text));
        }
        for (index, call) in response.tool_calls.into_iter().enumerate() {
            events.push(StreamEvent::ToolCallDelta {
                index,
                id: Some(call.id),
                name: Some(call.name),
                arguments_delta: call.arguments.to_string(),
            });
            if let Some(metadata) = call.metadata {
                events.push(StreamEvent::ToolCallMetadata { index, metadata });
            }
        }
        events.push(StreamEvent::Usage(response.usage));
        events.push(StreamEvent::Done(response.stop_reason));
        Ok(Box::pin(futures::stream::iter(events)))
    }

    fn estimate_tokens(&self, messages: &[Message], tools: &[ToolSpec]) -> u32 {
        let provider = self.0.agent.llm_provider();
        provider.estimate_request_tokens(messages, tools)
    }
}

#[async_trait]
impl Hook for ToolSteps<'_> {
    fn runs_tool_batches(&self) -> bool {
        true
    }

    async fn run_tool_batch(
        &self,
        calls: &[ToolCall],
        _cancel: &CancellationToken,
    ) -> Vec<ToolOutput> {
        let batch = ChatResponse {
            content: None,
            reasoning_content: None,
            tool_calls: calls.to_vec(),
            stop_reason: StopReason::ToolUse,
            usage: octos_llm::TokenUsage::default(),
            provider_index: None,
        };
        let mut state = self.state.lock().await;
        let state = &mut *state;
        let not_run = |calls: &[ToolCall]| {
            let output = ToolOutput {
                terminate: true,
                ..ToolOutput::error("Not run: the turn is ending.")
            };
            vec![output; calls.len()]
        };
        // The checks the agent's loop makes before it runs a batch.
        for call in calls {
            let call = self.agent.effective_tool_call(call);
            let budget = state.failures.as_ref();
            if let Some(reason) = budget.and_then(|budget| budget.before_command(&call)) {
                state.stop = Some(Stop::Fail(eyre::eyre!(reason)));
                return not_run(calls);
            }
            if state.terminal_tools.contains(&call.name) {
                tracing::warn!(tool = %call.name, "terminal tool retried in the same turn");
                state.stop = Some(Stop::Reply(terminal_tool_retry_message(&call.name)));
                return not_run(calls);
            }
        }
        // The step appends the assistant message and the results; the kernel
        // owns the session, so they go to a scratch list and only the results
        // are handed back.
        let mut rows = Vec::new();
        let mut outcomes = Vec::new();
        let mut pending = None;
        // The task loop keeps no per-call results, has no terminal-tool
        // rule and no host to ask for approval, and counts usage itself.
        let conversation = !self.task;
        let tracker = self.tracker.filter(|_| conversation);
        let step = self.agent.handle_tool_use(
            &batch,
            &mut rows,
            &mut state.files_modified,
            Some(&mut state.files_to_send),
            &mut state.turn,
            &mut state.retry,
            tracker,
            conversation.then_some(&mut state.tool_results),
            conversation.then_some(&mut outcomes),
            None,
            &mut state.detector,
            state.ledger.as_mut(),
            conversation.then_some(&mut state.terminal_tools),
            conversation.then_some(&mut pending),
        );
        let ran = match step.await {
            Ok(ran) => ran,
            Err(error) => {
                // A task lets its retry rules decide whether to go on.
                let at = state.turn.iteration();
                let retry = self.task
                    && matches!(
                        self.agent.handle_loop_error_with_dispatch(
                            &error,
                            &mut state.retry,
                            at,
                            &mut state.prompt,
                        ),
                        LoopErrorAction::Retry
                    );
                if retry {
                    let output = ToolOutput::error(format!("The tool step failed: {error:#}"));
                    return vec![output; calls.len()];
                }
                state.stop = Some(Stop::Fail(error));
                return not_run(calls);
            }
        };
        let budget = state.failures.as_mut();
        if let Some(reason) = budget.and_then(|b| b.observe(&ran.tool_calls, &outcomes, &rows)) {
            state.stop = Some(Stop::Fail(eyre::eyre!(reason)));
        }
        // A call waiting for approval suspends the turn: nothing in the batch
        // ran, and the run ends here so the host can ask.
        let suspended = pending.is_some();
        let mut verifier_failed = false;
        if suspended {
            state.pending_approval = pending;
        } else if state.stop.is_none() {
            let at = state.turn.iteration();
            let check = self.agent.maybe_run_verifier_after_tool_batch(
                &mut state.notes,
                state.ledger.as_mut(),
                at,
                &mut state.turn,
                tracker,
            );
            if let Err(error) = check.await {
                // The agent loop lets its retry rules decide about a failed
                // verifier call; so does this. Either way the batch gets no
                // acknowledgement.
                verifier_failed = true;
                let action = self.agent.handle_loop_error_with_dispatch(
                    &error,
                    &mut state.retry,
                    at,
                    &mut state.prompt,
                );
                if matches!(action, LoopErrorAction::Bail) {
                    state.stop = Some(Stop::Fail(error));
                }
            }
        }
        // A batch that started background work ends the turn with an
        // acknowledgement, unless a call in it failed or the verifier objects.
        let tools = &self.agent.tools;
        let started_background = calls
            .iter()
            .any(|call| tools.is_spawn_only(&self.agent.effective_tool_call(call).name));
        let mut acknowledged = false;
        if started_background
            && conversation
            && !suspended
            && !verifier_failed
            && state.stop.is_none()
            && !any_tool_invocation_errored(&rows, &ran, &outcomes)
        {
            let gated = state
                .ledger
                .as_ref()
                .is_some_and(TurnLedger::ready_gate_active);
            let at = state.turn.iteration();
            let allowed = match gated {
                false => Ok(true),
                true => {
                    let verdict = self.agent.verifier_allows_termination(
                        &mut state.notes,
                        state.ledger.as_mut(),
                        "Background work started.",
                        at,
                        &mut state.turn,
                        self.tracker,
                    );
                    verdict.await
                }
            };
            match allowed {
                Ok(true) => {
                    let ran = self.agent.effective_tool_response(&ran);
                    let background = ran
                        .tool_calls
                        .iter()
                        .filter(|c| tools.is_spawn_only(&c.name));
                    let supervisor = tools.supervisor();
                    let mut names = Vec::new();
                    for call in background {
                        supervisor.mark_synth_ack_emitted(&call.id);
                        names.push(call.name.as_str());
                    }
                    state.stop = Some(Stop::Reply(spawn_only_ack(&names)));
                    state.spawn_ack = true;
                    acknowledged = true;
                }
                Ok(false) => {}
                Err(error) => state.stop = Some(Stop::Fail(error)),
            }
        }
        let ending = suspended || acknowledged;
        let output = |call: &ToolCall| {
            let id = sanitize_tool_call_id(&call.id);
            let row = rows.iter().find(|row| {
                row.role == MessageRole::Tool && row.tool_call_id.as_deref() == Some(&id)
            });
            match row {
                Some(row) => ToolOutput {
                    content: row.content.clone(),
                    media: row.media.clone(),
                    is_error: outcomes.iter().any(|(done, ok)| *done == id && !ok),
                    terminate: ending,
                },
                None => ToolOutput {
                    terminate: ending,
                    ..ToolOutput::error(format!(
                        "Tool {} was not run: it repeats an identical call in this batch.",
                        call.name
                    ))
                },
            }
        };
        calls.iter().map(output).collect()
    }

    async fn after_turn(&self, turn: &Turn<'_>) -> TurnDecision {
        let mut state = self.state.lock().await;
        let state = &mut *state;
        // A batch can hold calls the kernel answered itself, whose results do
        // not ask to stop; the turn still ends when the step said so.
        let last_call = state.task_end != TaskEnd::Answer;
        if state.stop.is_some() || state.pending_approval.is_some() || last_call {
            return TurnDecision::End;
        }
        let asked_for_tools = turn
            .assistant
            .tool_calls
            .as_ref()
            .is_some_and(|c| !c.is_empty());
        // New user input comes first: the kernel takes it and runs on.
        if asked_for_tools || self.agent.steer_input_pending() {
            return TurnDecision::Natural;
        }
        // The model gave its answer; the verifier may send it back to work.
        let at = state.turn.iteration();
        let verdict = self.agent.verifier_allows_termination(
            &mut state.notes,
            state.ledger.as_mut(),
            &turn.assistant.content,
            at,
            &mut state.turn,
            self.tracker.filter(|_| !self.task),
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

    /// User input that arrived while the turn was running.
    async fn steering(&self) -> Vec<Message> {
        let Some(buffer) = self.agent.steer_buffer.as_ref() else {
            return Vec::new();
        };
        let drained = buffer.drain();
        if drained.is_empty() {
            return Vec::new();
        }
        tracing::info!(count = drained.len(), "taking mid-turn user input");
        let messages = drained.iter().cloned().map(Message::user).collect();
        if let Some(callback) = self.agent.steer_drained_callback.as_ref() {
            callback(drained).await;
        }
        messages
    }

    /// Streamed text is reported by the model step and tool progress by the
    /// executor; only the start of a turn is reported here.
    fn on_event(&self, event: &Event) {
        if matches!(event, Event::TurnStart) {
            let iteration = self.iteration.fetch_add(1, Ordering::Relaxed) + 1;
            self.agent
                .reporter()
                .report(ProgressEvent::Thinking { iteration });
        }
    }
}

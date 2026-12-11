//! Runs a conversation turn on the `octos-kernel` loop, behind
//! [`KERNEL_LOOP_ENV`].
//!
//! The kernel owns the loop: it streams the model, runs the tool batch and
//! compacts the request when it would not fit. A tool call still goes through
//! this agent's existing executor, so approval, sandboxing, hooks and progress
//! reporting behave as they do under the agent's own loop.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use eyre::Result;
use octos_core::{Message, MessageRole, Task, ToolCall};
use octos_kernel::{
    CancellationToken, Hook, Model, ModelStream, StreamEvent, Tool, ToolOutput, Turn, TurnDecision,
};
use octos_llm::{ChatConfig, ChatResponse, StopReason, ToolSpec};

use super::activity::LoopActivityState;
use super::loop_runner::{
    LoopErrorAction, PersistentRetryStateGuard, TaskPromptHistory, any_tool_invocation_errored,
    terminal_tool_retry_message,
};
use super::message_repair::sanitize_tool_call_id;
use super::tool_failures::ToolFailures;
use super::turn_state::LoopTurnState;
use super::verifier::TurnLedger;
use super::{Agent, TokenTracker};
use crate::loop_detect::LoopDetector;
use crate::progress::ProgressEvent;

mod background;
mod conversation;
mod cut_off;
mod host;
mod model_errors;
mod task;
mod turn_budget;
mod verifier;

/// Set to `1` to run conversation turns on the `octos-kernel` loop instead of
/// this agent's own loop. Off by default.
const KERNEL_LOOP_ENV: &str = "OCTOS_KERNEL_LOOP";

/// Pieces to leave out of a kernel run, comma separated, for seeing what each
/// one costs or contributes: `verifier`, `background-ack`, `steer`,
/// `progress`, `budget`, `cut-off`, `retries`. Unset, every piece is on.
/// Left out means gone, with what follows from that: without `budget` a run
/// has no iteration cap, and without `cut-off` a task takes a reply cut off at
/// the output limit as its answer, unmarked.
const WITHOUT_ENV: &str = "OCTOS_KERNEL_WITHOUT";
const PIECES: [&str; 7] = [
    "verifier",
    "background-ack",
    "steer",
    "progress",
    "budget",
    "cut-off",
    "retries",
];

fn without() -> Vec<String> {
    let listed = std::env::var(WITHOUT_ENV).unwrap_or_default();
    let names = listed
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty());
    let (known, unknown): (Vec<_>, Vec<_>) = names.partition(|name| PIECES.contains(name));
    if !unknown.is_empty() {
        tracing::warn!(?unknown, known = ?PIECES, "{WITHOUT_ENV} names pieces that do not exist");
    }
    if !known.is_empty() {
        tracing::warn!(without = ?known, "kernel run with pieces left out");
    }
    known.into_iter().map(String::from).collect()
}

pub(super) fn enabled() -> bool {
    std::env::var_os(KERNEL_LOOP_ENV).is_some_and(|value| value == "1")
}

impl Agent {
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
            without: without(),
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
                batch: None,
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
        // The tool executor first: when it ends the turn, that stands. Each
        // of the others adds one behaviour and can be left out on its own.
        let hooks: [(&str, Arc<dyn Hook + '_>); 5] = [
            ("verifier", Arc::new(verifier::BatchVerifier(steps.clone()))),
            (
                "background-ack",
                Arc::new(background::BackgroundAck(steps.clone())),
            ),
            (
                "verifier",
                Arc::new(verifier::AnswerVerifier(steps.clone())),
            ),
            ("steer", Arc::new(host::SteerInput(self))),
            ("progress", Arc::new(host::ThinkingProgress::new(self))),
        ];
        kernel.hooks.push(steps.clone());
        let attached = hooks.into_iter().filter(|(piece, _)| steps.has(piece));
        kernel.hooks.extend(attached.map(|(_, hook)| hook));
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
    /// The batch the executor ran this turn, for the hooks that act on it.
    batch: Option<Batch>,
}

/// A tool batch the executor ran.
struct Batch {
    /// The calls as the kernel handed them over, and as the step ran them.
    calls: Vec<ToolCall>,
    ran: ChatResponse,
    /// Whether a call in it failed.
    errored: bool,
    /// Set when the verifier could not be asked about this batch.
    unverified: bool,
}

impl ToolSteps<'_> {
    /// Whether `piece` is part of this run.
    fn has(&self, piece: &str) -> bool {
        !self.without.iter().any(|left_out| left_out == piece)
    }
}

impl StepState {
    /// Whether the turn ends now whatever the model asked for: a step said
    /// stop, a call waits for approval, or this was the one call past budget.
    fn ending(&self) -> bool {
        self.stop.is_some() || self.pending_approval.is_some() || self.task_end != TaskEnd::Answer
    }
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
    /// The pieces left out of this run; see [`WITHOUT_ENV`].
    without: Vec<String>,
    tracker: Option<&'a TokenTracker>,
    activity: &'a LoopActivityState,
    started: Instant,
    /// Whether the steps are those of the task loop.
    task: bool,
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
        // A batch is for the hooks of the turn that ran it.
        state.batch = None;
        state.prompt.append(&mut state.notes);
        let last_call = steps.check_budget(state)?;
        let tools = if last_call.is_some() { &[] } else { tools };
        let iteration = state.turn.advance_iteration();
        steps.note_progress(state, iteration, messages.len() - 1);
        agent
            .prepare_model_prompt(
                &mut state.prompt,
                &mut state.turn,
                iteration,
                steps.task,
                steps.tracker,
            )
            .await;
        // Whether the call in flight is the second try after an empty reply.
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
            match call.await {
                Ok((mut response, _, cost)) => {
                    second_try = false;
                    Agent::normalize_inline_invokes(&mut response);
                    let cut_off =
                        last_call.is_none() && response.stop_reason == StopReason::MaxTokens;
                    let again = cut_off
                        && steps.ask_again_after_cut_off(state, &mut response, cost, iteration);
                    if !again {
                        break (response, cost);
                    }
                }
                Err(error) => {
                    second_try =
                        steps.recover_from_model_error(state, error, iteration, second_try)?;
                }
            }
        };
        super::llm_call::log_reply(iteration, &response);
        state
            .turn
            .record_llm_usage(&response.usage, steps.tracker, cost);
        state.last_reply = Some((response.usage.clone(), response.provider_index, cost));
        if let Some(fallback) = last_call {
            steps.end_on_last_call(state, &mut response, fallback);
        }
        let mut response = steps.join_cut_off_parts(state, response);
        if steps.task {
            if response.stop_reason == StopReason::ContentFiltered {
                tracing::warn!("content filtered by provider safety/moderation in task");
                response.tool_calls.clear();
                state.task_end = TaskEnd::Filtered;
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
            StopReason::MaxTokens if steps.has("cut-off") => {
                return Err(steps.fail_cut_off(state, response));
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
        state.pending_approval = pending;
        state.batch = Some(Batch {
            errored: any_tool_invocation_errored(&rows, &ran, &outcomes),
            calls: calls.to_vec(),
            ran,
            unverified: false,
        });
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
                    terminate: false,
                },
                None => ToolOutput::error(format!(
                    "Tool {} was not run: it repeats an identical call in this batch.",
                    call.name
                )),
            }
        };
        calls.iter().map(output).collect()
    }

    /// A batch can hold calls the kernel answered itself, whose results do
    /// not ask to stop; the turn still ends when the step said so.
    async fn after_turn(&self, _turn: &Turn<'_>) -> TurnDecision {
        match self.state.lock().await.ending() {
            true => TurnDecision::End,
            false => TurnDecision::Natural,
        }
    }
}

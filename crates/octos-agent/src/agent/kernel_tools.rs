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
use octos_core::{Message, MessageRole, ToolCall};
use octos_kernel::{
    CancellationToken, Event, Hook, Model, ModelStream, RunEnd, StreamEvent, Tool, ToolOutput,
    Turn, TurnDecision,
};
use octos_llm::{ChatConfig, ChatResponse, StopReason, ToolSpec};

use super::loop_runner::{LoopErrorAction, terminal_tool_retry_message};
use super::loop_state::LoopRetryState;
use super::message_repair::sanitize_tool_call_id;
use super::tool_failures::ToolFailures;
use super::turn_state::LoopTurnState;
use super::verifier::TurnLedger;
use super::{Agent, AssistantSegmentProvenance, ConversationResponse, TokenTracker};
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
    ) -> Result<ConversationResponse> {
        let provider = self.llm_provider();
        let steps = Arc::new(ToolSteps {
            agent: self,
            tracker,
            iteration: AtomicU32::new(0),
            state: tokio::sync::Mutex::new(StepState {
                turn: LoopTurnState::new_with_budget(Instant::now(), &self.config),
                retry: LoopRetryState::new(),
                detector: LoopDetector::new(12),
                ledger: self.new_turn_ledger(),
                terminal_tools: HashSet::new(),
                files_modified: Vec::new(),
                files_to_send: Vec::new(),
                tool_results: Vec::new(),
                pending_approval: None,
                failures: self.interactive_failure_budget.then(|| {
                    ToolFailures::new(
                        LoopRetryState::new().limits.tool_execution,
                        self.config.default_interactive_tool_timeout_secs,
                    )
                }),
                stop: None,
            }),
        });
        let mut kernel = octos_kernel::Agent::new(Arc::new(AgentModel(steps.clone())));
        kernel.chat = self.chat_config();
        // Compact at the threshold the agent's own loop uses for this window
        // (70% of it, capped); the kernel keeps `reserve_tokens` below its budget.
        let window = provider.context_window();
        let threshold = crate::compaction::compact_threshold_tokens(window);
        let threshold = u32::try_from(threshold).unwrap_or(u32::MAX);
        let budget = threshold.saturating_add(kernel.compaction.reserve_tokens);
        kernel.compaction.context_tokens = budget.min(window);
        for spec in self.tools.specs() {
            kernel.tools.push(Arc::new(AgentTool(spec)));
        }
        kernel.hooks.push(steps.clone());
        tracing::info!(model = %provider.model_id(), "running the turn on octos-kernel");

        let out = kernel
            .run(&mut messages, Vec::new(), &self.turn_cancel)
            .await;
        drop(kernel);
        let Some(steps) = Arc::into_inner(steps) else {
            eyre::bail!("the kernel run still holds the turn's tool state");
        };
        let done = steps.state.into_inner();
        let usage = done.turn.total_usage().clone();
        if let Some(error) = out.error {
            return Err(error);
        }
        let stopped_with = match done.stop {
            Some(Stop::Fail(error)) => return Err(error),
            Some(Stop::Reply(reply)) => Some(reply),
            None => None,
        };

        let content = stopped_with.unwrap_or_else(|| {
            let last = out
                .messages
                .iter()
                .rev()
                .find(|message| message.role == MessageRole::Assistant);
            last.map(|message| message.content.clone())
                .unwrap_or_default()
        });
        // The response lists this turn's rows, starting with the user message.
        let mut rows = vec![user];
        rows.extend(out.messages);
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
        Ok(ConversationResponse {
            content,
            reasoning_content: None,
            provider_metadata: None,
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
            synthesized_from_spawn_only: false,
            pending_approval: done.pending_approval,
        })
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

/// What the agent's own loop keeps for the tool steps of one turn.
struct StepState {
    turn: LoopTurnState,
    retry: LoopRetryState,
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
}

/// Why the turn ends before the model stops asking for tools.
enum Stop {
    Fail(eyre::Report),
    /// End the turn with this reply.
    Reply(String),
}

/// Runs every tool batch through the agent loop's own tool step, so approval
/// rules, duplicate-call removal, the per-batch call cap, repeat detection
/// and usage accounting are the ones the agent's loop applies.
struct ToolSteps<'a> {
    agent: &'a Agent,
    tracker: Option<&'a TokenTracker>,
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
        let iteration = steps.iteration.load(Ordering::Relaxed);
        let mut state = steps.state.lock().await;
        let state = &mut *state;
        let mut request = std::borrow::Cow::Borrowed(messages);
        let (response, cost) = loop {
            // A compaction summary is not part of the reply, so it goes to the
            // provider directly instead of through the step that streams to
            // the user.
            if octos_kernel::Compaction::is_summary_request(messages) {
                let response = agent.llm_provider().chat(messages, tools, config).await?;
                let usage = &response.usage;
                let cost = agent.response_usage_cost(
                    usage.input_tokens,
                    usage.output_tokens,
                    usage.cache_read_tokens,
                    usage.cache_write_tokens,
                    response.provider_index,
                );
                break (response, cost);
            }
            let spent = state.turn.total_usage().clone();
            let call = agent.call_llm_with_hooks(
                &request,
                tools,
                config,
                iteration,
                &spent,
                &mut state.turn,
                steps.tracker,
            );
            match call.await {
                Ok((response, _, cost)) => break (response, cost),
                Err(error) => {
                    let request = request.to_mut();
                    let action = agent.handle_loop_error_with_dispatch(
                        &error,
                        &mut state.retry,
                        iteration,
                        request,
                    );
                    if matches!(action, LoopErrorAction::Bail) {
                        return Err(error);
                    }
                }
            }
        };
        let usage = octos_core::TokenUsage {
            input_tokens: response.usage.input_tokens,
            output_tokens: response.usage.output_tokens,
            reasoning_tokens: response.usage.reasoning_tokens,
            cache_read_tokens: response.usage.cache_read_tokens,
            cache_write_tokens: response.usage.cache_write_tokens,
        };
        state.turn.record_usage(&usage, steps.tracker, cost);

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
        let step = self.agent.handle_tool_use(
            &batch,
            &mut rows,
            &mut state.files_modified,
            Some(&mut state.files_to_send),
            &mut state.turn,
            &mut state.retry,
            self.tracker,
            Some(&mut state.tool_results),
            Some(&mut outcomes),
            None,
            &mut state.detector,
            state.ledger.as_mut(),
            Some(&mut state.terminal_tools),
            Some(&mut pending),
        );
        let ran = match step.await {
            Ok(ran) => ran,
            Err(error) => {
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
        if suspended {
            state.pending_approval = pending;
        }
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
                    terminate: suspended,
                },
                None => ToolOutput {
                    terminate: suspended,
                    ..ToolOutput::error(format!(
                        "Tool {} was not run: it repeats an identical call in this batch.",
                        call.name
                    ))
                },
            }
        };
        calls.iter().map(output).collect()
    }

    async fn after_turn(&self, _turn: &Turn<'_>) -> TurnDecision {
        let state = self.state.lock().await;
        // A batch can hold calls the kernel answered itself, whose results do
        // not ask to stop; the turn still ends when the step said so.
        if state.stop.is_some() || state.pending_approval.is_some() {
            return TurnDecision::End;
        }
        TurnDecision::Natural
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

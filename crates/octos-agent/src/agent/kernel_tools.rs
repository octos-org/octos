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
use octos_kernel::{CancellationToken, Event, Hook, RunEnd, Tool, ToolOutput, Turn, TurnDecision};
use octos_llm::{ChatResponse, StopReason, ToolSpec};

use super::loop_runner::terminal_tool_retry_message;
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
        let mut kernel =
            octos_kernel::Agent::new(Arc::new(octos_kernel::LlmModel(provider.clone())));
        kernel.chat = self.chat_config();
        kernel.compaction.context_tokens = kernel
            .compaction
            .context_tokens
            .min(provider.context_window());
        for spec in self.tools.specs() {
            kernel.tools.push(Arc::new(AgentTool(spec)));
        }
        let steps = Arc::new(ToolSteps {
            agent: self,
            tracker,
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
                model_usage: octos_core::TokenUsage::default(),
            }),
        });
        kernel.hooks.push(steps.clone());
        kernel.hooks.push(Arc::new(StreamProgress {
            agent: self,
            iteration: AtomicU32::new(0),
        }));
        tracing::info!(model = %provider.model_id(), "running the turn on octos-kernel");

        let out = kernel
            .run(&mut messages, Vec::new(), &self.turn_cancel)
            .await;
        drop(kernel);
        let Some(steps) = Arc::into_inner(steps) else {
            eyre::bail!("the kernel run still holds the turn's tool state");
        };
        let mut done = steps.state.into_inner();
        // A model call that failed or was cancelled never reached `after_turn`;
        // what it spent is the part of the run's usage not recorded yet.
        let recorded = &done.model_usage;
        let unrecorded = octos_core::TokenUsage {
            input_tokens: out.usage.input_tokens.saturating_sub(recorded.input_tokens),
            output_tokens: out
                .usage
                .output_tokens
                .saturating_sub(recorded.output_tokens),
            reasoning_tokens: out
                .usage
                .reasoning_tokens
                .saturating_sub(recorded.reasoning_tokens),
            cache_read_tokens: out
                .usage
                .cache_read_tokens
                .saturating_sub(recorded.cache_read_tokens),
            cache_write_tokens: out
                .usage
                .cache_write_tokens
                .saturating_sub(recorded.cache_write_tokens),
        };
        let cost = self.usage_cost(&unrecorded);
        done.turn.record_usage(&unrecorded, tracker, cost);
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
    /// Model usage recorded so far, tool usage excluded.
    model_usage: octos_core::TokenUsage,
}

/// Why the turn ends before the model stops asking for tools.
enum Stop {
    Fail(eyre::Report),
    /// End the turn with this reply.
    Reply(String),
}

impl Agent {
    fn usage_cost(&self, usage: &octos_core::TokenUsage) -> Option<f64> {
        self.response_usage_cost(
            usage.input_tokens,
            usage.output_tokens,
            usage.cache_read_tokens,
            usage.cache_write_tokens,
            None,
        )
    }
}

/// Runs every tool batch through the agent loop's own tool step, so approval
/// rules, duplicate-call removal, the per-batch call cap, repeat detection
/// and usage accounting are the ones the agent's loop applies.
struct ToolSteps<'a> {
    agent: &'a Agent,
    tracker: Option<&'a TokenTracker>,
    state: tokio::sync::Mutex<StepState>,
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

    async fn after_turn(&self, turn: &Turn<'_>) -> TurnDecision {
        let usage = octos_core::TokenUsage {
            input_tokens: turn.usage.input_tokens,
            output_tokens: turn.usage.output_tokens,
            reasoning_tokens: turn.usage.reasoning_tokens,
            cache_read_tokens: turn.usage.cache_read_tokens,
            cache_write_tokens: turn.usage.cache_write_tokens,
        };
        let cost = self.agent.usage_cost(&usage);
        let mut state = self.state.lock().await;
        state.turn.record_usage(&usage, self.tracker, cost);
        state.model_usage.input_tokens += usage.input_tokens;
        state.model_usage.output_tokens += usage.output_tokens;
        state.model_usage.reasoning_tokens += usage.reasoning_tokens;
        state.model_usage.cache_read_tokens += usage.cache_read_tokens;
        state.model_usage.cache_write_tokens += usage.cache_write_tokens;
        // A batch can hold calls the kernel answered itself, whose results do
        // not ask to stop; the turn still ends when the step said so.
        if state.stop.is_some() || state.pending_approval.is_some() {
            return TurnDecision::End;
        }
        TurnDecision::Natural
    }
}

/// Forwards the kernel's streamed text to the agent's progress reporter. Tool
/// start and completion are already reported by the executor.
struct StreamProgress<'a> {
    agent: &'a Agent,
    /// The kernel turn being streamed, numbered from 1.
    iteration: AtomicU32,
}

impl Hook for StreamProgress<'_> {
    fn on_event(&self, event: &Event) {
        let iteration = self.iteration.load(Ordering::Relaxed);
        let event = match event {
            Event::TurnStart => ProgressEvent::Thinking {
                iteration: self.iteration.fetch_add(1, Ordering::Relaxed) + 1,
            },
            Event::TextDelta(text) => ProgressEvent::StreamChunk {
                text: text.clone(),
                iteration,
            },
            Event::ReasoningDelta(text) => ProgressEvent::ReasoningChunk {
                text: text.clone(),
                iteration,
            },
            _ => return,
        };
        self.agent.reporter().report(event);
    }
}

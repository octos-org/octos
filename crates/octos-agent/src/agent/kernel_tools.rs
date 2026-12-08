//! Runs a conversation turn on the `octos-kernel` loop, behind
//! [`KERNEL_LOOP_ENV`].
//!
//! The kernel owns the loop: it streams the model, runs the tool batch and
//! compacts the request when it would not fit. A tool call still goes through
//! this agent's existing executor, so approval, sandboxing, hooks and progress
//! reporting behave as they do under the agent's own loop.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use async_trait::async_trait;
use eyre::Result;
use octos_core::{Message, MessageRole, ToolCall};
use octos_kernel::{CancellationToken, Event, Hook, RunEnd, Tool, ToolOutput};
use octos_llm::{ChatResponse, StopReason, ToolSpec};

use super::{Agent, AssistantSegmentProvenance, ConversationResponse, TokenTracker};
use crate::progress::ProgressEvent;
use crate::tools::ConcurrencyClass;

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
            let sequential =
                self.tools.concurrency_class(&spec.name) == ConcurrencyClass::Exclusive;
            kernel.tools.push(Arc::new(AgentTool {
                agent: self,
                spec,
                sequential,
            }));
        }
        kernel.hooks.push(Arc::new(StreamProgress {
            agent: self,
            iteration: AtomicU32::new(0),
        }));
        tracing::info!(model = %provider.model_id(), "running the turn on octos-kernel");

        let out = kernel
            .run(&mut messages, Vec::new(), &self.turn_cancel)
            .await;
        if let Some(tracker) = tracker {
            use Ordering::Relaxed;
            tracker.input_tokens.store(out.usage.input_tokens, Relaxed);
            tracker
                .output_tokens
                .store(out.usage.output_tokens, Relaxed);
            tracker
                .reasoning_tokens
                .store(out.usage.reasoning_tokens, Relaxed);
            tracker
                .cache_read_tokens
                .store(out.usage.cache_read_tokens, Relaxed);
            tracker
                .cache_write_tokens
                .store(out.usage.cache_write_tokens, Relaxed);
        }
        if let Some(error) = out.error {
            return Err(error);
        }

        let content = out
            .messages
            .iter()
            .rev()
            .find(|message| message.role == MessageRole::Assistant)
            .map(|message| message.content.clone())
            .unwrap_or_default();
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
                input_tokens: out.usage.input_tokens,
                output_tokens: out.usage.output_tokens,
                reasoning_tokens: out.usage.reasoning_tokens,
                cache_read_tokens: out.usage.cache_read_tokens,
                cache_write_tokens: out.usage.cache_write_tokens,
            },
            estimated_spend_usd: None,
            files_modified: Vec::new(),
            files_to_send: Vec::new(),
            streamed: out.end != RunEnd::Cancelled,
            messages: rows,
            assistant_segments,
            tool_results: Vec::new(),
            synthesized_from_spawn_only: false,
            pending_approval: None,
        })
    }
}

struct AgentTool<'a> {
    agent: &'a Agent,
    spec: ToolSpec,
    sequential: bool,
}

#[async_trait]
impl Tool for AgentTool<'_> {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    fn sequential(&self) -> bool {
        self.sequential
    }

    async fn execute(&self, call: &ToolCall, _cancel: &CancellationToken) -> ToolOutput {
        // The executor takes a model response; hand it this one call.
        let batch = ChatResponse {
            content: None,
            reasoning_content: None,
            tool_calls: vec![call.clone()],
            stop_reason: StopReason::ToolUse,
            usage: octos_llm::TokenUsage::default(),
            provider_index: None,
        };
        match self.agent.execute_tools_with_progress(&batch, false).await {
            Ok((messages, _, _, _, _, outcomes, _)) => match messages.into_iter().next() {
                Some(message) => ToolOutput {
                    content: message.content,
                    media: message.media,
                    is_error: outcomes.first().is_some_and(|(_, success)| !success),
                    terminate: false,
                },
                None => ToolOutput::error(format!("Tool {} returned no result", call.name)),
            },
            Err(error) => ToolOutput::error(format!("{error:#}")),
        }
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

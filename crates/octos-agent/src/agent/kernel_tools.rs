//! Runs a conversation turn on the `octos-kernel` loop, behind
//! [`KERNEL_LOOP_ENV`].
//!
//! The kernel owns the loop: it streams the model, runs the tool batch and
//! compacts the request when it would not fit. A tool call still goes through
//! this agent's existing executor, so approval, sandboxing, hooks and progress
//! reporting behave as they do under the agent's own loop.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use eyre::Result;
use octos_core::{Message, MessageRole, ToolCall};
use octos_kernel::{CancellationToken, Event, Hook, RunEnd, Tool, ToolOutput};
use octos_llm::{ChatResponse, StopReason, ToolSpec};

use super::{Agent, AssistantSegmentProvenance, ConversationResponse, TokenTracker};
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
        let batches = Arc::new(Batches {
            agent: self,
            done: Mutex::default(),
        });
        kernel.hooks.push(batches.clone());
        kernel.hooks.push(Arc::new(StreamProgress {
            agent: self,
            iteration: AtomicU32::new(0),
        }));
        tracing::info!(model = %provider.model_id(), "running the turn on octos-kernel");

        let out = kernel
            .run(&mut messages, Vec::new(), &self.turn_cancel)
            .await;
        let done = std::mem::take(&mut *batches.done.lock().unwrap_or_else(|e| e.into_inner()));
        let mut usage = out.usage.clone();
        usage.input_tokens += done.tokens.input_tokens;
        usage.output_tokens += done.tokens.output_tokens;
        usage.cache_read_tokens += done.tokens.cache_read_tokens;
        usage.cache_write_tokens += done.tokens.cache_write_tokens;
        if let Some(tracker) = tracker {
            use Ordering::Relaxed;
            tracker.input_tokens.store(usage.input_tokens, Relaxed);
            tracker.output_tokens.store(usage.output_tokens, Relaxed);
            tracker
                .reasoning_tokens
                .store(usage.reasoning_tokens, Relaxed);
            tracker
                .cache_read_tokens
                .store(usage.cache_read_tokens, Relaxed);
            tracker
                .cache_write_tokens
                .store(usage.cache_write_tokens, Relaxed);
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
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
                reasoning_tokens: usage.reasoning_tokens,
                cache_read_tokens: usage.cache_read_tokens,
                cache_write_tokens: usage.cache_write_tokens,
            },
            estimated_spend_usd: None,
            files_modified: done.files_modified,
            files_to_send: done.files_to_send,
            streamed: out.end != RunEnd::Cancelled,
            messages: rows,
            assistant_segments,
            tool_results: done.tool_results,
            synthesized_from_spawn_only: false,
            pending_approval: None,
        })
    }
}

/// A tool as the kernel sees it: its declaration. Calls reach the agent's
/// executor as whole batches through [`Batches`], never one by one.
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

/// What the tool batches of one turn produced besides their results.
#[derive(Default)]
struct BatchesDone {
    files_modified: Vec<std::path::PathBuf>,
    files_to_send: Vec<std::path::PathBuf>,
    tool_results: Vec<(String, serde_json::Value)>,
    tokens: octos_llm::TokenUsage,
}

/// Runs every tool batch on the agent's executor, which admits, times out and
/// snapshots a batch as a whole.
struct Batches<'a> {
    agent: &'a Agent,
    done: Mutex<BatchesDone>,
}

#[async_trait]
impl Hook for Batches<'_> {
    async fn run_tool_batch(
        &self,
        calls: &[ToolCall],
        _cancel: &CancellationToken,
    ) -> Option<Vec<ToolOutput>> {
        let batch = ChatResponse {
            content: None,
            reasoning_content: None,
            tool_calls: calls.to_vec(),
            stop_reason: StopReason::ToolUse,
            usage: octos_llm::TokenUsage::default(),
            provider_index: None,
        };
        let ran = self.agent.execute_tools_with_progress(&batch, false).await;
        let (messages, files_modified, files_to_send, tokens, tool_results, outcomes, _) = match ran
        {
            Ok(ran) => ran,
            Err(error) => {
                let failed = ToolOutput::error(format!("{error:#}"));
                return Some(vec![failed; calls.len()]);
            }
        };
        let mut done = self.done.lock().unwrap_or_else(|e| e.into_inner());
        done.files_modified.extend(files_modified);
        done.files_to_send.extend(files_to_send);
        done.tool_results.extend(tool_results);
        done.tokens.input_tokens += tokens.input_tokens;
        done.tokens.output_tokens += tokens.output_tokens;
        done.tokens.cache_read_tokens += tokens.cache_read_tokens;
        done.tokens.cache_write_tokens += tokens.cache_write_tokens;
        let output = |call: &ToolCall| {
            let id = Some(call.id.as_str());
            match messages.iter().find(|m| m.tool_call_id.as_deref() == id) {
                Some(message) => ToolOutput {
                    content: message.content.clone(),
                    media: message.media.clone(),
                    is_error: outcomes.iter().any(|(id, ok)| *id == call.id && !ok),
                    terminate: false,
                },
                None => ToolOutput::error(format!("Tool {} returned no result", call.name)),
            }
        };
        Some(calls.iter().map(output).collect())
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

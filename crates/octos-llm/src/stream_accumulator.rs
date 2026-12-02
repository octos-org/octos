//! Accumulates streaming events into a complete `ChatResponse`.
//!
//! Providers can use this to avoid duplicating response-building logic
//! when converting a stream of `StreamEvent`s into a final `ChatResponse`.

use octos_core::ToolCall;

use crate::types::{ChatResponse, StopReason, StreamEvent, TokenUsage};

/// Accumulates `StreamEvent`s into a final `ChatResponse`.
#[derive(Debug, Default)]
pub struct StreamAccumulator {
    text: String,
    reasoning: String,
    tool_calls: Vec<ToolCallBuilder>,
    usage: TokenUsage,
    stop_reason: Option<StopReason>,
}

#[derive(Debug, Default)]
struct ToolCallBuilder {
    id: String,
    name: String,
    arguments: String,
}

impl StreamAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Process a single stream event.
    pub fn process(&mut self, event: &StreamEvent) {
        match event {
            StreamEvent::TextDelta(text) => self.text.push_str(text),
            StreamEvent::ReasoningDelta(text) => self.reasoning.push_str(text),
            StreamEvent::ToolCallDelta {
                index,
                id,
                name,
                arguments_delta,
            } => {
                // Grow the tool_calls vec if needed
                while self.tool_calls.len() <= *index {
                    self.tool_calls.push(ToolCallBuilder::default());
                }
                let tc = &mut self.tool_calls[*index];
                if let Some(id) = id {
                    tc.id.clone_from(id);
                }
                if let Some(name) = name {
                    tc.name.clone_from(name);
                }
                tc.arguments.push_str(arguments_delta);
            }
            // Only the last Usage event is retained (providers emit final totals at stream end).
            StreamEvent::Usage(u) => self.usage = u.clone(),
            StreamEvent::Done(reason) => self.stop_reason = Some(*reason),
            StreamEvent::ProviderIndex(_)
            | StreamEvent::ToolCallMetadata { .. }
            | StreamEvent::Error(_) => {}
        }
    }

    /// Consume the accumulator and produce a `ChatResponse`.
    pub fn finish(self) -> ChatResponse {
        let tool_calls: Vec<ToolCall> = self
            .tool_calls
            .into_iter()
            .map(|tc| {
                let arguments = serde_json::from_str(&tc.arguments)
                    .unwrap_or(serde_json::Value::String(tc.arguments));
                ToolCall {
                    id: tc.id,
                    name: tc.name,
                    arguments,
                    metadata: None,
                }
            })
            .collect();

        let stop_reason = self.stop_reason.unwrap_or(if tool_calls.is_empty() {
            StopReason::EndTurn
        } else {
            StopReason::ToolUse
        });

        ChatResponse {
            content: if self.text.is_empty() {
                None
            } else {
                Some(self.text)
            },
            reasoning_content: if self.reasoning.is_empty() {
                None
            } else {
                Some(self.reasoning)
            },
            tool_calls,
            stop_reason,
            usage: self.usage,
            provider_index: None,
        }
    }
}

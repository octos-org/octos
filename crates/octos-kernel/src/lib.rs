//! Minimal agent loop for octos.
//!
//! One loop: stream an assistant message from the model, run the tool calls it
//! asks for, append the results to one linear session, repeat until the model
//! stops asking. The session is compacted explicitly before a request that
//! would not fit. Everything else (approval, retries, budgets, persistence,
//! transports, product features) lives outside and reaches the loop through
//! [`Tool`], [`Hook`] and [`Extension`].

mod agent;
mod compact;

use std::sync::Arc;

use async_trait::async_trait;
use octos_core::{Message, ToolCall};
use octos_llm::{StopReason, TokenUsage, ToolSpec};

pub use agent::{Agent, RunEnd, RunOutcome};
pub use compact::Compaction;
pub use tokio_util::sync::CancellationToken;

/// What a tool hands back to the model.
#[derive(Debug, Clone, Default)]
pub struct ToolOutput {
    pub content: String,
    /// Media file paths the model should see with the result.
    pub media: Vec<String>,
    pub is_error: bool,
    /// When every call of a batch sets this, the run ends after the batch.
    pub terminate: bool,
}

impl ToolOutput {
    pub fn ok(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            ..Self::default()
        }
    }

    pub fn error(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: true,
            ..Self::default()
        }
    }
}

/// Something the model can call.
#[async_trait]
pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;

    /// A sequential tool makes its whole batch run one call at a time.
    fn sequential(&self) -> bool {
        false
    }

    async fn execute(&self, call: &ToolCall, cancel: &CancellationToken) -> ToolOutput;
}

/// What the loop reports while it runs.
#[derive(Debug, Clone)]
pub enum Event {
    TurnStart,
    TextDelta(String),
    ReasoningDelta(String),
    /// A message was appended to the session.
    Message(Message),
    ToolStart(ToolCall),
    ToolEnd {
        call_id: String,
        output: ToolOutput,
    },
    Compacted {
        tokens_before: u32,
        tokens_after: u32,
    },
    TurnEnd,
}

/// One finished turn: the assistant message and the results of its tool calls.
pub struct Turn<'a> {
    pub assistant: &'a Message,
    pub stop: StopReason,
    pub tool_results: &'a [Message],
    /// Tokens used by this turn's model call, plus the summary call when the
    /// session was compacted before it.
    pub usage: &'a TokenUsage,
    pub session: &'a [Message],
}

/// What a hook wants after a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TurnDecision {
    /// Go on while the model asks for tools, stop when it does not.
    #[default]
    Natural,
    /// End the run now.
    End,
    /// Run one more turn even though the model asked for no tools.
    /// The request then ends on an assistant message, which some providers
    /// reject; a hook that asks for this should also queue a steering message.
    Continue,
}

/// Callbacks around the steps of the loop. Every method has a no-op default.
#[async_trait]
pub trait Hook: Send + Sync {
    /// Rewrite the messages sent to the model. The session itself is not changed.
    async fn before_request(&self, messages: Vec<Message>) -> Vec<Message> {
        messages
    }

    /// Return an output to answer the call without running the tool.
    async fn before_tool_call(&self, _call: &ToolCall) -> Option<ToolOutput> {
        None
    }

    async fn after_tool_call(&self, _call: &ToolCall, output: ToolOutput) -> ToolOutput {
        output
    }

    async fn after_turn(&self, _turn: &Turn<'_>) -> TurnDecision {
        TurnDecision::Natural
    }

    /// Messages to inject before the next request of a running run.
    async fn steering(&self) -> Vec<Message> {
        Vec::new()
    }

    /// Messages that start another turn when the run would otherwise end.
    async fn follow_up(&self) -> Vec<Message> {
        Vec::new()
    }

    fn on_event(&self, _event: &Event) {}
}

/// A unit of functionality added to an [`Agent`]: tools, a hook, or both.
pub trait Extension: Send + Sync {
    fn tools(&self) -> Vec<Arc<dyn Tool>> {
        Vec::new()
    }

    fn hook(&self) -> Option<Arc<dyn Hook>> {
        None
    }
}

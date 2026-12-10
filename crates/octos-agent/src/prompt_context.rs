//! Caller-owned prompt context management bridge.
//!
//! `octos-agent` is intentionally lower-level than the AppUI/session runtime:
//! it must not depend on the CLI crate's durable `ContextManager`. This module
//! defines the small object-safe hook the session runtime can implement so the
//! final model prompt can still be prepared by the server-owned context ledger
//! immediately before each LLM call.

use octos_core::Message;

/// Loop phase at which the prompt context bridge is invoked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptContextPhase {
    /// First model call of a user turn.
    TurnStart,
    /// Subsequent model call after tool execution or another loop iteration.
    Iteration,
    /// Retry path after the loop classifier requested context compaction.
    Retry,
}

impl PromptContextPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TurnStart => "turn_start",
            Self::Iteration => "iteration",
            Self::Retry => "retry",
        }
    }
}

/// Metadata describing the model prompt being prepared.
#[derive(Clone, Debug)]
pub struct PromptContextRequest {
    pub phase: PromptContextPhase,
    pub iteration: u32,
    pub provider_name: String,
    pub model_id: String,
    pub context_window: u32,
    /// When set, a summary call made while preparing the prompt gives up as
    /// soon as this is cancelled.
    pub cancel: Option<tokio_util::sync::CancellationToken>,
}

/// Summary returned by a prompt context bridge invocation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PromptContextReport {
    /// Whether the bridge replaced the message vector passed to the model.
    pub prompt_replaced: bool,
    /// Whether a durable/scratch compaction pass was installed.
    pub compaction_performed: bool,
    pub messages_before: usize,
    pub messages_after: usize,
    pub token_estimate: Option<usize>,
    pub generation: Option<u64>,
}

/// Object-safe bridge implemented by session runtimes that own a canonical
/// context ledger. Returning an error does not abort the agent loop; the agent
/// logs it and falls back to its existing prompt vector.
pub trait PromptContextManager: Send + Sync {
    fn prepare_prompt(
        &self,
        request: PromptContextRequest,
        messages: &mut Vec<Message>,
    ) -> Result<PromptContextReport, String>;

    /// Current durable prompt-cache epoch after the most recent projection or
    /// compaction. The agent queries this immediately before provider
    /// dispatch, so an in-turn compaction cannot keep attributing cache usage
    /// to the epoch captured when the per-turn Agent was constructed.
    fn prompt_cache_epoch_id(&self) -> Option<String> {
        None
    }

    /// Report the concrete provider route that actually produced a response.
    /// Wrapper providers may fail over after prompt preparation, so the
    /// durable OUP cache epoch cannot rely only on the wrapper's pre-dispatch
    /// route prediction. Implementations may rotate their epoch here; the
    /// default keeps non-OUP callers unchanged.
    fn observe_effective_provider_route(&self, _provider_name: &str, _model_id: &str) {}

    /// Token usage of model calls made while preparing prompts (compaction
    /// summaries) since the last call, handed out once so the turn counts it.
    fn take_compaction_usage(&self) -> octos_llm::TokenUsage {
        octos_llm::TokenUsage::default()
    }
}

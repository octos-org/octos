//! The loop on an `octos_llm` provider.
//!
//! Everything a caller needs is re-exported by this crate, so one dependency
//! is enough. A program without an async runtime drives a run with a
//! current-thread one:
//!
//! ```no_run
//! use octos_kernel::{Agent, CancellationToken, Event, Hook, LlmModel, Message, OpenAIProvider};
//! use octos_kernel::{Tool, ToolCall, ToolOutput, ToolSpec, async_trait};
//! use std::sync::Arc;
//!
//! struct Clock;
//! #[async_trait]
//! impl Tool for Clock {
//!     fn spec(&self) -> ToolSpec {
//!         let input_schema = serde_json::json!({"type": "object"});
//!         ToolSpec { name: "clock".into(), description: "Unix time".into(), input_schema }
//!     }
//!     async fn execute(&self, _call: &ToolCall, _cancel: &CancellationToken) -> ToolOutput {
//!         let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
//!         ToolOutput::ok(now.map(|t| t.as_secs()).unwrap_or(0).to_string())
//!     }
//! }
//!
//! struct Print;
//! impl Hook for Print {
//!     fn on_event(&self, event: &Event) {
//!         if let Event::TextDelta(text) = event { print!("{text}") }
//!     }
//! }
//!
//! let provider = OpenAIProvider::new("key", "model").with_base_url("https://example.com/v1");
//! let mut agent = Agent::new(Arc::new(LlmModel(Arc::new(provider))));
//! agent.tools.push(Arc::new(Clock));
//! agent.hooks.push(Arc::new(Print));
//! let mut session = vec![Message::system("Answer briefly.")];
//! let cancel = CancellationToken::new();
//! let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
//! let out = runtime.block_on(agent.run(&mut session, vec![Message::user("What time is it?")], &cancel));
//! println!("{:?}: {} in, {} cached, {} out", out.end, out.usage.input_tokens, out.usage.cache_read_tokens, out.usage.output_tokens);
//! ```

use std::sync::Arc;

use async_trait::async_trait;
use octos_core::Message;
use octos_core::chat_config::ChatConfig;
use octos_core::llm_types::ToolSpec;

pub use octos_llm::anthropic::AnthropicProvider;
pub use octos_llm::openai::OpenAIProvider;
pub use octos_llm::{LlmProvider, RetryProvider};

use crate::{Model, ModelStream};

/// Runs the loop on any [`LlmProvider`].
pub struct LlmModel(pub Arc<dyn LlmProvider>);

#[async_trait]
impl Model for LlmModel {
    async fn stream(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        config: &ChatConfig,
    ) -> eyre::Result<ModelStream> {
        self.0.chat_stream(messages, tools, config).await
    }

    fn estimate_tokens(&self, messages: &[Message], tools: &[ToolSpec]) -> u32 {
        self.0.estimate_request_tokens(messages, tools)
    }
}

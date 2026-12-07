//! Billing / spend-limit enforcement wrapper for LLM providers.

use std::sync::Arc;

use async_trait::async_trait;
use eyre::Result;
use octos_core::Message;

use crate::config::ChatConfig;
use crate::provider::LlmProvider;
use crate::types::{ChatResponse, ChatStream, ToolSpec};

type StartUnmetered = Box<dyn FnOnce() -> Result<std::fs::File> + Send>;
type SpendPolicy =
    dyn Fn(Option<(String, String)>, bool) -> Result<Option<StartUnmetered>> + Send + Sync;

/// An LLM provider wrapped with turn/profile spend-limit enforcement.
pub struct MiddlewareStack {
    inner: Arc<dyn LlmProvider>,
    requires_billing: bool,
    spend_policy: Option<Arc<SpendPolicy>>,
}

impl MiddlewareStack {
    /// Create a wrapper around the given provider.
    pub fn new(provider: Arc<dyn LlmProvider>) -> Self {
        Self {
            inner: provider,
            requires_billing: false,
            spend_policy: None,
        }
    }

    /// Require a priced physical send even if another runtime uses this provider.
    pub fn require_turn_billing(mut self) -> Self {
        self.requires_billing = true;
        self
    }

    pub fn with_profile_billing(
        mut self,
        policy: impl Fn(Option<(String, String)>, bool) -> Result<Option<StartUnmetered>>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        self.spend_policy = Some(Arc::new(policy));
        self
    }

    async fn check_billing(&self, messages: &[Message]) -> Result<Option<std::fs::File>> {
        if let Some(policy) = self.spend_policy.clone() {
            let origin = crate::openai::billing_origin();
            let text_only = messages.iter().all(|message| message.media.is_empty());
            if let Some(start) =
                tokio::task::spawn_blocking(move || policy(origin, text_only)).await??
            {
                return start().map(Some);
            }
        }
        if self.requires_billing || self.spend_policy.is_some() {
            eyre::ensure!(
                crate::openai::has_turn_billing(),
                "Spend limit active: this model call has no attributed turn"
            );
            eyre::ensure!(
                self.inner.api_style() == Some(crate::provider::ApiStyle::OpenAiChatCompletions),
                "Spend limit active: this adapter cannot reserve priced requests; configure an OpenAI-compatible route with input and output prices"
            );
        }
        Ok(None)
    }
}

#[async_trait]
impl LlmProvider for MiddlewareStack {
    async fn chat(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        config: &ChatConfig,
    ) -> Result<ChatResponse> {
        let unmetered = self.check_billing(messages).await?;
        let call = self.inner.chat(messages, tools, config);
        let result = if unmetered.is_some() {
            crate::openai::without_turn_billing(call).await
        } else {
            call.await
        };
        drop(unmetered);
        result
    }

    async fn chat_stream(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        config: &ChatConfig,
    ) -> Result<ChatStream> {
        let unmetered = self.check_billing(messages).await?;
        let call = self.inner.chat_stream(messages, tools, config);
        if let Some(activity) = unmetered {
            let stream = crate::openai::without_turn_billing(call).await?;
            use futures::StreamExt;
            return Ok(Box::pin(futures::stream::unfold(
                (stream, activity),
                |(mut stream, activity)| async move {
                    let event = stream.next().await?;
                    Some((event, (stream, activity)))
                },
            )));
        }
        call.await
    }

    async fn ensure_ready(&self) {
        self.inner.ensure_ready().await
    }

    fn max_output_tokens(&self) -> u32 {
        self.inner.max_output_tokens()
    }

    fn estimate_request_tokens(&self, messages: &[Message], tools: &[ToolSpec]) -> u32 {
        self.inner.estimate_request_tokens(messages, tools)
    }

    fn accepts_image_input(&self) -> bool {
        self.inner.accepts_image_input()
    }

    fn model_id(&self) -> &str {
        self.inner.model_id()
    }

    fn provider_name(&self) -> &str {
        self.inner.provider_name()
    }

    fn provider_metadata(&self) -> crate::ProviderMetadata {
        // #2194 R4: transparent wrapper — carry the inner slot's cache lane
        // (and identity) through, or pricing sees the default Residual lane.
        self.inner.provider_metadata()
    }

    fn provider_metadata_for_index(
        &self,
        provider_index: Option<usize>,
    ) -> crate::types::ProviderMetadata {
        self.inner.provider_metadata_for_index(provider_index)
    }

    fn provider_lane_count(&self) -> usize {
        self.inner.provider_lane_count()
    }

    fn api_style(&self) -> Option<crate::provider::ApiStyle> {
        self.inner.api_style()
    }

    fn context_window(&self) -> u32 {
        self.inner.context_window()
    }

    fn supports_semantic_checkpoint_hints(&self) -> bool {
        self.inner.supports_semantic_checkpoint_hints()
    }

    fn report_late_failure(&self) {
        self.inner.report_late_failure();
    }
}

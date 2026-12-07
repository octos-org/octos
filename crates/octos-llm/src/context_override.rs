//! Context window override wrapper for LlmProvider.

use std::sync::Arc;

use async_trait::async_trait;
use eyre::Result;
use octos_core::Message;

use crate::config::ChatConfig;
use crate::provider::LlmProvider;
use crate::types::{ChatResponse, ChatStream, ToolSpec};

/// A thin wrapper that overrides `context_window()` while delegating
/// all other methods to the inner provider. Used when a sub-agent needs
/// a different context budget without changing the underlying model.
pub struct ContextWindowOverride {
    inner: Arc<dyn LlmProvider>,
    window: u32,
}

impl ContextWindowOverride {
    pub fn new(inner: Arc<dyn LlmProvider>, window: u32) -> Self {
        Self { inner, window }
    }
}

#[async_trait]
impl LlmProvider for ContextWindowOverride {
    async fn chat(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        config: &ChatConfig,
    ) -> Result<ChatResponse> {
        self.inner.chat(messages, tools, config).await
    }

    async fn chat_stream(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        config: &ChatConfig,
    ) -> Result<ChatStream> {
        self.inner.chat_stream(messages, tools, config).await
    }

    async fn ensure_ready(&self) {
        self.inner.ensure_ready().await;
    }

    fn probed_model_limits(&self) -> (Option<u32>, Option<u32>) {
        (Some(self.window), self.inner.probed_model_limits().1)
    }

    fn max_output_tokens(&self) -> u32 {
        self.inner.max_output_tokens()
    }

    fn context_window(&self) -> u32 {
        self.window
    }

    fn estimate_request_tokens(
        &self,
        messages: &[Message],
        tools: &[crate::types::ToolSpec],
    ) -> u32 {
        // #2143 part 3: delegate so a concrete provider's request-size override
        // survives this wrapper (mirrors context_window delegation).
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

    fn supports_semantic_checkpoint_hints(&self) -> bool {
        self.inner.supports_semantic_checkpoint_hints()
    }

    fn report_late_failure(&self) {
        self.inner.report_late_failure();
    }
}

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

    fn context_window(&self) -> u32 {
        self.window
    }

    // #2143 part 3: delegate so a concrete provider's request-size override
    // survives this wrapper (mirrors context_window delegation).
    // #2194 R4: transparent wrapper — carry the inner slot's cache lane
    // (and identity) through, or pricing sees the default Residual lane.
    crate::provider::delegate_llm_methods!(self => self.inner;
        max_output_tokens, estimate_request_tokens, accepts_image_input,
        model_id, provider_name, provider_metadata, provider_metadata_for_index,
        provider_lane_count, api_style, supports_semantic_checkpoint_hints,
        hint_context_prefetch, drop_context_anchors, oasp_session,
        report_late_failure
    );
}

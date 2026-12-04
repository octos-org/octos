//! Semaphore-based throttling for LLM providers.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use async_trait::async_trait;
use eyre::Result;
use futures::Stream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use octos_core::Message;

use crate::config::ChatConfig;
use crate::provider::LlmProvider;
use crate::types::{ChatResponse, ChatStream, ProviderMetadata, StreamEvent, ToolSpec};

/// Wraps an [`LlmProvider`] and caps concurrent LLM calls with a shared semaphore.
///
/// The wrapper is deliberately provider-agnostic: it prevents thundering-herd
/// pipeline fan-outs without parsing provider-specific rate-limit responses or
/// competing with adaptive router circuit breakers.
pub struct SemaphoreThrottledProvider {
    inner: Arc<dyn LlmProvider>,
    semaphore: Arc<Semaphore>,
}

impl SemaphoreThrottledProvider {
    pub fn new(inner: Arc<dyn LlmProvider>, semaphore: Arc<Semaphore>) -> Self {
        Self { inner, semaphore }
    }

    pub fn with_limit(inner: Arc<dyn LlmProvider>, max_concurrent_calls: usize) -> Self {
        Self::new(inner, Arc::new(Semaphore::new(max_concurrent_calls.max(1))))
    }

    #[doc(hidden)]
    pub fn available_permits_for_test(&self) -> usize {
        self.semaphore.available_permits()
    }

    async fn acquire(&self) -> Result<OwnedSemaphorePermit> {
        self.semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|error| eyre::eyre!("LLM throttle semaphore closed: {error}"))
    }
}

#[async_trait]
impl LlmProvider for SemaphoreThrottledProvider {
    async fn chat(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        config: &ChatConfig,
    ) -> Result<ChatResponse> {
        let _permit = self.acquire().await?;
        self.inner.chat(messages, tools, config).await
    }

    async fn chat_stream(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        config: &ChatConfig,
    ) -> Result<ChatStream> {
        let permit = self.acquire().await?;
        let stream = self.inner.chat_stream(messages, tools, config).await?;
        Ok(Box::pin(PermitHeldStream {
            inner: stream,
            _permit: permit,
        }))
    }

    async fn ensure_ready(&self) {
        self.inner.ensure_ready().await;
    }

    fn context_window(&self) -> u32 {
        self.inner.context_window()
    }

    fn probed_model_limits(&self) -> (Option<u32>, Option<u32>) {
        self.inner.probed_model_limits()
    }

    fn max_output_tokens(&self) -> u32 {
        self.inner.max_output_tokens()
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

    fn provider_metadata(&self) -> ProviderMetadata {
        self.inner.provider_metadata()
    }

    fn provider_metadata_for_index(&self, provider_index: Option<usize>) -> ProviderMetadata {
        self.inner.provider_metadata_for_index(provider_index)
    }

    fn api_style(&self) -> Option<crate::provider::ApiStyle> {
        self.inner.api_style()
    }

    fn supports_semantic_checkpoint_hints(&self) -> bool {
        self.inner.supports_semantic_checkpoint_hints()
    }

    fn export_metrics(&self) -> Option<serde_json::Value> {
        self.inner.export_metrics()
    }

    fn report_late_failure(&self) {
        self.inner.report_late_failure();
    }

    fn report_stream_metrics(&self, output_tokens: u32, stream_duration_us: u64) {
        self.inner
            .report_stream_metrics(output_tokens, stream_duration_us);
    }
}

struct PermitHeldStream {
    inner: ChatStream,
    _permit: OwnedSemaphorePermit,
}

impl Stream for PermitHeldStream {
    type Item = StreamEvent;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        this.inner.as_mut().poll_next(cx)
    }
}

//! Middleware/interceptor pipeline for LLM requests and responses.
//!
//! Wraps `LlmProvider` with composable layers that can inspect, modify,
//! or short-circuit requests and responses (logging, cost tracking,
//! rate limiting, caching, etc.).

use std::sync::Arc;

use async_trait::async_trait;
use eyre::Result;
use octos_core::Message;

use crate::config::ChatConfig;
use crate::provider::LlmProvider;
use crate::types::{ChatResponse, ChatStream, ToolSpec};

/// A middleware that wraps an LLM provider call.

#[async_trait]
pub trait LlmMiddleware: Send + Sync {
    /// Called before the LLM request. Can modify messages/config or short-circuit.
    /// Return `None` to proceed to the next middleware/provider.
    /// Return `Some(response)` to short-circuit and skip the actual LLM call.
    async fn before(
        &self,
        _messages: &[Message],
        _tools: &[ToolSpec],
        _config: &ChatConfig,
    ) -> Result<Option<ChatResponse>> {
        Ok(None)
    }

    /// Called after a successful LLM response. Can inspect or transform.
    async fn after(&self, _messages: &[Message], response: ChatResponse) -> Result<ChatResponse> {
        Ok(response)
    }

    /// Called when the LLM request fails. Can inspect the error.
    /// Default: propagates the error unchanged.
    fn on_error(&self, _error: &eyre::Report) {}
}

type StartUnmetered = Box<dyn FnOnce() -> Result<std::fs::File> + Send>;
type SpendPolicy =
    dyn Fn(Option<(String, String)>, bool) -> Result<Option<StartUnmetered>> + Send + Sync;

/// An LLM provider wrapped with a middleware stack.
pub struct MiddlewareStack {
    inner: Arc<dyn LlmProvider>,
    layers: Vec<Arc<dyn LlmMiddleware>>,
    requires_billing: bool,
    spend_policy: Option<Arc<SpendPolicy>>,
}

impl MiddlewareStack {
    /// Create a stack wrapping the given provider.
    pub fn new(provider: Arc<dyn LlmProvider>) -> Self {
        Self {
            inner: provider,
            layers: Vec::new(),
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

    async fn check_billing(
        &self,
        messages: &[Message],
        dispatch: bool,
    ) -> Result<Option<std::fs::File>> {
        if let Some(policy) = self.spend_policy.clone() {
            let origin = crate::openai::billing_origin();
            let text_only = messages.iter().all(|message| message.media.is_empty());
            if let Some(start) =
                tokio::task::spawn_blocking(move || policy(origin, text_only)).await??
            {
                return dispatch.then(start).transpose();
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

    /// Add a middleware layer. Layers execute in insertion order.
    pub fn with(mut self, layer: Arc<dyn LlmMiddleware>) -> Self {
        self.layers.push(layer);
        self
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
        if !self.layers.is_empty() {
            self.check_billing(messages, false).await?;
            for layer in &self.layers {
                if let Some(cached) = layer.before(messages, tools, config).await? {
                    return Ok(cached);
                }
            }
        }

        let unmetered = self.check_billing(messages, true).await?;
        let call = self.inner.chat(messages, tools, config);
        let result = if unmetered.is_some() {
            crate::openai::without_turn_billing(call).await
        } else {
            call.await
        };
        drop(unmetered);

        match result {
            Ok(response) => {
                // Run after hooks in order
                let mut response = response;
                for layer in &self.layers {
                    response = layer.after(messages, response).await?;
                }
                Ok(response)
            }
            Err(e) => {
                for layer in &self.layers {
                    layer.on_error(&e);
                }
                Err(e)
            }
        }
    }

    async fn chat_stream(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        config: &ChatConfig,
    ) -> Result<ChatStream> {
        let unmetered = self.check_billing(messages, true).await?;
        if !self.layers.is_empty() {
            tracing::debug!(
                layer_count = self.layers.len(),
                "streaming call bypasses {} middleware layer(s)",
                self.layers.len()
            );
        }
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

/// Middleware that logs request/response metadata via `tracing`.
pub struct LoggingMiddleware;

#[async_trait]
impl LlmMiddleware for LoggingMiddleware {
    async fn before(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        _config: &ChatConfig,
    ) -> Result<Option<ChatResponse>> {
        tracing::debug!(
            message_count = messages.len(),
            tool_count = tools.len(),
            "LLM request"
        );
        Ok(None)
    }

    async fn after(&self, _messages: &[Message], response: ChatResponse) -> Result<ChatResponse> {
        tracing::debug!(
            input_tokens = response.usage.input_tokens,
            output_tokens = response.usage.output_tokens,
            tool_calls = response.tool_calls.len(),
            stop = ?response.stop_reason,
            "LLM response"
        );
        Ok(response)
    }

    fn on_error(&self, error: &eyre::Report) {
        tracing::warn!("LLM error: {error}");
    }
}

/// Middleware that tracks cumulative token usage.
pub struct CostTracker {
    total_input: std::sync::atomic::AtomicU64,
    total_output: std::sync::atomic::AtomicU64,
    request_count: std::sync::atomic::AtomicU64,
}

impl CostTracker {
    pub fn new() -> Self {
        Self {
            total_input: std::sync::atomic::AtomicU64::new(0),
            total_output: std::sync::atomic::AtomicU64::new(0),
            request_count: std::sync::atomic::AtomicU64::new(0),
        }
    }

    pub fn total_input_tokens(&self) -> u64 {
        self.total_input.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn total_output_tokens(&self) -> u64 {
        self.total_output.load(std::sync::atomic::Ordering::Relaxed)
    }
}

impl Default for CostTracker {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl LlmMiddleware for CostTracker {
    async fn after(&self, _messages: &[Message], response: ChatResponse) -> Result<ChatResponse> {
        use std::sync::atomic::Ordering::Relaxed;
        self.total_input
            .fetch_add(u64::from(response.usage.input_tokens), Relaxed);
        self.total_output
            .fetch_add(u64::from(response.usage.output_tokens), Relaxed);
        self.request_count.fetch_add(1, Relaxed);
        Ok(response)
    }
}

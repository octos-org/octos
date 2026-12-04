//! Fallback provider — wraps a primary provider with QoS-ranked fallbacks
//! and cooldown-based failure exclusion.

use std::sync::Arc;

use async_trait::async_trait;
use eyre::Result;
use octos_core::Message;
use tracing::warn;

use crate::config::ChatConfig;
use crate::provider::{
    LANE_FAILED_FAIL_FAST, LANE_FAILED_NOT_FAILOVER_WORTHY, LANES_EXHAUSTED, LaneFailure,
    LlmProvider, attribute_lane_failures,
};
use crate::retry::RetryProvider;
use crate::router::ProviderRouter;
use crate::types::{ChatResponse, ChatStream, ToolSpec};

/// A provider that falls back to compatible alternatives on failure.
/// When a provider fails, it's put in cooldown via the router so future
/// requests avoid it temporarily.
pub struct FallbackProvider {
    primary: Arc<dyn LlmProvider>,
    fallbacks: Vec<Arc<dyn LlmProvider>>,
    /// Optional router reference for recording failures (cooldown).
    router: Option<Arc<ProviderRouter>>,
}

impl FallbackProvider {
    pub fn new(primary: Arc<dyn LlmProvider>, fallbacks: Vec<Arc<dyn LlmProvider>>) -> Self {
        Self {
            primary,
            fallbacks,
            router: None,
        }
    }

    /// Attach a router for cooldown tracking.
    pub fn with_router(mut self, router: Arc<ProviderRouter>) -> Self {
        self.router = Some(router);
        self
    }

    /// Create a FallbackProvider only if there are fallbacks available.
    /// Returns the primary provider directly if no fallbacks.
    pub fn wrap_if_needed(
        primary: Arc<dyn LlmProvider>,
        fallbacks: Vec<Arc<dyn LlmProvider>>,
    ) -> Arc<dyn LlmProvider> {
        if fallbacks.is_empty() {
            primary
        } else {
            Arc::new(Self::new(primary, fallbacks))
        }
    }

    /// Create with router for cooldown tracking.
    pub fn wrap_with_router(
        primary: Arc<dyn LlmProvider>,
        fallbacks: Vec<Arc<dyn LlmProvider>>,
        router: Arc<ProviderRouter>,
    ) -> Arc<dyn LlmProvider> {
        if fallbacks.is_empty() {
            primary
        } else {
            Arc::new(Self::new(primary, fallbacks).with_router(router))
        }
    }

    /// Record a failure for cooldown tracking against the provider's router key.
    fn record_failure(&self, provider: &Arc<dyn LlmProvider>) {
        if let Some(ref router) = self.router {
            router.record_provider_failure(provider);
        }
    }

    /// Slot numbering shared by `chat`, `chat_stream`, and
    /// [`LlmProvider::provider_metadata_for_index`]: slot 0 is the primary,
    /// slot `i + 1` is `fallbacks[i]`. Response indices are FLAT leaf-lane
    /// indices: slot `s` owns `[lane_offset(s), lane_offset(s) + lane_count(s))`,
    /// so a nested composite's own index is carried inside the slot's range.
    fn slot_provider_ref(&self, slot: usize) -> &Arc<dyn LlmProvider> {
        match slot {
            0 => &self.primary,
            index => self.fallbacks.get(index - 1).unwrap_or(&self.primary),
        }
    }

    fn lane_counts(&self) -> Vec<usize> {
        std::iter::once(self.primary.provider_lane_count())
            .chain(self.fallbacks.iter().map(|fb| fb.provider_lane_count()))
            .collect()
    }

    fn lane_offset(&self, slot: usize) -> usize {
        crate::provider::lane_offset_for_slot(&self.lane_counts(), slot)
    }

    /// Flat index of the lane that served a response from slot `slot`,
    /// honoring an index a nested composite already tagged.
    fn flat_index(&self, slot: usize, inner: Option<usize>) -> usize {
        self.lane_offset(slot) + inner.unwrap_or(0)
    }

    /// Prefix the stream with the serving slot's flat lane offset, mirroring
    /// `ProviderChain`, so post-stream cache-usage attribution resolves the
    /// lane that answered — through a nested composite as well.
    fn stream_with_provider_index(&self, slot: usize, stream: ChatStream) -> ChatStream {
        crate::provider::stream_with_lane_offset(self.lane_offset(slot), stream)
    }
}

#[async_trait]
impl LlmProvider for FallbackProvider {
    async fn chat(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        config: &ChatConfig,
    ) -> Result<ChatResponse> {
        match self.primary.chat(messages, tools, config).await {
            Ok(mut resp) => {
                resp.provider_index = Some(self.flat_index(0, resp.provider_index));
                Ok(resp)
            }
            Err(primary_err) => {
                let mut failures = vec![LaneFailure::capture(self.primary.as_ref(), &primary_err)];
                if crate::current_llm_call_policy() == crate::LlmCallPolicy::FailFast {
                    return Err(attribute_lane_failures(
                        primary_err,
                        LANE_FAILED_FAIL_FAST,
                        &failures,
                    ));
                }
                if !RetryProvider::should_failover(&primary_err) {
                    return Err(attribute_lane_failures(
                        primary_err,
                        LANE_FAILED_NOT_FAILOVER_WORTHY,
                        &failures,
                    ));
                }
                self.record_failure(&self.primary);
                warn!(
                    primary = self.primary.model_id(),
                    error = %primary_err,
                    fallback_count = self.fallbacks.len(),
                    "primary provider failed, trying fallbacks"
                );
                for (i, fb) in self.fallbacks.iter().enumerate() {
                    // #2135 round-7 P1: the fallback receives the unchanged
                    // request — resolve its readiness and skip it when the
                    // prompt cannot fit its (possibly just-resolved) window.
                    if !crate::context::route_fits_request(fb, messages, tools).await {
                        warn!(
                            fallback = fb.model_id(),
                            window = fb.context_window(),
                            "skipping fallback: prompt does not fit its context window"
                        );
                        continue;
                    }
                    match fb.chat(messages, tools, config).await {
                        Ok(mut resp) => {
                            warn!(
                                primary = self.primary.model_id(),
                                fallback = fb.model_id(),
                                fallback_idx = i,
                                "fallback provider succeeded"
                            );
                            resp.provider_index = Some(self.flat_index(i + 1, resp.provider_index));
                            return Ok(resp);
                        }
                        Err(e) => {
                            self.record_failure(fb);
                            warn!(
                                fallback = fb.model_id(),
                                error = %e,
                                "fallback provider also failed"
                            );
                            failures.push(LaneFailure::capture(fb.as_ref(), &e));
                        }
                    }
                }
                // The primary's typed error stays the carrier (unchanged
                // classification for outer wrappers); the summary names
                // every lane that failed.
                Err(attribute_lane_failures(
                    primary_err,
                    LANES_EXHAUSTED,
                    &failures,
                ))
            }
        }
    }

    async fn chat_stream(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        config: &ChatConfig,
    ) -> Result<ChatStream> {
        match self.primary.chat_stream(messages, tools, config).await {
            Ok(stream) => Ok(self.stream_with_provider_index(0, stream)),
            Err(primary_err) => {
                let mut failures = vec![LaneFailure::capture(self.primary.as_ref(), &primary_err)];
                if crate::current_llm_call_policy() == crate::LlmCallPolicy::FailFast {
                    return Err(attribute_lane_failures(
                        primary_err,
                        LANE_FAILED_FAIL_FAST,
                        &failures,
                    ));
                }
                if !RetryProvider::should_failover(&primary_err) {
                    return Err(attribute_lane_failures(
                        primary_err,
                        LANE_FAILED_NOT_FAILOVER_WORTHY,
                        &failures,
                    ));
                }
                self.record_failure(&self.primary);
                warn!(
                    primary = self.primary.model_id(),
                    error = %primary_err,
                    "primary stream failed, trying fallbacks"
                );
                for (i, fb) in self.fallbacks.iter().enumerate() {
                    // #2135: fallback still has to fit the complete request.
                    if !crate::context::route_fits_request(fb, messages, tools).await {
                        warn!(
                            fallback = fb.model_id(),
                            window = fb.context_window(),
                            "skipping fallback: prompt does not fit its context window"
                        );
                        continue;
                    }
                    match fb.chat_stream(messages, tools, config).await {
                        Ok(stream) => return Ok(self.stream_with_provider_index(i + 1, stream)),
                        Err(e) => {
                            self.record_failure(fb);
                            warn!(fallback = fb.model_id(), error = %e, "fallback stream also failed");
                            failures.push(LaneFailure::capture(fb.as_ref(), &e));
                        }
                    }
                }
                Err(attribute_lane_failures(
                    primary_err,
                    LANES_EXHAUSTED,
                    &failures,
                ))
            }
        }
    }

    fn accepts_image_input(&self) -> bool {
        self.primary.accepts_image_input()
            && self.fallbacks.iter().all(|fb| fb.accepts_image_input())
    }

    fn model_id(&self) -> &str {
        self.primary.model_id()
    }

    fn provider_name(&self) -> &str {
        self.primary.provider_name()
    }

    /// The composite keeps identifying as its primary (backward compatible);
    /// use [`Self::provider_metadata_for_index`] with the response's
    /// `provider_index` to attribute a fallback-served response.
    fn provider_metadata(&self) -> crate::types::ProviderMetadata {
        self.primary.provider_metadata()
    }

    fn provider_metadata_for_index(
        &self,
        provider_index: Option<usize>,
    ) -> crate::types::ProviderMetadata {
        match provider_index {
            None => self.primary.provider_metadata_for_index(None),
            Some(index) => match crate::provider::slot_for_lane_index(&self.lane_counts(), index) {
                Some((slot, inner)) => self
                    .slot_provider_ref(slot)
                    .provider_metadata_for_index(Some(inner)),
                None => self.primary.provider_metadata(),
            },
        }
    }

    fn provider_lane_count(&self) -> usize {
        self.lane_counts().iter().sum()
    }

    fn api_style(&self) -> Option<crate::provider::ApiStyle> {
        self.primary.api_style()
    }

    fn context_window(&self) -> u32 {
        std::iter::once(self.primary.context_window())
            .chain(self.fallbacks.iter().map(|fb| fb.context_window()))
            .min()
            .unwrap_or_else(|| self.primary.context_window())
    }

    async fn ensure_ready(&self) {
        self.primary.ensure_ready().await;
    }

    fn max_output_tokens(&self) -> u32 {
        std::iter::once(self.primary.max_output_tokens())
            .chain(self.fallbacks.iter().map(|fb| fb.max_output_tokens()))
            .min()
            .unwrap_or_else(|| self.primary.max_output_tokens())
    }

    fn supports_semantic_checkpoint_hints(&self) -> bool {
        self.primary.supports_semantic_checkpoint_hints()
            || self
                .fallbacks
                .iter()
                .any(|provider| provider.supports_semantic_checkpoint_hints())
    }

    fn report_stream_metrics(&self, output_tokens: u32, stream_duration_us: u64) {
        self.primary
            .report_stream_metrics(output_tokens, stream_duration_us);
    }
}

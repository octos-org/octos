//! Provider failover chain with circuit breaker.
//!
//! Wraps multiple LLM providers and transparently fails over to the next
//! when one returns a retriable error (429, 5xx, connection failure).
//! Each provider has a circuit breaker that degrades after repeated failures
//! and resets on success.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use eyre::Result;
use octos_core::Message;
use tracing::{info, warn};

use crate::config::ChatConfig;
use crate::error::LlmError;
use crate::provider::{
    LANE_FAILED_FAIL_FAST, LANE_FAILED_NOT_FAILOVER_WORTHY, LANES_EXHAUSTED, LaneFailure,
    LlmProvider, attribute_lane_failures,
};
use crate::retry::RetryProvider;
use crate::types::{ChatResponse, ChatStream, ProviderMetadata, ToolSpec};

/// Circuit breaker state for a single provider.
struct ProviderSlot {
    provider: Arc<dyn LlmProvider>,
    failures: AtomicU32,
}

/// Multi-provider failover chain.
///
/// Tries providers in order, skipping degraded ones (failure count >= threshold).
/// On retriable error, moves to the next provider. On success, resets the
/// provider's failure count.
/// Number of consecutive failures before a provider is considered degraded.
const FAILURE_THRESHOLD: u32 = 3;

/// Default per-lane timeout for a single provider attempt (that provider's
/// internal retries included). A lane that exceeds it is recorded as failed
/// and the chain fails over to the next lane.
const DEFAULT_MAX_REQUEST_DURATION: Duration = Duration::from_secs(120);

pub struct ProviderChain {
    slots: Vec<ProviderSlot>,
    /// Index of the last provider that returned a successful response.
    /// Used by `report_late_failure` to penalize the correct provider.
    last_success_index: AtomicU32,
}

impl ProviderChain {
    /// Create a chain from multiple providers.
    ///
    /// Panics if `providers` is empty.
    pub fn new(providers: Vec<Arc<dyn LlmProvider>>) -> Self {
        assert!(
            !providers.is_empty(),
            "ProviderChain requires at least one provider"
        );
        let slots = providers
            .into_iter()
            .map(|p| ProviderSlot {
                provider: p,
                failures: AtomicU32::new(0),
            })
            .collect();
        Self {
            slots,
            last_success_index: AtomicU32::new(0),
        }
    }
    /// Find the first non-degraded provider index, or fall back to the one
    /// with the fewest failures if all are degraded.
    fn pick_start(&self) -> usize {
        // Prefer first non-degraded
        for (i, slot) in self.slots.iter().enumerate() {
            if slot.failures.load(Ordering::Relaxed) < FAILURE_THRESHOLD {
                return i;
            }
        }
        // All degraded: pick the one with fewest failures
        self.slots
            .iter()
            .enumerate()
            .min_by_key(|(_, s)| s.failures.load(Ordering::Relaxed))
            .map(|(i, _)| i)
            .unwrap_or(0)
    }

    fn record_success(&self, index: usize) {
        self.last_success_index
            .store(index as u32, Ordering::Relaxed);
        let prev = self.slots[index].failures.swap(0, Ordering::Relaxed);
        if prev > 0 {
            info!(
                provider = self.slots[index].provider.provider_name(),
                prev_failures = prev,
                "provider recovered, resetting circuit breaker"
            );
        }
    }

    /// Await a single lane's request, capped by `DEFAULT_MAX_REQUEST_DURATION`.
    ///
    /// A lane that exceeds the cap yields a typed `LlmErrorKind::Timeout`
    /// error attributed to that lane. The caller's `Err` arm then treats it
    /// like any other retriable failure: the lane's failure count is
    /// incremented (so `pick_start` stops re-selecting a hung lane) and the
    /// chain fails over to the next lane within the same call.
    async fn with_lane_timeout<T>(
        provider_name: &str,
        fut: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        match tokio::time::timeout(DEFAULT_MAX_REQUEST_DURATION, fut).await {
            Ok(result) => result,
            Err(_) => Err(LlmError::timeout(format!(
                "no response after {:.0}s",
                DEFAULT_MAX_REQUEST_DURATION.as_secs_f64()
            ))
            .with_provider(provider_name)
            .into()),
        }
    }

    /// Shared failover driver for unary (`chat`) and streaming (`chat_stream`).
    async fn run_failover<T, F, Fut>(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        failover_msg: &'static str,
        mut call: F,
    ) -> Result<(usize, T)>
    where
        F: FnMut(Arc<dyn LlmProvider>) -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let start = self.pick_start();
        let started = std::time::Instant::now();
        let mut failures: Vec<LaneFailure> = Vec::new();
        let mut last_error = None;

        for offset in 0..self.slots.len() {
            let idx = (start + offset) % self.slots.len();
            let slot = &self.slots[idx];

            // Skip degraded providers (unless it's our last resort)
            if offset > 0 && slot.failures.load(Ordering::Relaxed) >= FAILURE_THRESHOLD {
                continue;
            }

            let result = Self::with_lane_timeout(slot.provider.provider_name(), async {
                // #2135 rounds 7-8: an ALTERNATE lane receives the unchanged
                // request — resolve its readiness and skip it when the request
                // cannot fit its window. The guard runs INSIDE the lane
                // timeout so a slow local readiness counts against the SAME
                // deadline as the request and cannot delay failover.
                // Ok(None) = unfit skip, distinct from a lane failure.
                if offset > 0
                    && !crate::context::route_fits_request(&slot.provider, messages, tools).await
                {
                    return Ok(None);
                }
                crate::call_policy::on_lane(self.slots.len(), call(Arc::clone(&slot.provider)))
                    .await
                    .map(Some)
            })
            .await;

            match result {
                Ok(None) => {
                    tracing::warn!(
                        provider = slot.provider.provider_name(),
                        window = slot.provider.context_window(),
                        "skipping failover lane: request does not fit its context window"
                    );
                    continue;
                }
                Ok(Some(value)) => {
                    self.record_success(idx);
                    // A lane failed in this call and a later one answered:
                    // tell the session it now runs on the fallback.
                    if let Some(first) = failures.first() {
                        crate::adaptive::publish_failover_event(
                            &first.lane,
                            &crate::provider::lane_label(
                                slot.provider.provider_name(),
                                slot.provider.model_id(),
                                slot.provider.api_style(),
                            ),
                            &first.error,
                            started.elapsed().as_millis() as u64,
                        );
                    }
                    return Ok((idx, value));
                }
                Err(e) => {
                    let retryable = RetryProvider::should_failover(&e);
                    self.record_failure(idx);
                    failures.push(LaneFailure::capture(slot.provider.as_ref(), &e));

                    let fail_fast =
                        crate::current_llm_call_policy() == crate::LlmCallPolicy::FailFast;
                    if !fail_fast && retryable && offset + 1 < self.slots.len() {
                        warn!(
                            provider = slot.provider.provider_name(),
                            error = %e,
                            "{failover_msg}"
                        );
                        last_error = Some(e);
                        continue;
                    }
                    let outcome = if fail_fast {
                        LANE_FAILED_FAIL_FAST
                    } else if !retryable {
                        LANE_FAILED_NOT_FAILOVER_WORTHY
                    } else {
                        LANES_EXHAUSTED
                    };
                    return Err(attribute_lane_failures(e, outcome, &failures));
                }
            }
        }

        Err(last_error
            .map(|e| attribute_lane_failures(e, LANES_EXHAUSTED, &failures))
            .unwrap_or_else(|| eyre::eyre!("all providers exhausted")))
    }

    fn record_failure(&self, index: usize) {
        let count = self.slots[index].failures.fetch_add(1, Ordering::Relaxed) + 1;
        let name = self.slots[index].provider.provider_name();
        if count == FAILURE_THRESHOLD {
            warn!(
                provider = name,
                failures = count,
                "provider degraded (circuit breaker open)"
            );
        }
    }

    fn stream_with_provider_index(&self, idx: usize, stream: ChatStream) -> ChatStream {
        crate::provider::stream_with_lane_offset(self.lane_offset(idx), stream)
    }

    /// Flat leaf-lane bookkeeping (see [`LlmProvider::provider_lane_count`]):
    /// slot `idx` owns `[lane_offset(idx), lane_offset(idx) + lane_count)`.
    fn lane_counts(&self) -> Vec<usize> {
        self.slots
            .iter()
            .map(|slot| slot.provider.provider_lane_count())
            .collect()
    }

    fn lane_offset(&self, idx: usize) -> usize {
        crate::provider::lane_offset_for_slot(&self.lane_counts(), idx)
    }

    fn flat_index(&self, idx: usize, inner: Option<usize>) -> usize {
        self.lane_offset(idx) + inner.unwrap_or(0)
    }
}

#[async_trait]
impl LlmProvider for ProviderChain {
    async fn chat(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        config: &ChatConfig,
    ) -> Result<ChatResponse> {
        let (idx, mut response) = self
            .run_failover(
                messages,
                tools,
                "failing over to next provider",
                |p| async move { p.chat(messages, tools, config).await },
            )
            .await?;
        response.provider_index = Some(self.flat_index(idx, response.provider_index));
        Ok(response)
    }

    async fn chat_stream(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        config: &ChatConfig,
    ) -> Result<ChatStream> {
        let (idx, stream) = self
            .run_failover(
                messages,
                tools,
                "failing over stream to next provider",
                |p| async move { p.chat_stream(messages, tools, config).await },
            )
            .await?;
        Ok(self.stream_with_provider_index(idx, stream))
    }

    // #2135 round-6 P1: the MINIMUM across every slot — the chain fails
    // over with the SAME request, so the prompt must fit the smallest lane
    // it can land on, not just the preferred one.
    fn context_window(&self) -> u32 {
        self.slots
            .iter()
            .map(|slot| slot.provider.context_window())
            .min()
            .unwrap_or(32_768)
    }

    fn max_output_tokens(&self) -> u32 {
        self.slots
            .iter()
            .map(|slot| slot.provider.max_output_tokens())
            .min()
            .unwrap_or(4096)
    }

    async fn ensure_ready(&self) {
        let idx = self.pick_start();
        self.slots[idx].provider.ensure_ready().await;
    }

    fn accepts_image_input(&self) -> bool {
        self.slots
            .iter()
            .all(|slot| slot.provider.accepts_image_input())
    }

    crate::provider::delegate_llm_methods!(self => self.slots[self.pick_start()].provider;
        model_id, provider_name, provider_metadata, api_style,
        hint_context_prefetch, drop_context_anchors, oasp_session
    );

    fn provider_metadata_for_index(&self, provider_index: Option<usize>) -> ProviderMetadata {
        let Some(index) = provider_index else {
            return self.slots[self.pick_start()]
                .provider
                .provider_metadata_for_index(None);
        };
        match crate::provider::slot_for_lane_index(&self.lane_counts(), index) {
            Some((slot, inner)) => self.slots[slot]
                .provider
                .provider_metadata_for_index(Some(inner)),
            None => self.provider_metadata(),
        }
    }

    fn provider_lane_count(&self) -> usize {
        self.lane_counts().iter().sum()
    }

    fn supports_semantic_checkpoint_hints(&self) -> bool {
        self.slots
            .iter()
            .any(|slot| slot.provider.supports_semantic_checkpoint_hints())
    }

    fn report_late_failure(&self) {
        let idx = self.last_success_index.load(Ordering::Relaxed) as usize;
        self.record_failure(idx);
    }
}

//! Runtime-swappable LLM provider wrapper.
//!
//! Wraps an `Arc<dyn LlmProvider>` behind an `RwLock` so the active provider
//! can be atomically replaced at runtime (e.g. via a `switch_model` tool).

use std::collections::HashSet;
use std::sync::{Arc, OnceLock, RwLock};

use async_trait::async_trait;
use eyre::Result;
use octos_core::Message;

use crate::config::ChatConfig;
use crate::provider::LlmProvider;
use crate::types::{ChatResponse, ChatStream, ToolSpec};

/// Deduplicating interner for `&'static str` model/provider identifiers.
///
/// `LlmProvider::model_id()` and `provider_name()` return `&str` tied to
/// `&self`, which cannot borrow from behind an `RwLock`. Interning into a
/// deduplicated set ensures repeated swaps between configured models reuse the
/// exact same `&'static str` allocation instead of leaking on every swap.
fn intern_str(s: &str) -> &'static str {
    static INTERNED: OnceLock<RwLock<HashSet<&'static str>>> = OnceLock::new();
    let pool = INTERNED.get_or_init(|| RwLock::new(HashSet::new()));
    if let Some(&existing) = pool.read().unwrap_or_else(|e| e.into_inner()).get(s) {
        return existing;
    }
    let mut guard = pool.write().unwrap_or_else(|e| e.into_inner());
    if let Some(&existing) = guard.get(s) {
        return existing;
    }
    let leaked: &'static str = Box::leak(s.to_owned().into_boxed_str());
    guard.insert(leaked);
    leaked
}

struct SwappableState {
    provider: Arc<dyn LlmProvider>,
    model_id: &'static str,
    provider_name: &'static str,
}

/// A provider wrapper that allows swapping the inner provider at runtime.
///
/// All mutable fields live behind a single poison-safe `RwLock` so `swap()`
/// transitions the provider, model ID, and provider name atomically without
/// torn reads.
pub struct SwappableProvider {
    state: RwLock<SwappableState>,
}

impl SwappableProvider {
    /// Create a new swappable provider wrapping the given provider.
    pub fn new(provider: Arc<dyn LlmProvider>) -> Self {
        let model_id = intern_str(provider.model_id());
        let provider_name = intern_str(provider.provider_name());
        Self {
            state: RwLock::new(SwappableState {
                provider,
                model_id,
                provider_name,
            }),
        }
    }

    /// Atomically replace the inner provider with a new one.
    pub fn swap(&self, new_provider: Arc<dyn LlmProvider>) {
        let model_id = intern_str(new_provider.model_id());
        let provider_name = intern_str(new_provider.provider_name());
        let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
        guard.provider = new_provider;
        guard.model_id = model_id;
        guard.provider_name = provider_name;
    }

    /// Get the current provider name and model ID as owned strings.
    pub fn provider_info(&self) -> (String, String) {
        let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
        (guard.provider_name.to_string(), guard.model_id.to_string())
    }

    /// Get a clone of the current inner provider Arc.
    pub fn current(&self) -> Arc<dyn LlmProvider> {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .provider
            .clone()
    }
}

#[async_trait]
impl LlmProvider for SwappableProvider {
    async fn chat(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        config: &ChatConfig,
    ) -> Result<ChatResponse> {
        // Clone the Arc to release the lock before the async call.
        let provider = self.current();
        provider.chat(messages, tools, config).await
    }

    async fn chat_stream(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        config: &ChatConfig,
    ) -> Result<ChatStream> {
        let provider = self.current();
        provider.chat_stream(messages, tools, config).await
    }

    async fn ensure_ready(&self) {
        // Clone out of the guard: the await must not hold the lock.
        let provider = self.current();
        provider.ensure_ready().await;
    }

    fn model_id(&self) -> &str {
        // &'static str is Copy — reading it from the guard yields a value
        // that doesn't depend on the guard's lifetime.
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .model_id
    }

    fn provider_name(&self) -> &str {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .provider_name
    }

    // #2194 R4: delegate to the currently-swapped provider so its cache
    // lane reaches pricing (not the default Residual).
    crate::provider::delegate_llm_methods!(
        self => self.state.read().unwrap_or_else(|e| e.into_inner()).provider;
        context_window, probed_model_limits, max_output_tokens, accepts_image_input,
        estimate_request_tokens, provider_metadata, provider_metadata_for_index,
        provider_lane_count, api_style, supports_semantic_checkpoint_hints,
        hint_context_prefetch, drop_context_anchors, oasp_session,
        export_metrics, report_late_failure, report_stream_metrics
    );
}

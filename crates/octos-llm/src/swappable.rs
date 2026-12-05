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

    fn context_window(&self) -> u32 {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .provider
            .context_window()
    }

    fn probed_model_limits(&self) -> (Option<u32>, Option<u32>) {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .provider
            .probed_model_limits()
    }

    fn max_output_tokens(&self) -> u32 {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .provider
            .max_output_tokens()
    }

    async fn ensure_ready(&self) {
        // Clone out of the guard: the await must not hold the lock.
        let provider = self.current();
        provider.ensure_ready().await;
    }

    fn accepts_image_input(&self) -> bool {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .provider
            .accepts_image_input()
    }

    fn estimate_request_tokens(&self, messages: &[Message], tools: &[ToolSpec]) -> u32 {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .provider
            .estimate_request_tokens(messages, tools)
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

    fn provider_metadata(&self) -> crate::ProviderMetadata {
        // #2194 R4: delegate to the currently-swapped provider so its cache
        // lane reaches pricing (not the default Residual).
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .provider
            .provider_metadata()
    }

    fn provider_metadata_for_index(
        &self,
        provider_index: Option<usize>,
    ) -> crate::ProviderMetadata {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .provider
            .provider_metadata_for_index(provider_index)
    }

    fn provider_lane_count(&self) -> usize {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .provider
            .provider_lane_count()
    }

    fn api_style(&self) -> Option<crate::provider::ApiStyle> {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .provider
            .api_style()
    }

    fn supports_semantic_checkpoint_hints(&self) -> bool {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .provider
            .supports_semantic_checkpoint_hints()
    }

    fn export_metrics(&self) -> Option<serde_json::Value> {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .provider
            .export_metrics()
    }

    fn report_late_failure(&self) {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .provider
            .report_late_failure();
    }

    fn report_stream_metrics(&self, output_tokens: u32, stream_duration_us: u64) {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .provider
            .report_stream_metrics(output_tokens, stream_duration_us);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

    struct SpyProvider {
        name: &'static str,
        model: &'static str,
        max_out: u32,
        stream_tokens: Arc<AtomicU32>,
        stream_duration: Arc<AtomicU64>,
    }

    #[async_trait]
    impl LlmProvider for SpyProvider {
        async fn chat(
            &self,
            _messages: &[Message],
            _tools: &[ToolSpec],
            _config: &ChatConfig,
        ) -> Result<ChatResponse> {
            eyre::bail!("unused")
        }

        fn model_id(&self) -> &str {
            self.model
        }

        fn provider_name(&self) -> &str {
            self.name
        }

        fn max_output_tokens(&self) -> u32 {
            self.max_out
        }

        fn report_stream_metrics(&self, output_tokens: u32, stream_duration_us: u64) {
            self.stream_tokens.store(output_tokens, Ordering::SeqCst);
            self.stream_duration
                .store(stream_duration_us, Ordering::SeqCst);
        }
    }

    #[test]
    fn t12_swappable_forwards_max_output_tokens_and_stream_metrics_and_reuses_interned_ptrs() {
        let tokens = Arc::new(AtomicU32::new(0));
        let duration = Arc::new(AtomicU64::new(0));
        let p1 = Arc::new(SpyProvider {
            name: "t12-prov-a",
            model: "t12-model-a",
            max_out: 12_345,
            stream_tokens: tokens.clone(),
            stream_duration: duration.clone(),
        });
        let p2 = Arc::new(SpyProvider {
            name: "t12-prov-b",
            model: "t12-model-b",
            max_out: 54_321,
            stream_tokens: tokens.clone(),
            stream_duration: duration.clone(),
        });

        let swappable = SwappableProvider::new(p1.clone());
        assert_eq!(swappable.max_output_tokens(), 12_345);
        let first_model_ptr = swappable.model_id().as_ptr();
        let first_name_ptr = swappable.provider_name().as_ptr();

        swappable.swap(p2.clone());
        assert_eq!(swappable.max_output_tokens(), 54_321);
        swappable.report_stream_metrics(777, 99_000);
        assert_eq!(tokens.load(Ordering::SeqCst), 777);
        assert_eq!(duration.load(Ordering::SeqCst), 99_000);

        // Swapping back to p1 must reuse the exact same interned `&'static str`
        // pointers rather than leaking a fresh `Box::leak` on every swap.
        swappable.swap(p1);
        assert_eq!(swappable.model_id().as_ptr(), first_model_ptr);
        assert_eq!(swappable.provider_name().as_ptr(), first_name_ptr);
    }
}

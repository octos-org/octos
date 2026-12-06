use super::*;
use crate::types::{StopReason, TokenUsage};
use std::sync::Arc;

struct MockProvider {
    name: &'static str,
    model: &'static str,
    latency_ms: u64,
    fail: bool,
    error_msg: &'static str,
}

fn mock_provider(
    name: &'static str,
    model: &'static str,
    latency_ms: u64,
    fail: bool,
    error_msg: &'static str,
) -> Arc<dyn LlmProvider> {
    Arc::new(MockProvider {
        name,
        model,
        latency_ms,
        fail,
        error_msg,
    })
}

#[async_trait]
impl LlmProvider for MockProvider {
    async fn chat(
        &self,
        _messages: &[Message],
        _tools: &[ToolSpec],
        _config: &ChatConfig,
    ) -> Result<ChatResponse> {
        tokio::time::sleep(std::time::Duration::from_millis(self.latency_ms)).await;
        if self.fail {
            eyre::bail!("{} API error: 429 - rate limited", self.error_msg);
        }
        Ok(ChatResponse {
            content: Some(format!("from-{}", self.name)),
            reasoning_content: None,
            tool_calls: vec![],
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
            provider_index: None,
        })
    }

    fn model_id(&self) -> &str {
        self.model
    }

    fn provider_name(&self) -> &str {
        self.name
    }
}

struct QosHistory {
    events: Mutex<Vec<QosAttemptEvent>>,
    full: AtomicBool,
}
impl QosHistory {
    fn new() -> Self {
        Self {
            events: Mutex::new(Vec::new()),
            full: AtomicBool::new(false),
        }
    }
}
impl QosHistoryRecorder for QosHistory {
    fn record_attempt(&self, event: QosAttemptEvent) {
        if !self.full.load(Ordering::Relaxed) {
            self.events.lock().unwrap().push(event);
        }
    }
}
#[tokio::test]
async fn should_record_success_failure_attempts_with_run_attribution() {
    let router = AdaptiveRouter::new(
        vec![
            mock_provider("primary", "m1", 5, true, "Primary"),
            mock_provider("fallback", "m2", 1, false, ""),
        ],
        &[],
        AdaptiveConfig {
            probe_probability: 0.0,
            ..Default::default()
        },
    );
    let history = Arc::new(QosHistory::new());
    router.set_qos_history_recorder(history.clone());
    with_router_context(
        RouterContext {
            session_id: Some("session-a".into()),
            turn_id: Some("run-a".into()),
        },
        router.chat(&[], &[], &ChatConfig::default()),
    )
    .await
    .unwrap();
    let events = history.events.lock().unwrap().clone();
    assert_eq!(events.len(), 2, "events={events:?}");
    assert_eq!(events[1].kind, QosAttemptKind::Retry);
    assert_eq!(events[1].session_id.as_deref(), Some("session-a"));
    assert_eq!(events[1].run_id.as_deref(), Some("run-a"));
    let json = serde_json::to_string(&*events).unwrap();
    assert!(!json.contains("API error") && !json.contains("rate limited"));
    history.full.store(true, Ordering::Relaxed);
    tokio::time::timeout(
        Duration::from_millis(100),
        router.chat(&[], &[], &ChatConfig::default()),
    )
    .await
    .expect("routing waited for full QoS history")
    .unwrap();
}

struct TypedErrorProvider {
    name: &'static str,
    model: &'static str,
    kind: Option<crate::error::LlmErrorKind>,
    calls: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait]
impl LlmProvider for TypedErrorProvider {
    async fn chat(
        &self,
        _messages: &[Message],
        _tools: &[ToolSpec],
        _config: &ChatConfig,
    ) -> Result<ChatResponse> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(kind) = &self.kind {
            return Err(
                crate::error::LlmError::new(kind.clone(), format!("{} failed", self.name)).into(),
            );
        }
        Ok(ChatResponse {
            content: Some(format!("from-{}", self.name)),
            reasoning_content: None,
            tool_calls: vec![],
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
            provider_index: None,
        })
    }

    async fn chat_stream(
        &self,
        _messages: &[Message],
        _tools: &[ToolSpec],
        _config: &ChatConfig,
    ) -> Result<ChatStream> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(kind) = &self.kind {
            return Err(crate::error::LlmError::new(
                kind.clone(),
                format!("{} stream failed", self.name),
            )
            .into());
        }
        Ok(Box::pin(futures::stream::iter(vec![
            crate::types::StreamEvent::TextDelta(format!("stream-{}", self.name)),
            crate::types::StreamEvent::Done(StopReason::EndTurn),
        ])))
    }

    fn model_id(&self) -> &str {
        self.model
    }

    fn provider_name(&self) -> &str {
        self.name
    }
}

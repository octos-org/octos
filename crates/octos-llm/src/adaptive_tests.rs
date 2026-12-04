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

#[tokio::test]
async fn t12_adaptive_router_does_not_failover_on_non_failover_errors() {
    for kind in [
        crate::error::LlmErrorKind::ContentFiltered,
        crate::error::LlmErrorKind::ModelNotFound {
            model: "missing-model".into(),
        },
    ] {
        let primary_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let fallback_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let router = AdaptiveRouter::new(
            vec![
                Arc::new(TypedErrorProvider {
                    name: "primary",
                    model: "m1",
                    kind: Some(kind.clone()),
                    calls: primary_calls.clone(),
                }),
                Arc::new(TypedErrorProvider {
                    name: "fallback",
                    model: "m2",
                    kind: None,
                    calls: fallback_calls.clone(),
                }),
            ],
            &[],
            AdaptiveConfig {
                probe_probability: 0.0,
                ..Default::default()
            },
        );

        let err = router
            .chat(&[], &[], &ChatConfig::default())
            .await
            .expect_err("non-failover error must not succeed via fallback");
        assert!(
            err.to_string().contains("not failover-worthy"),
            "expected not failover-worthy outcome for {kind:?}, got: {err}"
        );
        assert_eq!(primary_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            fallback_calls.load(Ordering::SeqCst),
            0,
            "fallback should not be invoked for {kind:?} in chat()"
        );

        let stream_err = router
            .chat_stream(&[], &[], &ChatConfig::default())
            .await
            .err()
            .expect("non-failover error must not fail over in chat_stream()");
        assert!(
            stream_err.to_string().contains("not failover-worthy"),
            "expected not failover-worthy outcome in stream for {kind:?}, got: {stream_err}"
        );
        assert_eq!(
            fallback_calls.load(Ordering::SeqCst),
            0,
            "fallback should not be invoked for {kind:?} in chat_stream()"
        );
    }
}

#[tokio::test]
async fn t12_adaptive_router_late_failure_credits_actual_serving_failover_slot() {
    let primary_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let fallback_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let router = AdaptiveRouter::new(
        vec![
            Arc::new(TypedErrorProvider {
                name: "primary",
                model: "m1",
                kind: Some(crate::error::LlmErrorKind::RateLimited {
                    retry_after_secs: None,
                }),
                calls: primary_calls,
            }),
            Arc::new(TypedErrorProvider {
                name: "fallback",
                model: "m2",
                kind: None,
                calls: fallback_calls,
            }),
        ],
        &[],
        AdaptiveConfig {
            probe_probability: 0.0,
            ..Default::default()
        },
    );

    with_router_context(
        RouterContext {
            session_id: Some("s1".into()),
            turn_id: Some("t1".into()),
        },
        async {
            let resp = router.chat(&[], &[], &ChatConfig::default()).await.unwrap();
            assert_eq!(resp.content.as_deref(), Some("from-fallback"));
            let primary_failures_before = router.slots[0]
                .metrics
                .consecutive_failures
                .load(Ordering::Relaxed);
            let fallback_failures_before = router.slots[1]
                .metrics
                .consecutive_failures
                .load(Ordering::Relaxed);

            router.report_late_failure();

            assert_eq!(
                router.slots[0]
                    .metrics
                    .consecutive_failures
                    .load(Ordering::Relaxed),
                primary_failures_before,
                "late failure after failover must not double-penalize primary"
            );
            assert_eq!(
                router.slots[1]
                    .metrics
                    .consecutive_failures
                    .load(Ordering::Relaxed),
                fallback_failures_before + 1,
                "late failure must penalize the fallback slot that actually served"
            );
        },
    )
    .await;
}

#[tokio::test]
async fn m2_codex_hedge_fast_alternate_model_not_found_does_not_abort_healthy_primary() {
    let primary_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let alternate_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));

    struct SlowHealthyPrimary {
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait]
    impl LlmProvider for SlowHealthyPrimary {
        async fn chat(
            &self,
            _messages: &[Message],
            _tools: &[ToolSpec],
            _config: &ChatConfig,
        ) -> Result<ChatResponse> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(25)).await;
            Ok(ChatResponse {
                content: Some("from-healthy-primary".into()),
                reasoning_content: None,
                tool_calls: vec![],
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
                provider_index: None,
            })
        }
        fn model_id(&self) -> &str {
            "primary-m"
        }
        fn provider_name(&self) -> &str {
            "primary"
        }
    }

    let router = AdaptiveRouter::new(
        vec![
            Arc::new(SlowHealthyPrimary {
                calls: primary_calls.clone(),
            }),
            Arc::new(TypedErrorProvider {
                name: "alternate",
                model: "bad-m",
                kind: Some(crate::error::LlmErrorKind::ModelNotFound {
                    model: "bad-m".into(),
                }),
                calls: alternate_calls.clone(),
            }),
        ],
        &[],
        AdaptiveConfig {
            probe_probability: 0.0,
            ..Default::default()
        },
    );
    router.set_mode(AdaptiveMode::Hedge);

    let resp = router
        .chat(&[], &[], &ChatConfig::default())
        .await
        .expect("healthy primary must succeed even when speculative hedge alternate fails with ModelNotFound");
    assert_eq!(resp.content.as_deref(), Some("from-healthy-primary"));
}

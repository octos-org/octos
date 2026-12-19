//! Minimal primary/backup LLM provider failover wrapper.
//!
//! When the primary [`LlmProvider`] fails with a retryable error (408/429/499/5xx/529/timeout/network
//! interruption) after its own internal retries, [`FallbackProvider`] transparently switches to
//! each configured backup provider in order and invokes an optional failover callback.

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use futures::{StreamExt, stream::BoxStream};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use crate::{Error, Event, LlmProvider, Request};

const DEFAULT_ROUTE_COOLDOWN: Duration = Duration::from_secs(60);

/// A provider paired with a human-readable label (e.g. `openai/gpt-4.1`).
#[derive(Clone)]
pub struct NamedProvider {
    pub label: String,
    pub provider: Arc<dyn LlmProvider>,
}

impl NamedProvider {
    pub fn new(label: impl Into<String>, provider: Arc<dyn LlmProvider>) -> Self {
        Self {
            label: label.into(),
            provider,
        }
    }
}

/// Notification emitted whenever [`FallbackProvider`] switches from one route to the next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FallbackEvent {
    pub from: String,
    pub to: String,
    pub reason: String,
}

type FailoverCallback = Arc<dyn Fn(FallbackEvent) + Send + Sync>;

/// Wraps a primary [`LlmProvider`] and an ordered list of backups.
#[derive(Clone)]
pub struct FallbackProvider {
    providers: Vec<NamedProvider>,
    on_failover: Option<FailoverCallback>,
    cooldown: Duration,
    cooldown_until: Arc<Mutex<Vec<Option<Instant>>>>,
}

impl FallbackProvider {
    pub fn new(primary: NamedProvider, fallbacks: Vec<NamedProvider>) -> Self {
        let mut providers = Vec::with_capacity(1 + fallbacks.len());
        providers.push(primary);
        providers.extend(fallbacks);
        let len = providers.len();
        Self {
            providers,
            on_failover: None,
            cooldown: DEFAULT_ROUTE_COOLDOWN,
            cooldown_until: Arc::new(Mutex::new(vec![None; len])),
        }
    }

    pub fn with_on_failover<F>(mut self, callback: F) -> Self
    where
        F: Fn(FallbackEvent) + Send + Sync + 'static,
    {
        self.on_failover = Some(Arc::new(callback));
        self
    }

    /// Override how long a failed route is skipped before being probed again (default: 60s).
    pub fn with_cooldown(mut self, cooldown: Duration) -> Self {
        self.cooldown = cooldown;
        self
    }

    fn candidate_order(&self) -> Vec<usize> {
        let now = Instant::now();
        let slots = self.cooldown_until.lock().unwrap();
        let mut active = Vec::with_capacity(self.providers.len());
        let mut cooled = Vec::new();
        for (idx, until) in slots.iter().enumerate() {
            if until.is_none_or(|t| now >= t) {
                active.push(idx);
            } else {
                cooled.push(idx);
            }
        }
        active.extend(cooled);
        active
    }

    fn mark_cooldown(&self, idx: usize) {
        if self.cooldown.is_zero() {
            return;
        }
        if let Some(slot) = self.cooldown_until.lock().unwrap().get_mut(idx) {
            *slot = Some(Instant::now() + self.cooldown);
        }
    }

    fn clear_cooldown(&self, idx: usize) {
        if let Some(slot) = self.cooldown_until.lock().unwrap().get_mut(idx) {
            *slot = None;
        }
    }

    async fn run(self, request: Request, tx: &mpsc::Sender<Result<Event, Error>>) {
        let order = self.candidate_order();
        for (pos, &idx) in order.iter().enumerate() {
            let entry = &self.providers[idx];
            let mut stream = entry.provider.stream(request.clone());
            let mut emitted_any = false;
            let mut failed: Option<Error> = None;

            while let Some(item) = stream.next().await {
                match item {
                    Ok(ev) => {
                        emitted_any = true;
                        if tx.send(Ok(ev)).await.is_err() {
                            return;
                        }
                    }
                    Err(err) => {
                        failed = Some(err);
                        break;
                    }
                }
            }

            let Some(err) = failed else {
                self.clear_cooldown(idx);
                return;
            };

            let next_idx = order.get(pos + 1).copied();
            if let Some(next_idx) = next_idx
                && err.should_failover()
            {
                self.mark_cooldown(idx);
                let next_label = self.providers[next_idx].label.clone();
                if let Some(ref cb) = self.on_failover {
                    cb(FallbackEvent {
                        from: entry.label.clone(),
                        to: next_label,
                        reason: err.to_string(),
                    });
                }
                if emitted_any && tx.send(Ok(Event::Reset)).await.is_err() {
                    return;
                }
                continue;
            }

            let _ = tx.send(Err(err)).await;
            return;
        }
    }
}

impl LlmProvider for FallbackProvider {
    fn stream(&self, request: Request) -> BoxStream<'static, Result<Event, Error>> {
        let runner = self.clone();
        let (tx, rx) = mpsc::channel(64);
        tokio::spawn(async move {
            tokio::select! {
                _ = tx.closed() => {}
                _ = runner.run(request, &tx) => {}
            }
        });
        ReceiverStream::new(rx).boxed()
    }

    /// The contexts of the primary route. A backup does not know them and
    /// answers a request that names one as if it named none.
    fn control(&self) -> Option<&dyn crate::SessionControl> {
        self.providers.first()?.provider.control()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Block, Options, StopReason};
    use futures::stream;
    use std::sync::Mutex;

    struct StaticStreamProvider {
        items: Vec<Result<Event, Error>>,
    }

    impl LlmProvider for StaticStreamProvider {
        fn stream(&self, _request: Request) -> BoxStream<'static, Result<Event, Error>> {
            let mut out = Vec::with_capacity(self.items.len());
            for item in &self.items {
                out.push(match item {
                    Ok(Event::TextDelta(t)) => Ok(Event::TextDelta(t.clone())),
                    Ok(Event::Done { reason, blocks }) => Ok(Event::Done {
                        reason: *reason,
                        blocks: blocks.clone(),
                    }),
                    Ok(Event::Reset) => Ok(Event::Reset),
                    Err(Error::Http { status, message }) => Err(Error::Http {
                        status: *status,
                        message: message.clone(),
                    }),
                    Err(Error::Interrupted(m)) => Err(Error::Interrupted(m.clone())),
                    Err(Error::Protocol(m)) => Err(Error::Protocol(m.clone())),
                    _ => continue,
                });
            }
            Box::pin(stream::iter(out))
        }
    }

    fn dummy_request() -> Request {
        Request {
            system: String::new(),
            messages: Vec::new(),
            tools: Vec::new(),
            options: Options::default(),
            context_id: None,
        }
    }

    #[tokio::test]
    async fn fails_over_on_retryable_status_and_notifies() {
        let primary = NamedProvider::new(
            "openai/primary",
            Arc::new(StaticStreamProvider {
                items: vec![
                    Ok(Event::TextDelta("partial".into())),
                    Err(Error::Http {
                        status: 429,
                        message: "rate limited".into(),
                    }),
                ],
            }),
        );
        let backup = NamedProvider::new(
            "anthropic/backup",
            Arc::new(StaticStreamProvider {
                items: vec![
                    Ok(Event::TextDelta("ok from backup".into())),
                    Ok(Event::Done {
                        reason: StopReason::EndTurn,
                        blocks: vec![Block::Text {
                            text: "ok from backup".into(),
                        }],
                    }),
                ],
            }),
        );

        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_cb = seen.clone();
        let fp = FallbackProvider::new(primary, vec![backup]).with_on_failover(move |ev| {
            seen_cb.lock().unwrap().push(ev);
        });

        let events: Vec<_> = fp.stream(dummy_request()).collect().await;
        assert!(events.iter().any(|e| matches!(e, Ok(Event::Reset))));
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Ok(Event::TextDelta(t)) if t == "ok from backup"))
        );
        assert!(events.iter().any(|e| matches!(e, Ok(Event::Done { .. }))));

        let log = seen.lock().unwrap();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].from, "openai/primary");
        assert_eq!(log[0].to, "anthropic/backup");
    }

    #[tokio::test]
    async fn does_not_failover_on_non_retryable_400() {
        let primary = NamedProvider::new(
            "openai/primary",
            Arc::new(StaticStreamProvider {
                items: vec![Err(Error::Http {
                    status: 400,
                    message: "bad request".into(),
                })],
            }),
        );
        let backup = NamedProvider::new(
            "anthropic/backup",
            Arc::new(StaticStreamProvider {
                items: vec![Ok(Event::TextDelta("should not run".into()))],
            }),
        );

        let fp = FallbackProvider::new(primary, vec![backup]);
        let events: Vec<_> = fp.stream(dummy_request()).collect().await;
        assert_eq!(events.len(), 1);
        assert!(matches!(events[0], Err(Error::Http { status: 400, .. })));
    }

    #[tokio::test]
    async fn fails_over_on_auth_billing_not_found_and_quota_and_cools_down_primary() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingProvider {
            hits: Arc<AtomicUsize>,
            error_status: Option<(u16, &'static str)>,
        }

        impl LlmProvider for CountingProvider {
            fn stream(&self, _request: Request) -> BoxStream<'static, Result<Event, Error>> {
                self.hits.fetch_add(1, Ordering::SeqCst);
                if let Some((status, msg)) = self.error_status {
                    return Box::pin(stream::iter(vec![Err(Error::Http {
                        status,
                        message: msg.into(),
                    })]));
                }
                Box::pin(stream::iter(vec![
                    Ok(Event::TextDelta("backup ok".into())),
                    Ok(Event::Done {
                        reason: StopReason::EndTurn,
                        blocks: vec![Block::Text {
                            text: "backup ok".into(),
                        }],
                    }),
                ]))
            }
        }

        for (status, msg) in [
            (401, "invalid api key"),
            (402, "payment required"),
            (403, "forbidden model"),
            (404, "model not found"),
            (400, "insufficient_quota: credit balance is too low"),
        ] {
            let primary_hits = Arc::new(AtomicUsize::new(0));
            let backup_hits = Arc::new(AtomicUsize::new(0));
            let fp = FallbackProvider::new(
                NamedProvider::new(
                    "primary",
                    Arc::new(CountingProvider {
                        hits: primary_hits.clone(),
                        error_status: Some((status, msg)),
                    }),
                ),
                vec![NamedProvider::new(
                    "backup",
                    Arc::new(CountingProvider {
                        hits: backup_hits.clone(),
                        error_status: None,
                    }),
                )],
            )
            .with_cooldown(Duration::from_secs(60));

            // First call hits primary (fails) and switches to backup.
            let events1: Vec<_> = fp.stream(dummy_request()).collect().await;
            assert!(
                events1.iter().any(|e| matches!(e, Ok(Event::Done { .. }))),
                "expected failover for HTTP {status} ({msg})"
            );
            assert_eq!(primary_hits.load(Ordering::SeqCst), 1);
            assert_eq!(backup_hits.load(Ordering::SeqCst), 1);

            // Second call during cooldown skips dead primary and goes straight to backup.
            let events2: Vec<_> = fp.stream(dummy_request()).collect().await;
            assert!(events2.iter().any(|e| matches!(e, Ok(Event::Done { .. }))));
            assert_eq!(
                primary_hits.load(Ordering::SeqCst),
                1,
                "primary must stay skipped while cooled down"
            );
            assert_eq!(backup_hits.load(Ordering::SeqCst), 2);
        }

        // Once cooldown expires, primary is probed again.
        let primary_hits = Arc::new(AtomicUsize::new(0));
        let backup_hits = Arc::new(AtomicUsize::new(0));
        let fp = FallbackProvider::new(
            NamedProvider::new(
                "primary",
                Arc::new(CountingProvider {
                    hits: primary_hits.clone(),
                    error_status: Some((503, "down")),
                }),
            ),
            vec![NamedProvider::new(
                "backup",
                Arc::new(CountingProvider {
                    hits: backup_hits.clone(),
                    error_status: None,
                }),
            )],
        )
        .with_cooldown(Duration::from_millis(20));

        let _ = fp.stream(dummy_request()).collect::<Vec<_>>().await;
        assert_eq!(primary_hits.load(Ordering::SeqCst), 1);
        tokio::time::sleep(Duration::from_millis(35)).await;
        let _ = fp.stream(dummy_request()).collect::<Vec<_>>().await;
        assert_eq!(primary_hits.load(Ordering::SeqCst), 2);
    }
}

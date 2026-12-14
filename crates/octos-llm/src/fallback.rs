//! Minimal primary/backup LLM provider failover wrapper.
//!
//! When the primary [`LlmProvider`] fails with a retryable error (408/429/499/5xx/529/timeout/network
//! interruption) after its own internal retries, [`FallbackProvider`] transparently switches to
//! each configured backup provider in order and invokes an optional failover callback.

use std::sync::Arc;

use futures::{StreamExt, stream::BoxStream};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use crate::{Error, Event, LlmProvider, Request};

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
}

impl FallbackProvider {
    pub fn new(primary: NamedProvider, fallbacks: Vec<NamedProvider>) -> Self {
        let mut providers = Vec::with_capacity(1 + fallbacks.len());
        providers.push(primary);
        providers.extend(fallbacks);
        Self {
            providers,
            on_failover: None,
        }
    }

    pub fn with_on_failover<F>(mut self, callback: F) -> Self
    where
        F: Fn(FallbackEvent) + Send + Sync + 'static,
    {
        self.on_failover = Some(Arc::new(callback));
        self
    }

    async fn run(self, request: Request, tx: &mpsc::Sender<Result<Event, Error>>) {
        let total = self.providers.len();
        for (idx, entry) in self.providers.iter().enumerate() {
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
                return;
            };

            let has_next = idx + 1 < total;
            if has_next && err.is_retryable() {
                let next_label = self.providers[idx + 1].label.clone();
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
}

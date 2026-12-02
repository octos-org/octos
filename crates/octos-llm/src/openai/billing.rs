//! Per-attempt billing for an attributed Chat Completions provider.
//! The runtime supplies the accounting policy for one profile, session and optional job.
use std::{sync::Arc, time::Duration};

use async_trait::async_trait;
use eyre::{Result, eyre};
use futures::{Stream, StreamExt};
use reqwest::{Client, RequestBuilder, Response, Url};
use serde_json::Value;

use super::{SseEvent, parse_openai_sse_with_usage};
use crate::{ChatStream, StreamEvent};

#[async_trait]
pub trait OpenAiBilling: Send + Sync {
    /// Commit a fresh reservation before returning. The body is the final wire JSON.
    /// The implementation must pause here if it cannot price or admit the request.
    async fn reserve(&self, endpoint: &Url, body: &[u8]) -> Result<String>;

    /// Settle from the route's definitive usage. Missing billing fields must retain the hold.
    async fn settle(&self, attempt: &str, usage: &Value) -> Result<()>;
}

#[derive(Clone)]
pub(super) struct Billing {
    accounting: Arc<dyn OpenAiBilling>,
    client: Client,
}

impl Billing {
    pub(super) fn new(accounting: Arc<dyn OpenAiBilling>, connect_timeout_secs: u64) -> Self {
        Self {
            accounting,
            client: Self::client(connect_timeout_secs),
        }
    }

    fn client(connect_timeout_secs: u64) -> Client {
        Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(Duration::from_secs(connect_timeout_secs))
            .read_timeout(Duration::from_secs(
                crate::provider::DEFAULT_LLM_STREAM_IDLE_TIMEOUT_SECS,
            ))
            .build()
            .expect("failed to build model billing HTTP client")
    }

    pub(super) fn set_connect_timeout(&mut self, seconds: u64) {
        self.client = Self::client(seconds);
    }

    pub(super) async fn send(&self, builder: RequestBuilder) -> Result<(Response, Attempt)> {
        let request = builder.build()?;
        let body = request
            .body()
            .and_then(reqwest::Body::as_bytes)
            .ok_or_else(|| eyre!("model request has no JSON body"))?;
        let id = self.accounting.reserve(request.url(), body).await?;
        let response = self.client.execute(request).await?;
        Ok((
            response,
            Attempt {
                accounting: self.accounting.clone(),
                id,
            },
        ))
    }
}

pub(super) struct Attempt {
    accounting: Arc<dyn OpenAiBilling>,
    id: String,
}

impl Attempt {
    pub(super) async fn settle(self, usage: Option<&Value>) -> Result<()> {
        if let Some(usage) = usage.filter(|u| u.is_object()) {
            self.accounting.settle(&self.id, usage).await?;
        }
        Ok(())
    }

    /// Settle only a completed stream. EOF, cancellation and SSE errors leave the hold in place.
    pub(super) fn stream(
        self,
        events: impl Stream<Item = SseEvent> + Send + 'static,
    ) -> ChatStream {
        // Many consumers stop polling on Done. OpenAI can send final usage in a
        // separate frame after finish_reason, so deliver Done after settlement.
        let state = (Box::pin(events), self, None, None);
        let chunks = futures::stream::unfold(Some(state), |state| async move {
            let (mut events, attempt, mut usage, mut finish) = state?;
            let Some(event) = events.next().await else {
                let error = StreamEvent::Error("model stream closed before [DONE]".into());
                return Some((futures::stream::iter(vec![error]), None));
            };
            if event.data == "[DONE]" {
                let terminal = match finish {
                    Some(done) => match attempt.settle(usage.as_ref()).await {
                        Ok(()) => done,
                        Err(error) => StreamEvent::Error(error.to_string()),
                    },
                    None => StreamEvent::Error("model stream ended without a finish reason".into()),
                };
                return Some((futures::stream::iter(vec![terminal]), None));
            }
            let mut parsed =
                parse_openai_sse_with_usage(&event, finish.is_some().then_some(&mut usage));
            if parsed.iter().any(|e| matches!(e, StreamEvent::Error(_))) {
                return Some((futures::stream::iter(parsed), None));
            }
            parsed.retain(|event| {
                if let StreamEvent::Done(reason) = event {
                    finish = Some(StreamEvent::Done(*reason));
                    false
                } else {
                    true
                }
            });
            Some((
                futures::stream::iter(parsed),
                Some((events, attempt, usage, finish)),
            ))
        });
        Box::pin(chunks.flatten())
    }
}

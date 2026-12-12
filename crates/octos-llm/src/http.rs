use std::{sync::Arc, time::Duration};

use futures::{StreamExt, stream::BoxStream};
use reqwest::{Client, Url, redirect};
use serde_json::Value;
use sse_stream::SseStream;
use tokio::{sync::mpsc, time::sleep};
use tokio_stream::wrappers::ReceiverStream;

use crate::{Error, Event, LlmProvider, Protocol, Request, wire};

#[derive(Clone)]
pub struct HttpProvider {
    client: Client,
    protocol: Protocol,
    endpoint: Url,
    model: Arc<str>,
    api_key: Option<Arc<str>>,
    official: bool,
}

impl HttpProvider {
    pub fn new(
        protocol: Protocol,
        base_url: &str,
        api_key: Option<String>,
        model: impl Into<String>,
    ) -> Result<Self, Error> {
        let model = model.into();
        if protocol == Protocol::Oasp {
            let endpoint = crate::oasp::normalize_ws_url(base_url)?;
            let client = Client::builder()
                .connect_timeout(Duration::from_secs(20))
                .read_timeout(Duration::from_secs(300))
                .redirect(redirect::Policy::none())
                .build()
                .map_err(http_error)?;
            return Ok(Self {
                client,
                protocol,
                endpoint,
                model: model.into(),
                api_key: api_key.map(Into::into),
                official: false,
            });
        }
        let mut endpoint = Url::parse(base_url).map_err(|err| Error::Protocol(err.to_string()))?;
        if !matches!(endpoint.scheme(), "http" | "https") {
            return Err(Error::Protocol(
                "provider URL must use HTTP or HTTPS".into(),
            ));
        }
        let official = matches!(
            endpoint.host_str(),
            Some("api.openai.com" | "api.anthropic.com" | "generativelanguage.googleapis.com")
        );
        let path = endpoint.path().trim_end_matches('/');
        let target = match protocol {
            Protocol::OpenAi if !path.ends_with("/chat/completions") => {
                if path.is_empty() {
                    "/v1/chat/completions".into()
                } else {
                    format!("{path}/chat/completions")
                }
            }
            Protocol::Anthropic if !path.ends_with("/messages") => {
                if path.ends_with("/v1") {
                    format!("{path}/messages")
                } else {
                    format!("{path}/v1/messages")
                }
            }
            Protocol::Gemini if !path.ends_with(":streamGenerateContent") => {
                let model = model.strip_prefix("models/").unwrap_or(&model);
                let base = if path.is_empty() { "/v1beta" } else { path };
                format!("{base}/models/{model}:streamGenerateContent")
            }
            _ => path.to_owned(),
        };
        endpoint.set_path(&target);
        if protocol == Protocol::Gemini {
            endpoint.query_pairs_mut().append_pair("alt", "sse");
        }
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(20))
            .read_timeout(Duration::from_secs(300))
            .redirect(redirect::Policy::none())
            .build()
            .map_err(http_error)?;
        Ok(Self {
            client,
            protocol,
            endpoint,
            model: model.into(),
            api_key: api_key.map(Into::into),
            official,
        })
    }

    async fn attempt(
        &self,
        body: &Value,
        tx: &mpsc::Sender<Result<Event, Error>>,
    ) -> Result<(), Error> {
        let mut request = self.client.post(self.endpoint.clone()).json(body);
        request = match self.protocol {
            Protocol::OpenAi => {
                if let Some(key) = &self.api_key {
                    request.bearer_auth(key.as_ref())
                } else {
                    request
                }
            }
            Protocol::Anthropic => {
                request = request.header("anthropic-version", "2023-06-01");
                if let Some(key) = &self.api_key {
                    request.header("x-api-key", key.as_ref())
                } else {
                    request
                }
            }
            Protocol::Gemini => {
                if let Some(key) = &self.api_key {
                    request.header("x-goog-api-key", key.as_ref())
                } else {
                    request
                }
            }
            Protocol::Oasp => unreachable!("OASP uses WebSocket transport in run()"),
        };
        let mut response = request.send().await.map_err(http_error)?;
        let status = response.status();
        if !status.is_success() {
            let mut body = Vec::new();
            while body.len() < 8192 {
                let Some(chunk) = response.chunk().await.map_err(http_error)? else {
                    break;
                };
                body.extend_from_slice(&chunk[..chunk.len().min(8192 - body.len())]);
            }
            let message = String::from_utf8_lossy(&body);
            return Err(Error::Http {
                status: status.as_u16(),
                message: self.redact(&message),
            });
        }

        let events = SseStream::from_bytes_stream(response.bytes_stream());
        futures::pin_mut!(events);
        let mut decoder = wire::Decoder::default();
        while let Some(frame) = events.next().await {
            let frame = frame.map_err(|e| Error::Interrupted(e.to_string()))?;
            let Some(data) = frame.data else { continue };
            if data.trim() == "[DONE]" {
                break;
            }
            let value: Value = serde_json::from_str(&data)
                .map_err(|e| Error::Interrupted(format!("incomplete SSE data: {e}")))?;
            let done = value["type"] == "message_stop";
            for event in decoder
                .push(self.protocol, &value)
                .map_err(|error| self.redact_error(error))?
            {
                if tx.send(Ok(event)).await.is_err() {
                    return Ok(());
                }
            }
            if done {
                break;
            }
        }
        for event in decoder.finish()? {
            if tx.send(Ok(event)).await.is_err() {
                return Ok(());
            }
        }
        Ok(())
    }

    fn redact(&self, message: &str) -> String {
        match &self.api_key {
            Some(key) if !key.is_empty() => message.replace(key.as_ref(), "[redacted]"),
            _ => message.to_owned(),
        }
    }

    fn redact_error(&self, error: Error) -> Error {
        match error {
            Error::Http { status, message } => Error::Http {
                status,
                message: self.redact(&message),
            },
            Error::Interrupted(message) => Error::Interrupted(self.redact(&message)),
            Error::Protocol(message) => Error::Protocol(self.redact(&message)),
        }
    }

    async fn run(&self, request: Request, tx: &mpsc::Sender<Result<Event, Error>>) {
        if self.protocol == Protocol::Oasp {
            for n in 0..4 {
                let result = crate::oasp::run_ws_attempt(
                    &self.endpoint,
                    self.api_key.as_deref(),
                    &self.model,
                    &request,
                    tx,
                )
                .await
                .map_err(|e| self.redact_error(e));
                let error = match result {
                    Ok(()) => return,
                    Err(error) => error,
                };
                if n == 3 || !error.is_retryable() {
                    let _ = tx.send(Err(error)).await;
                    return;
                }
                if tx.send(Ok(Event::Reset)).await.is_err() {
                    return;
                }
                sleep(Duration::from_secs(1 << n)).await;
            }
            return;
        }
        let mut body = wire::request(self.protocol, &self.model, &request, self.official);
        for n in 0..4 {
            let mut result = self.attempt(&body, tx).await;
            if body["reasoning_effort"] == "medium"
                && let Err(Error::Http {
                    status: 400 | 422,
                    message,
                }) = &result
                && message.contains("reasoning effort")
                && message.contains("xhigh")
                && message.contains("medium")
            {
                // Some compatible endpoints only offer off, low, high and xhigh.
                body["reasoning_effort"] = Value::from("high");
                result = self.attempt(&body, tx).await;
            }
            let error = match result {
                Ok(()) => return,
                Err(error) => error,
            };
            if n == 3 || !error.is_retryable() {
                let _ = tx.send(Err(error)).await;
                return;
            }
            if tx.send(Ok(Event::Reset)).await.is_err() {
                return;
            }
            sleep(Duration::from_secs(1 << n)).await;
        }
    }
}

impl LlmProvider for HttpProvider {
    fn stream(&self, request: Request) -> BoxStream<'static, Result<Event, Error>> {
        let provider = self.clone();
        let (send, receive) = mpsc::channel(64);
        tokio::spawn(async move {
            tokio::select! {
                _ = send.closed() => {}
                _ = provider.run(request, &send) => {}
            }
        });
        ReceiverStream::new(receive).boxed()
    }
}

fn http_error(error: reqwest::Error) -> Error {
    if error.is_builder() {
        Error::Protocol(error.without_url().to_string())
    } else {
        Error::Interrupted(error.without_url().to_string())
    }
}

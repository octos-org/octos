use std::{
    error::Error as StdError,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use futures::{StreamExt, future::BoxFuture, stream::BoxStream};
use reqwest::{
    Certificate, Client, ClientBuilder, Url,
    header::{HeaderMap, RETRY_AFTER},
    redirect,
};
use serde_json::Value;
use tokio::{sync::mpsc, time::sleep};
use tokio_stream::wrappers::ReceiverStream;

use crate::{Error, Event, LlmProvider, Protocol, Request, wire};

const MAX_RETRY_AFTER_SECS: f64 = 30.0;
const MAX_RETRY_AFTER: Duration = Duration::from_secs(30);
const OVERLOAD_MAX_RETRIES: usize = 7;
const TRANSIENT_MAX_RETRIES: usize = 3;
const OVERLOAD_MAX_BACKOFF_FACTOR: u32 = 20;
const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const CHAT_FINISH_TAIL_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_CHAT_FINISH_TAIL_TIMEOUT_SECS: u64 = 300;

fn parse_chat_finish_tail_timeout(raw: Option<&str>) -> Duration {
    raw.and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&secs| (1..=MAX_CHAT_FINISH_TAIL_TIMEOUT_SECS).contains(&secs))
        .map(Duration::from_secs)
        .unwrap_or(CHAT_FINISH_TAIL_TIMEOUT)
}

fn default_chat_finish_tail_timeout() -> Duration {
    parse_chat_finish_tail_timeout(
        std::env::var("OCTOS_CHAT_TAIL_TIMEOUT_SECS")
            .ok()
            .as_deref(),
    )
}
const STREAM_PROGRESS_INTERVAL: Duration = Duration::from_secs(60);
const MAX_SSE_LINE_BYTES: usize = 1024 * 1024;
const MAX_SSE_EVENT_BYTES: usize = 4 * 1024 * 1024;

static JITTER_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug)]
struct AttemptError {
    error: Error,
    retry_after: Option<Duration>,
    retry_vertex_auth: bool,
}

impl From<Error> for AttemptError {
    fn from(error: Error) -> Self {
        Self {
            error,
            retry_after: None,
            retry_vertex_auth: false,
        }
    }
}

#[derive(Clone)]
pub struct HttpProvider {
    client: Option<Client>,
    protocol: Protocol,
    endpoint: Url,
    model: Arc<str>,
    api_key: Option<Arc<str>>,
    official: bool,
    overload_retries: usize,
    retry_base_delay: Duration,
    stream_idle_timeout: Duration,
    chat_finish_tail_timeout: Duration,
    progress_report_interval: Duration,
    /// The long-lived connection of `Protocol::Oasp`.
    oasp: Option<Arc<crate::oasp::OaspProvider>>,
    /// Async OAuth2 token cache for Vertex AI (`VertexGemini` / `VertexAnthropic`).
    vertex_auth: Option<Arc<crate::vertex::VertexAuth>>,
}

/// Build a `reqwest::Client` using platform root certificates first, and on Linux/Unix hosts
/// where no system CA bundle is installed (e.g. minimal containers without `ca-certificates`),
/// fall back to `webpki-root-certs` DER roots without overriding explicit CA configuration.
pub fn build_http_client(
    configure: impl Fn(ClientBuilder) -> ClientBuilder,
) -> Result<Client, reqwest::Error> {
    build_http_client_inner(configure, !has_explicit_ca_env())
}

fn build_http_client_inner(
    configure: impl Fn(ClientBuilder) -> ClientBuilder,
    allow_webpki_fallback: bool,
) -> Result<Client, reqwest::Error> {
    match configure(Client::builder()).build() {
        Ok(client) => Ok(client),
        Err(error) if allow_webpki_fallback && is_missing_system_roots_error(&error) => {
            configure(Client::builder())
                .tls_certs_merge(webpki_fallback_certs().iter().cloned())
                .build()
        }
        Err(error) => Err(error),
    }
}

fn has_explicit_ca_env() -> bool {
    ["SSL_CERT_FILE", "SSL_CERT_DIR"]
        .iter()
        .any(|var| std::env::var_os(var).is_some_and(|val| !val.is_empty()))
}

fn is_missing_system_roots_error(error: &reqwest::Error) -> bool {
    if !error.is_builder() {
        return false;
    }
    let mut current: Option<&(dyn StdError + 'static)> = Some(error);
    while let Some(err) = current {
        if err
            .to_string()
            .contains("No CA certificates were loaded from the system")
        {
            return true;
        }
        current = err.source();
    }
    false
}

fn webpki_fallback_certs() -> &'static [Certificate] {
    static CERTS: OnceLock<Vec<Certificate>> = OnceLock::new();
    CERTS.get_or_init(|| {
        webpki_root_certs::TLS_SERVER_ROOT_CERTS
            .iter()
            .filter_map(|der| Certificate::from_der(der.as_ref()).ok())
            .collect()
    })
}

fn build_default_http_client() -> Result<Client, Error> {
    build_http_client(|builder| {
        builder
            .connect_timeout(Duration::from_secs(20))
            .read_timeout(Duration::from_secs(300))
            .redirect(redirect::Policy::none())
    })
    .map_err(http_error)
}

impl HttpProvider {
    pub fn new(
        protocol: Protocol,
        base_url: &str,
        api_key: Option<String>,
        model: impl Into<String>,
    ) -> Result<Self, Error> {
        Self::with_client(protocol, base_url, api_key, model.into(), None, None)
    }

    /// Construct an [`HttpProvider`] using an already-built `reqwest::Client`
    /// (e.g. DNS-pinned, redirect-disabled) without allocating a throwaway default client.
    pub fn new_with_client(
        protocol: Protocol,
        base_url: &str,
        api_key: Option<String>,
        model: impl Into<String>,
        client: Client,
    ) -> Result<Self, Error> {
        Self::with_client(
            protocol,
            base_url,
            api_key,
            model.into(),
            None,
            Some(client),
        )
    }

    /// `set` stands in for what the process sets for every OASP task.
    #[cfg(test)]
    pub(crate) fn with(
        protocol: Protocol,
        base_url: &str,
        api_key: Option<String>,
        model: String,
        set: Option<crate::oasp::Overrides>,
    ) -> Result<Self, Error> {
        Self::with_client(protocol, base_url, api_key, model, set, None)
    }

    fn with_client(
        protocol: Protocol,
        base_url: &str,
        api_key: Option<String>,
        model: String,
        set: Option<crate::oasp::Overrides>,
        prebuilt_client: Option<Client>,
    ) -> Result<Self, Error> {
        if protocol == Protocol::Oasp {
            let (oasp_endpoint, redaction_url) =
                crate::oasp::parse_endpoint(base_url, api_key.clone())?;
            let model: Arc<str> = model.into();
            let api_key: Option<Arc<str>> = api_key.map(Into::into);
            // What the process sets for every OASP task is read once, here.
            let set = set.unwrap_or_else(crate::oasp::Overrides::from_env);
            let oasp = crate::oasp::OaspProvider::new(
                oasp_endpoint,
                redaction_url.clone(),
                api_key.clone(),
                model.clone(),
                set,
            );
            return Ok(Self {
                client: None,
                protocol,
                endpoint: redaction_url,
                model,
                api_key,
                official: false,
                overload_retries: OVERLOAD_MAX_RETRIES,
                retry_base_delay: Duration::from_secs(1),
                stream_idle_timeout: STREAM_IDLE_TIMEOUT,
                chat_finish_tail_timeout: default_chat_finish_tail_timeout(),
                progress_report_interval: STREAM_PROGRESS_INTERVAL,
                oasp: Some(Arc::new(oasp)),
                vertex_auth: None,
            });
        }
        if matches!(protocol, Protocol::VertexGemini | Protocol::VertexAnthropic) {
            let raw_sa = api_key
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    Error::Protocol(
                        "Vertex AI requires service account JSON (VERTEX_SA_JSON or GOOGLE_APPLICATION_CREDENTIALS)".into(),
                    )
                })?;
            let sa = crate::vertex::ServiceAccount::from_json(raw_sa).map_err(|err| match err {
                Error::Protocol(msg) => Error::Protocol(format!(
                    "Vertex AI requires service account JSON (VERTEX_SA_JSON or GOOGLE_APPLICATION_CREDENTIALS): {msg}"
                )),
                other => other,
            })?;
            return Self::from_vertex_sa(protocol, base_url, raw_sa, sa, model, prebuilt_client);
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
            Protocol::OpenAiResponses if !path.ends_with("/responses") => {
                if path.is_empty() {
                    "/v1/responses".into()
                } else {
                    format!("{path}/responses")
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
                let is_legacy_openai_suffix = (path.len() >= "/v1beta/openai".len()
                    && path[path.len() - "/v1beta/openai".len()..]
                        .eq_ignore_ascii_case("/v1beta/openai"))
                    || (path.len() >= "/v1/openai".len()
                        && path[path.len() - "/v1/openai".len()..]
                            .eq_ignore_ascii_case("/v1/openai"));
                let normalized = if is_legacy_openai_suffix {
                    &path[..path.len() - "/openai".len()]
                } else {
                    path
                };
                let base = if normalized.is_empty() {
                    "/v1beta"
                } else {
                    normalized
                };
                format!("{base}/models/{model}:streamGenerateContent")
            }
            _ => path.to_owned(),
        };
        endpoint.set_path(&target);
        if protocol == Protocol::Gemini && !endpoint.query_pairs().any(|(k, _)| k == "alt") {
            endpoint.query_pairs_mut().append_pair("alt", "sse");
        }
        let client = match prebuilt_client {
            Some(client) => client,
            None => build_default_http_client()?,
        };
        Ok(Self {
            client: Some(client),
            protocol,
            endpoint,
            model: model.into(),
            api_key: api_key.map(Into::into),
            official,
            overload_retries: OVERLOAD_MAX_RETRIES,
            retry_base_delay: Duration::from_secs(1),
            stream_idle_timeout: STREAM_IDLE_TIMEOUT,
            chat_finish_tail_timeout: default_chat_finish_tail_timeout(),
            progress_report_interval: STREAM_PROGRESS_INTERVAL,
            oasp: None,
            vertex_auth: None,
        })
    }

    fn from_vertex_sa(
        protocol: Protocol,
        base_url: &str,
        raw_sa: &str,
        sa: crate::vertex::ServiceAccount,
        model: String,
        prebuilt_client: Option<Client>,
    ) -> Result<Self, Error> {
        let endpoint = crate::vertex::vertex_endpoint(protocol, base_url, &sa.project_id, &model)?;
        let official = endpoint
            .host_str()
            .is_some_and(crate::vertex::is_vertex_host);
        let client = match prebuilt_client {
            Some(client) => client,
            None => build_default_http_client()?,
        };
        let vertex_auth = Arc::new(crate::vertex::VertexAuth::new(client.clone(), sa));
        Ok(Self {
            client: Some(client),
            protocol,
            endpoint,
            model: model.into(),
            api_key: Some(Arc::from(raw_sa)),
            official,
            overload_retries: OVERLOAD_MAX_RETRIES,
            retry_base_delay: Duration::from_secs(1),
            stream_idle_timeout: STREAM_IDLE_TIMEOUT,
            chat_finish_tail_timeout: default_chat_finish_tail_timeout(),
            progress_report_interval: STREAM_PROGRESS_INTERVAL,
            oasp: None,
            vertex_auth: Some(vertex_auth),
        })
    }

    #[cfg(test)]
    fn new_vertex_for_test(
        protocol: Protocol,
        base_url: &str,
        raw_sa: &str,
        model: impl Into<String>,
    ) -> Result<Self, Error> {
        let sa = crate::vertex::ServiceAccount::from_json_allow_custom_token_uri(raw_sa)?;
        Self::from_vertex_sa(protocol, base_url, raw_sa, sa, model.into(), None)
    }

    /// Replace the underlying `reqwest::Client` (e.g., with a DNS-pinned, redirect-disabled client).
    pub fn with_http_client(mut self, client: Client) -> Self {
        self.client = Some(client);
        self
    }

    /// Override the maximum number of retries on HTTP 429/529 overload responses (default: 7).
    pub fn with_overload_retries(mut self, retries: usize) -> Self {
        self.overload_retries = retries;
        self
    }

    /// Set a pre-warmed OASP root context ID for Turn 1 (takes precedence over
    /// `OASP_SHARED_CTX_ID`). No-op for non-OASP providers or empty IDs.
    pub fn with_oasp_shared_ctx(mut self, ctx_id: impl Into<String>) -> Self {
        if let Some(oasp) = &self.oasp {
            self.oasp = Some(Arc::new(oasp.with_shared_ctx(ctx_id.into())));
        }
        self
    }

    #[cfg(test)]
    fn with_retry_base_delay(mut self, delay: Duration) -> Self {
        self.retry_base_delay = delay;
        self
    }

    #[cfg(test)]
    fn with_stream_idle_timeout(mut self, timeout: Duration) -> Self {
        self.stream_idle_timeout = timeout;
        self
    }

    #[cfg(test)]
    fn with_chat_finish_tail_timeout(mut self, timeout: Duration) -> Self {
        self.chat_finish_tail_timeout = timeout;
        self
    }

    #[cfg(test)]
    fn with_progress_report_interval(mut self, interval: Duration) -> Self {
        self.progress_report_interval = interval;
        self
    }

    async fn attempt(
        &self,
        body: &Value,
        req_bytes: usize,
        attempt_no: usize,
        tx: &mpsc::Sender<Result<Event, Error>>,
    ) -> Result<(), AttemptError> {
        let attempt_started = tokio::time::Instant::now();
        if tx
            .send(Ok(Event::Telemetry(serde_json::json!({
                "phase": "attempt_start",
                "attempt": attempt_no,
                "payload_bytes": req_bytes,
            }))))
            .await
            .is_err()
        {
            return Ok(());
        }
        let (vertex_token, vertex_from_cache) = if let Some(auth) = &self.vertex_auth {
            let (token, from_cache) = auth
                .bearer_token()
                .await
                .map_err(|e| self.redact_error(e))?;
            (Some(token), from_cache)
        } else {
            (None, false)
        };
        let client = self
            .client
            .as_ref()
            .ok_or_else(|| Error::Protocol("HTTP client unavailable for OASP provider".into()))?;
        let mut request = client.post(self.endpoint.clone()).json(body);
        request = match self.protocol {
            Protocol::OpenAi | Protocol::OpenAiResponses => {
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
            Protocol::VertexGemini | Protocol::VertexAnthropic => {
                if let Some(token) = &vertex_token {
                    request.bearer_auth(token)
                } else {
                    request
                }
            }
            Protocol::Oasp => unreachable!("OASP uses WebSocket transport in run()"),
        };
        let mut response = request
            .send()
            .await
            .map_err(|e| self.redact_error_with_token(http_error(e), vertex_token.as_deref()))?;
        let status = response.status();
        let headers_ms = attempt_started.elapsed().as_millis() as u64;
        if !status.is_success() {
            let _ = tx
                .send(Ok(Event::Telemetry(serde_json::json!({
                    "phase": "response_headers",
                    "attempt": attempt_no,
                    "status": status.as_u16(),
                    "headers_ms": headers_ms,
                }))))
                .await;
            let mut retry_vertex_auth = false;
            if status == reqwest::StatusCode::UNAUTHORIZED
                && let Some(auth) = &self.vertex_auth
            {
                auth.invalidate().await;
                retry_vertex_auth = vertex_from_cache;
            }
            let retry_after = parse_retry_after(response.headers());
            let mut body = Vec::new();
            while body.len() < 8192 {
                let Some(chunk) = response.chunk().await.map_err(|e| {
                    self.redact_error_with_token(http_error(e), vertex_token.as_deref())
                })?
                else {
                    break;
                };
                body.extend_from_slice(&chunk[..chunk.len().min(8192 - body.len())]);
            }
            let message = String::from_utf8_lossy(&body);
            return Err(AttemptError {
                error: Error::Http {
                    status: status.as_u16(),
                    message: self.redact_with_token(&message, vertex_token.as_deref()),
                },
                retry_after,
                retry_vertex_auth,
            });
        }

        // How much was sent for the reply now arriving: the JSON of the
        // request body. An attempt the server turned away is not counted.
        let sent = serde_json::json!({
            "request_bytes": req_bytes,
            "phase": "response_headers",
            "attempt": attempt_no,
            "status": status.as_u16(),
            "headers_ms": headers_ms,
        });
        if tx.send(Ok(Event::Telemetry(sent))).await.is_err() {
            return Ok(());
        }
        let mut bytes_stream = response.bytes_stream();
        let mut sse = SseParser::default();
        let mut decoder = wire::Decoder::for_route(Arc::clone(&self.model));
        let mut frames = Vec::new();
        let mut deadline = tokio::time::Instant::now() + self.stream_idle_timeout;
        let mut next_progress_report = tokio::time::Instant::now() + self.progress_report_interval;
        let mut sse_bytes: usize = 0;
        let mut semantic_frames: u64 = 0;
        let mut idle_frames: u64 = 0;
        let mut first_progress_ms: Option<u64> = None;
        let mut last_progress_ms: Option<u64> = None;
        let mut chat_finished = false;
        let mut forwarded = false;
        let mut done = false;
        while !done {
            enum StreamWait<T> {
                Timeout,
                Heartbeat,
                Chunk(T),
            }
            let wait = tokio::select! {
                biased;
                _ = tokio::time::sleep_until(deadline) => StreamWait::Timeout,
                chunk = bytes_stream.next() => StreamWait::Chunk(chunk),
                _ = tokio::time::sleep_until(next_progress_report) => StreamWait::Heartbeat,
            };
            let chunk = match wait {
                StreamWait::Heartbeat => {
                    let now = tokio::time::Instant::now();
                    let progress = serde_json::json!({
                        "phase": "stream_progress",
                        "attempt": attempt_no,
                        "elapsed_ms": now.saturating_duration_since(attempt_started).as_millis() as u64,
                        "semantic_frames": semantic_frames,
                        "idle_frames": idle_frames,
                        "sse_bytes": sse_bytes,
                        "first_progress_ms": first_progress_ms,
                        "last_progress_ms": last_progress_ms,
                    });
                    if tx.send(Ok(Event::Telemetry(progress))).await.is_err() {
                        return Ok(());
                    }
                    next_progress_report = now + self.progress_report_interval;
                    continue;
                }
                StreamWait::Timeout if chat_finished => {
                    // OpenAI Chat already emitted a non-empty `finish_reason`; trailing
                    // `[DONE]`/EOF stalled past the short tail window, so finalize the
                    // completed reply directly without parsing partial trailing fragments.
                    break;
                }
                StreamWait::Timeout => {
                    if forwarded {
                        return Err(Error::StreamIdle.into());
                    }
                    return Err(Error::Interrupted(format!(
                        "provider SSE stream timed out (no semantic progress; semantic_frames={semantic_frames}, idle_frames={idle_frames}, sse_bytes={sse_bytes})"
                    ))
                    .into());
                }
                StreamWait::Chunk(Some(Ok(chunk))) => {
                    sse_bytes = sse_bytes.saturating_add(chunk.len());
                    Some(chunk)
                }
                StreamWait::Chunk(Some(Err(_))) if chat_finished => {
                    // Transport closed/reset after `finish_reason` was already received;
                    // preserve the completed reply rather than retrying the whole turn.
                    break;
                }
                StreamWait::Chunk(Some(Err(err))) => {
                    let mapped =
                        self.redact_error_with_token(http_error(err), vertex_token.as_deref());
                    if forwarded && mapped.is_retryable() {
                        return Err(Error::StreamAborted(mapped.to_string()).into());
                    }
                    return Err(mapped.into());
                }
                StreamWait::Chunk(None) => None,
            };
            let eof = match chunk {
                Some(chunk) => {
                    if let Err(err) = sse.push(&chunk, &mut frames) {
                        let err = if forwarded && err.is_retryable() {
                            Error::StreamAborted(err.to_string())
                        } else {
                            err
                        };
                        return Err(err.into());
                    }
                    false
                }
                None => {
                    if let Err(err) = sse.finish(&mut frames) {
                        if chat_finished {
                            // Final incomplete line after `finish_reason` ended mid-UTF-8;
                            // preserve the already-completed Chat reply.
                            break;
                        }
                        let err = if forwarded && err.is_retryable() {
                            Error::StreamAborted(err.to_string())
                        } else {
                            err
                        };
                        return Err(err.into());
                    }
                    true
                }
            };
            for frame in frames.drain(..) {
                if frame.data.trim() == "[DONE]" {
                    done = true;
                    break;
                }
                let value: Value = match serde_json::from_str(&frame.data) {
                    Ok(value) => value,
                    Err(_) if eof && chat_finished => {
                        // Partial trailing usage fragment at EOF after a complete Chat reply:
                        // preserve the completed reply rather than failing the turn.
                        done = true;
                        break;
                    }
                    Err(e) => {
                        let raw = if forwarded {
                            Error::StreamAborted(format!("incomplete SSE data: {e}"))
                        } else {
                            Error::Interrupted(format!("incomplete SSE data: {e}"))
                        };
                        return Err(self
                            .redact_error_with_token(raw, vertex_token.as_deref())
                            .into());
                    }
                };
                let event_type = value
                    .get("type")
                    .and_then(Value::as_str)
                    .filter(|t| !t.is_empty())
                    .or(frame.event.as_deref());
                let stream_stop = match self.protocol {
                    Protocol::Anthropic | Protocol::VertexAnthropic => {
                        event_type == Some("message_stop")
                    }
                    Protocol::OpenAiResponses => {
                        matches!(
                            event_type,
                            Some("response.completed" | "response.incomplete")
                        )
                    }
                    _ => false,
                };
                let before_progress = decoder.progress_units();
                let events = decoder
                    .push_with_event(self.protocol, frame.event.as_deref(), &value)
                    .map_err(|error| {
                        self.redact_error_with_token(error, vertex_token.as_deref())
                    })?;
                let progressed = decoder.progress_units() > before_progress;
                let now = tokio::time::Instant::now();
                if self.protocol == Protocol::OpenAi && decoder.has_stop_reason() && !chat_finished
                {
                    chat_finished = true;
                    deadline = deadline.min(now + self.chat_finish_tail_timeout);
                }
                if progressed && event_type != Some("ping") {
                    semantic_frames += 1;
                    let rel_ms = now.saturating_duration_since(attempt_started).as_millis() as u64;
                    first_progress_ms.get_or_insert(rel_ms);
                    last_progress_ms = Some(rel_ms);
                    if chat_finished {
                        deadline = deadline.min(now + self.chat_finish_tail_timeout);
                    } else {
                        deadline = now + self.stream_idle_timeout;
                    }
                } else {
                    idle_frames += 1;
                }
                for event in events {
                    if matches!(
                        event,
                        Event::TextDelta(_) | Event::ReasoningDelta(_) | Event::ToolCall(_)
                    ) {
                        forwarded = true;
                    }
                    if tx.send(Ok(event)).await.is_err() {
                        return Ok(());
                    }
                }
                if stream_stop {
                    done = true;
                    break;
                }
            }
            if eof {
                break;
            }
        }
        for event in decoder.finish().map_err(|error| {
            let redacted = self.redact_error_with_token(error, vertex_token.as_deref());
            if forwarded && redacted.is_retryable() {
                Error::StreamAborted(redacted.to_string())
            } else {
                redacted
            }
        })? {
            if tx.send(Ok(event)).await.is_err() {
                return Ok(());
            }
        }
        Ok(())
    }

    /// Return the underlying [`crate::oasp::OaspProvider`] when this provider
    /// speaks `Protocol::Oasp` (for L1 group orchestration or epoch inspection).
    pub fn oasp(&self) -> Option<&Arc<crate::oasp::OaspProvider>> {
        self.oasp.as_ref()
    }

    fn redact_with_token(&self, message: &str, token: Option<&str>) -> String {
        let mut out = crate::redact_secrets(&self.endpoint, self.api_key.as_deref(), message);
        if let Some(auth) = &self.vertex_auth {
            out = auth.redact(&out);
        }
        if let Some(token) = token.filter(|t| !t.is_empty()) {
            out = out.replace(token, "[redacted]");
        }
        out
    }

    fn redact_error(&self, error: Error) -> Error {
        self.redact_error_with_token(error, None)
    }

    fn redact_error_with_token(&self, error: Error, token: Option<&str>) -> Error {
        match error {
            Error::Http { status, message } => Error::Http {
                status,
                message: self.redact_with_token(&message, token),
            },
            Error::Interrupted(message) => {
                Error::Interrupted(self.redact_with_token(&message, token))
            }
            Error::StreamIdle => Error::StreamIdle,
            Error::StreamAborted(message) => {
                Error::StreamAborted(self.redact_with_token(&message, token))
            }
            Error::Protocol(message) => Error::Protocol(self.redact_with_token(&message, token)),
        }
    }

    fn resolve_output_budget(&self, options: &mut crate::Options) {
        if options.max_output_tokens == 0 {
            options.max_output_tokens = self.default_max_output_tokens().unwrap_or_default();
        }
    }

    async fn run(&self, mut request: Request, tx: &mpsc::Sender<Result<Event, Error>>) {
        self.resolve_output_budget(&mut request.options);
        if let Some(oasp) = &self.oasp {
            let mut n = 0usize;
            loop {
                let result = oasp.attempt(&request, tx).await;
                let (error, retry_after) = match result {
                    Ok(()) => return,
                    Err((error, retry_after)) => (self.redact_error(error), retry_after),
                };
                if !error.is_retryable() || n >= max_retries_for(&error, self.overload_retries) {
                    let _ = tx.send(Err(error)).await;
                    return;
                }
                if tx.send(Ok(Event::Reset)).await.is_err() {
                    return;
                }
                let delay = retry_delay(&error, n, retry_after, self.retry_base_delay);
                tokio::select! {
                    _ = tx.closed() => return,
                    _ = sleep(delay) => {}
                }
                n += 1;
            }
        }
        let mut body = wire::request_on_route(
            self.protocol,
            Arc::clone(&self.model),
            &request,
            self.official,
        );
        let mut req_bytes = body.to_string().len();
        let mut n = 0usize;
        let mut attempt_no = 0usize;
        let mut vertex_auth_retried = false;
        loop {
            let mut attempt_started = tokio::time::Instant::now();
            attempt_no += 1;
            let mut result = self.attempt(&body, req_bytes, attempt_no, tx).await;
            // If a cached Vertex OAuth token was revoked/expired early, `attempt`
            // already invalidated the cache: record this attempt's error and retry once immediately.
            if !vertex_auth_retried
                && let Err(AttemptError {
                    error,
                    retry_vertex_auth: true,
                    ..
                }) = &result
            {
                let err_telemetry = serde_json::json!({
                    "phase": "attempt_error",
                    "attempt": attempt_no,
                    "error_kind": error_kind(error),
                    "status": error_status(error),
                    "retryable": true,
                    "retry_delay_ms": 0u64,
                    "elapsed_ms": attempt_started.elapsed().as_millis() as u64,
                });
                if tx.send(Ok(Event::Telemetry(err_telemetry))).await.is_err() {
                    return;
                }
                vertex_auth_retried = true;
                attempt_started = tokio::time::Instant::now();
                attempt_no += 1;
                result = self.attempt(&body, req_bytes, attempt_no, tx).await;
            }
            let has_medium_effort =
                body["reasoning_effort"] == "medium" || body["reasoning"]["effort"] == "medium";
            if has_medium_effort
                && let Err(AttemptError {
                    error:
                        ref error @ Error::Http {
                            status: 400 | 422,
                            ref message,
                        },
                    ..
                }) = result
                && {
                    let lower = message.to_ascii_lowercase();
                    (lower.contains("reasoning effort")
                        || lower.contains("reasoning_effort")
                        || lower.contains("reasoning.effort"))
                        && lower.contains("xhigh")
                        && lower.contains("medium")
                }
            {
                let err_telemetry = serde_json::json!({
                    "phase": "attempt_error",
                    "attempt": attempt_no,
                    "error_kind": error_kind(error),
                    "status": error_status(error),
                    "retryable": true,
                    "retry_delay_ms": 0u64,
                    "elapsed_ms": attempt_started.elapsed().as_millis() as u64,
                });
                if tx.send(Ok(Event::Telemetry(err_telemetry))).await.is_err() {
                    return;
                }
                // Some compatible endpoints only offer off, low, high and xhigh.
                if body["reasoning_effort"] == "medium" {
                    body["reasoning_effort"] = Value::from("high");
                } else {
                    body["reasoning"]["effort"] = Value::from("high");
                }
                req_bytes = body.to_string().len();
                attempt_started = tokio::time::Instant::now();
                attempt_no += 1;
                result = self.attempt(&body, req_bytes, attempt_no, tx).await;
            }
            let AttemptError {
                error, retry_after, ..
            } = match result {
                Ok(()) => return,
                Err(attempt_err) => attempt_err,
            };
            let will_retry =
                error.is_retryable() && n < max_retries_for(&error, self.overload_retries);
            let delay =
                will_retry.then(|| retry_delay(&error, n, retry_after, self.retry_base_delay));
            let err_telemetry = serde_json::json!({
                "phase": "attempt_error",
                "attempt": attempt_no,
                "error_kind": error_kind(&error),
                "status": error_status(&error),
                "retryable": will_retry,
                "retry_delay_ms": delay.map(|d| d.as_millis() as u64),
                "elapsed_ms": attempt_started.elapsed().as_millis() as u64,
            });
            if tx.send(Ok(Event::Telemetry(err_telemetry))).await.is_err() {
                return;
            }
            let Some(delay) = delay else {
                let _ = tx.send(Err(error)).await;
                return;
            };
            if tx.send(Ok(Event::Reset)).await.is_err() {
                return;
            }
            tokio::select! {
                _ = tx.closed() => return,
                _ = sleep(delay) => {}
            }
            n += 1;
        }
    }
}

impl LlmProvider for HttpProvider {
    fn model_limits(&self) -> BoxFuture<'_, Option<crate::ModelLimits>> {
        Box::pin(async move {
            Some(match self.oasp.as_deref() {
                Some(oasp) => oasp.model_limits().await,
                None => {
                    let id = crate::catalog_model_id(self.endpoint.as_str(), &self.model);
                    crate::model_limits(&id).unwrap_or_default()
                }
            })
        })
    }

    fn default_max_output_tokens(&self) -> Option<u32> {
        let id = crate::catalog_model_id(self.endpoint.as_str(), &self.model);
        crate::model_limits(&id).map(crate::ModelLimits::default_max_output_tokens)
    }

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

    fn control(&self) -> Option<&dyn crate::SessionControl> {
        let oasp = self.oasp.as_deref()?;
        Some(oasp)
    }
}

struct SseFrame {
    event: Option<String>,
    data: String,
}

/// Bounded WHATWG-compliant SSE frame parser over raw HTTP response chunks.
#[derive(Default)]
struct SseParser {
    started: bool,
    line_buf: Vec<u8>,
    event_name: Option<String>,
    data_buf: String,
    has_data: bool,
}

impl SseParser {
    fn push(&mut self, chunk: &[u8], out: &mut Vec<SseFrame>) -> Result<(), Error> {
        let mut rest = chunk;
        while !rest.is_empty() {
            if let Some(nl) = rest.iter().position(|&b| b == b'\n') {
                let segment = &rest[..nl];
                let added = segment.strip_suffix(b"\r").unwrap_or(segment).len();
                if self.line_buf.len().saturating_add(added) > MAX_SSE_LINE_BYTES {
                    return Err(Error::Protocol(format!(
                        "SSE line exceeded {MAX_SSE_LINE_BYTES} byte limit"
                    )));
                }
                self.line_buf.extend_from_slice(segment);
                rest = &rest[nl + 1..];
                self.process_line(out)?;
                self.line_buf.clear();
            } else {
                if self.line_buf.len().saturating_add(rest.len()) > MAX_SSE_LINE_BYTES {
                    return Err(Error::Protocol(format!(
                        "SSE line exceeded {MAX_SSE_LINE_BYTES} byte limit"
                    )));
                }
                self.line_buf.extend_from_slice(rest);
                break;
            }
        }
        Ok(())
    }

    fn finish(&mut self, out: &mut Vec<SseFrame>) -> Result<(), Error> {
        if !self.line_buf.is_empty() {
            self.process_line(out)?;
            self.line_buf.clear();
        }
        self.flush_event(out);
        Ok(())
    }

    fn process_line(&mut self, out: &mut Vec<SseFrame>) -> Result<(), Error> {
        let raw = self.line_buf.strip_suffix(b"\r").unwrap_or(&self.line_buf);
        let mut line = std::str::from_utf8(raw)
            .map_err(|_| Error::Interrupted("invalid UTF-8 in SSE stream".into()))?;
        if !self.started {
            self.started = true;
            line = line.strip_prefix('\u{feff}').unwrap_or(line);
        }
        if line.is_empty() {
            self.flush_event(out);
            return Ok(());
        }
        if line.starts_with(':') {
            return Ok(());
        }
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        if field == "event" {
            self.event_name = (!value.is_empty()).then(|| value.to_owned());
        } else if field == "data" {
            let extra = usize::from(self.has_data) + value.len();
            if self.data_buf.len().saturating_add(extra) > MAX_SSE_EVENT_BYTES {
                return Err(Error::Protocol(format!(
                    "SSE event exceeded {MAX_SSE_EVENT_BYTES} byte limit"
                )));
            }
            if self.has_data {
                self.data_buf.push('\n');
            }
            self.data_buf.push_str(value);
            self.has_data = true;
        }
        Ok(())
    }

    fn flush_event(&mut self, out: &mut Vec<SseFrame>) {
        let event = self.event_name.take();
        if !self.has_data {
            return;
        }
        self.has_data = false;
        let data = std::mem::take(&mut self.data_buf);
        if !data.trim().is_empty() {
            out.push(SseFrame { event, data });
        }
    }
}

fn format_reqwest_error(error: &reqwest::Error) -> String {
    let mut msg = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let piece = cause.to_string();
        if !piece.is_empty() && !msg.contains(&piece) {
            msg.push_str(": ");
            msg.push_str(&piece);
        }
        source = cause.source();
    }
    msg
}

fn http_error(error: reqwest::Error) -> Error {
    let cleaned = error.without_url();
    if cleaned.is_builder() {
        Error::Protocol(format_reqwest_error(&cleaned))
    } else {
        let kind = if cleaned.is_timeout() {
            "timeout"
        } else if cleaned.is_connect() {
            "connect"
        } else if cleaned.is_body() {
            "body"
        } else if cleaned.is_decode() {
            "decode"
        } else {
            "request"
        };
        Error::Interrupted(format!("{kind}: {}", format_reqwest_error(&cleaned)))
    }
}

fn error_status(error: &Error) -> Option<u16> {
    match error {
        Error::Http { status, .. } => Some(*status),
        _ => None,
    }
}

fn error_kind(error: &Error) -> &'static str {
    match error {
        Error::Http {
            status: 429 | 529, ..
        } => "overload",
        Error::Http {
            status: 500..=599, ..
        } => "http_5xx",
        Error::Http {
            status: 400..=499, ..
        } => "http_4xx",
        Error::Http { .. } => "http",
        Error::Protocol(_) => "protocol",
        Error::StreamIdle => "timeout",
        Error::StreamAborted(_) => "stream_aborted",
        Error::Interrupted(msg) => {
            if msg.starts_with("timeout:") || msg.contains("timed out") {
                "timeout"
            } else if msg.starts_with("connect:") {
                "connect"
            } else if msg.starts_with("body:") {
                "body"
            } else if msg.starts_with("decode:") || msg.contains("incomplete SSE") {
                "decode"
            } else {
                "interrupted"
            }
        }
    }
}

fn is_overload(error: &Error) -> bool {
    matches!(
        error,
        Error::Http {
            status: 429 | 529,
            ..
        }
    )
}

fn max_retries_for(error: &Error, overload_retries: usize) -> usize {
    if is_overload(error) {
        overload_retries
    } else {
        TRANSIENT_MAX_RETRIES
    }
}

fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    parse_retry_after_at(headers, SystemTime::now())
}

fn parse_retry_after_at(headers: &HeaderMap, now: SystemTime) -> Option<Duration> {
    if let Some(raw) = headers.get("retry-after-ms").and_then(|v| v.to_str().ok())
        && let Ok(ms) = raw.trim().parse::<f64>()
        && ms.is_finite()
        && ms >= 0.0
    {
        return Some(Duration::from_secs_f64(
            (ms / 1000.0).min(MAX_RETRY_AFTER_SECS),
        ));
    }
    let raw = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(secs) = raw.parse::<f64>() {
        if !secs.is_finite() || secs < 0.0 {
            return None;
        }
        return Some(Duration::from_secs_f64(secs.min(MAX_RETRY_AFTER_SECS)));
    }
    let target = parse_http_date_unix_secs(raw)?;
    let now_secs = now.duration_since(UNIX_EPOCH).ok()?.as_secs();
    let delta = target.saturating_sub(now_secs);
    Some(Duration::from_secs(delta).min(MAX_RETRY_AFTER))
}

/// Parse an RFC 7231 IMF-fixdate (`Sun, 06 Nov 1994 08:49:37 GMT`) into Unix epoch seconds.
fn parse_http_date_unix_secs(raw: &str) -> Option<u64> {
    let parts: Vec<&str> = raw.split_whitespace().collect();
    if parts.len() != 6 || !parts[0].ends_with(',') || !parts[5].eq_ignore_ascii_case("GMT") {
        return None;
    }
    let day: u32 = parts[1].parse().ok()?;
    let month: u32 = match parts[2] {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year: i64 = parts[3].parse().ok()?;
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let max_day = match month {
        2 => {
            if leap {
                29
            } else {
                28
            }
        }
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    if !(1970..=9999).contains(&year) || !(1..=max_day).contains(&day) {
        return None;
    }
    let mut hms = parts[4].split(':');
    let hour: u64 = hms.next()?.parse().ok()?;
    let min: u64 = hms.next()?.parse().ok()?;
    let sec: u64 = hms.next()?.parse().ok()?;
    if hms.next().is_some() || hour > 23 || min > 59 || sec > 60 {
        return None;
    }
    // Howard Hinnant's civil-from-days inverse (UTC days since 1970-01-01).
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + u64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe as i64 - 719_468;
    let days = u64::try_from(days).ok()?;
    Some(days * 86_400 + hour * 3_600 + min * 60 + sec)
}

fn jitter_permille() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    let step = JITTER_COUNTER.fetch_add(1, Ordering::Relaxed);
    // +0..=25% jitter (0..=250 permille) without external RNG dependencies.
    nanos.wrapping_add(step.wrapping_mul(131)) % 251
}

fn retry_delay(
    error: &Error,
    attempt: usize,
    retry_after: Option<Duration>,
    base_delay: Duration,
) -> Duration {
    let factor = if is_overload(error) {
        (1u32 << attempt.min(5)).min(OVERLOAD_MAX_BACKOFF_FACTOR)
    } else {
        1u32 << attempt.min(2)
    };
    let base = base_delay.saturating_mul(factor);
    let jitter_ns = (base.as_nanos() * u128::from(jitter_permille())) / 1000;
    let jittered = base + Duration::from_nanos(jitter_ns as u64);
    jittered
        .max(retry_after.unwrap_or(Duration::ZERO))
        .min(MAX_RETRY_AFTER)
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_tls;

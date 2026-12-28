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
                    return Err(self
                        .redact_error_with_token(http_error(err), vertex_token.as_deref())
                        .into());
                }
                StreamWait::Chunk(None) => None,
            };
            let eof = match chunk {
                Some(chunk) => {
                    sse.push(&chunk, &mut frames)?;
                    false
                }
                None => {
                    if let Err(err) = sse.finish(&mut frames) {
                        if chat_finished {
                            // Final incomplete line after `finish_reason` ended mid-UTF-8;
                            // preserve the already-completed Chat reply.
                            break;
                        }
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
                        return Err(self
                            .redact_error_with_token(
                                Error::Interrupted(format!("incomplete SSE data: {e}")),
                                vertex_token.as_deref(),
                            )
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
        for event in decoder
            .finish()
            .map_err(|error| self.redact_error_with_token(error, vertex_token.as_deref()))?
        {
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
mod tests {
    use std::sync::atomic::AtomicUsize;

    use reqwest::header::{HeaderName, HeaderValue};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    use super::*;
    use crate::{Message, Options, Role, StopReason};

    #[test]
    fn direct_route_defaults_match_the_catalog_without_rewriting_model_ids() {
        for suffix in [
            "",
            "/v1/",
            "/v1/chat/completions",
            "/v1/chat/completions?test=1",
        ] {
            let url = format!("https://api.orcarouter.ai{suffix}");
            let model = "kimi/kimi-k2.6";
            assert_eq!(
                crate::catalog_model_id(&url, model),
                "orcarouter/kimi/kimi-k2.6"
            );
            let provider = HttpProvider::new(Protocol::OpenAi, &url, None, model).unwrap();
            let mut options = Options::default();
            provider.resolve_output_budget(&mut options);
            assert_eq!(options.max_output_tokens, 32_768);
            assert_eq!(provider.model.as_ref(), model);
            options.max_output_tokens = 12_345;
            provider.resolve_output_budget(&mut options);
            assert_eq!(options.max_output_tokens, 12_345);
        }
        let id = crate::catalog_model_id(
            "https://openrouter.ai/api/v1/chat/completions",
            "minimax/minimax-m4",
        );
        assert_eq!(crate::model_limits(&id).unwrap().max_output_tokens, 524_288);
        for url in [
            "https://api.orcarouter.ai/proxy/v1/chat/completions",
            "https://api.orcarouter.ai:444/v1",
            "https://api.orcarouter.ai.example.org/v1",
        ] {
            assert_eq!(
                crate::catalog_model_id(url, "kimi/kimi-k2.6"),
                "kimi/kimi-k2.6"
            );
        }
        for (url, id) in [
            ("https://api.anthropic.com/v1/messages", "anthropic/m"),
            ("https://api.openai.com/v1/responses", "openai/m"),
            ("wss://infer.gaac.cloud/v1/oasp/ws", "gaac/m"),
            (
                "https://openrouter.ai/api/v1/chat/completions",
                "openrouter/m",
            ),
        ] {
            assert_eq!(crate::catalog_model_id(url, "m"), id);
        }
    }

    #[test]
    fn parse_retry_after_and_max_retries_policy() {
        let mut h = HeaderMap::new();
        assert_eq!(parse_retry_after(&h), None);

        h.insert(RETRY_AFTER, HeaderValue::from_static("5"));
        assert_eq!(parse_retry_after(&h), Some(Duration::from_secs(5)));

        h.insert(RETRY_AFTER, HeaderValue::from_static("1.5"));
        assert_eq!(parse_retry_after(&h), Some(Duration::from_millis(1500)));

        h.insert(RETRY_AFTER, HeaderValue::from_static("120"));
        assert_eq!(parse_retry_after(&h), Some(Duration::from_secs(30)));

        h.insert(RETRY_AFTER, HeaderValue::from_static("not-a-number"));
        assert_eq!(parse_retry_after(&h), None);

        h.insert(RETRY_AFTER, HeaderValue::from_static("-3"));
        assert_eq!(parse_retry_after(&h), None);

        let ms_header = HeaderName::from_static("retry-after-ms");
        h.insert(ms_header.clone(), HeaderValue::from_static("250"));
        assert_eq!(parse_retry_after(&h), Some(Duration::from_millis(250)));

        h.insert(ms_header, HeaderValue::from_static("99999"));
        assert_eq!(parse_retry_after(&h), Some(Duration::from_secs(30)));

        // RFC 7231 IMF-fixdate Retry-After parsing (delta + clamping + past dates + invalid dates)
        let mut date_hdr = HeaderMap::new();
        let base = UNIX_EPOCH + Duration::from_secs(1_760_000_000); // Thu, 09 Oct 2025 08:53:20 GMT
        date_hdr.insert(
            RETRY_AFTER,
            HeaderValue::from_static("Thu, 09 Oct 2025 08:53:32 GMT"),
        );
        assert_eq!(
            parse_retry_after_at(&date_hdr, base),
            Some(Duration::from_secs(12))
        );
        date_hdr.insert(
            RETRY_AFTER,
            HeaderValue::from_static("Thu, 09 Oct 2025 08:55:00 GMT"),
        );
        assert_eq!(
            parse_retry_after_at(&date_hdr, base),
            Some(Duration::from_secs(30))
        );
        date_hdr.insert(
            RETRY_AFTER,
            HeaderValue::from_static("Wed, 21 Oct 2015 07:28:00 GMT"),
        );
        assert_eq!(parse_retry_after_at(&date_hdr, base), Some(Duration::ZERO));
        date_hdr.insert(
            RETRY_AFTER,
            HeaderValue::from_static("Sun, 31 Feb 2025 08:00:00 GMT"),
        );
        assert_eq!(parse_retry_after_at(&date_hdr, base), None);

        // Gemini endpoint must not duplicate ?alt=sse when already present.
        let gemini = HttpProvider::new(
            Protocol::Gemini,
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-3-pro:streamGenerateContent?alt=sse",
            Some("k".into()),
            "models/gemini-3-pro",
        )
        .unwrap();
        let alt_count = gemini
            .endpoint
            .query_pairs()
            .filter(|(k, _)| k == "alt")
            .count();
        assert_eq!(alt_count, 1);

        // Legacy Gemini /v1beta/openai URLs normalize cleanly to native /v1beta.
        let legacy_gemini = HttpProvider::new(
            Protocol::Gemini,
            "https://generativelanguage.googleapis.com/v1beta/openai",
            Some("k".into()),
            "gemini-2.5-pro",
        )
        .unwrap();
        assert_eq!(
            legacy_gemini.endpoint.as_str(),
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse"
        );

        assert_eq!(
            max_retries_for(
                &Error::Http {
                    status: 429,
                    message: "rate limited".into()
                },
                OVERLOAD_MAX_RETRIES,
            ),
            7
        );
        assert_eq!(
            max_retries_for(
                &Error::Http {
                    status: 529,
                    message: "overloaded".into()
                },
                2,
            ),
            2
        );
        assert_eq!(
            max_retries_for(
                &Error::Http {
                    status: 500,
                    message: "internal".into()
                },
                OVERLOAD_MAX_RETRIES,
            ),
            3
        );
        assert_eq!(
            max_retries_for(
                &Error::Http {
                    status: 499,
                    message: "closed".into()
                },
                OVERLOAD_MAX_RETRIES,
            ),
            3
        );
        assert_eq!(
            max_retries_for(&Error::Interrupted("eof".into()), OVERLOAD_MAX_RETRIES),
            3
        );
    }

    async fn spawn_mock_http_server(
        responses: Vec<String>,
    ) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_cl = hits.clone();
        let server = tokio::spawn(async move {
            for resp in responses {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                hits_cl.fetch_add(1, Ordering::SeqCst);
                let mut buf = vec![0u8; 4096];
                let _ = socket.read(&mut buf).await;
                let _ = socket.write_all(resp.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        (format!("http://{addr}"), hits, server)
    }

    fn sample_request() -> Request {
        Request {
            system: "sys".into(),
            messages: vec![Message::text(Role::User, "hi")],
            tools: Vec::new(),
            options: Options {
                max_output_tokens: 128,
                ..Options::default()
            },
            context_id: None,
        }
    }

    #[tokio::test]
    async fn http_provider_survives_five_consecutive_529_and_fails_fast_on_403() {
        let overload_body = r#"{"type":"error","error":{"type":"overloaded"}}"#;
        let overload = format!(
            "HTTP/1.1 529 Overloaded\r\nRetry-After: 0\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            overload_body.len(),
            overload_body
        );
        let sse_body = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"survived\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let ok_resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            sse_body.len(),
            sse_body
        );

        let mut responses = vec![overload.to_owned(); 5];
        responses.push(ok_resp);
        let (base_url, hits, server) = spawn_mock_http_server(responses).await;

        let provider = HttpProvider::new(Protocol::OpenAi, &base_url, None, "test-model")
            .unwrap()
            .with_retry_base_delay(Duration::from_millis(1));
        let events: Vec<_> = provider.stream(sample_request()).collect().await;
        server.await.unwrap();

        assert_eq!(hits.load(Ordering::SeqCst), 6);
        let resets = events
            .iter()
            .filter(|e| matches!(e, Ok(Event::Reset)))
            .count();
        assert_eq!(resets, 5);
        // Only the attempt that was answered says how much it sent.
        let sent: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                Ok(Event::Telemetry(telemetry)) => telemetry["request_bytes"].as_u64(),
                _ => None,
            })
            .collect();
        assert!(sent.len() == 1 && sent[0] > 0, "{sent:?}");
        assert!(events.iter().any(|e| matches!(
            e,
            Ok(Event::Done {
                reason: StopReason::EndTurn,
                ..
            })
        )));

        // Non-retryable 403 must fail immediately on the first attempt.
        let forbidden = concat!(
            "HTTP/1.1 403 Forbidden\r\n",
            "Content-Length: 9\r\n",
            "Connection: close\r\n\r\n",
            "forbidden"
        );
        let (base_url_403, hits_403, server_403) =
            spawn_mock_http_server(vec![forbidden.to_owned()]).await;
        let provider_403 = HttpProvider::new(Protocol::OpenAi, &base_url_403, None, "test-model")
            .unwrap()
            .with_retry_base_delay(Duration::from_millis(1));
        let events_403: Vec<_> = provider_403.stream(sample_request()).collect().await;
        server_403.await.unwrap();

        assert_eq!(hits_403.load(Ordering::SeqCst), 1);
        assert!(matches!(
            events_403.last(),
            Some(Err(Error::Http { status: 403, .. }))
        ));
    }

    #[tokio::test]
    async fn with_overload_retries_fails_over_primary_fast_into_backup() {
        let overload_body = r#"{"type":"error","error":{"type":"overloaded"}}"#;
        let overload = format!(
            "HTTP/1.1 529 Overloaded\r\nRetry-After: 0\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            overload_body.len(),
            overload_body
        );
        let sse_body = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"from-backup\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let ok_resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            sse_body.len(),
            sse_body
        );

        // Primary returns 529 on all 3 attempts (1 initial + 2 retries), then FallbackProvider switches.
        let (primary_url, primary_hits, primary_srv) =
            spawn_mock_http_server(vec![overload; 3]).await;
        let (backup_url, backup_hits, backup_srv) = spawn_mock_http_server(vec![ok_resp]).await;

        let primary = HttpProvider::new(Protocol::OpenAi, &primary_url, None, "primary-model")
            .unwrap()
            .with_overload_retries(2)
            .with_retry_base_delay(Duration::from_millis(1));
        let backup = HttpProvider::new(Protocol::OpenAi, &backup_url, None, "backup-model")
            .unwrap()
            .with_retry_base_delay(Duration::from_millis(1));

        let fallback = crate::FallbackProvider::new(
            crate::NamedProvider::new("primary", Arc::new(primary)),
            vec![crate::NamedProvider::new("backup", Arc::new(backup))],
        );

        let events: Vec<_> = fallback.stream(sample_request()).collect().await;
        primary_srv.await.unwrap();
        backup_srv.await.unwrap();

        assert_eq!(primary_hits.load(Ordering::SeqCst), 3);
        assert_eq!(backup_hits.load(Ordering::SeqCst), 1);
        assert!(events.iter().any(|e| matches!(
            e,
            Ok(Event::TextDelta(text)) if text == "from-backup"
        )));
    }

    #[tokio::test]
    async fn sse_ignores_empty_data_keepalive_and_comments_and_flushes_eof() {
        let sse_body = concat!(
            "\u{feff}: keepalive comment\r\n\r\n",
            "data:\r\n\r\n",
            "data:    \n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\r\n\r\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}"
        );
        let ok_resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            sse_body.len(),
            sse_body
        );
        let (base_url, hits, server) = spawn_mock_http_server(vec![ok_resp]).await;
        let provider = HttpProvider::new(Protocol::OpenAi, &base_url, None, "test-model").unwrap();
        let events: Vec<_> = provider.stream(sample_request()).collect().await;
        server.await.unwrap();

        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(events.iter().all(Result::is_ok), "{events:?}");
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Ok(Event::TextDelta(t)) if t == "hello"))
        );
        assert!(events.iter().any(|e| matches!(
            e,
            Ok(Event::Done {
                reason: StopReason::EndTurn,
                ..
            })
        )));
    }

    #[tokio::test]
    async fn sse_rejects_oversized_line_without_oom() {
        let oversized = format!("data: {}", "a".repeat(MAX_SSE_LINE_BYTES + 128));
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            oversized.len(),
            oversized
        );
        let (base_url, hits, server) = spawn_mock_http_server(vec![resp]).await;
        let provider = HttpProvider::new(Protocol::OpenAi, &base_url, None, "test-model").unwrap();
        let events: Vec<_> = provider.stream(sample_request()).collect().await;
        server.await.unwrap();

        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(
            matches!(
                events.last(),
                Some(Err(Error::Protocol(msg))) if msg.contains("byte limit")
            ),
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn sse_semantic_idle_timeout_ignores_keepalives_and_anthropic_pings() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut buf = vec![0u8; 4096];
            let _ = socket.read(&mut buf).await;
            let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n";
            if socket.write_all(header.as_bytes()).await.is_err() {
                return;
            }
            for frame in [
                ": keepalive\n\n",
                "data:\n\n",
                "event: ping\ndata: {\"type\":\"ping\"}\n\n",
            ]
            .into_iter()
            .cycle()
            .take(40)
            {
                let chunk = format!("{:x}\r\n{}\r\n", frame.len(), frame);
                if socket.write_all(chunk.as_bytes()).await.is_err() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        });

        let provider =
            HttpProvider::new(Protocol::Anthropic, &format!("http://{addr}"), None, "test")
                .unwrap()
                .with_stream_idle_timeout(Duration::from_millis(90));
        let body = wire::request(provider.protocol, &provider.model, &sample_request(), false);
        let (tx, _rx) = mpsc::channel(16);
        let err = tokio::time::timeout(Duration::from_secs(2), provider.attempt(&body, 10, 1, &tx))
            .await
            .expect("semantic idle timeout must fire promptly")
            .expect_err("keepalive-only stream must time out");
        assert!(
            matches!(err.error, Error::Interrupted(ref msg) if msg.contains("timed out")),
            "{:?}",
            err.error
        );
        server.abort();
    }

    #[tokio::test]
    async fn mid_stream_error_redacts_url_query_and_api_key() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut buf = vec![0u8; 4096];
            let _ = socket.read(&mut buf).await;
            // Claim Content-Length: 500, send only partial body, then close socket.
            let resp = concat!(
                "HTTP/1.1 200 OK\r\n",
                "Content-Type: text/event-stream\r\n",
                "Content-Length: 500\r\n",
                "Connection: close\r\n\r\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"part\"}}]}\n\n"
            );
            let _ = socket.write_all(resp.as_bytes()).await;
            let _ = socket.shutdown().await;
        });

        let url = format!("http://{addr}/v1?api_key=url-query-secret-xyz");
        let provider = HttpProvider::new(
            Protocol::OpenAi,
            &url,
            Some("sk-header-secret-xyz".into()),
            "test-model",
        )
        .unwrap();
        let body = wire::request(provider.protocol, &provider.model, &sample_request(), false);
        let (tx, _rx) = mpsc::channel(16);
        let err = provider
            .attempt(&body, 10, 1, &tx)
            .await
            .expect_err("truncated body must error mid-stream");
        server.await.unwrap();

        let msg = err.error.to_string();
        assert!(!msg.contains("url-query-secret-xyz"), "leaked query: {msg}");
        assert!(!msg.contains("sk-header-secret-xyz"), "leaked key: {msg}");
    }

    #[test]
    fn openai_responses_endpoint_normalization_and_official_flag() {
        for (input, expected, official) in [
            (
                "https://api.openai.com",
                "https://api.openai.com/v1/responses",
                true,
            ),
            (
                "https://api.openai.com/",
                "https://api.openai.com/v1/responses",
                true,
            ),
            (
                "https://api.openai.com/v1",
                "https://api.openai.com/v1/responses",
                true,
            ),
            (
                "https://api.openai.com/v1/",
                "https://api.openai.com/v1/responses",
                true,
            ),
            (
                "https://api.openai.com/v1/responses",
                "https://api.openai.com/v1/responses",
                true,
            ),
            (
                "https://proxy.example.com/custom/v1",
                "https://proxy.example.com/custom/v1/responses",
                false,
            ),
            (
                "https://proxy.example.com/custom/responses",
                "https://proxy.example.com/custom/responses",
                false,
            ),
        ] {
            let p = HttpProvider::new(
                Protocol::OpenAiResponses,
                input,
                Some("sk-k".into()),
                "gpt-5",
            )
            .unwrap();
            assert_eq!(p.endpoint.as_str(), expected, "input={input}");
            assert_eq!(p.official, official, "input={input}");
        }
    }

    #[tokio::test]
    async fn openai_responses_end_to_end_sse_and_reasoning_effort_retry() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let captured_cl = captured.clone();

        let err_body = r#"{"error":{"message":"invalid reasoning.effort medium; supported: off, low, high, xhigh"}}"#;
        let bad_effort = format!(
            "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            err_body.len(),
            err_body
        );
        let sse_body = concat!(
            "event: response.created\n",
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\",\"status\":\"in_progress\"}}\n\n",
            "event: response.reasoning_summary_text.delta\n",
            "data: {\"type\":\"response.reasoning_summary_text.delta\",\"item_id\":\"rs_1\",\"delta\":\"Thinking...\"}\n\n",
            "event: response.output_text.delta\n",
            "data: {\"item_id\":\"msg_1\",\"delta\":\"Checking file.\"}\n\n",
            "event: response.output_item.added\n",
            "data: {\"type\":\"response.output_item.added\",\"item\":{\"id\":\"fc_1\",\"call_id\":\"call_42\",\"type\":\"function_call\",\"name\":\"read_file\",\"arguments\":\"\"}}\n\n",
            "event: response.function_call_arguments.delta\n",
            "data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_1\",\"delta\":\"{\\\"path\\\":\\\"README.md\\\"}\"}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"status\":\"completed\",\"usage\":{\"input_tokens\":100,\"input_tokens_details\":{\"cached_tokens\":40},\"output_tokens\":25}}}\n\n",
        );
        let ok_resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            sse_body.len(),
            sse_body
        );

        let server = tokio::spawn(async move {
            for resp in [bad_effort, ok_resp] {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 8192];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                captured_cl
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buf[..n]).into_owned());
                let _ = socket.write_all(resp.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });

        let mut req = sample_request();
        req.options.effort = Some(crate::Effort::Medium);
        req.tools = vec![crate::ToolSpec {
            name: "read_file".into(),
            description: "read a file".into(),
            parameters: serde_json::json!({"type": "object"}),
        }];

        let provider = HttpProvider::new(
            Protocol::OpenAiResponses,
            &format!("http://{addr}"),
            Some("sk-resp-token".into()),
            "gpt-5",
        )
        .unwrap()
        .with_retry_base_delay(Duration::from_millis(1));
        let events: Vec<_> = provider.stream(req).collect().await;
        server.await.unwrap();

        let requests = captured.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(
            requests[0].starts_with("POST /v1/responses HTTP/1.1\r\n"),
            "{}",
            requests[0]
        );
        assert!(
            requests[0]
                .to_ascii_lowercase()
                .contains("authorization: bearer sk-resp-token"),
            "{}",
            requests[0]
        );
        assert!(requests[0].contains("\"strict\":false"), "{}", requests[0]);
        assert!(
            requests[0].contains("\"effort\":\"medium\""),
            "{}",
            requests[0]
        );
        assert!(
            requests[1].contains("\"effort\":\"high\""),
            "{}",
            requests[1]
        );

        assert!(events.iter().all(Result::is_ok), "{events:?}");
        assert!(events.iter().any(|e| matches!(
            e,
            Ok(Event::ReasoningDelta(r)) if r == "Thinking..."
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            Ok(Event::TextDelta(t)) if t == "Checking file."
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            Ok(Event::Usage(u)) if u.input_tokens == 60 && u.cache_read_tokens == 40 && u.output_tokens == 25
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            Ok(Event::ToolCall(c)) if c.id == "call_42" && c.name == "read_file" && c.arguments["path"] == "README.md" && !c.invalid_arguments
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            Ok(Event::Done {
                reason: StopReason::ToolUse,
                ..
            })
        )));
    }

    async fn read_full_http_request(socket: &mut tokio::net::TcpStream) -> String {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        loop {
            let n = socket.read(&mut tmp).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let header_end = pos + 4;
                let headers = String::from_utf8_lossy(&buf[..header_end]);
                let content_len = headers
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                if buf.len() >= header_end + content_len {
                    break;
                }
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    async fn spawn_mock_oauth_server(token: &'static str) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let _ = read_full_http_request(&mut socket).await;
            let body =
                format!(r#"{{"access_token":"{token}","expires_in":3600,"token_type":"Bearer"}}"#);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = socket.write_all(resp.as_bytes()).await;
            let _ = socket.shutdown().await;
        });
        (format!("http://{addr}/token"), server)
    }

    #[tokio::test]
    async fn vertex_gemini_and_anthropic_end_to_end_streaming_and_redaction() {
        // Missing credential produces clear error.
        let missing = HttpProvider::new(
            Protocol::VertexGemini,
            "https://aiplatform.googleapis.com",
            None,
            "gemini-2.5-pro",
        )
        .err()
        .expect("VertexGemini without SA JSON must fail");
        assert!(missing.to_string().contains("VERTEX_SA_JSON"), "{missing}");

        // Security: production `HttpProvider::new` MUST refuse filesystem paths and
        // attacker-controlled `token_uri` values (SSRF / arbitrary host file read prevention).
        let dir = tempfile::tempdir().unwrap();
        let sa_path = dir.path().join("host-sa.json");
        let sa_official = crate::vertex::test_support::test_service_account_json(
            "https://oauth2.googleapis.com/token",
        );
        std::fs::write(&sa_path, &sa_official).unwrap();
        assert!(
            HttpProvider::new(
                Protocol::VertexGemini,
                "https://aiplatform.googleapis.com",
                Some(sa_path.to_string_lossy().into_owned()),
                "gemini-2.5-pro",
            )
            .is_err(),
            "HttpProvider::new must never read local SA file paths"
        );
        let bad_token_uri_sa = crate::vertex::test_support::test_service_account_json(
            "http://169.254.169.254/computeMetadata/v1/",
        );
        assert!(
            HttpProvider::new(
                Protocol::VertexGemini,
                "https://aiplatform.googleapis.com",
                Some(bad_token_uri_sa),
                "gemini-2.5-pro",
            )
            .is_err(),
            "HttpProvider::new must reject non-Google token_uri"
        );

        // Official flag is true on global and regional Vertex hosts.
        let official_provider = HttpProvider::new(
            Protocol::VertexAnthropic,
            "https://us-east5-aiplatform.googleapis.com",
            Some(sa_official),
            "claude-opus-4-6",
        )
        .unwrap();
        assert!(official_provider.official);

        // 1. End-to-end VertexGemini mock OAuth -> Bearer token -> Vertex SSE stream.
        let (oauth_url_g, oauth_srv_g) = spawn_mock_oauth_server("ya29.vertex-gemini-tok").await;
        let vertex_listener_g = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let vertex_addr_g = vertex_listener_g.local_addr().unwrap();
        let captured_g = Arc::new(std::sync::Mutex::new(String::new()));
        let captured_g_srv = captured_g.clone();
        let vertex_srv_g = tokio::spawn(async move {
            let (mut socket, _) = vertex_listener_g.accept().await.unwrap();
            let req = read_full_http_request(&mut socket).await;
            *captured_g_srv.lock().unwrap() = req;
            let sse = concat!(
                "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"from vertex gemini\"}]}}]}\n\n",
                "data: {\"candidates\":[{\"content\":{\"parts\":[]},\"finishReason\":\"STOP\"}]}\n\n"
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            let _ = socket.write_all(resp.as_bytes()).await;
            let _ = socket.shutdown().await;
        });

        let sa_g = crate::vertex::test_support::test_service_account_json(&oauth_url_g);
        let provider_g = HttpProvider::new_vertex_for_test(
            Protocol::VertexGemini,
            &format!("http://{vertex_addr_g}"),
            &sa_g,
            "models/gemini-2.5-pro",
        )
        .unwrap();
        assert!(!provider_g.official);
        let events_g: Vec<_> = provider_g.stream(sample_request()).collect().await;
        oauth_srv_g.await.unwrap();
        vertex_srv_g.await.unwrap();

        assert!(
            events_g
                .iter()
                .any(|e| matches!(e, Ok(Event::TextDelta(t)) if t == "from vertex gemini")),
            "{events_g:?}"
        );
        assert!(
            events_g.iter().any(|e| matches!(
                e,
                Ok(Event::Done {
                    reason: StopReason::EndTurn,
                    ..
                })
            )),
            "{events_g:?}"
        );
        let req_g = captured_g.lock().unwrap().clone();
        let (headers_g, _) = req_g.split_once("\r\n\r\n").unwrap();
        let first_line_g = headers_g.lines().next().unwrap();
        assert!(
            first_line_g.starts_with(
                "POST /v1/projects/test-gcp-project/locations/global/publishers/google/models/gemini-2.5-pro:streamGenerateContent?alt=sse "
            ),
            "unexpected VertexGemini request line: {first_line_g}"
        );
        let lower_headers_g = headers_g.to_ascii_lowercase();
        assert!(
            lower_headers_g.contains("authorization: bearer ya29.vertex-gemini-tok"),
            "{headers_g}"
        );
        assert!(!lower_headers_g.contains("x-goog-api-key"), "{headers_g}");
        assert!(!first_line_g.contains("key="), "{first_line_g}");

        // 2. End-to-end VertexAnthropic mock OAuth -> Bearer token -> Vertex SSE stream.
        let (oauth_url_a, oauth_srv_a) = spawn_mock_oauth_server("ya29.vertex-claude-tok").await;
        let vertex_listener_a = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let vertex_addr_a = vertex_listener_a.local_addr().unwrap();
        let captured_a = Arc::new(std::sync::Mutex::new(String::new()));
        let captured_a_srv = captured_a.clone();
        let vertex_srv_a = tokio::spawn(async move {
            let (mut socket, _) = vertex_listener_a.accept().await.unwrap();
            let req = read_full_http_request(&mut socket).await;
            *captured_a_srv.lock().unwrap() = req;
            let sse = concat!(
                "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":5}}}\n\n",
                "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"from vertex claude\"}}\n\n",
                "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":4}}\n\n",
                "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            let _ = socket.write_all(resp.as_bytes()).await;
            let _ = socket.shutdown().await;
        });

        let sa_a = crate::vertex::test_support::test_service_account_json(&oauth_url_a);
        let provider_a = HttpProvider::new_vertex_for_test(
            Protocol::VertexAnthropic,
            &format!("http://{vertex_addr_a}/v1/locations/us-east5"),
            &sa_a,
            "claude-sonnet-4-5@20250929",
        )
        .unwrap();
        let events_a: Vec<_> = provider_a.stream(sample_request()).collect().await;
        oauth_srv_a.await.unwrap();
        vertex_srv_a.await.unwrap();

        assert!(
            events_a
                .iter()
                .any(|e| matches!(e, Ok(Event::TextDelta(t)) if t == "from vertex claude")),
            "{events_a:?}"
        );
        assert!(
            events_a.iter().any(|e| matches!(
                e,
                Ok(Event::Done {
                    reason: StopReason::EndTurn,
                    ..
                })
            )),
            "{events_a:?}"
        );
        let req_a = captured_a.lock().unwrap().clone();
        let (headers_a, body_a) = req_a.split_once("\r\n\r\n").unwrap();
        let first_line_a = headers_a.lines().next().unwrap();
        assert!(
            first_line_a.starts_with(
                "POST /v1/projects/test-gcp-project/locations/us-east5/publishers/anthropic/models/claude-sonnet-4-5@20250929:streamRawPredict "
            ),
            "unexpected VertexAnthropic request line: {first_line_a}"
        );
        let lower_headers_a = headers_a.to_ascii_lowercase();
        assert!(
            lower_headers_a.contains("authorization: bearer ya29.vertex-claude-tok"),
            "{headers_a}"
        );
        assert!(!lower_headers_a.contains("x-api-key"), "{headers_a}");
        assert!(
            !lower_headers_a.contains("anthropic-version"),
            "{headers_a}"
        );
        let parsed_body_a: Value = serde_json::from_str(body_a).unwrap();
        assert_eq!(parsed_body_a["anthropic_version"], "vertex-2023-10-16");
        assert!(parsed_body_a.get("model").is_none());

        // 3. Vertex error body echoing Bearer token must be redacted.
        let (oauth_url_e, oauth_srv_e) = spawn_mock_oauth_server("ya29.secret-leak-check").await;
        let err_body = "denied for token ya29.secret-leak-check";
        let err_resp = format!(
            "HTTP/1.1 403 Forbidden\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            err_body.len(),
            err_body
        );
        let (err_base_url, _hits, err_srv) = spawn_mock_http_server(vec![err_resp]).await;
        let sa_e = crate::vertex::test_support::test_service_account_json(&oauth_url_e);
        let provider_e = HttpProvider::new_vertex_for_test(
            Protocol::VertexGemini,
            &err_base_url,
            &sa_e,
            "gemini-2.5-pro",
        )
        .unwrap();
        let events_e: Vec<_> = provider_e.stream(sample_request()).collect().await;
        oauth_srv_e.await.unwrap();
        err_srv.await.unwrap();
        let err_msg = events_e.last().unwrap().as_ref().unwrap_err().to_string();
        assert!(
            !err_msg.contains("ya29.secret-leak-check"),
            "bearer token leaked: {err_msg}"
        );
        assert!(err_msg.contains("[redacted]"), "{err_msg}");

        // 4. Cached Vertex token hitting HTTP 401 automatically invalidates, refreshes,
        //    and retries once seamlessly on the same turn.
        let oauth_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let oauth_addr = oauth_listener.local_addr().unwrap();
        let oauth_url = format!("http://{oauth_addr}/token");
        let oauth_srv = tokio::spawn(async move {
            for tok in ["ya29.cached-old", "ya29.fresh-new"] {
                let (mut socket, _) = oauth_listener.accept().await.unwrap();
                let _ = read_full_http_request(&mut socket).await;
                let body = format!(
                    r#"{{"access_token":"{tok}","expires_in":3600,"token_type":"Bearer"}}"#
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(resp.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        let ok_sse = concat!(
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"ok-after-refresh\"}]}}]}\n\n",
            "data: {\"candidates\":[{\"content\":{\"parts\":[]},\"finishReason\":\"STOP\"}]}\n\n"
        );
        let ok_resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            ok_sse.len(),
            ok_sse
        );
        let unauth_resp =
            "HTTP/1.1 401 Unauthorized\r\nContent-Length: 7\r\nConnection: close\r\n\r\nrevoked"
                .to_string();
        let (refresh_url, refresh_hits, refresh_srv) =
            spawn_mock_http_server(vec![ok_resp.clone(), unauth_resp, ok_resp]).await;
        let sa_r = crate::vertex::test_support::test_service_account_json(&oauth_url);
        let provider_r = HttpProvider::new_vertex_for_test(
            Protocol::VertexGemini,
            &refresh_url,
            &sa_r,
            "gemini-2.5-pro",
        )
        .unwrap();
        // Turn 1 populates the cache with `ya29.cached-old`.
        let ev1: Vec<_> = provider_r.stream(sample_request()).collect().await;
        assert!(
            ev1.iter()
                .any(|e| matches!(e, Ok(Event::TextDelta(t)) if t == "ok-after-refresh")),
            "{ev1:?}"
        );
        // Turn 2 sends cached token -> 401 -> auto-refreshes to `ya29.fresh-new` -> retries once -> 200 OK.
        let ev2: Vec<_> = provider_r.stream(sample_request()).collect().await;
        oauth_srv.await.unwrap();
        refresh_srv.await.unwrap();
        assert_eq!(refresh_hits.load(Ordering::SeqCst), 3);
        assert!(
            ev2.iter()
                .any(|e| matches!(e, Ok(Event::TextDelta(t)) if t == "ok-after-refresh")),
            "{ev2:?}"
        );
    }

    // ---- Pure-Rust ephemeral X.509 v3 DER cert helpers (aws-lc-rs, zero committed keys) ----

    fn der_tag(tag: u8, content: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        let len = content.len();
        if len < 0x80 {
            out.push(len as u8);
        } else if len <= 0xff {
            out.push(0x81);
            out.push(len as u8);
        } else {
            out.push(0x82);
            out.push((len >> 8) as u8);
            out.push((len & 0xff) as u8);
        }
        out.extend_from_slice(content);
        out
    }

    fn der_seq(parts: &[Vec<u8>]) -> Vec<u8> {
        let body: Vec<u8> = parts.iter().flat_map(|p| p.iter().copied()).collect();
        der_tag(0x30, &body)
    }

    fn der_set(parts: &[Vec<u8>]) -> Vec<u8> {
        let body: Vec<u8> = parts.iter().flat_map(|p| p.iter().copied()).collect();
        der_tag(0x31, &body)
    }

    fn der_bit_string(bytes: &[u8]) -> Vec<u8> {
        let mut body = Vec::with_capacity(bytes.len() + 1);
        body.push(0);
        body.extend_from_slice(bytes);
        der_tag(0x03, &body)
    }

    fn der_oid(encoded: &[u8]) -> Vec<u8> {
        der_tag(0x06, encoded)
    }

    fn der_int(bytes: &[u8]) -> Vec<u8> {
        der_tag(0x02, bytes)
    }

    fn der_name_cn(cn: &str) -> Vec<u8> {
        // OID 2.5.4.3 (commonName) = 55 04 03
        der_seq(&[der_set(&[der_seq(&[
            der_oid(&[0x55, 0x04, 0x03]),
            der_tag(0x0c, cn.as_bytes()),
        ])])])
    }

    fn der_p256_spki(pub_bytes: &[u8]) -> Vec<u8> {
        // id-ecPublicKey (1.2.840.10045.2.1) + prime256v1 (1.2.840.10045.3.1.7)
        der_seq(&[
            der_seq(&[
                der_oid(&[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01]),
                der_oid(&[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07]),
            ]),
            der_bit_string(pub_bytes),
        ])
    }

    fn der_ecdsa_sha256_alg() -> Vec<u8> {
        // ecdsa-with-SHA256 (1.2.840.10045.4.3.2)
        der_seq(&[der_oid(&[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02])])
    }

    fn der_validity() -> Vec<u8> {
        // 2020-01-01 .. 2099-01-01 (GeneralizedTime)
        der_seq(&[
            der_tag(0x18, b"20200101000000Z"),
            der_tag(0x18, b"20990101000000Z"),
        ])
    }

    fn sign_x509_cert(
        serial: u8,
        issuer_cn: &str,
        subject_cn: &str,
        subject_pub: &[u8],
        signer: &aws_lc_rs::signature::EcdsaKeyPair,
        is_ca: bool,
    ) -> Vec<u8> {
        let mut exts = Vec::new();
        // basicConstraints (2.5.29.19)
        let bc_val = if is_ca {
            der_seq(&[der_tag(0x01, &[0xff])])
        } else {
            der_seq(&[])
        };
        exts.push(der_seq(&[
            der_oid(&[0x55, 0x1d, 0x13]),
            der_tag(0x01, &[0xff]),
            der_tag(0x04, &bc_val),
        ]));
        if is_ca {
            // keyUsage (2.5.29.15): keyCertSign (bit 5 -> 0x04, 2 unused bits)
            let ku = der_tag(0x03, &[0x02, 0x04]);
            exts.push(der_seq(&[
                der_oid(&[0x55, 0x1d, 0x0f]),
                der_tag(0x01, &[0xff]),
                der_tag(0x04, &ku),
            ]));
        } else {
            // subjectAltName (2.5.29.17): DNS:localhost + IP:127.0.0.1
            let san = der_seq(&[der_tag(0x82, b"localhost"), der_tag(0x87, &[127, 0, 0, 1])]);
            exts.push(der_seq(&[
                der_oid(&[0x55, 0x1d, 0x11]),
                der_tag(0x04, &san),
            ]));
            // extendedKeyUsage (2.5.29.37): serverAuth (1.3.6.1.5.5.7.3.1)
            let eku = der_seq(&[der_oid(&[0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01])]);
            exts.push(der_seq(&[
                der_oid(&[0x55, 0x1d, 0x25]),
                der_tag(0x04, &eku),
            ]));
        }
        let tbs = der_seq(&[
            der_tag(0xa0, &der_int(&[0x02])), // v3
            der_int(&[serial]),
            der_ecdsa_sha256_alg(),
            der_name_cn(issuer_cn),
            der_validity(),
            der_name_cn(subject_cn),
            der_p256_spki(subject_pub),
            der_tag(0xa3, &der_seq(&exts)),
        ]);
        let rng = aws_lc_rs::rand::SystemRandom::new();
        let sig = signer.sign(&rng, &tbs).unwrap();
        der_seq(&[tbs, der_ecdsa_sha256_alg(), der_bit_string(sig.as_ref())])
    }

    fn pem_wrap(label: &str, der: &[u8]) -> String {
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode(der);
        let mut out = format!("-----BEGIN {label}-----\n");
        for chunk in b64.as_bytes().chunks(64) {
            out.push_str(std::str::from_utf8(chunk).unwrap());
            out.push('\n');
        }
        out.push_str(&format!("-----END {label}-----\n"));
        out
    }

    struct EphemeralPki {
        ca_pem: String,
        leaf_der: Vec<u8>,
        leaf_key_pkcs8_der: Vec<u8>,
    }

    fn generate_ephemeral_pki(ca_cn: &str) -> EphemeralPki {
        use aws_lc_rs::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair};
        let rng = aws_lc_rs::rand::SystemRandom::new();
        let ca_pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
        let ca_pair =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, ca_pkcs8.as_ref()).unwrap();
        let ca_der = sign_x509_cert(
            1,
            ca_cn,
            ca_cn,
            ca_pair.public_key().as_ref(),
            &ca_pair,
            true,
        );

        let leaf_pkcs8 =
            EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
        let leaf_pair =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, leaf_pkcs8.as_ref()).unwrap();
        let leaf_der = sign_x509_cert(
            2,
            ca_cn,
            "localhost",
            leaf_pair.public_key().as_ref(),
            &ca_pair,
            false,
        );
        EphemeralPki {
            ca_pem: pem_wrap("CERTIFICATE", &ca_der),
            leaf_der,
            leaf_key_pkcs8_der: leaf_pkcs8.as_ref().to_vec(),
        }
    }

    async fn spawn_https_ok_server(
        leaf_der: Vec<u8>,
        key_pkcs8_der: Vec<u8>,
    ) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let server_cfg = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(leaf_der)],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_pkcs8_der)),
            )
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_cfg));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            if let Ok((tcp, _)) = listener.accept().await
                && let Ok(mut tls) = acceptor.accept(tcp).await
            {
                let mut buf = [0u8; 1024];
                let _ = tls.read(&mut buf).await;
                let _ = tls
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await;
                let _ = tls.shutdown().await;
            }
        });
        (addr, task)
    }

    #[tokio::test]
    async fn tls_rootless_fallback_enterprise_ca_bad_cert_and_oasp_no_http_client() {
        // Subprocess runner avoids `unsafe { std::env::set_var }` while exercising real
        // process-level `SSL_CERT_FILE` / `SSL_CERT_DIR` loading in `rustls-platform-verifier`.
        if let Ok(mode) = std::env::var("OCTOS_TLS_CHILD_MODE") {
            match mode.as_str() {
                "rootless_fallback" => {
                    // Explicit `SSL_CERT_FILE` points nowhere so platform verifier returns
                    // "No CA certificates were loaded from the system", simulating a bare
                    // Linux container without `ca-certificates`. Enabling fallback must recover
                    // using `webpki-root-certs`, serve plain HTTP, and still reject untrusted HTTPS.
                    let client =
                        build_http_client_inner(|b| b.redirect(redirect::Policy::none()), true)
                            .expect(
                                "webpki-root-certs fallback must build client without system CAs",
                            );

                    let (http_url, _hits, http_srv) = spawn_mock_http_server(vec![
                        "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                            .into(),
                    ])
                    .await;
                    let resp = client.get(&http_url).send().await.unwrap();
                    assert_eq!(resp.status(), reqwest::StatusCode::OK);
                    http_srv.await.unwrap();

                    let untrusted = generate_ephemeral_pki("Untrusted Root");
                    let (https_addr, https_srv) =
                        spawn_https_ok_server(untrusted.leaf_der, untrusted.leaf_key_pkcs8_der)
                            .await;
                    let err = client
                        .get(format!("https://127.0.0.1:{}/", https_addr.port()))
                        .send()
                        .await
                        .expect_err("fallback roots must still reject untrusted TLS certs");
                    assert!(
                        !err.is_builder(),
                        "expected TLS handshake rejection, got: {err}"
                    );
                    https_srv.abort();
                }
                "explicit_broken_env_fails_closed" => {
                    // When the operator explicitly configures a broken SSL_CERT_FILE,
                    // `build_http_client` must fail closed instead of silently swapping in
                    // public Mozilla roots, and `http_error` must include the root cause.
                    let err = build_http_client(|b| b)
                        .expect_err("explicit broken SSL_CERT_FILE must fail closed");
                    assert!(is_missing_system_roots_error(&err), "{err:?}");
                    let formatted = http_error(err).to_string();
                    assert!(
                        formatted.contains("No CA certificates were loaded from the system"),
                        "diagnostic source missing: {formatted}"
                    );
                }
                "oasp_skips_http_client" => {
                    // Even with broken SSL_CERT_FILE, OASP UDS and WS must not build an HTTP client.
                    let uds = HttpProvider::new(
                        Protocol::Oasp,
                        "unix:///tmp/octos-oasp-test.sock",
                        None,
                        "qwen4",
                    )
                    .expect("OASP UDS must not require an HTTP client or CA bundle");
                    assert!(uds.client.is_none());
                    let ws =
                        HttpProvider::new(Protocol::Oasp, "ws://127.0.0.1:9999", None, "qwen4")
                            .expect("OASP WS must not require an HTTP client or CA bundle");
                    assert!(ws.client.is_none());
                }
                "enterprise_ca" => {
                    let leaf_der =
                        std::fs::read(std::env::var("OCTOS_TLS_GOOD_LEAF").unwrap()).unwrap();
                    let leaf_key =
                        std::fs::read(std::env::var("OCTOS_TLS_GOOD_KEY").unwrap()).unwrap();
                    let other_leaf =
                        std::fs::read(std::env::var("OCTOS_TLS_BAD_LEAF").unwrap()).unwrap();
                    let other_key =
                        std::fs::read(std::env::var("OCTOS_TLS_BAD_KEY").unwrap()).unwrap();

                    let client = build_http_client(|b| b.redirect(redirect::Policy::none()))
                        .expect("enterprise CA SSL_CERT_FILE must build client");

                    let (good_addr, good_srv) = spawn_https_ok_server(leaf_der, leaf_key).await;
                    let resp = client
                        .get(format!("https://127.0.0.1:{}/", good_addr.port()))
                        .send()
                        .await
                        .expect("client must trust leaf signed by enterprise CA");
                    assert_eq!(resp.status(), reqwest::StatusCode::OK);
                    good_srv.await.unwrap();

                    let (bad_addr, bad_srv) = spawn_https_ok_server(other_leaf, other_key).await;
                    let err = client
                        .get(format!("https://127.0.0.1:{}/", bad_addr.port()))
                        .send()
                        .await
                        .expect_err("client must reject leaf signed by a different CA");
                    assert!(!err.is_builder(), "expected TLS handshake failure: {err}");
                    bad_srv.abort();
                }
                other => panic!("unexpected OCTOS_TLS_CHILD_MODE: {other}"),
            }
            return;
        }

        // Compile the platform verifier cases everywhere. Only run them on
        // platforms that honor SSL_CERT_FILE instead of the system keychain.
        if cfg!(all(
            unix,
            not(target_os = "macos"),
            not(target_os = "android")
        )) {
            let exe = std::env::current_exe().unwrap();
            let test_name =
                "http::tests::tls_rootless_fallback_enterprise_ca_bad_cert_and_oasp_no_http_client";
            let dir = tempfile::tempdir().unwrap();
            let missing_file = dir.path().join("does-not-exist.pem");
            let missing_dir = dir.path().join("does-not-exist-dir");

            // 1-3: Linux-only platform-verifier env behavior (macOS/Windows use Keychain/CertStore).
            for mode in [
                "rootless_fallback",
                "explicit_broken_env_fails_closed",
                "oasp_skips_http_client",
            ] {
                let output = std::process::Command::new(&exe)
                    .args(["--exact", test_name, "--nocapture"])
                    .env("OCTOS_TLS_CHILD_MODE", mode)
                    .env("SSL_CERT_FILE", &missing_file)
                    .env("SSL_CERT_DIR", &missing_dir)
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "child mode `{mode}` failed:\nstdout: {}\nstderr: {}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }

            // 4: Enterprise CA trust & untrusted CA rejection (Unix platforms honoring SSL_CERT_FILE).
            let corp = generate_ephemeral_pki("Octos Enterprise Test CA");
            let other = generate_ephemeral_pki("Octos Untrusted Other CA");
            let ca_path = dir.path().join("corp-ca.pem");
            let good_leaf = dir.path().join("good-leaf.der");
            let good_key = dir.path().join("good-key.der");
            let bad_leaf = dir.path().join("bad-leaf.der");
            let bad_key = dir.path().join("bad-key.der");
            std::fs::write(&ca_path, &corp.ca_pem).unwrap();
            std::fs::write(&good_leaf, &corp.leaf_der).unwrap();
            std::fs::write(&good_key, &corp.leaf_key_pkcs8_der).unwrap();
            std::fs::write(&bad_leaf, &other.leaf_der).unwrap();
            std::fs::write(&bad_key, &other.leaf_key_pkcs8_der).unwrap();

            let output = std::process::Command::new(&exe)
                .args(["--exact", test_name, "--nocapture"])
                .env("OCTOS_TLS_CHILD_MODE", "enterprise_ca")
                .env("SSL_CERT_FILE", &ca_path)
                .env("SSL_CERT_DIR", &missing_dir)
                .env("OCTOS_TLS_GOOD_LEAF", &good_leaf)
                .env("OCTOS_TLS_GOOD_KEY", &good_key)
                .env("OCTOS_TLS_BAD_LEAF", &bad_leaf)
                .env("OCTOS_TLS_BAD_KEY", &bad_key)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "child mode `enterprise_ca` failed:\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }

        // 5: Prebuilt single-client constructor works directly without rebuilding a default client.
        let (url, hits, srv) = spawn_mock_http_server(vec![
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 91\r\nConnection: close\r\n\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
                .into(),
        ])
        .await;
        let prebuilt = build_http_client(|b| b.redirect(redirect::Policy::none())).unwrap();
        let provider = HttpProvider::new_with_client(
            Protocol::OpenAi,
            &url,
            Some("test-key".into()),
            "gpt-test",
            prebuilt,
        )
        .unwrap();
        let events: Vec<_> = provider.stream(sample_request()).collect().await;
        srv.await.unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Ok(Event::TextDelta(t)) if t == "hi")),
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn semantic_sse_idle_times_out_empty_json_allows_tool_args_and_finishes_chat_tail() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // 1. Continuous empty non-ping JSON frames MUST NOT keep the idle timer alive forever.
        let listener1 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr1 = listener1.local_addr().unwrap();
        let srv1 = tokio::spawn(async move {
            let (mut sock, _) = listener1.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n")
                .await;
            for _ in 0..20 {
                if sock
                    .write_all(b"data: {\"choices\":[{\"delta\":{}}]}\n\n")
                    .await
                    .is_err()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        });
        let p1 = HttpProvider::new(Protocol::OpenAi, &format!("http://{addr1}"), None, "m")
            .unwrap()
            .with_retry_base_delay(Duration::from_millis(1))
            .with_stream_idle_timeout(Duration::from_millis(80))
            .with_overload_retries(0);
        // Run a single attempt directly to avoid 3x transient retries slowing the test.
        let (tx1, mut rx1) = mpsc::channel(32);
        let body1 = wire::request(Protocol::OpenAi, "m", &sample_request(), false);
        let res1 = p1.attempt(&body1, 10, 1, &tx1).await;
        assert!(
            matches!(res1, Err(AttemptError { error: Error::Interrupted(ref msg), .. }) if msg.contains("no semantic progress")),
            "expected semantic idle timeout, got {res1:?}"
        );
        let mut saw_attempt_start = false;
        let mut saw_headers = false;
        while let Ok(ev) = rx1.try_recv() {
            if let Ok(Event::Telemetry(t)) = ev {
                if t["phase"] == "attempt_start" {
                    assert!(t.get("request_bytes").is_none());
                    saw_attempt_start = true;
                }
                if t["phase"] == "response_headers" && t["request_bytes"] == 10 {
                    saw_headers = true;
                }
            }
        }
        assert!(saw_attempt_start && saw_headers);
        srv1.abort();

        // 2. Streaming tool-call arguments refresh semantic idle across >stream_idle_timeout and emit progress heartbeat.
        let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let srv2 = tokio::spawn(async move {
            let (mut sock, _) = listener2.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n")
                .await;
            let chunks = [
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"read_file\",\"arguments\":\"\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"path\\\"\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\":\\\"a.txt\\\"\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"}\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                "data: [DONE]\n\n",
            ];
            for c in chunks {
                let _ = sock.write_all(c.as_bytes()).await;
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        });
        let p2 = HttpProvider::new(Protocol::OpenAi, &format!("http://{addr2}"), None, "m")
            .unwrap()
            .with_stream_idle_timeout(Duration::from_millis(100))
            .with_progress_report_interval(Duration::from_millis(45));
        let events2: Vec<_> = p2.stream(sample_request()).collect().await;
        srv2.await.unwrap();
        assert!(
            events2.iter().any(
                |e| matches!(e, Ok(Event::ToolCall(tc)) if tc.name == "read_file" && tc.arguments["path"] == "a.txt")
            ),
            "{events2:?}"
        );
        assert!(
            events2
                .iter()
                .any(|e| matches!(e, Ok(Event::Telemetry(t)) if t["phase"] == "stream_progress" && t["semantic_frames"].as_u64().unwrap_or(0) >= 1)),
            "expected stream_progress heartbeat: {events2:?}"
        );

        // 3. OpenAI Chat `finish_reason` followed by stalled partial usage fragment (no [DONE], no EOF)
        // finishes cleanly in 1 request after short tail timeout instead of failing or retrying.
        let listener3 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr3 = listener3.local_addr().unwrap();
        let hits3 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits3_srv = hits3.clone();
        let srv3 = tokio::spawn(async move {
            let (mut sock, _) = listener3.accept().await.unwrap();
            hits3_srv.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let _ = sock
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"done-without-eof\"},\"finish_reason\":\"stop\"}]}\n\ndata: {\"usage\":",
                )
                .await;
            // Hold socket open far longer than chat_finish_tail_timeout with half-written trailing usage.
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let p3 = HttpProvider::new(Protocol::OpenAi, &format!("http://{addr3}"), None, "m")
            .unwrap()
            .with_stream_idle_timeout(Duration::from_secs(10))
            .with_chat_finish_tail_timeout(Duration::from_millis(60));
        let started = tokio::time::Instant::now();
        let events3: Vec<_> = p3.stream(sample_request()).collect().await;
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(
            hits3.load(Ordering::SeqCst),
            1,
            "must not retry after finish_reason"
        );
        assert!(
            events3.iter().any(|e| matches!(
                e,
                Ok(Event::Done {
                    reason: StopReason::EndTurn,
                    ..
                })
            )),
            "expected clean EndTurn after chat finish tail timeout: {events3:?}"
        );
        srv3.abort();

        // 4. OpenAI Chat empty `finish_reason: ""` on deltas MUST NOT lock the short tail window.
        let listener4 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr4 = listener4.local_addr().unwrap();
        let srv4 = tokio::spawn(async move {
            let (mut sock, _) = listener4.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let _ = sock
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"part1-\"},\"finish_reason\":\"\"}]}\n\n",
                )
                .await;
            // Pause longer than chat_finish_tail_timeout (40ms) but shorter than stream_idle_timeout (500ms).
            tokio::time::sleep(Duration::from_millis(90)).await;
            let _ = sock
                .write_all(
                    b"data: {\"choices\":[{\"delta\":{\"content\":\"part2\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                )
                .await;
        });
        let p4 = HttpProvider::new(Protocol::OpenAi, &format!("http://{addr4}"), None, "m")
            .unwrap()
            .with_stream_idle_timeout(Duration::from_millis(500))
            .with_chat_finish_tail_timeout(Duration::from_millis(40));
        let events4: Vec<_> = p4.stream(sample_request()).collect().await;
        srv4.await.unwrap();
        let text4: String = events4
            .iter()
            .filter_map(|e| match e {
                Ok(Event::TextDelta(t)) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            text4, "part1-part2",
            "empty finish_reason truncated stream: {events4:?}"
        );

        // 5. Post-`finish_reason` transport disconnect (incomplete Content-Length) finishes cleanly in 1 request.
        let listener5 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr5 = listener5.local_addr().unwrap();
        let hits5 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits5_srv = hits5.clone();
        let srv5 = tokio::spawn(async move {
            let (mut sock, _) = listener5.accept().await.unwrap();
            hits5_srv.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let _ = sock
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 500\r\nConnection: close\r\n\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
                )
                .await;
            let _ = sock.shutdown().await;
        });
        let p5 = HttpProvider::new(Protocol::OpenAi, &format!("http://{addr5}"), None, "m")
            .unwrap()
            .with_stream_idle_timeout(Duration::from_secs(5));
        let events5: Vec<_> = p5.stream(sample_request()).collect().await;
        srv5.await.unwrap();
        assert_eq!(hits5.load(Ordering::SeqCst), 1);
        assert!(events5.iter().any(|e| matches!(
            e,
            Ok(Event::Done {
                reason: StopReason::EndTurn,
                ..
            })
        )));

        // 6. Complete silence after HTTP 2xx STILL emits stream_progress heartbeats before idle timeout,
        // and no-op frames across protocols (same tool id + empty args, empty refusal.delta, repeated block_stop)
        // never refresh idle timeout.
        let listener6 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr6 = listener6.local_addr().unwrap();
        let srv6 = tokio::spawn(async move {
            let (mut sock, _) = listener6.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n")
                .await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let p6 = HttpProvider::new(Protocol::OpenAi, &format!("http://{addr6}"), None, "m")
            .unwrap()
            .with_stream_idle_timeout(Duration::from_millis(120))
            .with_progress_report_interval(Duration::from_millis(35));
        let (tx6, mut rx6) = mpsc::channel(32);
        let body6 = wire::request(Protocol::OpenAi, "m", &sample_request(), false);
        let res6 = p6.attempt(&body6, 10, 1, &tx6).await;
        assert!(matches!(
            res6,
            Err(AttemptError {
                error: Error::Interrupted(_),
                ..
            })
        ));
        let mut silent_heartbeats = 0usize;
        while let Ok(ev) = rx6.try_recv() {
            if let Ok(Event::Telemetry(t)) = ev
                && t["phase"] == "stream_progress"
                && t["semantic_frames"] == 0
                && t["sse_bytes"] == 0
            {
                silent_heartbeats += 1;
            }
        }
        assert!(
            silent_heartbeats >= 1,
            "expected silent stream_progress heartbeat"
        );
        srv6.abort();

        // 7. Post-`finish_reason` EOF truncated mid-UTF-8 finishes cleanly in 1 request.
        let listener7 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr7 = listener7.local_addr().unwrap();
        let hits7 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits7_srv = hits7.clone();
        let srv7 = tokio::spawn(async move {
            let (mut sock, _) = listener7.accept().await.unwrap();
            hits7_srv.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let _ = sock
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: \xf0\x9f",
                )
                .await;
            let _ = sock.shutdown().await;
        });
        let p7 = HttpProvider::new(Protocol::OpenAi, &format!("http://{addr7}"), None, "m")
            .unwrap()
            .with_stream_idle_timeout(Duration::from_secs(5));
        let events7: Vec<_> = p7.stream(sample_request()).collect().await;
        srv7.await.unwrap();
        assert_eq!(hits7.load(Ordering::SeqCst), 1);
        assert!(events7.iter().any(|e| matches!(
            e,
            Ok(Event::Done {
                reason: StopReason::EndTurn,
                ..
            })
        )));

        // No-op frame invariance across OpenAI Chat, Responses, Anthropic, and Gemini decoders.
        let mut d_oai = wire::Decoder::default();
        d_oai
            .push(
                Protocol::OpenAi,
                &serde_json::json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"f","arguments":""}}]}}]}),
            )
            .unwrap();
        let p_before = d_oai.progress_units();
        d_oai
            .push(
                Protocol::OpenAi,
                &serde_json::json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"arguments":""}}]}}]}),
            )
            .unwrap();
        assert_eq!(
            d_oai.progress_units(),
            p_before,
            "repeated same id + empty args must not advance progress"
        );

        let mut d_resp = wire::Decoder::default();
        let p_resp = d_resp.progress_units();
        d_resp
            .push(
                Protocol::OpenAiResponses,
                &serde_json::json!({"type":"response.refusal.delta","delta":""}),
            )
            .unwrap();
        assert_eq!(
            d_resp.progress_units(),
            p_resp,
            "empty refusal.delta must not advance progress"
        );
        d_resp
            .push(
                Protocol::OpenAiResponses,
                &serde_json::json!({"type":"response.refusal.done","refusal":"no"}),
            )
            .unwrap();
        let p_refusal_done = d_resp.progress_units();
        d_resp
            .push(
                Protocol::OpenAiResponses,
                &serde_json::json!({"type":"response.refusal.done","refusal":"no"}),
            )
            .unwrap();
        assert_eq!(
            d_resp.progress_units(),
            p_refusal_done,
            "duplicate non-empty refusal.done must not advance progress"
        );

        let mut d_anth = wire::Decoder::default();
        d_anth
            .push(
                Protocol::Anthropic,
                &serde_json::json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            )
            .unwrap();
        let p_anth_start = d_anth.progress_units();
        d_anth
            .push(
                Protocol::Anthropic,
                &serde_json::json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            )
            .unwrap();
        assert_eq!(
            d_anth.progress_units(),
            p_anth_start,
            "duplicate empty text content_block_start must not advance progress"
        );
        d_anth
            .push(
                Protocol::Anthropic,
                &serde_json::json!({"type":"content_block_stop","index":0}),
            )
            .unwrap();
        let p_anth = d_anth.progress_units();
        d_anth
            .push(
                Protocol::Anthropic,
                &serde_json::json!({"type":"content_block_stop","index":0}),
            )
            .unwrap();
        assert_eq!(
            d_anth.progress_units(),
            p_anth,
            "duplicate content_block_stop must not advance progress"
        );

        let mut d_gem = wire::Decoder::default();
        d_gem
            .push(
                Protocol::Gemini,
                &serde_json::json!({"candidates":[{"content":{"parts":[{"thoughtSignature":"sig1"}]}}]}),
            )
            .unwrap();
        let p_gem = d_gem.progress_units();
        let b_gem = d_gem.block_count();
        d_gem
            .push(
                Protocol::Gemini,
                &serde_json::json!({"candidates":[{"content":{"parts":[{"thoughtSignature":"sig1"}]}}]}),
            )
            .unwrap();
        assert_eq!(
            d_gem.progress_units(),
            p_gem,
            "consecutive identical pure thoughtSignature must not advance progress"
        );
        assert_eq!(
            d_gem.block_count(),
            b_gem,
            "consecutive identical pure thoughtSignature must not append duplicate empty Reasoning block"
        );
    }

    #[test]
    fn chat_finish_tail_timeout_bounds() {
        assert_eq!(
            parse_chat_finish_tail_timeout(None),
            Duration::from_secs(15)
        );
        assert_eq!(
            parse_chat_finish_tail_timeout(Some("")),
            Duration::from_secs(15)
        );
        assert_eq!(
            parse_chat_finish_tail_timeout(Some("0")),
            Duration::from_secs(15)
        );
        assert_eq!(
            parse_chat_finish_tail_timeout(Some("1")),
            Duration::from_secs(1)
        );
        assert_eq!(
            parse_chat_finish_tail_timeout(Some(" 30 ")),
            Duration::from_secs(30)
        );
        assert_eq!(
            parse_chat_finish_tail_timeout(Some("300")),
            Duration::from_secs(300)
        );
        assert_eq!(
            parse_chat_finish_tail_timeout(Some("301")),
            Duration::from_secs(15)
        );
        assert_eq!(
            parse_chat_finish_tail_timeout(Some("18446744073709551615")),
            Duration::from_secs(15)
        );
        assert_eq!(
            parse_chat_finish_tail_timeout(Some("abc")),
            Duration::from_secs(15)
        );
    }
}

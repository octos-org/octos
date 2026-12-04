//! OASP/1.0-draft endpoint resolution, WebSocket/UDS framing, and HTTP telemetry helpers.

use crate::error::{OaspError, Result};
use crate::protocol::EngineState;
use futures::{Sink, SinkExt, Stream, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;
use std::pin::Pin;
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::{AUTHORIZATION, HeaderName, HeaderValue};

/// Connection target for an OASP server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OaspEndpoint {
    /// LAN/cluster WebSocket endpoint (`ws://host:port/v1/oasp/ws` or `wss://...`).
    WebSocket {
        url: String,
        api_key: Option<String>,
        principal: Option<String>,
        max_priority: Option<u8>,
    },
    /// Same-host Unix Domain Socket (`unix:///path/to/oasp.sock`, NDJSON JSON-RPC 2.0).
    #[cfg(unix)]
    UnixSocket { path: PathBuf },
}

impl OaspEndpoint {
    /// Parse a WebSocket, HTTP(S), or `unix://` endpoint string.
    ///
    /// HTTP(S) base URLs such as `http://127.0.0.1:8000` or
    /// `http://127.0.0.1:8000/v1` are automatically normalized to
    /// `ws://127.0.0.1:8000/v1/oasp/ws`.
    pub fn parse(raw: &str, api_key: Option<String>) -> Result<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(OaspError::Protocol("OASP endpoint URL is empty".into()));
        }
        #[cfg(unix)]
        if let Some(rest) = trimmed.strip_prefix("unix://") {
            let expanded = expand_tilde(rest);
            return Ok(Self::UnixSocket { path: expanded });
        }
        #[cfg(unix)]
        if trimmed.starts_with('/') || trimmed.starts_with("~/") {
            return Ok(Self::UnixSocket {
                path: expand_tilde(trimmed),
            });
        }

        let ws_url = normalize_ws_url(trimmed)?;
        Ok(Self::WebSocket {
            url: ws_url,
            api_key: api_key.filter(|k| !k.trim().is_empty()),
            principal: None,
            max_priority: None,
        })
    }

    pub fn with_principal(
        mut self,
        principal: impl Into<String>,
        max_priority: Option<u8>,
    ) -> Self {
        if let Self::WebSocket {
            principal: ref mut p,
            max_priority: ref mut mp,
            ..
        } = self
        {
            *p = Some(principal.into());
            *mp = max_priority;
        }
        self
    }

    /// Derive the corresponding HTTP base URL (`http(s)://host:port`) for REST
    /// discovery/telemetry (`/health`, `/v1/models`, `/v1/oasp/state`), if this
    /// endpoint is WebSocket-based.
    pub fn http_origin(&self) -> Option<String> {
        match self {
            Self::WebSocket { url, .. } => {
                let mut parsed = url::Url::parse(url).ok()?;
                let scheme = match parsed.scheme() {
                    "wss" | "https" => "https",
                    "ws" | "http" => "http",
                    _ => return None,
                };
                let _ = parsed.set_scheme(scheme);
                parsed.set_path("");
                parsed.set_query(None);
                parsed.set_fragment(None);
                Some(parsed.as_str().trim_end_matches('/').to_string())
            }
            #[cfg(unix)]
            Self::UnixSocket { .. } => None,
        }
    }

    pub fn api_key(&self) -> Option<&str> {
        match self {
            Self::WebSocket { api_key, .. } => api_key.as_deref(),
            #[cfg(unix)]
            Self::UnixSocket { .. } => None,
        }
    }
}

#[cfg(unix)]
fn expand_tilde(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(path)
}

fn normalize_ws_url(raw: &str) -> Result<String> {
    let mut parsed = url::Url::parse(raw)
        .map_err(|e| OaspError::Protocol(format!("invalid URL '{raw}': {e}")))?;
    let ws_scheme = match parsed.scheme() {
        "http" => "ws",
        "https" => "wss",
        "ws" => "ws",
        "wss" => "wss",
        other => {
            return Err(OaspError::Protocol(format!(
                "unsupported OASP URL scheme '{other}'"
            )));
        }
    };
    parsed
        .set_scheme(ws_scheme)
        .map_err(|_| OaspError::Protocol(format!("failed to convert scheme for '{raw}'")))?;
    let path = parsed.path().trim_end_matches('/');
    if path.is_empty() || path == "/v1" {
        parsed.set_path("/v1/oasp/ws");
    } else if !path.ends_with("/oasp/ws") {
        // Leave explicit custom WS paths untouched only if they end with /ws;
        // otherwise append /oasp/ws or /v1/oasp/ws cleanly.
        if !path.ends_with("/ws") {
            if path.ends_with("/v1") {
                parsed.set_path(&format!("{path}/oasp/ws"));
            } else {
                parsed.set_path(&format!("{path}/v1/oasp/ws"));
            }
        }
    }
    Ok(parsed.into())
}

pub(crate) type FrameSink = Pin<Box<dyn Sink<String, Error = OaspError> + Send>>;
pub(crate) type FrameStream = Pin<Box<dyn Stream<Item = Result<String>> + Send>>;

pub(crate) async fn connect_frames(endpoint: &OaspEndpoint) -> Result<(FrameSink, FrameStream)> {
    match endpoint {
        OaspEndpoint::WebSocket {
            url,
            api_key,
            principal,
            max_priority,
        } => {
            let mut req = url
                .as_str()
                .into_client_request()
                .map_err(|e| OaspError::Protocol(format!("invalid WS request '{url}': {e}")))?;
            if let Some(key) = api_key {
                let val = HeaderValue::from_str(&format!("Bearer {key}")).map_err(|e| {
                    OaspError::Protocol(format!("invalid Authorization header: {e}"))
                })?;
                req.headers_mut().insert(AUTHORIZATION, val);
            }
            if let Some(p) = principal {
                let name = HeaderName::from_static("x-ominix-principal");
                let val = HeaderValue::from_str(p)
                    .map_err(|e| OaspError::Protocol(format!("invalid principal header: {e}")))?;
                req.headers_mut().insert(name, val);
            }
            if let Some(mp) = max_priority {
                let name = HeaderName::from_static("x-ominix-max-priority");
                let val = HeaderValue::from_str(&mp.to_string()).map_err(|e| {
                    OaspError::Protocol(format!("invalid max-priority header: {e}"))
                })?;
                req.headers_mut().insert(name, val);
            }

            let (ws_stream, _resp) =
                tokio_tungstenite::connect_async(req)
                    .await
                    .map_err(|e| match e {
                        tokio_tungstenite::tungstenite::Error::Http(resp) => {
                            let status = resp.status().as_u16();
                            let body = resp
                                .body()
                                .as_deref()
                                .map(|b| String::from_utf8_lossy(b).into_owned())
                                .unwrap_or_default();
                            OaspError::HttpStatus { status, body }
                        }
                        other => OaspError::Transport(other.to_string()),
                    })?;

            let (ws_sink, ws_rx) = ws_stream.split();
            let sink: FrameSink = Box::pin(
                ws_sink
                    .sink_map_err(|e| OaspError::Transport(e.to_string()))
                    .with(|text: String| async move {
                        Ok::<WsMessage, OaspError>(WsMessage::Text(text.into()))
                    }),
            );

            let stream: FrameStream = Box::pin(ws_rx.filter_map(|item| async move {
                match item {
                    Ok(WsMessage::Text(txt)) => Some(Ok(txt.to_string())),
                    Ok(WsMessage::Binary(bin)) => {
                        Some(Ok(String::from_utf8_lossy(&bin).into_owned()))
                    }
                    Ok(WsMessage::Close(_)) => None,
                    Ok(WsMessage::Ping(_) | WsMessage::Pong(_) | WsMessage::Frame(_)) => None,
                    Err(e) => Some(Err(OaspError::Transport(e.to_string()))),
                }
            }));
            Ok((sink, stream))
        }
        #[cfg(unix)]
        OaspEndpoint::UnixSocket { path } => {
            use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

            let stream = tokio::net::UnixStream::connect(path).await.map_err(|e| {
                OaspError::Transport(format!(
                    "failed to connect OASP Unix socket {}: {e}",
                    path.display()
                ))
            })?;
            let (read_half, write_half) = stream.into_split();

            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
            tokio::spawn(async move {
                let mut w = write_half;
                while let Some(mut line) = rx.recv().await {
                    line.push('\n');
                    if w.write_all(line.as_bytes()).await.is_err() {
                        break;
                    }
                }
            });

            let sink: FrameSink =
                Box::pin(futures::sink::unfold(tx, |tx, text: String| async move {
                    tx.send(text).map_err(|_| OaspError::Closed)?;
                    Ok::<_, OaspError>(tx)
                }));

            let lines = BufReader::new(read_half).lines();
            let stream: FrameStream =
                Box::pin(futures::stream::unfold(lines, |mut lines| async move {
                    loop {
                        match lines.next_line().await {
                            Ok(Some(line)) => {
                                let trimmed = line.trim();
                                if trimmed.is_empty() {
                                    continue;
                                }
                                return Some((Ok(trimmed.to_string()), lines));
                            }
                            Ok(None) => return None,
                            Err(e) => {
                                return Some((Err(OaspError::Transport(e.to_string())), lines));
                            }
                        }
                    }
                }));
            Ok((sink, stream))
        }
    }
}

// ---- Optional HTTP Discovery & Telemetry Client ----

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthResponse {
    #[serde(default)]
    pub service: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub version: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HttpModelEntry {
    pub id: String,
    #[serde(default)]
    pub max_model_len: Option<u64>,
    #[serde(default)]
    pub context_length: Option<u64>,
    #[serde(default)]
    pub max_output_tokens: Option<u64>,
    #[serde(default)]
    pub loaded: Option<bool>,
    #[serde(default)]
    pub endpoints: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HttpModelsResponse {
    #[serde(default)]
    pub data: Vec<HttpModelEntry>,
}

/// Lightweight HTTP helper for OASP REST endpoints (`/health`, `/v1/models`, `/v1/oasp/state`).
#[derive(Clone)]
pub struct OaspHttpClient {
    origin: String,
    api_key: Option<String>,
    http: reqwest::Client,
}

impl OaspHttpClient {
    pub fn new(origin: impl Into<String>, api_key: Option<String>) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| OaspError::Transport(e.to_string()))?;
        Ok(Self {
            origin: origin.into().trim_end_matches('/').to_string(),
            api_key: api_key.filter(|k| !k.trim().is_empty()),
            http,
        })
    }

    pub fn from_endpoint(endpoint: &OaspEndpoint) -> Result<Option<Self>> {
        let Some(origin) = endpoint.http_origin() else {
            return Ok(None);
        };
        Ok(Some(Self::new(
            origin,
            endpoint.api_key().map(str::to_string),
        )?))
    }

    async fn get_json<T: for<'de> Deserialize<'de>>(&self, path: &str, auth: bool) -> Result<T> {
        let url = format!("{}{}", self.origin, path);
        let mut req = self.http.get(&url);
        if auth && let Some(ref key) = self.api_key {
            req = req.bearer_auth(key);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| OaspError::Transport(e.to_string()))?;
        let status = resp.status();
        let body = resp
            .text()
            .await
            .map_err(|e| OaspError::Transport(e.to_string()))?;
        if !status.is_success() {
            return Err(OaspError::HttpStatus {
                status: status.as_u16(),
                body,
            });
        }
        Ok(serde_json::from_str(&body)?)
    }

    pub async fn health(&self) -> Result<HealthResponse> {
        self.get_json("/health", false).await
    }

    pub async fn models(&self) -> Result<HttpModelsResponse> {
        self.get_json("/v1/models", true).await
    }

    pub async fn state_raw(&self) -> Result<Value> {
        self.get_json("/v1/oasp/state", true).await
    }

    pub async fn engine_state(&self) -> Result<EngineState> {
        self.get_json("/v1/oasp/state", true).await
    }
}

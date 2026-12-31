//! Authenticated multimodal proxy endpoints for ASR, TTS, voice cloning, streaming
//! podcasts, image generation, and video generation backed by OminiX-API / OASP
//! WebSocket (`/v1/oasp/ws`) via `OCTOS_ASR_URL`, `OCTOS_TTS_URL`, `OCTOS_IMAGE_URL`,
//! `OCTOS_VIDEO_URL`, and optional `OCTOS_MEDIA_API_KEY`.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use axum::Json;
use axum::body::Body;
use axum::extract::ws::{Message as AxumWsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{Multipart, Path as AxumPath, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_TYPE, SEC_WEBSOCKET_PROTOCOL, X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use futures::{SinkExt as _, StreamExt as _};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::broadcast;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{AuthIdentity, require_allowed_origin_if_present};
use crate::files::store_upload;
use crate::media_store::{
    StoredPodcastRecord, StoredPodcastTurn, StoredVideoRecord, delete_stored_podcast,
    delete_stored_video, delete_stored_voice, get_stored_voice, list_stored_podcasts,
    list_stored_videos, list_stored_voices, normalize_audio_to_wav, now_unix_secs,
    record_stored_podcast, record_stored_video, register_stored_voice, rename_stored_podcast,
    stitch_wav_segments, transcode_wav_to_mp3, wav_duration_sec,
};

pub const MAX_AUDIO_UPLOAD_BYTES: usize = 25 * 1024 * 1024; // 25 MiB
pub const MAX_VOICE_REF_BYTES: usize = 15 * 1024 * 1024; // 15 MiB
const MAX_PODCAST_WS_FRAME_BYTES: usize = 32 * 1024 * 1024; // 32 MiB

const ASR_TIMEOUT: Duration = Duration::from_secs(180);
const TTS_TIMEOUT: Duration = Duration::from_secs(180);
const IMAGE_TIMEOUT: Duration = Duration::from_secs(240);
const VIDEO_TIMEOUT: Duration = Duration::from_secs(2400);
const OASP_WS_PING_INTERVAL: Duration = Duration::from_secs(25);
const MAX_VIDEO_JOBS: usize = 64;

#[derive(Debug, Clone, Default)]
pub struct MediaEndpoints {
    pub asr_url: Option<String>,
    pub tts_url: Option<String>,
    pub image_url: Option<String>,
    pub video_url: Option<String>,
    pub api_key: Option<String>,
}

impl MediaEndpoints {
    pub fn from_env() -> Self {
        Self {
            asr_url: clean_env_url("OCTOS_ASR_URL"),
            tts_url: clean_env_url("OCTOS_TTS_URL"),
            image_url: clean_env_url("OCTOS_IMAGE_URL"),
            video_url: clean_env_url("OCTOS_VIDEO_URL"),
            api_key: std::env::var("OCTOS_MEDIA_API_KEY")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
        }
    }
}

pub(crate) fn apply_bearer(
    req: reqwest::RequestBuilder,
    api_key: Option<&str>,
) -> reqwest::RequestBuilder {
    match api_key.map(str::trim).filter(|s| !s.is_empty()) {
        Some(key) => req.bearer_auth(key),
        None => req,
    }
}

fn clean_env_url(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| {
            s.starts_with("http://")
                || s.starts_with("https://")
                || s.starts_with("ws://")
                || s.starts_with("wss://")
        })
}

fn oasp_ws_url(base: &str) -> Result<String, MediaProxyError> {
    let trimmed = base.trim().trim_end_matches('/');
    let ws_base = if let Some(rest) = trimmed.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        format!("ws://{rest}")
    } else if trimmed.starts_with("ws://") || trimmed.starts_with("wss://") {
        trimmed.to_string()
    } else {
        return Err(MediaProxyError::bad_request(format!(
            "unsupported OASP endpoint scheme: {base}"
        )));
    };
    if ws_base.ends_with("/v1/oasp/ws") {
        Ok(ws_base)
    } else {
        Ok(format!("{ws_base}/v1/oasp/ws"))
    }
}

fn oasp_http_base(base: &str) -> String {
    let trimmed = base.trim().trim_end_matches('/');
    let without_ws = trimmed.strip_suffix("/v1/oasp/ws").unwrap_or(trimmed);
    if let Some(rest) = without_ws.strip_prefix("wss://") {
        format!("https://{rest}")
    } else if let Some(rest) = without_ws.strip_prefix("ws://") {
        format!("http://{rest}")
    } else {
        without_ws.to_string()
    }
}

type OaspWsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Reusable authenticated OASP WebSocket session supporting multi-task submission,
/// periodic client Ping keepalives, live `task/event` callbacks, and `task.cancel`.
pub(crate) struct OaspWsSession {
    ws: OaspWsStream,
    next_id: u64,
}

impl OaspWsSession {
    pub(crate) async fn connect(
        base: &str,
        api_key: Option<&str>,
    ) -> Result<Self, MediaProxyError> {
        let ws_url = oasp_ws_url(base)?;
        let mut ws_req = ws_url
            .into_client_request()
            .map_err(|e| MediaProxyError::bad_gateway(format!("invalid OASP WS URL: {e}")))?;
        if let Some(key) = api_key.map(str::trim).filter(|s| !s.is_empty()) {
            let header_val = HeaderValue::from_str(&format!("Bearer {key}")).map_err(|e| {
                MediaProxyError::bad_gateway(format!("invalid API key header: {e}"))
            })?;
            ws_req.headers_mut().insert("Authorization", header_val);
        }

        let (mut ws, _) = tokio::time::timeout(
            Duration::from_secs(15),
            tokio_tungstenite::connect_async(ws_req),
        )
        .await
        .map_err(|_| MediaProxyError::bad_gateway("OASP WebSocket connect timed out"))?
        .map_err(|e| MediaProxyError::bad_gateway(format!("OASP WebSocket connect failed: {e}")))?;

        let hello = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "oasp/hello",
            "params": {
                "client": "octos-server",
                "telemetry": { "engine_state_interval_ms": 0 }
            }
        });
        ws.send(WsMessage::Text(hello.to_string().into()))
            .await
            .map_err(|e| MediaProxyError::bad_gateway(format!("OASP hello send failed: {e}")))?;

        let hello_reply = tokio::time::timeout(Duration::from_secs(15), async {
            while let Some(frame) = ws.next().await {
                let msg = frame.map_err(|e| {
                    MediaProxyError::bad_gateway(format!("OASP hello read failed: {e}"))
                })?;
                match msg {
                    WsMessage::Text(text) => {
                        let val: Value = serde_json::from_str(text.as_ref()).map_err(|e| {
                            MediaProxyError::bad_gateway(format!("invalid OASP hello JSON: {e}"))
                        })?;
                        if val.get("id").and_then(Value::as_u64) == Some(1) {
                            return Ok(val);
                        }
                    }
                    WsMessage::Ping(p) => {
                        let _ = ws.send(WsMessage::Pong(p)).await;
                    }
                    WsMessage::Close(_) => {
                        return Err(MediaProxyError::bad_gateway(
                            "OASP WebSocket closed during handshake",
                        ));
                    }
                    _ => {}
                }
            }
            Err(MediaProxyError::bad_gateway(
                "OASP WebSocket ended before hello reply",
            ))
        })
        .await
        .map_err(|_| MediaProxyError::bad_gateway("OASP hello handshake timed out"))??;

        if let Some(err) = hello_reply.get("error") {
            return Err(MediaProxyError::bad_gateway(format!(
                "OASP hello error: {err}"
            )));
        }

        Ok(Self { ws, next_id: 2 })
    }

    async fn send_cancel(&mut self, task_id: &str) {
        let cancel_id = self.next_id;
        self.next_id += 1;
        let cancel_frame = json!({
            "jsonrpc": "2.0",
            "id": cancel_id,
            "method": "task.cancel",
            "params": { "task_id": task_id }
        });
        let _ = self
            .ws
            .send(WsMessage::Text(cancel_frame.to_string().into()))
            .await;
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn submit_task(
        &mut self,
        modality: &str,
        model: &str,
        schedule: Value,
        input: Value,
        timeout: Duration,
        cancel: CancellationToken,
        mut on_event: impl FnMut(&str, &Value),
    ) -> Result<Value, MediaProxyError> {
        if cancel.is_cancelled() {
            return Err(MediaProxyError::bad_request(format!(
                "{modality} generation cancelled"
            )));
        }
        let req_id = self.next_id;
        self.next_id += 1;
        let submit = json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": "task.submit",
            "params": {
                "modality": modality,
                "model": model,
                "schedule": schedule,
                "input": input
            }
        });
        self.ws
            .send(WsMessage::Text(submit.to_string().into()))
            .await
            .map_err(|e| {
                MediaProxyError::bad_gateway(format!("OASP task.submit send failed: {e}"))
            })?;

        let mut active_task_id: Option<String> = None;
        let mut cancelled_by_user = false;
        let mut ping_interval = tokio::time::interval(OASP_WS_PING_INTERVAL);
        ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ping_interval.tick().await; // consume immediate first tick

        let wait_res = tokio::time::timeout(timeout, async {
            loop {
                let next_frame = tokio::select! {
                    _ = cancel.cancelled() => {
                        cancelled_by_user = true;
                        return Err(MediaProxyError::bad_request(format!(
                            "{modality} generation cancelled"
                        )));
                    }
                    _ = ping_interval.tick() => {
                        if let Err(e) = self.ws.send(WsMessage::Ping(Vec::new().into())).await {
                            return Err(MediaProxyError::bad_gateway(format!(
                                "{model} OASP WebSocket keepalive failed: {e}"
                            )));
                        }
                        continue;
                    }
                    frame = self.ws.next() => frame,
                };
                let Some(frame) = next_frame else {
                    break;
                };
                let msg = frame.map_err(|e| {
                    MediaProxyError::bad_gateway(format!("OASP {modality} stream error: {e}"))
                })?;
                match msg {
                    WsMessage::Text(text) => {
                        let val: Value = serde_json::from_str(text.as_ref()).map_err(|e| {
                            MediaProxyError::bad_gateway(format!("invalid OASP frame JSON: {e}"))
                        })?;
                        if val.get("id").and_then(Value::as_u64) == Some(req_id) {
                            if let Some(err) = val.get("error") {
                                let msg = err
                                    .get("message")
                                    .and_then(Value::as_str)
                                    .unwrap_or("OASP task.submit rejected");
                                return Err(MediaProxyError::bad_gateway(format!(
                                    "{model} task.submit failed: {msg}"
                                )));
                            }
                            active_task_id = val
                                .get("result")
                                .and_then(|r| r.get("task_id"))
                                .and_then(Value::as_str)
                                .map(str::to_string);
                            if let Some(result_obj) = val.get("result") {
                                on_event("task.submitted", result_obj);
                            }
                            continue;
                        }
                        if val.get("method").and_then(Value::as_str) == Some("task/event")
                            && let Some(params) = val.get("params")
                        {
                            if let (Some(expected), Some(got)) = (
                                active_task_id.as_deref(),
                                params.get("task_id").and_then(Value::as_str),
                            ) && expected != got
                            {
                                continue;
                            }
                            let ev_type = params.get("type").and_then(Value::as_str).unwrap_or("");
                            on_event(ev_type, params);
                            match ev_type {
                                "task.completed" => return Ok(params.clone()),
                                "task.failed" | "task.cancelled" | "task.deadline_missed" => {
                                    let detail = params
                                        .get("error")
                                        .and_then(|e| {
                                            e.as_str().or_else(|| {
                                                e.get("message").and_then(Value::as_str)
                                            })
                                        })
                                        .or_else(|| params.get("message").and_then(Value::as_str))
                                        .or_else(|| params.get("reason").and_then(Value::as_str))
                                        .unwrap_or(ev_type);
                                    return Err(MediaProxyError::bad_gateway(format!(
                                        "{model} {modality} task {ev_type}: {detail}"
                                    )));
                                }
                                _ => {}
                            }
                        }
                    }
                    WsMessage::Ping(p) => {
                        let _ = self.ws.send(WsMessage::Pong(p)).await;
                    }
                    WsMessage::Close(_) => {
                        return Err(MediaProxyError::bad_gateway(format!(
                            "{model} OASP {modality} stream closed before task.completed"
                        )));
                    }
                    _ => {}
                }
            }
            Err(MediaProxyError::bad_gateway(format!(
                "{model} OASP {modality} stream ended before task.completed"
            )))
        })
        .await;

        match wait_res {
            Ok(Ok(res)) => Ok(res),
            Ok(Err(err)) => {
                if cancelled_by_user && let Some(tid) = active_task_id.as_deref() {
                    self.send_cancel(tid).await;
                }
                Err(err)
            }
            Err(_) => {
                if let Some(tid) = active_task_id.as_deref() {
                    self.send_cancel(tid).await;
                }
                Err(MediaProxyError::bad_gateway(format!(
                    "{model} {modality} generation timed out"
                )))
            }
        }
    }

    pub(crate) async fn close(mut self) {
        let _ = self.ws.close(None).await;
    }
}

pub(crate) fn build_http_client(timeout: Duration) -> Result<reqwest::Client, MediaProxyError> {
    reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(10))
        .timeout(timeout)
        .build()
        .map_err(|e| MediaProxyError::internal(format!("failed to build HTTP client: {e}")))
}

#[derive(Debug)]
pub struct MediaProxyError {
    pub status: StatusCode,
    pub message: String,
}

impl MediaProxyError {
    pub fn unavailable(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::SERVICE_UNAVAILABLE,
            message: msg.into(),
        }
    }

    pub fn bad_request(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message: msg.into(),
        }
    }

    pub fn forbidden(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::FORBIDDEN,
            message: msg.into(),
        }
    }

    pub fn payload_too_large(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::PAYLOAD_TOO_LARGE,
            message: msg.into(),
        }
    }

    pub fn bad_gateway(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_GATEWAY,
            message: msg.into(),
        }
    }

    pub fn internal(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: msg.into(),
        }
    }
}

impl IntoResponse for MediaProxyError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(json!({ "ok": false, "error": self.message })),
        )
            .into_response()
    }
}

#[derive(Debug, Serialize)]
pub struct MediaCapabilitiesResponse {
    pub asr: bool,
    pub tts: bool,
    pub voice_duplex: bool,
    pub voice_clone: bool,
    pub podcast: bool,
    pub image: bool,
    pub video: bool,
    pub video_models: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AsrSegment {
    pub start: f64,
    pub end: f64,
    pub text: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AsrTranscription {
    #[serde(default = "default_true")]
    pub ok: bool,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub segments: Vec<AsrSegment>,
    #[serde(default, alias = "duration")]
    pub duration_sec: f64,
    #[serde(default)]
    pub wall_ms: Option<f64>,
}

fn default_true() -> bool {
    true
}

pub(crate) fn validate_voice_id(id: &str) -> Result<&str, MediaProxyError> {
    let trimmed = id.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(MediaProxyError::bad_request("invalid voice id"));
    }
    Ok(trimmed)
}

/// Format ASR segments into timestamped Markdown lines suitable for notebook indexing.
pub fn format_transcript_for_notebook(tr: &AsrTranscription) -> String {
    if tr.segments.is_empty() {
        return tr.text.trim().to_string();
    }
    let mut out = String::new();
    for seg in &tr.segments {
        let text = seg.text.trim();
        if text.is_empty() {
            continue;
        }
        let s_min = (seg.start.max(0.0) as u64) / 60;
        let s_sec = (seg.start.max(0.0) as u64) % 60;
        let e_min = (seg.end.max(0.0) as u64) / 60;
        let e_sec = (seg.end.max(0.0) as u64) % 60;
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&format!(
            "[{s_min:02}:{s_sec:02} - {e_min:02}:{e_sec:02}] {text}"
        ));
    }
    if out.is_empty() {
        tr.text.trim().to_string()
    } else {
        out
    }
}

/// Transcribe already-normalized PCM WAV bytes via OASP WebSocket (`modality: "asr"`,
/// `model: "qwen3-asr"`), supporting cancellation for full-duplex voice barge-in.
pub(crate) async fn transcribe_wav_on_oasp(
    wav_bytes: &[u8],
    language: Option<&str>,
    cancel: CancellationToken,
) -> Result<AsrTranscription, MediaProxyError> {
    let endpoints = MediaEndpoints::from_env();
    let Some(base) = endpoints.asr_url else {
        return Err(MediaProxyError::unavailable(
            "ASR service is not configured (set OCTOS_ASR_URL)",
        ));
    };
    let encoded = base64::engine::general_purpose::STANDARD.encode(wav_bytes);
    let mut input = json!({
        "file": encoded,
    });
    if let Some(lang) = language.map(str::trim).filter(|s| !s.is_empty()) {
        input["language"] = json!(lang);
    }

    let mut session = tokio::select! {
        _ = cancel.cancelled() => return Err(MediaProxyError::bad_request("transcription cancelled")),
        connected = OaspWsSession::connect(&base, endpoints.api_key.as_deref()) => connected?,
    };
    let mut delta_text = String::new();
    let completed = session
        .submit_task(
            "asr",
            "qwen3-asr",
            json!({ "class": "interactive", "priority": 100 }),
            input,
            ASR_TIMEOUT,
            cancel,
            |ev_type, params| {
                if ev_type == "task.delta"
                    && let Some(d) = params.get("delta").and_then(Value::as_str)
                {
                    delta_text.push_str(d);
                }
            },
        )
        .await;
    session.close().await;
    let completed = completed?;

    let first_out = completed
        .get("output")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first());
    let text = completed
        .get("text")
        .and_then(Value::as_str)
        .or_else(|| {
            first_out
                .and_then(|o| o.get("text"))
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| delta_text.trim().to_string());
    let duration_sec = first_out
        .and_then(|o| o.get("duration").or_else(|| o.get("duration_sec")))
        .and_then(Value::as_f64)
        .or_else(|| {
            completed
                .get("duration")
                .or_else(|| completed.get("duration_sec"))
                .and_then(Value::as_f64)
        })
        .or_else(|| wav_duration_sec(wav_bytes))
        .unwrap_or(0.0);
    let segments: Vec<AsrSegment> = first_out
        .and_then(|o| o.get("segments"))
        .or_else(|| completed.get("segments"))
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    let wall_ms = completed
        .pointer("/timing/total_ms")
        .and_then(Value::as_f64);

    Ok(AsrTranscription {
        ok: true,
        text,
        segments,
        duration_sec,
        wall_ms,
    })
}

/// Call the configured ASR endpoint over OASP WebSocket (`modality: "asr"`, `model: "qwen3-asr"`)
/// to transcribe raw audio bytes (normalizing non-WAV uploads to 24 kHz WAV).
pub async fn transcribe_audio_bytes(
    bytes: &[u8],
    _filename: &str,
    _mime: &str,
    language: Option<&str>,
) -> Result<AsrTranscription, MediaProxyError> {
    if bytes.is_empty() {
        return Err(MediaProxyError::bad_request("audio file is empty"));
    }
    if bytes.len() > MAX_AUDIO_UPLOAD_BYTES {
        return Err(MediaProxyError::payload_too_large(
            "audio file exceeds 25 MiB limit",
        ));
    }

    let wav_bytes = normalize_audio_to_wav(bytes)
        .await
        .map_err(|e| MediaProxyError::bad_request(e.to_string()))?;
    transcribe_wav_on_oasp(&wav_bytes, language, CancellationToken::new()).await
}

async fn discover_video_models(base: &str, api_key: Option<&str>) -> Vec<String> {
    let http_base = oasp_http_base(base);
    let Ok(client) = build_http_client(Duration::from_secs(3)) else {
        return vec!["minimax-h3".to_string()];
    };
    let resp = apply_bearer(client.get(format!("{http_base}/v1/models")), api_key)
        .send()
        .await;
    let Ok(resp) = resp else {
        return vec!["minimax-h3".to_string()];
    };
    if !resp.status().is_success() {
        return vec!["minimax-h3".to_string()];
    }
    let Ok(val) = resp.json::<Value>().await else {
        return vec!["minimax-h3".to_string()];
    };
    let mut models = Vec::new();
    if let Some(items) = val.get("data").and_then(Value::as_array) {
        for item in items {
            let is_video = item.get("type").and_then(Value::as_str) == Some("video")
                || item.get("modality").and_then(Value::as_str) == Some("video");
            if is_video
                && let Some(id) = item.get("id").and_then(Value::as_str)
                && !id.trim().is_empty()
            {
                models.push(id.trim().to_string());
            }
        }
    }
    if models.is_empty() {
        models.push("minimax-h3".to_string());
    }
    models
}

/// `GET /api/media/capabilities` — advertise configured multimodal services without leaking URLs.
pub async fn media_capabilities() -> Json<MediaCapabilitiesResponse> {
    let ep = MediaEndpoints::from_env();
    let tts = ep.tts_url.is_some();
    let video_models = match ep.video_url.as_deref() {
        Some(base) => discover_video_models(base, ep.api_key.as_deref()).await,
        None => Vec::new(),
    };
    Json(MediaCapabilitiesResponse {
        asr: ep.asr_url.is_some(),
        tts,
        voice_duplex: tts && ep.asr_url.is_some(),
        voice_clone: tts,
        podcast: tts,
        image: ep.image_url.is_some(),
        video: ep.video_url.is_some(),
        video_models,
    })
}

/// `POST /api/audio/transcriptions` — multipart audio upload forwarded to `OCTOS_ASR_URL`.
pub async fn audio_transcriptions(
    mut multipart: Multipart,
) -> Result<Json<AsrTranscription>, MediaProxyError> {
    let mut file_bytes: Option<Vec<u8>> = None;
    let mut filename = "recording.webm".to_string();
    let mut mime = "audio/webm".to_string();
    let mut language: Option<String> = None;

    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| MediaProxyError::bad_request(format!("invalid multipart form: {e}")))?
    {
        let field_name = field.name().unwrap_or("").to_string();
        if matches!(field_name.as_str(), "file" | "audio") {
            if let Some(fn_raw) = field.file_name().filter(|s| !s.trim().is_empty()) {
                filename = fn_raw.to_string();
            }
            if let Some(ct) = field.content_type().filter(|s| !s.trim().is_empty()) {
                mime = ct.to_string();
            }
            let bytes = field
                .bytes()
                .await
                .map_err(|_| MediaProxyError::payload_too_large("audio upload too large"))?;
            if bytes.len() > MAX_AUDIO_UPLOAD_BYTES {
                return Err(MediaProxyError::payload_too_large(
                    "audio upload exceeds 25 MiB limit",
                ));
            }
            file_bytes = Some(bytes.to_vec());
        } else if field_name == "language"
            && let Ok(val) = field.text().await
        {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                language = Some(trimmed.to_string());
            }
        }
    }

    let bytes = file_bytes
        .ok_or_else(|| MediaProxyError::bad_request("missing multipart audio `file` field"))?;
    let result = transcribe_audio_bytes(&bytes, &filename, &mime, language.as_deref()).await?;
    Ok(Json(result))
}

fn normalize_upstream_voice(raw: &Value) -> Option<Value> {
    let obj = raw.as_object()?;
    let id = obj
        .get("id")
        .or_else(|| obj.get("name"))
        .and_then(Value::as_str)?
        .trim();
    if id.is_empty() {
        return None;
    }
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(id);
    let lang = obj
        .get("lang")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if id.contains("english") || matches!(id, "ryan" | "aiden" | "ellen") {
                "English"
            } else {
                "Chinese"
            }
        });
    let builtin = obj.get("builtin").and_then(Value::as_bool).unwrap_or(true);
    Some(json!({
        "id": id,
        "name": name,
        "lang": lang,
        "builtin": builtin,
        "duration_sec": obj.get("duration_sec").cloned().unwrap_or(Value::Null),
        "created_at": obj.get("created_at").cloned().unwrap_or(Value::Null),
    }))
}

/// `GET /api/audio/voices` — list locally registered cloned voices and built-in TTS voices.
pub async fn list_voices(
    State(state): State<Arc<AppState>>,
) -> Result<Json<Value>, MediaProxyError> {
    let ep = MediaEndpoints::from_env();
    let Some(base) = ep.tts_url else {
        return Err(MediaProxyError::unavailable(
            "TTS service is not configured (set OCTOS_TTS_URL)",
        ));
    };

    let mut voices: Vec<Value> = list_stored_voices(state.store.data_dir())
        .into_iter()
        .map(|v| {
            json!({
                "id": v.id,
                "name": v.name,
                "lang": v.lang,
                "builtin": false,
                "duration_sec": v.duration_sec,
                "created_at": v.created_at,
            })
        })
        .collect();

    let http_base = oasp_http_base(&base);
    let client = build_http_client(Duration::from_secs(15))?;
    let resp = apply_bearer(
        client.get(format!("{http_base}/v1/voices")),
        ep.api_key.as_deref(),
    )
    .send()
    .await
    .map_err(|e| MediaProxyError::bad_gateway(format!("TTS voices request failed: {e}")))?;
    let status = resp.status();
    let value: Value = resp
        .json()
        .await
        .map_err(|e| MediaProxyError::bad_gateway(format!("invalid voices JSON: {e}")))?;
    if !status.is_success() {
        return Err(MediaProxyError::bad_gateway(format!(
            "TTS voices returned {status}: {value}"
        )));
    }
    if let Some(arr) = value.get("voices").and_then(Value::as_array) {
        for item in arr {
            if let Some(norm) = normalize_upstream_voice(item) {
                voices.push(norm);
            }
        }
    }
    Ok(Json(json!({ "voices": voices })))
}

/// `POST /api/audio/voices/register` — persist a cloned voice reference sample (WAV/MP3/M4A/WebM)
/// locally so multi-speaker TTS/podcast can clone it via OminiX-API `/v1/audio/tts/clone`.
pub async fn register_voice(
    State(state): State<Arc<AppState>>,
    axum::Extension(identity): axum::Extension<AuthIdentity>,
    mut multipart: Multipart,
) -> Result<Json<Value>, MediaProxyError> {
    if !state.config.solo_mode && !identity.is_admin() {
        return Err(MediaProxyError::forbidden(
            "only administrators can register shared voices",
        ));
    }
    if MediaEndpoints::from_env().tts_url.is_none() {
        return Err(MediaProxyError::unavailable(
            "TTS service is not configured (set OCTOS_TTS_URL)",
        ));
    }

    let mut file_bytes: Option<Vec<u8>> = None;
    let mut name = String::new();
    let mut lang = "Chinese".to_string();
    let mut ref_text = String::new();

    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| MediaProxyError::bad_request(format!("invalid multipart form: {e}")))?
    {
        match field.name().unwrap_or("") {
            "file" | "audio" | "reference_audio" => {
                let bytes = field
                    .bytes()
                    .await
                    .map_err(|_| MediaProxyError::payload_too_large("voice sample too large"))?;
                if bytes.len() > MAX_VOICE_REF_BYTES {
                    return Err(MediaProxyError::payload_too_large(
                        "voice sample exceeds 15 MiB limit",
                    ));
                }
                file_bytes = Some(bytes.to_vec());
            }
            "name" => {
                if let Ok(v) = field.text().await {
                    name = v.trim().to_string();
                }
            }
            "lang" | "language" => {
                if let Ok(v) = field.text().await {
                    let t = v.trim();
                    if !t.is_empty() {
                        lang = t.to_string();
                    }
                }
            }
            "ref_text" => {
                if let Ok(v) = field.text().await {
                    ref_text = v.trim().to_string();
                }
            }
            _ => {}
        }
    }

    let bytes = file_bytes
        .ok_or_else(|| MediaProxyError::bad_request("missing reference audio `file` field"))?;
    if bytes.is_empty() {
        return Err(MediaProxyError::bad_request("reference audio is empty"));
    }
    if name.is_empty() {
        name = "Custom Voice".to_string();
    }

    let wav_bytes = normalize_audio_to_wav(&bytes)
        .await
        .map_err(|e| MediaProxyError::bad_request(e.to_string()))?;
    let normalized_lang = normalize_tts_language(Some(&lang), &name);
    let voice = register_stored_voice(
        state.store.data_dir(),
        &name,
        &normalized_lang,
        (!ref_text.is_empty()).then_some(ref_text.as_str()),
        &wav_bytes,
    )
    .map_err(|e| MediaProxyError::internal(format!("failed to save voice reference: {e}")))?;

    Ok(Json(json!({
        "ok": true,
        "voice": {
            "id": voice.id,
            "name": voice.name,
            "lang": voice.lang,
            "builtin": false,
            "duration_sec": voice.duration_sec,
            "created_at": voice.created_at,
        }
    })))
}

/// `DELETE /api/audio/voices/{id}` — remove a user-registered cloned voice.
pub async fn delete_voice(
    State(state): State<Arc<AppState>>,
    axum::Extension(identity): axum::Extension<AuthIdentity>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, MediaProxyError> {
    if !state.config.solo_mode && !identity.is_admin() {
        return Err(MediaProxyError::forbidden(
            "only administrators can delete shared voices",
        ));
    }
    let voice_id = validate_voice_id(&id)?;
    let removed = delete_stored_voice(state.store.data_dir(), voice_id)
        .map_err(|e| MediaProxyError::internal(format!("failed to delete voice: {e}")))?;
    if !removed {
        return Err(MediaProxyError::bad_request("voice not found"));
    }
    Ok(Json(json!({ "ok": true, "id": voice_id })))
}

fn normalize_tts_language(lang: Option<&str>, text: &str) -> String {
    if let Some(raw) = lang.map(str::trim).filter(|s| !s.is_empty()) {
        match raw.to_ascii_lowercase().as_str() {
            "zh" | "zh-cn" | "zh-tw" | "zh-hans" | "zh-hant" | "chinese" | "mandarin" => {
                return "chinese".to_string();
            }
            "en" | "en-us" | "en-gb" | "english" => return "english".to_string(),
            "ja" | "jp" | "japanese" => return "japanese".to_string(),
            "ko" | "kr" | "korean" => return "korean".to_string(),
            "de" | "german" => return "german".to_string(),
            "fr" | "french" => return "french".to_string(),
            "es" | "spanish" => return "spanish".to_string(),
            "ru" | "russian" => return "russian".to_string(),
            "pt" | "portuguese" => return "portuguese".to_string(),
            "it" | "italian" => return "italian".to_string(),
            _ => {}
        }
    }
    if text.chars().any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c)) {
        "chinese".to_string()
    } else {
        "english".to_string()
    }
}

fn build_tts_oasp_request(
    data_dir: &Path,
    voice: &str,
    text: &str,
    lang: Option<&str>,
) -> (&'static str, Value) {
    let resolved_lang = normalize_tts_language(lang, text);
    if let Some((rec, ref_audio)) = get_stored_voice(data_dir, voice) {
        let effective_lang = if lang.is_some() {
            resolved_lang
        } else if text.chars().any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c)) {
            "chinese".to_string()
        } else {
            normalize_tts_language(Some(rec.lang.as_str()), text)
        };
        let encoded_ref = base64::engine::general_purpose::STANDARD.encode(&ref_audio);
        let mut input = json!({
            "text": text,
            "language": effective_lang,
            "reference_audio": encoded_ref,
            "response_format": "wav",
        });
        if let Some(ref_text) = rec.ref_text.as_deref().filter(|s| !s.trim().is_empty()) {
            input["ref_text"] = json!(ref_text);
        }
        ("qwen3-tts-base", input)
    } else {
        let mapped_voice = match voice {
            "host_a" | "" => "vivian",
            "host_b" => "ryan",
            "ellen" => "serena",
            other => other,
        };
        (
            "qwen3-tts-customvoice",
            json!({
                "text": text,
                "voice": mapped_voice,
                "language": resolved_lang,
                "response_format": "wav",
            }),
        )
    }
}

pub(crate) async fn synthesize_turn_wav_on_ws(
    session: &mut OaspWsSession,
    data_dir: &Path,
    voice: &str,
    text: &str,
    lang: Option<&str>,
    cancel: CancellationToken,
) -> Result<Vec<u8>, MediaProxyError> {
    let (model, input) = build_tts_oasp_request(data_dir, voice, text, lang);
    let mut delta_audio_b64: Option<String> = None;
    let completed = session
        .submit_task(
            "tts",
            model,
            json!({ "class": "interactive", "priority": 100 }),
            input,
            TTS_TIMEOUT,
            cancel,
            |ev_type, params| {
                if ev_type == "task.delta"
                    && let Some(b64) = params.get("audio_base64").and_then(Value::as_str)
                    && !b64.is_empty()
                {
                    delta_audio_b64 = Some(b64.to_string());
                }
            },
        )
        .await?;

    let b64 = completed
        .get("output")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|o| o.get("audio_base64"))
        .and_then(Value::as_str)
        .or_else(|| {
            completed
                .get("result")
                .and_then(|r| r.get("audio_base64"))
                .and_then(Value::as_str)
        })
        .or(delta_audio_b64.as_deref())
        .ok_or_else(|| {
            MediaProxyError::bad_gateway(format!(
                "{model} OASP task.completed missing audio_base64"
            ))
        })?;

    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64.trim())
        .map_err(|e| MediaProxyError::bad_gateway(format!("invalid OASP TTS base64 audio: {e}")))?;
    if bytes.len() <= 44 {
        return Err(MediaProxyError::bad_gateway(
            "TTS upstream returned empty audio payload",
        ));
    }
    Ok(bytes)
}

async fn synthesize_turn_wav(
    data_dir: &Path,
    base: &str,
    api_key: Option<&str>,
    voice: &str,
    text: &str,
    lang: Option<&str>,
) -> Result<Vec<u8>, MediaProxyError> {
    let mut session = OaspWsSession::connect(base, api_key).await?;
    let res = synthesize_turn_wav_on_ws(
        &mut session,
        data_dir,
        voice,
        text,
        lang,
        CancellationToken::new(),
    )
    .await;
    session.close().await;
    res
}

#[derive(Debug, Deserialize)]
pub struct SpeechRequest {
    pub input: String,
    #[serde(default)]
    pub voice: Option<String>,
    #[serde(default)]
    pub lang: Option<String>,
    #[serde(default)]
    pub response_format: Option<String>,
}

/// `POST /api/audio/speech` — synthesize single-speaker TTS audio (WAV or MP3),
/// automatically supporting registered cloned voices via OminiX-API `/v1/audio/tts/clone`.
pub async fn audio_speech(
    State(state): State<Arc<AppState>>,
    Json(req): Json<SpeechRequest>,
) -> Result<Response, MediaProxyError> {
    let ep = MediaEndpoints::from_env();
    let Some(base) = ep.tts_url else {
        return Err(MediaProxyError::unavailable(
            "TTS service is not configured (set OCTOS_TTS_URL)",
        ));
    };
    let text = req.input.trim();
    if text.is_empty() {
        return Err(MediaProxyError::bad_request("`input` text is required"));
    }
    let wav = synthesize_turn_wav(
        state.store.data_dir(),
        &base,
        ep.api_key.as_deref(),
        req.voice.as_deref().unwrap_or("vivian"),
        text,
        req.lang.as_deref(),
    )
    .await?;

    let (ct, body) = if req.response_format.as_deref() == Some("mp3") {
        match transcode_wav_to_mp3(&wav).await {
            Some(mp3) => ("audio/mpeg", mp3),
            None => ("audio/wav", wav),
        }
    } else {
        ("audio/wav", wav)
    };

    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, HeaderValue::from_static(ct))
        .header(CACHE_CONTROL, HeaderValue::from_static("private, no-store"))
        .header(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"))
        .body(Body::from(body))
        .map_err(|e| MediaProxyError::internal(e.to_string()))
}

#[derive(Debug, Deserialize, Serialize)]
pub struct PodcastTurn {
    #[serde(default)]
    pub speaker: Option<String>,
    #[serde(default)]
    pub voice: Option<String>,
    #[serde(default)]
    pub lang: Option<String>,
    pub text: String,
}

#[derive(Debug, Deserialize)]
pub struct PodcastRequest {
    pub turns: Vec<PodcastTurn>,
    #[serde(default)]
    pub pause_ms: Option<u32>,
    #[serde(default)]
    pub response_format: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub host_a_label: Option<String>,
    #[serde(default)]
    pub host_b_label: Option<String>,
    #[serde(default = "default_true")]
    pub save: bool,
}

async fn finalize_and_save_podcast(
    state: &AppState,
    owner_user_id: &str,
    req: &PodcastRequest,
    clean_turns: &[&PodcastTurn],
    segments: &[Vec<u8>],
    pause_ms: u32,
) -> Result<(StoredPodcastRecord, &'static str, Vec<u8>), MediaProxyError> {
    let (stitched_wav, duration_sec) = stitch_wav_segments(segments, pause_ms)
        .map_err(|e| MediaProxyError::internal(format!("failed to stitch podcast audio: {e}")))?;
    let want_mp3 = req.response_format.as_deref() != Some("wav");
    let (ext, mime, bytes) = if want_mp3 {
        match transcode_wav_to_mp3(&stitched_wav).await {
            Some(mp3) => ("mp3", "audio/mpeg", mp3),
            None => ("wav", "audio/wav", stitched_wav),
        }
    } else {
        ("wav", "audio/wav", stitched_wav)
    };

    let slug: String = req
        .title
        .as_deref()
        .unwrap_or("notebook-podcast")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .chars()
        .take(48)
        .collect();
    let stem = if slug.is_empty() {
        "notebook-podcast"
    } else {
        &slug
    };
    let filename = format!("{stem}.{ext}");
    let stored = store_upload(
        &state.store.uploads_dir(),
        owner_user_id,
        &filename,
        Some(mime.to_string()),
        &bytes,
    )
    .map_err(|e| MediaProxyError::internal(format!("failed to save podcast audio: {e}")))?;

    let rounded_dur = (duration_sec * 100.0).round() / 100.0;
    let resolved_mime = stored.mime_type.unwrap_or_else(|| mime.to_string());
    let resolved_size = stored.size_bytes.unwrap_or(bytes.len() as u64);
    let short = Uuid::now_v7().simple().to_string();
    let title = req
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Notebook Audio Overview")
        .to_string();
    let stored_turns: Vec<StoredPodcastTurn> = clean_turns
        .iter()
        .map(|t| StoredPodcastTurn {
            speaker: t.speaker.clone(),
            voice: t.voice.clone(),
            text: t.text.trim().to_string(),
        })
        .collect();
    let record = StoredPodcastRecord {
        id: format!("pod_{}", &short[..12]),
        owner_user_id: owner_user_id.to_string(),
        title,
        handle: stored.handle,
        filename: stored.filename,
        mime_type: resolved_mime,
        size_bytes: resolved_size,
        duration_sec: rounded_dur,
        turn_count: clean_turns.len(),
        host_a_label: req.host_a_label.clone(),
        host_b_label: req.host_b_label.clone(),
        turns: stored_turns,
        created_at: now_unix_secs(),
    };
    let saved = record_stored_podcast(state.store.data_dir(), record)
        .map_err(|e| MediaProxyError::internal(format!("failed to index podcast: {e}")))?;
    Ok((saved, mime, bytes))
}

/// `POST /api/audio/podcast` — synthesize a multi-speaker NotebookLM podcast turn-by-turn
/// over a single OASP WebSocket session, stitch PCM with pauses, encode MP3/WAV, and persist
/// under upload storage (`up/<b64>/<name>.mp3`) so `<audio>` plays it via `/api/files`.
pub async fn audio_podcast(
    State(state): State<Arc<AppState>>,
    axum::Extension(identity): axum::Extension<AuthIdentity>,
    Json(req): Json<PodcastRequest>,
) -> Result<Response, MediaProxyError> {
    let ep = MediaEndpoints::from_env();
    let Some(base) = ep.tts_url else {
        return Err(MediaProxyError::unavailable(
            "TTS service is not configured (set OCTOS_TTS_URL)",
        ));
    };
    let clean_turns: Vec<&PodcastTurn> = req
        .turns
        .iter()
        .filter(|t| !t.text.trim().is_empty())
        .collect();
    if clean_turns.is_empty() {
        return Err(MediaProxyError::bad_request(
            "at least one non-empty dialogue turn is required",
        ));
    }
    if clean_turns.len() > 40 {
        return Err(MediaProxyError::bad_request(
            "podcast exceeds maximum 40 turns per request",
        ));
    }

    let pause_ms = req.pause_ms.unwrap_or(320).clamp(0, 2000);
    let mut oasp = OaspWsSession::connect(&base, ep.api_key.as_deref()).await?;
    let mut segments = Vec::with_capacity(clean_turns.len());
    for (idx, turn) in clean_turns.iter().enumerate() {
        let default_voice = if idx % 2 == 0 { "vivian" } else { "ryan" };
        let voice = turn
            .voice
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(default_voice);
        let wav = match synthesize_turn_wav_on_ws(
            &mut oasp,
            state.store.data_dir(),
            voice,
            turn.text.trim(),
            turn.lang.as_deref(),
            CancellationToken::new(),
        )
        .await
        {
            Ok(w) => w,
            Err(err) => {
                oasp.close().await;
                return Err(err);
            }
        };
        segments.push(wav);
    }
    oasp.close().await;

    if !req.save {
        let (stitched_wav, _) = stitch_wav_segments(&segments, pause_ms).map_err(|e| {
            MediaProxyError::internal(format!("failed to stitch podcast audio: {e}"))
        })?;
        let want_mp3 = req.response_format.as_deref() != Some("wav");
        let (mime, bytes) = if want_mp3 {
            match transcode_wav_to_mp3(&stitched_wav).await {
                Some(mp3) => ("audio/mpeg", mp3),
                None => ("audio/wav", stitched_wav),
            }
        } else {
            ("audio/wav", stitched_wav)
        };
        return Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, HeaderValue::from_static(mime))
            .header(CACHE_CONTROL, HeaderValue::from_static("private, no-store"))
            .header(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"))
            .body(Body::from(bytes))
            .map_err(|e| MediaProxyError::internal(e.to_string()));
    }

    let (saved, _, _) = finalize_and_save_podcast(
        &state,
        &identity.user.id,
        &req,
        &clean_turns,
        &segments,
        pause_ms,
    )
    .await?;

    Ok(Json(json!({
        "ok": true,
        "id": saved.id,
        "handle": saved.handle,
        "filename": saved.filename,
        "mime_type": saved.mime_type,
        "size_bytes": saved.size_bytes,
        "duration_sec": saved.duration_sec,
        "turn_count": saved.turn_count,
        "podcast": saved,
    }))
    .into_response())
}

pub(crate) fn upgrade_media_ws(
    ws: WebSocketUpgrade,
    headers: &HeaderMap,
    max_frame_bytes: usize,
) -> Result<WebSocketUpgrade, StatusCode> {
    require_allowed_origin_if_present(headers)?;
    let wants_bearer_proto = headers
        .get(SEC_WEBSOCKET_PROTOCOL)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|raw| raw.split(',').any(|p| p.trim() == "octos.bearer"));
    let ws = ws
        .max_message_size(max_frame_bytes)
        .max_frame_size(max_frame_bytes);
    Ok(if wants_bearer_proto {
        ws.protocols(["octos.bearer"])
    } else {
        ws
    })
}

/// `GET /api/audio/podcast/ws` — streaming turn-by-turn podcast synthesis over WebSocket.
/// Synthesizes each turn over one OASP WS connection and pushes each turn's WAV audio
/// immediately so clients start playback on Turn 1 while remaining turns synthesize.
pub async fn podcast_ws(
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    axum::Extension(identity): axum::Extension<AuthIdentity>,
) -> Response {
    let ws = match upgrade_media_ws(ws, &headers, MAX_PODCAST_WS_FRAME_BYTES) {
        Ok(u) => u,
        Err(status) => return (status, "origin not allowed").into_response(),
    };
    ws.on_upgrade(move |socket| handle_podcast_ws(socket, state, identity))
}

async fn send_ws_json(
    ws_tx: &mut futures::stream::SplitSink<WebSocket, AxumWsMessage>,
    v: Value,
) -> bool {
    ws_tx
        .send(AxumWsMessage::Text(v.to_string().into()))
        .await
        .is_ok()
}

async fn handle_podcast_ws(socket: WebSocket, state: Arc<AppState>, identity: AuthIdentity) {
    let (mut ws_tx, mut ws_rx) = socket.split();

    // Wait for initial `podcast.start` payload.
    let req: PodcastRequest = loop {
        match ws_rx.next().await {
            Some(Ok(AxumWsMessage::Text(raw))) => {
                let parsed: Value = match serde_json::from_str(raw.as_ref()) {
                    Ok(v) => v,
                    Err(err) => {
                        let _ = send_ws_json(
                            &mut ws_tx,
                            json!({ "type": "podcast.error", "error": format!("invalid JSON: {err}") }),
                        )
                        .await;
                        return;
                    }
                };
                if parsed.get("type").and_then(Value::as_str) == Some("podcast.cancel") {
                    let _ = send_ws_json(&mut ws_tx, json!({ "type": "podcast.cancelled" })).await;
                    return;
                }
                match serde_json::from_value::<PodcastRequest>(parsed) {
                    Ok(r) => break r,
                    Err(err) => {
                        let _ = send_ws_json(
                            &mut ws_tx,
                            json!({ "type": "podcast.error", "error": format!("invalid podcast payload: {err}") }),
                        )
                        .await;
                        return;
                    }
                }
            }
            Some(Ok(AxumWsMessage::Ping(p))) => {
                if ws_tx.send(AxumWsMessage::Pong(p)).await.is_err() {
                    return;
                }
            }
            Some(Ok(AxumWsMessage::Close(_))) | None | Some(Err(_)) => return,
            _ => {}
        }
    };

    let ep = MediaEndpoints::from_env();
    let Some(base) = ep.tts_url else {
        let _ = send_ws_json(
            &mut ws_tx,
            json!({ "type": "podcast.error", "error": "TTS service is not configured (set OCTOS_TTS_URL)" }),
        )
        .await;
        return;
    };

    let clean_turns: Vec<&PodcastTurn> = req
        .turns
        .iter()
        .filter(|t| !t.text.trim().is_empty())
        .collect();
    if clean_turns.is_empty() || clean_turns.len() > 40 {
        let _ = send_ws_json(
            &mut ws_tx,
            json!({ "type": "podcast.error", "error": "podcast requires 1–40 non-empty dialogue turns" }),
        )
        .await;
        return;
    }

    let cancel = CancellationToken::new();
    let cancel_reader = cancel.clone();
    let reader_task = tokio::spawn(async move {
        while let Some(frame) = ws_rx.next().await {
            match frame {
                Ok(AxumWsMessage::Text(raw)) => {
                    if let Ok(v) = serde_json::from_str::<Value>(raw.as_ref())
                        && v.get("type").and_then(Value::as_str) == Some("podcast.cancel")
                    {
                        cancel_reader.cancel();
                        break;
                    }
                }
                Ok(AxumWsMessage::Close(_)) | Err(_) => {
                    cancel_reader.cancel();
                    break;
                }
                _ => {}
            }
        }
        cancel_reader.cancel();
    });

    let pause_ms = req.pause_ms.unwrap_or(320).clamp(0, 2000);
    let title = req
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Notebook Audio Overview");

    if !send_ws_json(
        &mut ws_tx,
        json!({
            "type": "podcast.started",
            "total_turns": clean_turns.len(),
            "title": title,
            "pause_ms": pause_ms,
        }),
    )
    .await
    {
        cancel.cancel();
        reader_task.abort();
        return;
    }

    let mut oasp = match OaspWsSession::connect(&base, ep.api_key.as_deref()).await {
        Ok(s) => s,
        Err(err) => {
            let _ = send_ws_json(
                &mut ws_tx,
                json!({ "type": "podcast.error", "error": err.message }),
            )
            .await;
            reader_task.abort();
            return;
        }
    };

    let mut segments = Vec::with_capacity(clean_turns.len());
    for (idx, turn) in clean_turns.iter().enumerate() {
        if cancel.is_cancelled() {
            oasp.close().await;
            let _ = send_ws_json(&mut ws_tx, json!({ "type": "podcast.cancelled" })).await;
            reader_task.abort();
            return;
        }
        let default_voice = if idx % 2 == 0 { "vivian" } else { "ryan" };
        let voice = turn
            .voice
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(default_voice);
        let text = turn.text.trim();
        let wav = match synthesize_turn_wav_on_ws(
            &mut oasp,
            state.store.data_dir(),
            voice,
            text,
            turn.lang.as_deref(),
            cancel.clone(),
        )
        .await
        {
            Ok(w) => w,
            Err(err) => {
                oasp.close().await;
                if cancel.is_cancelled() {
                    let _ = send_ws_json(&mut ws_tx, json!({ "type": "podcast.cancelled" })).await;
                } else {
                    let _ = send_ws_json(
                        &mut ws_tx,
                        json!({ "type": "podcast.error", "error": err.message }),
                    )
                    .await;
                }
                reader_task.abort();
                return;
            }
        };

        let dur = wav_duration_sec(&wav).unwrap_or(0.0);
        let rounded = (dur * 1000.0).round() / 1000.0;
        let audio_b64 = base64::engine::general_purpose::STANDARD.encode(&wav);
        let pushed = send_ws_json(
            &mut ws_tx,
            json!({
                "type": "podcast.turn",
                "index": idx,
                "total_turns": clean_turns.len(),
                "speaker": turn.speaker.as_deref().unwrap_or(if idx % 2 == 0 { "Host A" } else { "Host B" }),
                "voice": voice,
                "text": text,
                "duration_sec": rounded,
                "mime_type": "audio/wav",
                "audio_base64": audio_b64,
            }),
        )
        .await;
        if !pushed {
            oasp.close().await;
            cancel.cancel();
            reader_task.abort();
            return;
        }
        segments.push(wav);
    }
    oasp.close().await;

    if cancel.is_cancelled() {
        let _ = send_ws_json(&mut ws_tx, json!({ "type": "podcast.cancelled" })).await;
        reader_task.abort();
        return;
    }

    match finalize_and_save_podcast(
        &state,
        &identity.user.id,
        &req,
        &clean_turns,
        &segments,
        pause_ms,
    )
    .await
    {
        Ok((saved, _, _)) => {
            let _ = send_ws_json(
                &mut ws_tx,
                json!({
                    "type": "podcast.completed",
                    "id": saved.id,
                    "handle": saved.handle,
                    "filename": saved.filename,
                    "mime_type": saved.mime_type,
                    "size_bytes": saved.size_bytes,
                    "duration_sec": saved.duration_sec,
                    "turn_count": saved.turn_count,
                    "podcast": saved,
                }),
            )
            .await;
        }
        Err(err) => {
            let _ = send_ws_json(
                &mut ws_tx,
                json!({ "type": "podcast.error", "error": err.message }),
            )
            .await;
        }
    }
    reader_task.abort();
}

/// `GET /api/audio/podcasts` — list persisted generated podcast episodes.
pub async fn list_podcasts(
    State(state): State<Arc<AppState>>,
    axum::Extension(identity): axum::Extension<AuthIdentity>,
) -> Json<Value> {
    let podcasts = list_stored_podcasts(
        state.store.data_dir(),
        &identity.user.id,
        state.config.solo_mode || identity.is_admin(),
    );
    Json(json!({ "ok": true, "podcasts": podcasts }))
}

#[derive(Debug, Deserialize)]
pub struct RenamePodcastRequest {
    pub title: String,
}

/// `PATCH /api/audio/podcasts/{id}` — rename a saved podcast episode.
pub async fn rename_podcast(
    State(state): State<Arc<AppState>>,
    axum::Extension(identity): axum::Extension<AuthIdentity>,
    AxumPath(id): AxumPath<String>,
    Json(req): Json<RenamePodcastRequest>,
) -> Result<Json<Value>, MediaProxyError> {
    let pod_id = validate_voice_id(&id)?;
    let title = req.title.trim();
    if title.is_empty() || title.chars().count() > 200 {
        return Err(MediaProxyError::bad_request(
            "`title` must be 1–200 characters",
        ));
    }
    let updated = rename_stored_podcast(
        state.store.data_dir(),
        pod_id,
        title,
        &identity.user.id,
        state.config.solo_mode || identity.is_admin(),
    )
    .map_err(|e| MediaProxyError::internal(format!("failed to rename podcast: {e}")))?;
    let Some(podcast) = updated else {
        return Err(MediaProxyError::bad_request("podcast not found"));
    };
    Ok(Json(json!({ "ok": true, "podcast": podcast })))
}

/// `DELETE /api/audio/podcasts/{id}` — remove a saved podcast episode entry.
pub async fn delete_podcast(
    State(state): State<Arc<AppState>>,
    axum::Extension(identity): axum::Extension<AuthIdentity>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, MediaProxyError> {
    let pod_id = validate_voice_id(&id)?;
    let removed = delete_stored_podcast(
        state.store.data_dir(),
        pod_id,
        &identity.user.id,
        state.config.solo_mode || identity.is_admin(),
    )
    .map_err(|e| MediaProxyError::internal(format!("failed to delete podcast: {e}")))?;
    if !removed {
        return Err(MediaProxyError::bad_request("podcast not found"));
    }
    Ok(Json(json!({ "ok": true, "id": pod_id })))
}

#[derive(Debug, Deserialize)]
pub struct ImageGenRequest {
    pub prompt: String,
    #[serde(default)]
    pub size: Option<String>,
    #[serde(default)]
    pub steps: Option<u32>,
    #[serde(default)]
    pub response_format: Option<String>,
}

/// `POST /api/images/generations` — proxy image generation to `OCTOS_IMAGE_URL`.
pub async fn image_generations(
    Json(req): Json<ImageGenRequest>,
) -> Result<Json<Value>, MediaProxyError> {
    let ep = MediaEndpoints::from_env();
    let Some(base) = ep.image_url else {
        return Err(MediaProxyError::unavailable(
            "Image generation service is not configured (set OCTOS_IMAGE_URL)",
        ));
    };
    let prompt = req.prompt.trim();
    if prompt.is_empty() {
        return Err(MediaProxyError::bad_request("`prompt` is required"));
    }
    let client = build_http_client(IMAGE_TIMEOUT)?;
    let resp = apply_bearer(
        client
            .post(format!("{base}/v1/images/generations"))
            .json(&json!({
                "prompt": prompt,
                "size": req.size.as_deref().unwrap_or("1024x1024"),
                "steps": req.steps.unwrap_or(8).clamp(1, 30),
                "response_format": req.response_format.as_deref().unwrap_or("b64_json"),
            })),
        ep.api_key.as_deref(),
    )
    .send()
    .await
    .map_err(|e| MediaProxyError::bad_gateway(format!("image generation failed: {e}")))?;
    let status = resp.status();
    let value: Value = resp
        .json()
        .await
        .map_err(|e| MediaProxyError::bad_gateway(format!("invalid image JSON: {e}")))?;
    if !status.is_success() {
        return Err(MediaProxyError::bad_gateway(format!(
            "image upstream returned {status}: {value}"
        )));
    }
    Ok(Json(value))
}

// ---------------------------------------------------------------------------
// Unified OASP Video Generation (`minimax-h3` + `magi-2`, backed by `OCTOS_VIDEO_URL`)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct VideoGenRequest {
    #[serde(default)]
    pub model: Option<String>,
    pub prompt: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub tier: Option<String>,
    #[serde(default)]
    pub seconds: Option<f32>,
    #[serde(default)]
    pub width: Option<u32>,
    #[serde(default)]
    pub height: Option<u32>,
    #[serde(default)]
    pub upscale_w: Option<u32>,
    #[serde(default)]
    pub upscale_h: Option<u32>,
    #[serde(default)]
    pub steps: Option<u32>,
    #[serde(default)]
    pub seed: Option<u64>,
    #[serde(default)]
    pub sr_mode: Option<String>,
    #[serde(default)]
    pub decoder: Option<String>,
    #[serde(default)]
    pub resolution: Option<String>,
    #[serde(default)]
    pub upscale_ane: Option<bool>,
    #[serde(default)]
    pub interp_fps: Option<u32>,
}

fn resolve_h3_tier(tier: &str, sr_mode: &str) -> (u32, u32, Option<(u32, u32)>) {
    let use_sr = sr_mode == "ane" || sr_mode == "metal";
    match tier {
        "hd_1080p" => (896, 512, use_sr.then_some((1792, 1024))),
        "cinema_768p" => (1344, 768, None),
        "uhd_2k" => (1344, 768, use_sr.then_some((2688, 1536))),
        _ => (768, 448, use_sr.then_some((1536, 896))), // realtime_hd
    }
}

struct PreparedVideoJob {
    model: String,
    tier: String,
    default_res: String,
    seconds: f32,
    steps: u32,
    seed: u64,
    sr_mode: String,
    oasp_input: Value,
}

fn prepare_video_job(req: &VideoGenRequest, prompt: &str) -> PreparedVideoJob {
    let requested_model = req
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("minimax-h3");
    let seed = req.seed.unwrap_or_else(|| now_unix_secs() % 1_000_000);

    if requested_model == "magi-2" {
        let resolution = match req.resolution.as_deref() {
            Some(r @ ("480p" | "540p" | "720p" | "1080p")) => r,
            _ => match req.tier.as_deref() {
                Some("cinema_768p" | "uhd_2k") => "720p",
                _ => "540p",
            },
        };
        let upscale_ane = req
            .upscale_ane
            .unwrap_or_else(|| req.sr_mode.as_deref() != Some("none"));
        let interp_fps = req.interp_fps.unwrap_or(2).clamp(1, 2);
        let seconds = req.seconds.unwrap_or(5.0).clamp(2.0, 15.0);
        let mut input = json!({
            "prompt": prompt,
            "seconds": seconds,
            "resolution": resolution,
            "upscale_ane": upscale_ane,
            "interp_fps": interp_fps,
        });
        if req.seed.is_some() {
            input["seed"] = json!(seed);
        }
        let tier_label = if upscale_ane {
            format!("{resolution}_ane")
        } else {
            format!("{resolution}_native")
        };
        return PreparedVideoJob {
            model: "magi-2".to_string(),
            tier: tier_label,
            default_res: resolution.to_string(),
            seconds,
            steps: req.steps.unwrap_or(0),
            seed,
            sr_mode: if upscale_ane { "ane" } else { "none" }.to_string(),
            oasp_input: input,
        };
    }

    let tier = match req.tier.as_deref().unwrap_or("realtime_hd") {
        t @ ("realtime_hd" | "hd_1080p" | "cinema_768p" | "uhd_2k") => t,
        _ => "realtime_hd",
    };
    let sr_mode = match req.sr_mode.as_deref().unwrap_or("ane") {
        s @ ("ane" | "metal" | "none") => s,
        _ => "ane",
    };
    let (def_w, def_h, def_up) = resolve_h3_tier(tier, sr_mode);
    let width = req.width.unwrap_or(def_w).clamp(256, 2048);
    let height = req.height.unwrap_or(def_h).clamp(256, 2048);
    let seconds = req.seconds.unwrap_or(5.0).clamp(5.0, 15.0);
    let steps = req.steps.unwrap_or(2).clamp(1, 8);
    let decoder = match req.decoder.as_deref() {
        Some("tiny") => "tiny",
        _ => "dwd",
    };

    let mut input = json!({
        "prompt": prompt,
        "seconds": seconds,
        "width": width,
        "height": height,
        "steps": steps,
        "seed": seed,
        "decoder": decoder,
        "mux_mp4": true,
        "mux_async": false,
    });
    if sr_mode != "none" {
        input["sr_mode"] = json!(sr_mode);
        let up_w = req.upscale_w.or(def_up.map(|(w, _)| w));
        let up_h = req.upscale_h.or(def_up.map(|(_, h)| h));
        if let (Some(uw), Some(uh)) = (up_w, up_h) {
            input["upscale_w"] = json!(uw);
            input["upscale_h"] = json!(uh);
        }
    }
    PreparedVideoJob {
        model: requested_model.to_string(),
        tier: tier.to_string(),
        default_res: format!("{width}x{height}"),
        seconds,
        steps,
        seed,
        sr_mode: sr_mode.to_string(),
        oasp_input: input,
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct VideoJobView {
    pub id: String,
    pub owner_user_id: String,
    pub model: String,
    pub title: String,
    pub prompt: String,
    pub tier: String,
    pub seconds: f32,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oasp_task_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video: Option<StoredVideoRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub created_at: u64,
    pub updated_at: u64,
}

struct VideoJobEntry {
    view: VideoJobView,
    cancel: CancellationToken,
}

fn video_jobs_registry() -> &'static Mutex<HashMap<String, VideoJobEntry>> {
    static JOBS: OnceLock<Mutex<HashMap<String, VideoJobEntry>>> = OnceLock::new();
    JOBS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn video_jobs_events() -> &'static broadcast::Sender<VideoJobView> {
    static EVENTS: OnceLock<broadcast::Sender<VideoJobView>> = OnceLock::new();
    EVENTS.get_or_init(|| {
        let (tx, _) = broadcast::channel(256);
        tx
    })
}

fn update_video_job(job_id: Option<&str>, f: impl FnOnce(&mut VideoJobView)) {
    let Some(id) = job_id else { return };
    let snapshot = {
        let mut map = video_jobs_registry()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(entry) = map.get_mut(id) else {
            return;
        };
        f(&mut entry.view);
        entry.view.updated_at = now_unix_secs();
        entry.view.clone()
    };
    let _ = video_jobs_events().send(snapshot);
}

fn list_visible_video_jobs(identity: &AuthIdentity) -> Vec<VideoJobView> {
    let map = video_jobs_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut jobs: Vec<VideoJobView> = map
        .values()
        .filter(|e| identity.is_admin() || e.view.owner_user_id == identity.user.id)
        .map(|e| e.view.clone())
        .collect();
    jobs.sort_by_key(|j| std::cmp::Reverse(j.created_at));
    jobs
}

fn cancel_video_job_inner(
    identity: &AuthIdentity,
    job_id: &str,
) -> Result<VideoJobView, MediaProxyError> {
    let snapshot = {
        let mut map = video_jobs_registry()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(entry) = map.get_mut(job_id) else {
            return Err(MediaProxyError::bad_request("video job not found"));
        };
        if !identity.is_admin() && entry.view.owner_user_id != identity.user.id {
            return Err(MediaProxyError::forbidden(
                "cannot cancel another user's video job",
            ));
        }
        entry.cancel.cancel();
        if matches!(
            entry.view.status.as_str(),
            "queued" | "running" | "downloading"
        ) {
            entry.view.status = "cancelled".to_string();
            entry.view.updated_at = now_unix_secs();
        }
        entry.view.clone()
    };
    let _ = video_jobs_events().send(snapshot.clone());
    Ok(snapshot)
}

fn prune_video_jobs(map: &mut HashMap<String, VideoJobEntry>) {
    while map.len() > MAX_VIDEO_JOBS {
        let oldest = map
            .iter()
            .filter(|(_, e)| {
                !matches!(e.view.status.as_str(), "queued" | "running" | "downloading")
            })
            .min_by_key(|(_, e)| e.view.updated_at)
            .map(|(k, _)| k.clone());
        let Some(key) = oldest else { break };
        map.remove(&key);
    }
}

async fn cancel_oasp_video_task_http(base: &str, api_key: Option<&str>, task_id: &str) {
    let http_base = oasp_http_base(base);
    let Ok(client) = build_http_client(Duration::from_secs(15)) else {
        return;
    };
    let url = format!("{http_base}/v1/videos/{task_id}");
    let _ = apply_bearer(client.delete(url), api_key).send().await;
}

/// Recover an already-submitted OASP video task via `GET /v1/videos/{task_id}`
/// (shared `OaspRuntime` state machine in OminiX-API) if the WebSocket drops
/// mid-flight during a long native 720p render.
async fn poll_oasp_video_task_http(
    base: &str,
    api_key: Option<&str>,
    model: &str,
    task_id: &str,
    cancel: CancellationToken,
    job_id: Option<&str>,
) -> Result<Value, MediaProxyError> {
    let http_base = oasp_http_base(base);
    let poll_url = format!("{http_base}/v1/videos/{task_id}");
    let client = build_http_client(Duration::from_secs(30))?;
    let deadline = tokio::time::Instant::now() + VIDEO_TIMEOUT;
    let mut consecutive_errors: u32 = 0;

    update_video_job(job_id, |v| {
        v.status = "running".to_string();
        if v.stage.is_none() {
            v.stage = Some("reconnecting".to_string());
        }
    });

    loop {
        if cancel.is_cancelled() {
            cancel_oasp_video_task_http(base, api_key, task_id).await;
            return Err(MediaProxyError::bad_request("video generation cancelled"));
        }
        if tokio::time::Instant::now() >= deadline {
            cancel_oasp_video_task_http(base, api_key, task_id).await;
            return Err(MediaProxyError::bad_gateway(format!(
                "{model} video generation timed out while recovering task {task_id}"
            )));
        }

        let req_fut = apply_bearer(client.get(&poll_url), api_key).send();
        let resp = tokio::select! {
            _ = cancel.cancelled() => {
                cancel_oasp_video_task_http(base, api_key, task_id).await;
                return Err(MediaProxyError::bad_request("video generation cancelled"));
            }
            r = req_fut => r,
        };

        match resp {
            Ok(r) if r.status().is_success() => {
                consecutive_errors = 0;
                let body: Value = match r.json().await {
                    Ok(v) => v,
                    Err(e) => {
                        tracing::warn!(
                            task_id = %task_id,
                            error = %e,
                            "OASP HTTP video recovery returned invalid JSON; retrying"
                        );
                        tokio::select! {
                            _ = cancel.cancelled() => {
                                cancel_oasp_video_task_http(base, api_key, task_id).await;
                                return Err(MediaProxyError::bad_request("video generation cancelled"));
                            }
                            _ = tokio::time::sleep(Duration::from_secs(3)) => continue,
                        }
                    }
                };
                let status = body
                    .get("status")
                    .or_else(|| body.get("state"))
                    .and_then(Value::as_str)
                    .unwrap_or("running");
                match status {
                    "completed" | "succeeded" => return Ok(body),
                    "failed" | "cancelled" | "canceled" | "deadline_missed" => {
                        let detail = body
                            .get("error")
                            .and_then(|e| {
                                e.as_str()
                                    .or_else(|| e.get("message").and_then(Value::as_str))
                            })
                            .or_else(|| body.pointer("/result/error").and_then(Value::as_str))
                            .or_else(|| body.get("message").and_then(Value::as_str))
                            .unwrap_or(status);
                        return Err(MediaProxyError::bad_gateway(format!(
                            "{model} video task {status}: {detail}"
                        )));
                    }
                    other => {
                        let progress = body.get("progress").and_then(Value::as_f64).or_else(|| {
                            body.get("events")
                                .and_then(Value::as_array)
                                .and_then(|evs| {
                                    evs.iter()
                                        .rev()
                                        .find_map(|ev| ev.get("progress").and_then(Value::as_f64))
                                })
                        });
                        let stage = body
                            .get("stage")
                            .or_else(|| body.get("phase"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .or_else(|| (other == "queued").then(|| "queued".to_string()));
                        update_video_job(job_id, |v| {
                            v.status = if other == "queued" {
                                "queued".to_string()
                            } else {
                                "running".to_string()
                            };
                            if let Some(p) = progress {
                                v.progress = Some(p);
                            }
                            if stage.is_some() {
                                v.stage = stage;
                            }
                        });
                    }
                }
            }
            Ok(r) if r.status() == reqwest::StatusCode::NOT_FOUND => {
                return Err(MediaProxyError::bad_gateway(format!(
                    "{model} video task {task_id} not found on gateway during recovery"
                )));
            }
            Ok(r) => {
                consecutive_errors += 1;
                let code = r.status();
                tracing::warn!(
                    task_id = %task_id,
                    status = %code,
                    attempt = consecutive_errors,
                    "transient HTTP status polling OASP video task"
                );
                if consecutive_errors >= 20 {
                    return Err(MediaProxyError::bad_gateway(format!(
                        "{model} video recovery failed after {consecutive_errors} HTTP errors (last {code})"
                    )));
                }
            }
            Err(e) => {
                consecutive_errors += 1;
                tracing::warn!(
                    task_id = %task_id,
                    error = %e,
                    attempt = consecutive_errors,
                    "transient network error polling OASP video task"
                );
                if consecutive_errors >= 20 {
                    return Err(MediaProxyError::bad_gateway(format!(
                        "{model} video recovery lost gateway connection: {e}"
                    )));
                }
            }
        }

        let backoff_secs = if consecutive_errors == 0 {
            3
        } else {
            (consecutive_errors as u64 * 2).min(10)
        };
        tokio::select! {
            _ = cancel.cancelled() => {
                cancel_oasp_video_task_http(base, api_key, task_id).await;
                return Err(MediaProxyError::bad_request("video generation cancelled"));
            }
            _ = tokio::time::sleep(Duration::from_secs(backoff_secs)) => {}
        }
    }
}

async fn submit_oasp_video_task(
    base: &str,
    api_key: Option<&str>,
    model: &str,
    input: Value,
    cancel: CancellationToken,
    job_id: Option<&str>,
) -> Result<Value, MediaProxyError> {
    let mut session = OaspWsSession::connect(base, api_key).await?;
    let mut submitted_task_id: Option<String> = None;
    let mut terminal_event = false;
    let res = session
        .submit_task(
            "video",
            model,
            json!({ "class": "batch", "priority": 80 }),
            input,
            VIDEO_TIMEOUT,
            cancel.clone(),
            |ev_type, params| match ev_type {
                "task.submitted" => {
                    if let Some(tid) = params.get("task_id").and_then(Value::as_str) {
                        submitted_task_id = Some(tid.to_string());
                        update_video_job(job_id, |v| {
                            v.oasp_task_id = Some(tid.to_string());
                            v.status = "running".to_string();
                        });
                    }
                }
                "task.queued" => {
                    let pos = params
                        .get("position")
                        .or_else(|| params.get("queue_position"))
                        .and_then(Value::as_u64);
                    update_video_job(job_id, |v| {
                        v.status = "queued".to_string();
                        v.stage = pos.map(|p| format!("queue #{p}"));
                    });
                }
                "task.admission" | "task.started" | "task.progress" | "task.delta" => {
                    let progress = params.get("progress").and_then(Value::as_f64).or_else(|| {
                        let step = params.get("step").and_then(Value::as_f64)?;
                        let total = params
                            .get("total_steps")
                            .or_else(|| params.get("steps"))
                            .and_then(Value::as_f64)?;
                        (total > 0.0).then_some((step / total).clamp(0.0, 1.0))
                    });
                    let stage = params
                        .get("stage")
                        .or_else(|| params.get("phase"))
                        .or_else(|| params.get("message"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    update_video_job(job_id, |v| {
                        v.status = "running".to_string();
                        if let Some(p) = progress {
                            v.progress = Some(p);
                        }
                        if stage.is_some() {
                            v.stage = stage;
                        }
                    });
                }
                "task.failed" | "task.cancelled" | "task.deadline_missed" => {
                    terminal_event = true;
                }
                _ => {}
            },
        )
        .await;
    session.close().await;

    match res {
        Ok(val) => Ok(val),
        Err(err) => {
            if !cancel.is_cancelled()
                && !terminal_event
                && let Some(tid) = submitted_task_id.as_deref()
            {
                tracing::warn!(
                    task_id = %tid,
                    model = %model,
                    ws_error = %err.message,
                    "OASP video WebSocket disconnected mid-flight; recovering via GET /v1/videos/{tid}"
                );
                return poll_oasp_video_task_http(base, api_key, model, tid, cancel, job_id).await;
            }
            Err(err)
        }
    }
}

fn completed_video_payload(completed: &Value) -> &Value {
    completed
        .get("result")
        .filter(|v| v.is_object())
        .or_else(|| {
            completed.get("output").and_then(|v| {
                if v.is_object() {
                    Some(v)
                } else {
                    v.as_array().and_then(|arr| arr.first())
                }
            })
        })
        .unwrap_or(completed)
}

fn pick_str<'a>(primary: &'a Value, secondary: &'a Value, key: &str) -> Option<&'a str> {
    primary
        .get(key)
        .and_then(Value::as_str)
        .or_else(|| secondary.get(key).and_then(Value::as_str))
}

fn pick_f64(primary: &Value, secondary: &Value, timing: Option<&Value>, key: &str) -> Option<f64> {
    primary
        .get(key)
        .and_then(Value::as_f64)
        .or_else(|| secondary.get(key).and_then(Value::as_f64))
        .or_else(|| timing.and_then(|t| t.get(key)).and_then(Value::as_f64))
}

fn pick_u32(primary: &Value, secondary: &Value, key: &str) -> Option<u32> {
    primary
        .get(key)
        .and_then(Value::as_u64)
        .or_else(|| secondary.get(key).and_then(Value::as_u64))
        .and_then(|n| u32::try_from(n).ok())
}

/// `GET /api/videos` — list saved generated videos for the current user.
pub async fn list_videos(
    State(state): State<Arc<AppState>>,
    axum::Extension(identity): axum::Extension<AuthIdentity>,
) -> Json<Value> {
    let videos = list_stored_videos(
        state.store.data_dir(),
        &identity.user.id,
        identity.is_admin(),
    );
    Json(json!({ "ok": true, "videos": videos }))
}

/// `DELETE /api/videos/{id}` — remove a saved video entry from the gallery.
pub async fn delete_video(
    State(state): State<Arc<AppState>>,
    axum::Extension(identity): axum::Extension<AuthIdentity>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, MediaProxyError> {
    let video_id = validate_voice_id(&id)?;
    let deleted = delete_stored_video(
        state.store.data_dir(),
        video_id,
        &identity.user.id,
        identity.is_admin(),
    )
    .map_err(|e| MediaProxyError::internal(format!("failed to delete video: {e}")))?;
    if !deleted {
        return Err(MediaProxyError::bad_request("video not found"));
    }
    Ok(Json(json!({ "ok": true, "id": video_id })))
}

async fn execute_video_job(
    state: Arc<AppState>,
    owner_user_id: String,
    req: VideoGenRequest,
    cancel: tokio_util::sync::CancellationToken,
    job_id: Option<&str>,
) -> Result<StoredVideoRecord, MediaProxyError> {
    let ep = MediaEndpoints::from_env();
    let Some(base) = ep.video_url else {
        return Err(MediaProxyError::unavailable(
            "Video generation service is not configured (set OCTOS_VIDEO_URL)",
        ));
    };
    let prompt = req.prompt.trim();
    if prompt.is_empty() {
        return Err(MediaProxyError::bad_request("`prompt` is required"));
    }

    let job = prepare_video_job(&req, prompt);
    let http_base = oasp_http_base(&base);
    let started = std::time::Instant::now();
    let completed = submit_oasp_video_task(
        &base,
        ep.api_key.as_deref(),
        &job.model,
        job.oasp_input,
        cancel,
        job_id,
    )
    .await?;
    let wall_s = started.elapsed().as_secs_f64();

    update_video_job(job_id, |v| {
        v.status = "downloading".to_string();
        v.stage = Some("downloading".to_string());
    });

    let payload = completed_video_payload(&completed);
    let timing = payload.get("timing").or_else(|| completed.get("timing"));

    let download_url = pick_str(payload, &completed, "download_url")
        .filter(|s| s.starts_with('/') || s.starts_with("http://") || s.starts_with("https://"))
        .ok_or_else(|| {
            MediaProxyError::bad_gateway(format!(
                "{} task.completed missing `download_url`",
                job.model
            ))
        })?;
    let full_download_url = if download_url.starts_with('/') {
        format!("{http_base}{download_url}")
    } else {
        download_url.to_string()
    };

    let client = build_http_client(VIDEO_TIMEOUT)?;
    let mp4_resp = apply_bearer(client.get(&full_download_url), ep.api_key.as_deref())
        .send()
        .await
        .map_err(|e| {
            MediaProxyError::bad_gateway(format!("failed to download {} MP4: {e}", job.model))
        })?;
    if !mp4_resp.status().is_success() {
        return Err(MediaProxyError::bad_gateway(format!(
            "{} MP4 download returned {}",
            job.model,
            mp4_resp.status()
        )));
    }
    let mp4_bytes = mp4_resp.bytes().await.map_err(|e| {
        MediaProxyError::bad_gateway(format!("failed reading {} MP4 bytes: {e}", job.model))
    })?;

    let short = Uuid::now_v7().simple().to_string();
    let id = format!("vid_{}", &short[..12]);
    let title = req
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| prompt.chars().take(48).collect());
    let slug: String = title
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .chars()
        .take(40)
        .collect();
    let stem = if slug.is_empty() { &id } else { &slug };
    let filename = format!("{stem}.mp4");
    let stored = store_upload(
        &state.store.uploads_dir(),
        &owner_user_id,
        &filename,
        Some("video/mp4".to_string()),
        &mp4_bytes,
    )
    .map_err(|e| MediaProxyError::internal(format!("failed to save video upload: {e}")))?;

    let out_res = pick_str(payload, &completed, "out_res")
        .or_else(|| pick_str(payload, &completed, "resolution"))
        .map(str::to_string)
        .or_else(|| {
            match (
                pick_u32(payload, &completed, "width"),
                pick_u32(payload, &completed, "height"),
            ) {
                (Some(w), Some(h)) => Some(format!("{w}x{h}")),
                _ => None,
            }
        })
        .unwrap_or_else(|| job.default_res.clone());
    let work_res = pick_str(payload, &completed, "work_res")
        .map(str::to_string)
        .unwrap_or_else(|| out_res.clone());

    let record = StoredVideoRecord {
        id,
        owner_user_id,
        title,
        prompt: prompt.to_string(),
        handle: stored.handle,
        filename: stored.filename,
        mime_type: "video/mp4".to_string(),
        size_bytes: stored.size_bytes.unwrap_or(mp4_bytes.len() as u64),
        model: pick_str(payload, &completed, "model")
            .unwrap_or(&job.model)
            .to_string(),
        tier: job.tier,
        out_res,
        work_res,
        frames: pick_u32(payload, &completed, "frames")
            .or_else(|| pick_u32(payload, &completed, "num_frames"))
            .unwrap_or(0),
        clip_s: pick_f64(payload, &completed, timing, "clip_s")
            .or_else(|| pick_f64(payload, &completed, timing, "seconds"))
            .or_else(|| pick_f64(payload, &completed, timing, "duration_s"))
            .unwrap_or(f64::from(job.seconds)),
        total_s: pick_f64(payload, &completed, timing, "total_s")
            .or_else(|| pick_f64(payload, &completed, timing, "wall_s"))
            .or_else(|| pick_f64(payload, &completed, timing, "total_ms").map(|ms| ms / 1000.0))
            .unwrap_or(wall_s),
        seed: job.seed,
        steps: job.steps,
        sr_mode: job.sr_mode,
        sr_backend: pick_str(payload, &completed, "sr_backend").map(str::to_string),
        te_s: pick_f64(payload, &completed, timing, "te_s"),
        dit_s: pick_f64(payload, &completed, timing, "dit_s"),
        vdec_s: pick_f64(payload, &completed, timing, "vdec_s"),
        avae_s: pick_f64(payload, &completed, timing, "avae_s"),
        mux_s: pick_f64(payload, &completed, timing, "mux_s"),
        created_at: now_unix_secs(),
    };
    record_stored_video(state.store.data_dir(), record)
        .map_err(|e| MediaProxyError::internal(format!("failed to index video: {e}")))
}

/// `POST /api/videos/generations` — synchronous video generation wrapper over OASP WebSocket.
pub async fn video_generations(
    State(state): State<Arc<AppState>>,
    axum::Extension(identity): axum::Extension<AuthIdentity>,
    Json(req): Json<VideoGenRequest>,
) -> Result<Json<Value>, MediaProxyError> {
    let saved = execute_video_job(
        state,
        identity.user.id,
        req,
        tokio_util::sync::CancellationToken::new(),
        None,
    )
    .await?;
    Ok(Json(json!({ "ok": true, "video": saved })))
}

/// `POST /api/videos/jobs` — start a detached background OASP video job that survives proxy
/// timeouts, page reloads, and tab switches. Clients poll `GET /api/videos/jobs/{id}`.
pub async fn create_video_job(
    State(state): State<Arc<AppState>>,
    axum::Extension(identity): axum::Extension<AuthIdentity>,
    Json(req): Json<VideoGenRequest>,
) -> Result<(StatusCode, Json<Value>), MediaProxyError> {
    let ep = MediaEndpoints::from_env();
    if ep.video_url.is_none() {
        return Err(MediaProxyError::unavailable(
            "Video generation service is not configured (set OCTOS_VIDEO_URL)",
        ));
    }
    let prompt = req.prompt.trim().to_string();
    if prompt.is_empty() {
        return Err(MediaProxyError::bad_request("`prompt` is required"));
    }
    let prepared = prepare_video_job(&req, &prompt);
    let short = Uuid::now_v7().simple().to_string();
    let job_id = format!("vjob_{}", &short[..12]);
    let now = now_unix_secs();
    let title = req
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| prompt.chars().take(48).collect());
    let view = VideoJobView {
        id: job_id.clone(),
        owner_user_id: identity.user.id.clone(),
        model: prepared.model,
        title,
        prompt,
        tier: prepared.tier,
        seconds: prepared.seconds,
        status: "queued".to_string(),
        oasp_task_id: None,
        progress: None,
        stage: None,
        video: None,
        error: None,
        created_at: now,
        updated_at: now,
    };
    let cancel = CancellationToken::new();
    {
        let mut map = video_jobs_registry()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.insert(
            job_id.clone(),
            VideoJobEntry {
                view: view.clone(),
                cancel: cancel.clone(),
            },
        );
        prune_video_jobs(&mut map);
    }
    let _ = video_jobs_events().send(view.clone());

    let bg_job_id = job_id.clone();
    let owner_id = identity.user.id.clone();
    tokio::spawn(async move {
        match execute_video_job(state, owner_id, req, cancel.clone(), Some(&bg_job_id)).await {
            Ok(saved) => update_video_job(Some(&bg_job_id), |v| {
                v.status = "completed".to_string();
                v.progress = Some(1.0);
                v.stage = Some("completed".to_string());
                v.video = Some(saved);
                v.error = None;
            }),
            Err(err) => update_video_job(Some(&bg_job_id), |v| {
                v.status = if cancel.is_cancelled() {
                    "cancelled".to_string()
                } else {
                    "failed".to_string()
                };
                v.error = Some(err.message);
            }),
        }
    });

    Ok((
        StatusCode::ACCEPTED,
        Json(json!({ "ok": true, "job": view })),
    ))
}

/// `GET /api/videos/jobs` — list active and recent background video jobs for the user.
pub async fn list_video_jobs(
    axum::Extension(identity): axum::Extension<AuthIdentity>,
) -> Json<Value> {
    Json(json!({ "ok": true, "jobs": list_visible_video_jobs(&identity) }))
}

/// `GET /api/videos/jobs/ws` — real-time WebSocket push for video jobs (`jobs.snapshot` + `job.update`)
/// with client-initiated `job.cancel` and periodic Ping keepalive.
pub async fn video_jobs_ws(
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    axum::Extension(identity): axum::Extension<AuthIdentity>,
) -> Response {
    let ws = match upgrade_media_ws(ws, &headers, 256 * 1024) {
        Ok(u) => u,
        Err(status) => return (status, "origin not allowed").into_response(),
    };
    ws.on_upgrade(move |socket| handle_video_jobs_ws(socket, state, identity))
}

async fn handle_video_jobs_ws(socket: WebSocket, state: Arc<AppState>, identity: AuthIdentity) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let mut rx = video_jobs_events().subscribe();
    let initial = list_visible_video_jobs(&identity);
    if !send_ws_json(
        &mut ws_tx,
        json!({ "type": "jobs.snapshot", "jobs": initial }),
    )
    .await
    {
        return;
    }

    let mut shutdown_rx = state.shutdown_tx.as_ref().map(|tx| tx.subscribe());
    let mut ping_interval = tokio::time::interval(OASP_WS_PING_INTERVAL);
    ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ping_interval.tick().await;

    loop {
        tokio::select! {
            ev = rx.recv() => {
                match ev {
                    Ok(job) => {
                        if (identity.is_admin() || job.owner_user_id == identity.user.id)
                            && !send_ws_json(
                                &mut ws_tx,
                                json!({ "type": "job.update", "job": job }),
                            )
                            .await
                        {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let jobs = list_visible_video_jobs(&identity);
                        if !send_ws_json(&mut ws_tx, json!({ "type": "jobs.snapshot", "jobs": jobs })).await {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = ping_interval.tick() => {
                if ws_tx.send(AxumWsMessage::Ping(Vec::new().into())).await.is_err() {
                    break;
                }
            }
            frame = ws_rx.next() => {
                match frame {
                    Some(Ok(AxumWsMessage::Text(raw))) => {
                        if let Ok(val) = serde_json::from_str::<Value>(raw.as_ref())
                            && val.get("type").and_then(Value::as_str) == Some("job.cancel")
                            && let Some(raw_id) = val.get("id").and_then(Value::as_str)
                            && let Ok(job_id) = validate_voice_id(raw_id)
                        {
                            let _ = cancel_video_job_inner(&identity, job_id);
                        }
                    }
                    Some(Ok(AxumWsMessage::Ping(p))) => {
                        if ws_tx.send(AxumWsMessage::Pong(p)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(AxumWsMessage::Close(_))) | None | Some(Err(_)) => break,
                    _ => {}
                }
            }
            changed = async {
                match shutdown_rx.as_mut() {
                    Some(rx) => rx.changed().await,
                    None => std::future::pending().await,
                }
            } => {
                if changed.is_err() || shutdown_rx.as_ref().is_some_and(|r| *r.borrow()) {
                    break;
                }
            }
        }
    }
}

/// `GET /api/videos/jobs/{id}` — fetch current status of one background video job.
pub async fn get_video_job(
    axum::Extension(identity): axum::Extension<AuthIdentity>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, MediaProxyError> {
    let job_id = validate_voice_id(&id)?;
    let map = video_jobs_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let Some(entry) = map.get(job_id) else {
        return Err(MediaProxyError::bad_request("video job not found"));
    };
    if !identity.is_admin() && entry.view.owner_user_id != identity.user.id {
        return Err(MediaProxyError::forbidden(
            "cannot view another user's video job",
        ));
    }
    Ok(Json(json!({ "ok": true, "job": entry.view })))
}

/// `DELETE /api/videos/jobs/{id}` — cancel an in-flight background video job (sends OASP `task.cancel`).
pub async fn cancel_video_job(
    axum::Extension(identity): axum::Extension<AuthIdentity>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, MediaProxyError> {
    let job_id = validate_voice_id(&id)?;
    let job = cancel_video_job_inner(&identity, job_id)?;
    Ok(Json(json!({ "ok": true, "job": job })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_id_validation_blocks_traversal() {
        assert!(validate_voice_id("host_a").is_ok());
        assert!(validate_voice_id("clone_a1b2c3-01").is_ok());
        assert!(validate_voice_id("").is_err());
        assert!(validate_voice_id("../etc").is_err());
        assert!(validate_voice_id("a/b").is_err());
        assert!(validate_voice_id("has space").is_err());
    }

    #[test]
    fn build_tts_oasp_request_selects_customvoice_and_base_clone() {
        let dir = tempfile::tempdir().unwrap();
        let (model, input) = build_tts_oasp_request(dir.path(), "host_a", "你好世界", None);
        assert_eq!(model, "qwen3-tts-customvoice");
        assert_eq!(input["voice"], "vivian");
        assert_eq!(input["language"], "chinese");
        assert_eq!(input["response_format"], "wav");

        let wav = crate::media_store::encode_wav(&vec![0u8; 4800], 24_000, 1, 16);
        let rec =
            register_stored_voice(dir.path(), "Custom Host", "Chinese", Some("参考文本"), &wav)
                .unwrap();
        let (clone_model, clone_input) =
            build_tts_oasp_request(dir.path(), &rec.id, "hello world", Some("en"));
        assert_eq!(clone_model, "qwen3-tts-base");
        assert_eq!(clone_input["language"], "english");
        assert_eq!(clone_input["ref_text"], "参考文本");
        assert!(
            clone_input["reference_audio"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
        );
    }

    #[test]
    fn format_transcript_renders_mm_ss_timestamps() {
        let tr = AsrTranscription {
            ok: true,
            text: "fallback".into(),
            segments: vec![
                AsrSegment {
                    start: 0.0,
                    end: 42.3,
                    text: "开场介绍项目背景。".into(),
                },
                AsrSegment {
                    start: 65.0,
                    end: 125.0,
                    text: "核心营收增长 28%。".into(),
                },
            ],
            duration_sec: 125.0,
            wall_ms: Some(320.0),
        };
        let formatted = format_transcript_for_notebook(&tr);
        assert_eq!(
            formatted,
            "[00:00 - 00:42] 开场介绍项目背景。\n[01:05 - 02:05] 核心营收增长 28%。"
        );
    }

    #[tokio::test]
    async fn media_routes_require_authentication() {
        use axum::http::Request;
        use tower::ServiceExt;

        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("workspace");
        std::fs::create_dir_all(&ws).unwrap();
        let store = Arc::new(octos_store::Store::open(dir.path()).unwrap());
        let mut cfg = crate::ServerConfig::new("127.0.0.1:0".parse().unwrap(), false, ws);
        cfg.allow_missing_connect_info_for_tests = true;
        let backend: Arc<dyn crate::TurnBackend> = Arc::new(crate::backend::StubTurnBackend::new());
        let state = AppState::new(cfg, store, backend);
        let app = crate::build_router(state);

        for uri in [
            "/api/media/capabilities",
            "/api/audio/podcast/ws",
            "/api/videos/jobs/ws",
        ] {
            let resp = app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::UNAUTHORIZED,
                "expected 401 for unauthenticated {uri}"
            );
        }
    }

    #[test]
    fn normalize_tts_language_maps_iso_codes_and_detects_cjk() {
        assert_eq!(normalize_tts_language(Some("zh"), "hello"), "chinese");
        assert_eq!(normalize_tts_language(Some("zh-CN"), "hello"), "chinese");
        assert_eq!(normalize_tts_language(Some("en-US"), "你好"), "english");
        assert_eq!(normalize_tts_language(Some("ja"), "test"), "japanese");
        assert_eq!(normalize_tts_language(Some("auto"), "你好世界"), "chinese");
        assert_eq!(normalize_tts_language(None, "Hello world"), "english");
    }

    #[test]
    fn oasp_url_helpers_and_dual_model_video_inputs() {
        assert_eq!(
            oasp_ws_url("http://127.0.0.1:8000").unwrap(),
            "ws://127.0.0.1:8000/v1/oasp/ws"
        );
        assert_eq!(
            oasp_ws_url("https://gw.example.com/").unwrap(),
            "wss://gw.example.com/v1/oasp/ws"
        );
        assert_eq!(
            oasp_ws_url("ws://127.0.0.1:8000/v1/oasp/ws").unwrap(),
            "ws://127.0.0.1:8000/v1/oasp/ws"
        );
        assert_eq!(
            oasp_http_base("ws://127.0.0.1:8000/v1/oasp/ws"),
            "http://127.0.0.1:8000"
        );
        assert_eq!(
            oasp_http_base("wss://gw.example.com/v1/oasp/ws"),
            "https://gw.example.com"
        );

        let magi_req: VideoGenRequest = serde_json::from_value(json!({
            "model": "magi-2",
            "prompt": "A serene dawn over a misty Kyoto pond",
            "seconds": 5.0,
            "resolution": "540p",
            "upscale_ane": true,
            "interp_fps": 2
        }))
        .unwrap();
        let magi_job = prepare_video_job(&magi_req, &magi_req.prompt);
        assert_eq!(magi_job.model, "magi-2");
        assert_eq!(magi_job.oasp_input["resolution"], "540p");
        assert_eq!(magi_job.oasp_input["upscale_ane"], true);
        assert_eq!(magi_job.oasp_input["interp_fps"], 2);
        assert_eq!(magi_job.oasp_input["seconds"], 5.0);

        let h3_req: VideoGenRequest = serde_json::from_value(json!({
            "prompt": "Starship launch",
            "tier": "hd_1080p",
            "steps": 2
        }))
        .unwrap();
        let h3_job = prepare_video_job(&h3_req, &h3_req.prompt);
        assert_eq!(h3_job.model, "minimax-h3");
        assert_eq!(h3_job.oasp_input["width"], 896);
        assert_eq!(h3_job.oasp_input["height"], 512);
        assert_eq!(h3_job.oasp_input["upscale_w"], 1792);
        assert_eq!(h3_job.oasp_input["upscale_h"], 1024);

        let completed_envelope = json!({
            "type": "task.completed",
            "download_url": "/v1/videos/files/demo/output.mp4",
            "output": [{ "type": "video", "download_url": "/v1/videos/files/demo/output.mp4" }],
            "result": { "out_res": "1536x896", "dit_s": 3.03, "total_s": 4.01 }
        });
        let extracted = completed_video_payload(&completed_envelope);
        assert_eq!(extracted["out_res"], "1536x896");
        assert_eq!(extracted["dit_s"], 3.03);
    }

    #[tokio::test]
    async fn poll_oasp_video_task_http_recovers_past_transient_502_and_cancels_cleanly() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        use axum::Router;
        use axum::routing::get;

        let hits = Arc::new(AtomicUsize::new(0));
        let deleted = Arc::new(AtomicBool::new(false));
        let hits_get = hits.clone();
        let del_flag = deleted.clone();

        let app = Router::new().route(
            "/v1/videos/{id}",
            get(move || {
                let n = hits_get.fetch_add(1, Ordering::SeqCst);
                async move {
                    match n {
                        0 => (
                            StatusCode::BAD_GATEWAY,
                            Json(json!({ "error": "transient proxy 502" })),
                        )
                            .into_response(),
                        _ => Json(json!({
                            "id": "tsk_recover",
                            "status": "completed",
                            "download_url": "/v1/videos/files/recover/output.mp4",
                            "result": {
                                "out_res": "1280x720",
                                "total_s": 412.5,
                                "download_url": "/v1/videos/files/recover/output.mp4"
                            }
                        }))
                        .into_response(),
                    }
                }
            })
            .delete(move || {
                del_flag.store(true, Ordering::SeqCst);
                async { StatusCode::OK }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let base = format!("http://{addr}");
        let recovered = poll_oasp_video_task_http(
            &base,
            None,
            "magi-2",
            "tsk_recover",
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(recovered["status"], "completed");
        assert_eq!(completed_video_payload(&recovered)["out_res"], "1280x720");
        assert!(hits.load(Ordering::SeqCst) >= 2);

        // Pre-cancelled token triggers DELETE /v1/videos/{id} immediately.
        let cancel = CancellationToken::new();
        cancel.cancel();
        let err = poll_oasp_video_task_http(&base, None, "magi-2", "tsk_recover", cancel, None)
            .await
            .unwrap_err();
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
        assert!(deleted.load(Ordering::SeqCst));

        server.abort();
    }
}

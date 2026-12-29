//! Authenticated HTTP proxy endpoints for ASR, TTS, voice cloning, podcast synthesis,
//! and image generation backed by external inference endpoints (`OCTOS_ASR_URL`,
//! `OCTOS_TTS_URL`, `OCTOS_IMAGE_URL`).

use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::body::Body;
use axum::extract::{Multipart, Path as AxumPath, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, X_CONTENT_TYPE_OPTIONS};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::AuthIdentity;
use crate::files::store_upload;

pub const MAX_AUDIO_UPLOAD_BYTES: usize = 25 * 1024 * 1024; // 25 MiB
pub const MAX_VOICE_REF_BYTES: usize = 15 * 1024 * 1024; // 15 MiB

const ASR_TIMEOUT: Duration = Duration::from_secs(180);
const TTS_TIMEOUT: Duration = Duration::from_secs(120);
const PODCAST_TIMEOUT: Duration = Duration::from_secs(360);
const IMAGE_TIMEOUT: Duration = Duration::from_secs(240);

#[derive(Debug, Clone, Default)]
pub struct MediaEndpoints {
    pub asr_url: Option<String>,
    pub tts_url: Option<String>,
    pub image_url: Option<String>,
}

impl MediaEndpoints {
    pub fn from_env() -> Self {
        Self {
            asr_url: clean_env_url("OCTOS_ASR_URL"),
            tts_url: clean_env_url("OCTOS_TTS_URL"),
            image_url: clean_env_url("OCTOS_IMAGE_URL"),
        }
    }
}

fn clean_env_url(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
}

fn build_http_client(timeout: Duration) -> Result<reqwest::Client, MediaProxyError> {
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
    pub voice_clone: bool,
    pub podcast: bool,
    pub image: bool,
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
    #[serde(default)]
    pub duration_sec: f64,
    #[serde(default)]
    pub wall_ms: Option<f64>,
}

fn default_true() -> bool {
    true
}

fn sanitize_header_token(raw: &str, fallback: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|&c| !matches!(c, '\r' | '\n' | '"' | '\\'))
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

/// Build an RFC 7578 `multipart/form-data` payload with text fields and one binary file part.
pub(crate) fn build_multipart_body(
    boundary: &str,
    text_fields: &[(&str, &str)],
    file_field: (&str, &str, &str, &[u8]),
) -> Vec<u8> {
    let (field_name, filename, content_type, data) = file_field;
    let safe_field = sanitize_header_token(field_name, "file");
    let safe_filename = sanitize_header_token(filename, "audio.bin");
    let safe_ct = sanitize_header_token(content_type, "application/octet-stream");

    let mut body = Vec::with_capacity(data.len() + 512);
    for (name, value) in text_fields {
        let safe_name = sanitize_header_token(name, "field");
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"{safe_name}\"\r\n\r\n").as_bytes(),
        );
        body.extend_from_slice(value.as_bytes());
        body.extend_from_slice(b"\r\n");
    }

    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        format!(
            "Content-Disposition: form-data; name=\"{safe_field}\"; filename=\"{safe_filename}\"\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(format!("Content-Type: {safe_ct}\r\n\r\n").as_bytes());
    body.extend_from_slice(data);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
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

/// Call the configured ASR endpoint to transcribe raw audio bytes.
pub async fn transcribe_audio_bytes(
    bytes: &[u8],
    filename: &str,
    mime: &str,
    language: Option<&str>,
) -> Result<AsrTranscription, MediaProxyError> {
    let endpoints = MediaEndpoints::from_env();
    let Some(base) = endpoints.asr_url else {
        return Err(MediaProxyError::unavailable(
            "ASR service is not configured (set OCTOS_ASR_URL)",
        ));
    };
    if bytes.is_empty() {
        return Err(MediaProxyError::bad_request("audio file is empty"));
    }
    if bytes.len() > MAX_AUDIO_UPLOAD_BYTES {
        return Err(MediaProxyError::payload_too_large(
            "audio file exceeds 25 MiB limit",
        ));
    }

    let boundary = format!("octos-asr-{}", Uuid::now_v7().simple());
    let mut fields: Vec<(&str, &str)> = Vec::new();
    if let Some(lang) = language.map(str::trim).filter(|s| !s.is_empty()) {
        fields.push(("language", lang));
    }
    let payload = build_multipart_body(&boundary, &fields, ("file", filename, mime, bytes));
    let client = build_http_client(ASR_TIMEOUT)?;
    let resp = client
        .post(format!("{base}/v1/audio/transcriptions"))
        .header(
            reqwest::header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(payload)
        .send()
        .await
        .map_err(|e| MediaProxyError::bad_gateway(format!("ASR request failed: {e}")))?;

    let status = resp.status();
    let body_text = resp
        .text()
        .await
        .map_err(|e| MediaProxyError::bad_gateway(format!("ASR read failed: {e}")))?;
    if !status.is_success() {
        return Err(MediaProxyError::bad_gateway(format!(
            "ASR upstream returned {status}: {body_text}"
        )));
    }

    serde_json::from_str::<AsrTranscription>(&body_text)
        .map_err(|e| MediaProxyError::bad_gateway(format!("invalid ASR JSON response: {e}")))
}

/// `GET /api/media/capabilities` — advertise configured multimodal services without leaking URLs.
pub async fn media_capabilities() -> Json<MediaCapabilitiesResponse> {
    let ep = MediaEndpoints::from_env();
    let tts = ep.tts_url.is_some();
    Json(MediaCapabilitiesResponse {
        asr: ep.asr_url.is_some(),
        tts,
        voice_clone: tts,
        podcast: tts,
        image: ep.image_url.is_some(),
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

/// `GET /api/audio/voices` — list built-in and cloned voices from `OCTOS_TTS_URL`.
pub async fn list_voices() -> Result<Json<Value>, MediaProxyError> {
    let Some(base) = MediaEndpoints::from_env().tts_url else {
        return Err(MediaProxyError::unavailable(
            "TTS service is not configured (set OCTOS_TTS_URL)",
        ));
    };
    let client = build_http_client(Duration::from_secs(15))?;
    let resp = client
        .get(format!("{base}/v1/voices"))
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
    Ok(Json(value))
}

/// `POST /api/audio/voices/register` — register a cloned voice reference sample (WAV/MP3/M4A/WebM).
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
    let Some(base) = MediaEndpoints::from_env().tts_url else {
        return Err(MediaProxyError::unavailable(
            "TTS service is not configured (set OCTOS_TTS_URL)",
        ));
    };

    let mut file_bytes: Option<Vec<u8>> = None;
    let mut filename = "voice_sample.webm".to_string();
    let mut mime = "audio/webm".to_string();
    let mut name = String::new();
    let mut lang = "Chinese".to_string();
    let mut ref_text = String::new();

    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| MediaProxyError::bad_request(format!("invalid multipart form: {e}")))?
    {
        match field.name().unwrap_or("") {
            "file" | "audio" => {
                if let Some(fn_raw) = field.file_name().filter(|s| !s.trim().is_empty()) {
                    filename = fn_raw.to_string();
                }
                if let Some(ct) = field.content_type().filter(|s| !s.trim().is_empty()) {
                    mime = ct.to_string();
                }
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
    if name.is_empty() {
        name = "Custom Voice".to_string();
    }

    let boundary = format!("octos-voice-{}", Uuid::now_v7().simple());
    let mut text_fields: Vec<(&str, &str)> = vec![("name", &name), ("lang", &lang)];
    if !ref_text.is_empty() {
        text_fields.push(("ref_text", &ref_text));
    }
    let payload = build_multipart_body(&boundary, &text_fields, ("file", &filename, &mime, &bytes));
    let client = build_http_client(Duration::from_secs(60))?;
    let resp = client
        .post(format!("{base}/v1/voices/register"))
        .header(
            reqwest::header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(payload)
        .send()
        .await
        .map_err(|e| MediaProxyError::bad_gateway(format!("voice registration failed: {e}")))?;

    let status = resp.status();
    let value: Value = resp
        .json()
        .await
        .map_err(|e| MediaProxyError::bad_gateway(format!("invalid register JSON: {e}")))?;
    if !status.is_success() {
        let msg = value
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("voice registration rejected");
        return Err(MediaProxyError::bad_request(msg));
    }
    Ok(Json(value))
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
    let Some(base) = MediaEndpoints::from_env().tts_url else {
        return Err(MediaProxyError::unavailable(
            "TTS service is not configured (set OCTOS_TTS_URL)",
        ));
    };
    let client = build_http_client(Duration::from_secs(15))?;
    let resp = client
        .delete(format!("{base}/v1/voices/{voice_id}"))
        .send()
        .await
        .map_err(|e| MediaProxyError::bad_gateway(format!("delete voice failed: {e}")))?;
    let status = resp.status();
    let value: Value = resp
        .json()
        .await
        .map_err(|e| MediaProxyError::bad_gateway(format!("invalid delete voice JSON: {e}")))?;
    if !status.is_success() {
        let msg = value
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("failed to delete voice");
        return Err(MediaProxyError::bad_request(msg));
    }
    Ok(Json(value))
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

/// `POST /api/audio/speech` — synthesize single-speaker TTS audio (WAV or MP3).
pub async fn audio_speech(Json(req): Json<SpeechRequest>) -> Result<Response, MediaProxyError> {
    let Some(base) = MediaEndpoints::from_env().tts_url else {
        return Err(MediaProxyError::unavailable(
            "TTS service is not configured (set OCTOS_TTS_URL)",
        ));
    };
    let text = req.input.trim();
    if text.is_empty() {
        return Err(MediaProxyError::bad_request("`input` text is required"));
    }
    let fmt = match req.response_format.as_deref() {
        Some("mp3") => "mp3",
        _ => "wav",
    };
    let client = build_http_client(TTS_TIMEOUT)?;
    let resp = client
        .post(format!("{base}/v1/audio/speech"))
        .json(&json!({
            "input": text,
            "voice": req.voice.as_deref().unwrap_or("host_a"),
            "lang": req.lang,
            "response_format": fmt,
        }))
        .send()
        .await
        .map_err(|e| MediaProxyError::bad_gateway(format!("TTS synthesis failed: {e}")))?;

    let status = resp.status();
    let ct = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or(if fmt == "mp3" {
            "audio/mpeg"
        } else {
            "audio/wav"
        })
        .to_string();
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| MediaProxyError::bad_gateway(format!("TTS body read failed: {e}")))?;
    if !status.is_success() {
        return Err(MediaProxyError::bad_gateway(format!(
            "TTS upstream returned {status}: {}",
            String::from_utf8_lossy(&bytes)
        )));
    }

    Response::builder()
        .status(StatusCode::OK)
        .header(
            CONTENT_TYPE,
            HeaderValue::from_str(&ct).unwrap_or_else(|_| HeaderValue::from_static("audio/wav")),
        )
        .header(CACHE_CONTROL, HeaderValue::from_static("private, no-store"))
        .header(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"))
        .body(Body::from(bytes.to_vec()))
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
    #[serde(default = "default_true")]
    pub save: bool,
}

/// `POST /api/audio/podcast` — synthesize a multi-speaker NotebookLM podcast and persist it
/// under the user's upload storage (`up/<b64>/<name>.mp3`) so `<audio>` can play it via `/api/files`.
pub async fn audio_podcast(
    State(state): State<Arc<AppState>>,
    axum::Extension(identity): axum::Extension<AuthIdentity>,
    Json(req): Json<PodcastRequest>,
) -> Result<Response, MediaProxyError> {
    let Some(base) = MediaEndpoints::from_env().tts_url else {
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

    let fmt = match req.response_format.as_deref() {
        Some("wav") => "wav",
        _ => "mp3",
    };
    let pause_ms = req.pause_ms.unwrap_or(320).clamp(0, 2000);
    let client = build_http_client(PODCAST_TIMEOUT)?;
    let resp = client
        .post(format!("{base}/v1/audio/podcast"))
        .json(&json!({
            "turns": clean_turns,
            "pause_ms": pause_ms,
            "response_format": fmt,
        }))
        .send()
        .await
        .map_err(|e| MediaProxyError::bad_gateway(format!("podcast synthesis failed: {e}")))?;

    let status = resp.status();
    let duration_sec = resp
        .headers()
        .get("x-audio-duration-sec")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<f64>().ok());
    let mime = if fmt == "mp3" {
        "audio/mpeg"
    } else {
        "audio/wav"
    };
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| MediaProxyError::bad_gateway(format!("podcast body read failed: {e}")))?;
    if !status.is_success() {
        return Err(MediaProxyError::bad_gateway(format!(
            "podcast upstream returned {status}: {}",
            String::from_utf8_lossy(&bytes)
        )));
    }

    if !req.save {
        return Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, HeaderValue::from_static(mime))
            .header(CACHE_CONTROL, HeaderValue::from_static("private, no-store"))
            .header(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"))
            .body(Body::from(bytes.to_vec()))
            .map_err(|e| MediaProxyError::internal(e.to_string()));
    }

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
    let filename = format!("{stem}.{fmt}");
    let stored = store_upload(
        &state.store.uploads_dir(),
        &identity.user.id,
        &filename,
        Some(mime.to_string()),
        &bytes,
    )
    .map_err(|e| MediaProxyError::internal(format!("failed to save podcast audio: {e}")))?;

    Ok(Json(json!({
        "ok": true,
        "handle": stored.handle,
        "filename": stored.filename,
        "mime_type": stored.mime_type.unwrap_or_else(|| mime.to_string()),
        "size_bytes": stored.size_bytes,
        "duration_sec": duration_sec,
        "turn_count": clean_turns.len(),
    }))
    .into_response())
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
    let Some(base) = MediaEndpoints::from_env().image_url else {
        return Err(MediaProxyError::unavailable(
            "Image generation service is not configured (set OCTOS_IMAGE_URL)",
        ));
    };
    let prompt = req.prompt.trim();
    if prompt.is_empty() {
        return Err(MediaProxyError::bad_request("`prompt` is required"));
    }
    let client = build_http_client(IMAGE_TIMEOUT)?;
    let resp = client
        .post(format!("{base}/v1/images/generations"))
        .json(&json!({
            "prompt": prompt,
            "size": req.size.as_deref().unwrap_or("1024x1024"),
            "steps": req.steps.unwrap_or(8).clamp(1, 30),
            "response_format": req.response_format.as_deref().unwrap_or("b64_json"),
        }))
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
    fn multipart_body_frames_fields_and_binary_file() {
        let body = build_multipart_body(
            "test-boundary",
            &[("name", "Boss Voice"), ("lang", "Chinese")],
            (
                "file",
                "clip\"bad\r\n.wav",
                "audio/wav",
                b"RIFF\x00\x01WAVE",
            ),
        );
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("--test-boundary\r\n"));
        assert!(text.contains("name=\"name\"\r\n\r\nBoss Voice\r\n"));
        assert!(text.contains("name=\"lang\"\r\n\r\nChinese\r\n"));
        assert!(text.contains("filename=\"clipbad.wav\""));
        assert!(text.contains("Content-Type: audio/wav\r\n\r\n"));
        assert!(body.ends_with(b"\r\n--test-boundary--\r\n"));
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

        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/media/capabilities")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }
}

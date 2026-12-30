//! Authenticated HTTP proxy endpoints for ASR, TTS, voice cloning, podcast synthesis,
//! image generation, and video generation backed by OminiX-API / OASP
//! (`OCTOS_ASR_URL`, `OCTOS_TTS_URL`, `OCTOS_IMAGE_URL`, `OCTOS_VIDEO_URL`,
//! optional `OCTOS_MEDIA_API_KEY`).

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use axum::Json;
use axum::body::Body;
use axum::extract::{Multipart, Path as AxumPath, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, X_CONTENT_TYPE_OPTIONS};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use futures::{SinkExt as _, StreamExt as _};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use uuid::Uuid;

use crate::AppState;
use crate::auth::AuthIdentity;
use crate::files::store_upload;
use crate::media_store::{
    StoredPodcastRecord, StoredPodcastTurn, StoredVideoRecord, delete_stored_podcast,
    delete_stored_video, delete_stored_voice, get_stored_voice, list_stored_podcasts,
    list_stored_videos, list_stored_voices, normalize_audio_to_wav, now_unix_secs,
    record_stored_podcast, record_stored_video, register_stored_voice, rename_stored_podcast,
    stitch_wav_segments, transcode_wav_to_mp3,
};

pub const MAX_AUDIO_UPLOAD_BYTES: usize = 25 * 1024 * 1024; // 25 MiB
pub const MAX_VOICE_REF_BYTES: usize = 15 * 1024 * 1024; // 15 MiB

const ASR_TIMEOUT: Duration = Duration::from_secs(180);
const TTS_TIMEOUT: Duration = Duration::from_secs(180);
const IMAGE_TIMEOUT: Duration = Duration::from_secs(240);
const VIDEO_TIMEOUT: Duration = Duration::from_secs(2400);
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
        .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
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

/// Call the configured ASR endpoint (OminiX-API `/v1/audio/transcriptions`)
/// to transcribe raw audio bytes (normalizing non-WAV uploads to 24 kHz WAV).
pub async fn transcribe_audio_bytes(
    bytes: &[u8],
    _filename: &str,
    _mime: &str,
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

    let wav_bytes = normalize_audio_to_wav(bytes)
        .await
        .map_err(|e| MediaProxyError::bad_request(e.to_string()))?;
    let encoded = base64::engine::general_purpose::STANDARD.encode(&wav_bytes);
    let mut body = json!({
        "model": "qwen3-asr",
        "file": encoded,
    });
    if let Some(lang) = language.map(str::trim).filter(|s| !s.is_empty()) {
        body["language"] = json!(lang);
    }

    let client = build_http_client(ASR_TIMEOUT)?;
    let resp = apply_bearer(
        client
            .post(format!("{base}/v1/audio/transcriptions"))
            .json(&body),
        endpoints.api_key.as_deref(),
    )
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

async fn discover_video_models(base: &str, api_key: Option<&str>) -> Vec<String> {
    let Ok(client) = build_http_client(Duration::from_secs(3)) else {
        return vec!["minimax-h3".to_string()];
    };
    let resp = apply_bearer(client.get(format!("{base}/v1/models")), api_key)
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

    let client = build_http_client(Duration::from_secs(15))?;
    let resp = apply_bearer(
        client.get(format!("{base}/v1/voices")),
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

async fn synthesize_turn_wav(
    data_dir: &Path,
    base: &str,
    api_key: Option<&str>,
    voice: &str,
    text: &str,
    lang: Option<&str>,
) -> Result<Vec<u8>, MediaProxyError> {
    let client = build_http_client(TTS_TIMEOUT)?;
    let resolved_lang = normalize_tts_language(lang, text);
    let resp = if let Some((rec, ref_audio)) = get_stored_voice(data_dir, voice) {
        let effective_lang = if lang.is_some() {
            resolved_lang.clone()
        } else if text.chars().any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c)) {
            "chinese".to_string()
        } else {
            normalize_tts_language(Some(rec.lang.as_str()), text)
        };
        let boundary = format!("octos-clone-{}", Uuid::now_v7().simple());
        let payload = build_multipart_body(
            &boundary,
            &[("input", text), ("language", &effective_lang)],
            ("reference_audio", &rec.filename, "audio/wav", &ref_audio),
        );
        apply_bearer(
            client
                .post(format!("{base}/v1/audio/tts/clone?format=wav"))
                .header(
                    reqwest::header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(payload),
            api_key,
        )
        .send()
        .await
        .map_err(|e| MediaProxyError::bad_gateway(format!("TTS clone request failed: {e}")))?
    } else {
        let mapped_voice = match voice {
            "host_a" | "" => "vivian",
            "host_b" => "ryan",
            "ellen" => "serena",
            other => other,
        };
        apply_bearer(
            client
                .post(format!("{base}/v1/audio/speech?format=wav"))
                .json(&json!({
                    "model": "qwen3-tts-customvoice",
                    "input": text,
                    "voice": mapped_voice,
                    "language": resolved_lang,
                    "response_format": "wav",
                })),
            api_key,
        )
        .send()
        .await
        .map_err(|e| MediaProxyError::bad_gateway(format!("TTS synthesis failed: {e}")))?
    };

    let status = resp.status();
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
    if bytes.len() <= 44 {
        return Err(MediaProxyError::bad_gateway(
            "TTS upstream returned empty audio payload",
        ));
    }
    Ok(bytes.to_vec())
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

/// `POST /api/audio/podcast` — synthesize a multi-speaker NotebookLM podcast turn-by-turn
/// using OminiX-API TTS & voice cloning, stitch PCM with pauses, encode MP3/WAV, and persist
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
    let mut segments = Vec::with_capacity(clean_turns.len());
    for (idx, turn) in clean_turns.iter().enumerate() {
        let default_voice = if idx % 2 == 0 { "vivian" } else { "ryan" };
        let voice = turn
            .voice
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(default_voice);
        let wav = synthesize_turn_wav(
            state.store.data_dir(),
            &base,
            ep.api_key.as_deref(),
            voice,
            turn.text.trim(),
            turn.lang.as_deref(),
        )
        .await?;
        segments.push(wav);
    }

    let (stitched_wav, duration_sec) = stitch_wav_segments(&segments, pause_ms)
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

    if !req.save {
        return Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, HeaderValue::from_static(mime))
            .header(CACHE_CONTROL, HeaderValue::from_static("private, no-store"))
            .header(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"))
            .body(Body::from(bytes))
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
    let filename = format!("{stem}.{ext}");
    let stored = store_upload(
        &state.store.uploads_dir(),
        &identity.user.id,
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
        owner_user_id: identity.user.id.clone(),
        title,
        handle: stored.handle.clone(),
        filename: stored.filename.clone(),
        mime_type: resolved_mime.clone(),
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

    Ok(Json(json!({
        "ok": true,
        "id": saved.id,
        "handle": stored.handle,
        "filename": stored.filename,
        "mime_type": resolved_mime,
        "size_bytes": resolved_size,
        "duration_sec": rounded_dur,
        "turn_count": clean_turns.len(),
        "podcast": saved,
    }))
    .into_response())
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

fn video_oasp_ws_url(base: &str) -> Result<String, MediaProxyError> {
    let trimmed = base.trim().trim_end_matches('/');
    let ws_base = if let Some(rest) = trimmed.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        format!("ws://{rest}")
    } else if trimmed.starts_with("ws://") || trimmed.starts_with("wss://") {
        trimmed.to_string()
    } else {
        return Err(MediaProxyError::bad_request(format!(
            "unsupported OCTOS_VIDEO_URL scheme: {base}"
        )));
    };
    if ws_base.ends_with("/v1/oasp/ws") {
        Ok(ws_base)
    } else {
        Ok(format!("{ws_base}/v1/oasp/ws"))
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
    pub video: Option<StoredVideoRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub created_at: u64,
    pub updated_at: u64,
}

struct VideoJobEntry {
    view: VideoJobView,
    cancel: tokio_util::sync::CancellationToken,
}

fn video_jobs_registry() -> &'static Mutex<HashMap<String, VideoJobEntry>> {
    static JOBS: OnceLock<Mutex<HashMap<String, VideoJobEntry>>> = OnceLock::new();
    JOBS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn update_video_job(job_id: Option<&str>, f: impl FnOnce(&mut VideoJobView)) {
    let Some(id) = job_id else { return };
    let mut map = video_jobs_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(entry) = map.get_mut(id) {
        f(&mut entry.view);
        entry.view.updated_at = now_unix_secs();
    }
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

async fn submit_oasp_video_task(
    ws_url: &str,
    api_key: Option<&str>,
    model: &str,
    input: Value,
    cancel: tokio_util::sync::CancellationToken,
    job_id: Option<&str>,
) -> Result<Value, MediaProxyError> {
    let mut ws_req = ws_url
        .into_client_request()
        .map_err(|e| MediaProxyError::bad_gateway(format!("invalid OASP WS URL: {e}")))?;
    if let Some(key) = api_key.map(str::trim).filter(|s| !s.is_empty()) {
        let header_val = HeaderValue::from_str(&format!("Bearer {key}"))
            .map_err(|e| MediaProxyError::bad_gateway(format!("invalid API key header: {e}")))?;
        ws_req.headers_mut().insert("Authorization", header_val);
    }

    let (mut ws, _) = tokio::time::timeout(
        Duration::from_secs(15),
        tokio_tungstenite::connect_async(ws_req),
    )
    .await
    .map_err(|_| MediaProxyError::bad_gateway("OASP video WebSocket connect timed out"))?
    .map_err(|e| {
        MediaProxyError::bad_gateway(format!("OASP video WebSocket connect failed: {e}"))
    })?;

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

    let submit = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "task.submit",
        "params": {
            "modality": "video",
            "model": model,
            "schedule": { "class": "batch", "priority": 80 },
            "input": input
        }
    });
    ws.send(WsMessage::Text(submit.to_string().into()))
        .await
        .map_err(|e| MediaProxyError::bad_gateway(format!("OASP task.submit send failed: {e}")))?;

    let mut active_task_id: Option<String> = None;
    let mut cancelled_by_user = false;
    let wait_res = tokio::time::timeout(VIDEO_TIMEOUT, async {
        loop {
            let next_frame = tokio::select! {
                _ = cancel.cancelled() => {
                    cancelled_by_user = true;
                    return Err(MediaProxyError::bad_request("video generation cancelled"));
                }
                frame = ws.next() => frame,
            };
            let Some(frame) = next_frame else {
                break;
            };
            let msg = frame.map_err(|e| {
                MediaProxyError::bad_gateway(format!("OASP video stream error: {e}"))
            })?;
            match msg {
                WsMessage::Text(text) => {
                    let val: Value = serde_json::from_str(text.as_ref()).map_err(|e| {
                        MediaProxyError::bad_gateway(format!("invalid OASP frame JSON: {e}"))
                    })?;
                    if val.get("id").and_then(Value::as_u64) == Some(2) {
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
                        if let Some(ref tid) = active_task_id {
                            update_video_job(job_id, |v| {
                                v.oasp_task_id = Some(tid.clone());
                                v.status = "running".to_string();
                            });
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
                        match ev_type {
                            "task.queued" => update_video_job(job_id, |v| {
                                v.status = "queued".to_string();
                            }),
                            "task.admission" | "task.started" | "task.progress" | "task.delta" => {
                                update_video_job(job_id, |v| {
                                    v.status = "running".to_string();
                                });
                            }
                            "task.completed" => return Ok(params.clone()),
                            "task.failed" | "task.cancelled" | "task.deadline_missed" => {
                                let detail = params
                                    .get("error")
                                    .and_then(|e| {
                                        e.as_str()
                                            .or_else(|| e.get("message").and_then(Value::as_str))
                                    })
                                    .or_else(|| params.get("message").and_then(Value::as_str))
                                    .or_else(|| params.get("reason").and_then(Value::as_str))
                                    .unwrap_or(ev_type);
                                return Err(MediaProxyError::bad_gateway(format!(
                                    "{model} video task {ev_type}: {detail}"
                                )));
                            }
                            _ => {}
                        }
                    }
                }
                WsMessage::Ping(p) => {
                    let _ = ws.send(WsMessage::Pong(p)).await;
                }
                WsMessage::Close(_) => {
                    return Err(MediaProxyError::bad_gateway(format!(
                        "{model} OASP video stream closed before task.completed"
                    )));
                }
                _ => {}
            }
        }
        Err(MediaProxyError::bad_gateway(format!(
            "{model} OASP video stream ended before task.completed"
        )))
    })
    .await;

    let result = match wait_res {
        Ok(Ok(res)) => res,
        Ok(Err(err)) => {
            if cancelled_by_user && let Some(tid) = active_task_id {
                let cancel_frame = json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "task.cancel",
                    "params": { "task_id": tid }
                });
                let _ = ws
                    .send(WsMessage::Text(cancel_frame.to_string().into()))
                    .await;
            }
            let _ = ws.close(None).await;
            return Err(err);
        }
        Err(_) => {
            if let Some(tid) = active_task_id {
                let cancel_frame = json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "task.cancel",
                    "params": { "task_id": tid }
                });
                let _ = ws
                    .send(WsMessage::Text(cancel_frame.to_string().into()))
                    .await;
            }
            let _ = ws.close(None).await;
            return Err(MediaProxyError::bad_gateway(format!(
                "{model} video generation timed out"
            )));
        }
    };

    let _ = ws.close(None).await;
    Ok(result)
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
    let ws_url = video_oasp_ws_url(&base)?;
    let started = std::time::Instant::now();
    let completed = submit_oasp_video_task(
        &ws_url,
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
        format!("{base}{download_url}")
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
        video: None,
        error: None,
        created_at: now,
        updated_at: now,
    };
    let cancel = tokio_util::sync::CancellationToken::new();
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

    let bg_job_id = job_id.clone();
    let owner_id = identity.user.id.clone();
    tokio::spawn(async move {
        match execute_video_job(state, owner_id, req, cancel.clone(), Some(&bg_job_id)).await {
            Ok(saved) => update_video_job(Some(&bg_job_id), |v| {
                v.status = "completed".to_string();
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
    let map = video_jobs_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut jobs: Vec<VideoJobView> = map
        .values()
        .filter(|e| identity.is_admin() || e.view.owner_user_id == identity.user.id)
        .map(|e| e.view.clone())
        .collect();
    jobs.sort_by_key(|j| std::cmp::Reverse(j.created_at));
    Json(json!({ "ok": true, "jobs": jobs }))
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
    Ok(Json(json!({ "ok": true, "job": entry.view })))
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
    fn video_oasp_ws_url_and_dual_model_inputs() {
        assert_eq!(
            video_oasp_ws_url("http://127.0.0.1:8000").unwrap(),
            "ws://127.0.0.1:8000/v1/oasp/ws"
        );
        assert_eq!(
            video_oasp_ws_url("https://gw.example.com/").unwrap(),
            "wss://gw.example.com/v1/oasp/ws"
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
}

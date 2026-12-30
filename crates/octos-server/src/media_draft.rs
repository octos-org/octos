//! LLM-backed drafting for Studio media workflows (`POST /api/media/draft`).
//!
//! Turns selected Notes / source excerpts into:
//! - `kind: "podcast"`: crisp, spoken-word two-host dialogue (`Host A:` / `Host B:`)
//!   in the requested output language (`chinese`, `english`, `japanese`, `korean`, or `auto`).
//! - `kind: "video"`: vivid visual + ambient-audio scene prompt for MiniMax-H3.

use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::State;
use serde::Deserialize;
use serde_json::{Value, json};
use url::Url;

use crate::AppState;
use crate::auth::AuthIdentity;
use crate::media_proxy::{MediaProxyError, apply_bearer, build_http_client};

const DRAFT_TIMEOUT: Duration = Duration::from_secs(90);
const MAX_CONTENT_CHARS: usize = 1_800;

#[derive(Debug, Deserialize)]
pub struct MediaDraftRequest {
    /// `"podcast"` or `"video"`.
    pub kind: String,
    #[serde(default)]
    pub title: Option<String>,
    /// Selected note(s) or source markdown to transform (optional when refining `current_script` or using `instruction`).
    #[serde(default)]
    pub content: String,
    /// Existing draft script/prompt to refine when fine-tuning.
    #[serde(default)]
    pub current_script: Option<String>,
    /// Natural-language fine-tuning or drafting instruction from the user.
    #[serde(default)]
    pub instruction: Option<String>,
    /// Target output language: `"auto"`, `"chinese"`, `"english"`, `"japanese"`, `"korean"`.
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub host_a: Option<String>,
    #[serde(default)]
    pub host_b: Option<String>,
    #[serde(default)]
    pub turns: Option<usize>,
}

fn chat_completions_url(base_url: &str) -> Option<String> {
    let trimmed = base_url.trim().trim_end_matches('/');
    let http_url = if let Some(rest) = trimmed.strip_prefix("ws://") {
        format!("http://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("wss://") {
        format!("https://{rest}")
    } else if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else {
        return None;
    };
    let parsed = Url::parse(&http_url).ok()?;
    let origin = parsed.origin().ascii_serialization();
    if parsed.path().contains("/oasp") || parsed.path().is_empty() || parsed.path() == "/" {
        Some(format!("{origin}/v1/chat/completions"))
    } else if parsed.path().ends_with("/chat/completions") {
        Some(http_url)
    } else if parsed.path().ends_with("/v1") {
        Some(format!("{http_url}/chat/completions"))
    } else {
        Some(format!("{origin}/v1/chat/completions"))
    }
}

fn resolve_target_language(requested: Option<&str>, content: &str) -> &'static str {
    if let Some(raw) = requested.map(str::trim).filter(|s| !s.is_empty()) {
        match raw.to_ascii_lowercase().as_str() {
            "zh" | "zh-cn" | "zh-tw" | "chinese" => return "Chinese",
            "en" | "en-us" | "english" => return "English",
            "ja" | "jp" | "japanese" => return "Japanese",
            "ko" | "kr" | "korean" => return "Korean",
            _ => {}
        }
    }
    if content
        .chars()
        .any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c))
    {
        "Chinese"
    } else {
        "English"
    }
}

/// `POST /api/media/draft` — use the user's configured LLM route to draft a clean
/// podcast dialogue script or cinematic video prompt from selected notes/sources.
pub async fn draft_media(
    State(state): State<Arc<AppState>>,
    axum::Extension(identity): axum::Extension<AuthIdentity>,
    Json(req): Json<MediaDraftRequest>,
) -> Result<Json<Value>, MediaProxyError> {
    let content = req.content.trim();
    let current_script = req
        .current_script
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let instruction = req
        .instruction
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if content.is_empty() && current_script.is_none() && instruction.is_none() {
        return Err(MediaProxyError::bad_request(
            "`content`, `current_script`, or `instruction` is required",
        ));
    }
    let kind = req.kind.trim().to_ascii_lowercase();
    if kind != "podcast" && kind != "video" {
        return Err(MediaProxyError::bad_request(
            "`kind` must be `podcast` or `video`",
        ));
    }

    let (profile, routes) = state
        .store
        .profile_llm_settings(&identity.user.id)
        .map_err(|e| MediaProxyError::internal(format!("failed loading LLM settings: {e}")))?;
    let route = routes
        .into_iter()
        .next()
        .ok_or_else(|| MediaProxyError::unavailable("no LLM route configured for this profile"))?;
    let endpoint = chat_completions_url(&route.config.base_url).ok_or_else(|| {
        MediaProxyError::unavailable(format!(
            "active LLM route `{}` does not expose an HTTP chat completions endpoint",
            route.config.base_url
        ))
    })?;
    let model = profile
        .and_then(|p| p.default_model)
        .or_else(|| route.config.models.first().cloned())
        .ok_or_else(|| MediaProxyError::unavailable("no default model configured"))?;

    let lang_probe = instruction
        .or(current_script)
        .filter(|s| !s.is_empty())
        .unwrap_or(content);
    let target_lang = resolve_target_language(req.language.as_deref(), lang_probe);
    let source_budget = if current_script.is_some() {
        900
    } else {
        MAX_CONTENT_CHARS
    };
    let excerpt: String = content.chars().take(source_budget).collect();
    let script_excerpt: Option<String> = current_script.map(|s| s.chars().take(1_200).collect());
    let title_hint = req
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Podcast Episode");

    let (system_prompt, user_prompt, max_tokens) = if kind == "podcast" {
        let turns = req.turns.unwrap_or(4).clamp(2, 10);
        let host_a = req.host_a.as_deref().unwrap_or("Host A");
        let host_b = req.host_b.as_deref().unwrap_or("Host B");
        let sys = if script_excerpt.is_some() && instruction.is_some() {
            format!(
                "You are an expert podcast script editor. Revise the user's existing two-host dialogue \
                 strictly following their editing instruction, written in {target_lang}. \
                 Write the exact number of alternating turns requested by the user (or 4–6 alternating turns if not specified; \
                 do NOT stop at 2 lines unless the user asks for 2 lines). \
                 Output ONLY alternating dialogue lines formatted strictly as:\n\
                 Host A: <spoken sentence>\n\
                 Host B: <spoken sentence>\n\
                 Host A: <spoken sentence>\n\
                 Host B: <spoken sentence>\n\
                 Rules: honor the requested tone, pacing, turn count, or angle changes; keep each turn natural \
                 and spoken-word ready; no Markdown symbols (*, #, `, [] or bullet lists), no stage directions, \
                 and no commentary outside the Host A/Host B lines."
            )
        } else {
            format!(
                "You are an expert NotebookLM-style podcast scriptwriter. \
                 Write a natural, engaging, spoken-word two-host dialogue strictly in {target_lang}. \
                 Output EXACTLY {turns} alternating dialogue lines (Host A, Host B, Host A, Host B...) formatted strictly as:\n\
                 Host A: <spoken sentence>\n\
                 Host B: <spoken sentence>\n\
                 Rules: keep each turn concise (1–2 natural spoken sentences, under 65 Chinese characters or 32 English words), \
                 no Markdown symbols (*, #, `, [] or bullet lists), no file paths or code blocks, \
                 no stage directions, and no preamble or outro outside the Host A/Host B lines."
            )
        };
        let mut sections = vec![format!(
            "Topic: {title_hint}\nHosts: Host A ({host_a}) and Host B ({host_b})\nOutput language: {target_lang}"
        )];
        if let Some(existing) = &script_excerpt {
            sections.push(format!("Current script:\n{existing}"));
        }
        if !excerpt.is_empty() {
            sections.push(format!("Reference notes:\n{excerpt}"));
        }
        if let Some(inst) = instruction {
            sections.push(format!("Editing instruction:\n{inst}"));
        }
        (sys, sections.join("\n\n"), 640)
    } else {
        let sys = format!(
            "You are a film director writing a single visual-and-audio generation prompt for MiniMax-H3 \
             (a synchronized video + 32 kHz stereo audio model). \
             Output ONLY one concise, vivid paragraph strictly in {target_lang} (under 280 characters / 75 words) \
             describing concrete visual imagery, camera motion, lighting, atmosphere, and ambient sound effects. \
             No Markdown, no quotes, no bullet lists, no preamble."
        );
        let mut sections = vec![format!(
            "Topic: {title_hint}\nOutput language: {target_lang}"
        )];
        if let Some(existing) = &script_excerpt {
            sections.push(format!("Current prompt:\n{existing}"));
        }
        if !excerpt.is_empty() {
            sections.push(format!("Reference notes:\n{excerpt}"));
        }
        if let Some(inst) = instruction {
            sections.push(format!("Editing instruction:\n{inst}"));
        }
        (sys, sections.join("\n\n"), 320)
    };

    let client = build_http_client(DRAFT_TIMEOUT)?;
    let resp = apply_bearer(
        client.post(&endpoint).json(&json!({
            "model": model,
            "reasoning_effort": "none",
            "temperature": 0.7,
            "max_tokens": max_tokens,
            "messages": [
                { "role": "system", "content": system_prompt },
                { "role": "user", "content": user_prompt },
            ],
        })),
        route.api_key.as_deref(),
    )
    .send()
    .await
    .map_err(|e| MediaProxyError::bad_gateway(format!("LLM draft request failed: {e}")))?;

    let status = resp.status();
    let val: Value = resp
        .json()
        .await
        .map_err(|e| MediaProxyError::bad_gateway(format!("invalid LLM draft response: {e}")))?;
    if !status.is_success() {
        let msg = val
            .get("error")
            .and_then(|e| {
                e.as_str()
                    .or_else(|| e.get("message").and_then(Value::as_str))
            })
            .unwrap_or("LLM draft failed");
        return Err(MediaProxyError::bad_gateway(format!(
            "LLM draft returned {status}: {msg}"
        )));
    }

    let text = val
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|c| c.first())
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| MediaProxyError::bad_gateway("LLM returned empty draft"))?;

    Ok(Json(json!({
        "ok": true,
        "kind": kind,
        "language": target_lang.to_ascii_lowercase(),
        "model": model,
        "text": text,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_completions_url_normalizes_oasp_and_http_routes() {
        assert_eq!(
            chat_completions_url("ws://127.0.0.1:8000/v1/oasp/ws").as_deref(),
            Some("http://127.0.0.1:8000/v1/chat/completions")
        );
        assert_eq!(
            chat_completions_url("wss://api.example.com/v1/oasp/ws").as_deref(),
            Some("https://api.example.com/v1/chat/completions")
        );
        assert_eq!(
            chat_completions_url("https://api.openai.com/v1").as_deref(),
            Some("https://api.openai.com/v1/chat/completions")
        );
    }

    #[test]
    fn resolve_target_language_honors_explicit_selection_before_auto() {
        assert_eq!(
            resolve_target_language(Some("english"), "中文内容"),
            "English"
        );
        assert_eq!(
            resolve_target_language(Some("chinese"), "English text"),
            "Chinese"
        );
        assert_eq!(resolve_target_language(Some("auto"), "中文内容"), "Chinese");
        assert_eq!(
            resolve_target_language(Some("auto"), "English text"),
            "English"
        );
    }
}

//! Pure-reqwest Telegram Bot transport: NAT-friendly long-polling, Markdown-to-HTML
//! formatting with automatic plaintext fallback and 429 retry-after handling, inbound
//! voice/photo/document downloads, and outbound photo/document uploads.

use std::sync::Arc;
use std::time::Duration;

use eyre::{Result, bail, eyre};
use serde_json::{Value, json};
use tokio::sync::watch;
use tracing::{info, warn};

use crate::AppState;

use super::bridge::{
    InboundImMessage, OUTBOUND_TIMEOUT, PendingInboundMedia, build_safe_im_client,
    dispatch_inbound_message, is_safe_telegram_token, read_json_bounded, url_with_query,
};
use super::media::{
    InboundMediaKind, MAX_IM_MEDIA_BYTES, OutboundFile, build_multipart_body, is_image_filename,
};
use super::store::ImChannelConfig;

const TELEGRAM_POLL_TIMEOUT_SECS: u64 = 25;
const MAX_RETRY_AFTER_SECS: u64 = 10;

#[derive(Debug, Clone)]
pub struct TelegramCallbackAction {
    pub callback_query_id: String,
    pub sender_id: String,
    pub chat_id: String,
    pub message_id: Option<i64>,
    pub data: String,
}

/// Parse an inbound Telegram `callback_query` (inline keyboard button tap).
pub fn parse_telegram_callback_query(upd: &Value) -> Option<TelegramCallbackAction> {
    let cq = upd.get("callback_query")?;
    let callback_query_id = cq.get("id")?.as_str()?.to_string();
    let data = cq.get("data")?.as_str()?.to_string();
    let sender_id = cq.pointer("/from/id")?.as_i64()?.to_string();
    let msg = cq.get("message")?;
    let chat_id = msg.pointer("/chat/id")?.as_i64()?.to_string();
    let message_id = msg.get("message_id").and_then(Value::as_i64);
    Some(TelegramCallbackAction {
        callback_query_id,
        sender_id,
        chat_id,
        message_id,
        data,
    })
}

pub fn telegram_api_base(cfg: &ImChannelConfig) -> String {
    cfg.credentials
        .api_base_url
        .as_deref()
        .map(|s| s.trim_end_matches('/'))
        .filter(|s| !s.is_empty())
        .unwrap_or("https://api.telegram.org")
        .to_string()
}

/// Parse an inbound Telegram Update JSON object (text, captions, voice, audio, photos,
/// documents) into a normalized [`InboundImMessage`].
pub fn parse_telegram_update(upd: &Value) -> Option<InboundImMessage> {
    let update_id = upd.get("update_id")?.as_i64()?;
    let msg = upd.get("message").or_else(|| upd.get("edited_message"))?;
    if msg
        .pointer("/from/is_bot")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return None;
    }

    let text = msg
        .get("text")
        .or_else(|| msg.get("caption"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .unwrap_or_default();

    let mut pending_media = Vec::new();

    if let Some(file_id) = msg
        .pointer("/voice/file_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        let mime = msg
            .pointer("/voice/mime_type")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        pending_media.push(PendingInboundMedia::TelegramFile {
            file_id: file_id.to_string(),
            filename: "telegram_voice.ogg".to_string(),
            mime_type: mime,
            kind: InboundMediaKind::Audio,
        });
    }

    if let Some(file_id) = msg
        .pointer("/audio/file_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        let fname = msg
            .pointer("/audio/file_name")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("telegram_audio.mp3")
            .to_string();
        let mime = msg
            .pointer("/audio/mime_type")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        pending_media.push(PendingInboundMedia::TelegramFile {
            file_id: file_id.to_string(),
            filename: fname,
            mime_type: mime,
            kind: InboundMediaKind::Audio,
        });
    }

    if let Some(photos) = msg.get("photo").and_then(Value::as_array)
        && let Some(largest) = photos.last()
        && let Some(file_id) = largest
            .get("file_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    {
        pending_media.push(PendingInboundMedia::TelegramFile {
            file_id: file_id.to_string(),
            filename: "telegram_photo.jpg".to_string(),
            mime_type: Some("image/jpeg".to_string()),
            kind: InboundMediaKind::Image,
        });
    }

    if let Some(file_id) = msg
        .pointer("/document/file_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        let fname = msg
            .pointer("/document/file_name")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("telegram_document.bin")
            .to_string();
        let mime = msg
            .pointer("/document/mime_type")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let kind = if is_image_filename(&fname)
            || mime.as_deref().is_some_and(|m| m.starts_with("image/"))
        {
            InboundMediaKind::Image
        } else if mime.as_deref().is_some_and(|m| m.starts_with("audio/")) {
            InboundMediaKind::Audio
        } else {
            InboundMediaKind::Document
        };
        pending_media.push(PendingInboundMedia::TelegramFile {
            file_id: file_id.to_string(),
            filename: fname,
            mime_type: mime,
            kind,
        });
    }

    if text.is_empty() && pending_media.is_empty() {
        return None;
    }

    let chat_id = msg.pointer("/chat/id")?.to_string();
    let chat_type = msg
        .pointer("/chat/type")
        .and_then(Value::as_str)
        .unwrap_or("private");
    let is_group = chat_type != "private";
    let chat_title = msg
        .pointer("/chat/title")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let sender_id = msg
        .pointer("/from/id")
        .map(Value::to_string)
        .unwrap_or_else(|| chat_id.clone());
    let sender_name = msg
        .pointer("/from/username")
        .or_else(|| msg.pointer("/from/first_name"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let message_id = msg.get("message_id").map(Value::to_string);
    let mentioned_bot = !is_group
        || text.starts_with('/')
        || msg
            .get("entities")
            .or_else(|| msg.get("caption_entities"))
            .and_then(Value::as_array)
            .is_some_and(|ents| {
                ents.iter().any(|e| {
                    matches!(
                        e.get("type").and_then(Value::as_str),
                        Some("mention" | "bot_command")
                    )
                })
            });

    Some(InboundImMessage {
        event_id: format!("tg_{update_id}"),
        chat_id,
        chat_title,
        sender_id,
        sender_name,
        text,
        is_group,
        mentioned_bot,
        reply_to_message_id: message_id,
        thread_ts: None,
        context_token: None,
        pending_media,
    })
}

/// Download a Telegram attachment by `file_id` via `getFile` + `/file/bot<token>/<file_path>`.
pub async fn download_telegram_file(
    cfg: &ImChannelConfig,
    file_id: &str,
    allow_private: bool,
) -> Result<(Vec<u8>, Option<String>)> {
    let bot_token = cfg
        .credentials
        .bot_token
        .as_deref()
        .map(str::trim)
        .filter(|s| is_safe_telegram_token(s))
        .ok_or_else(|| eyre!("Telegram `bot_token` is not configured or invalid"))?;
    let raw_base = telegram_api_base(cfg);
    let (client, base) = build_safe_im_client(&raw_base, allow_private, OUTBOUND_TIMEOUT).await?;

    let info_url = url_with_query(
        &format!("{base}/bot{bot_token}/getFile"),
        &[("file_id", file_id)],
    )?;
    let info_http = client
        .get(&info_url)
        .send()
        .await
        .map_err(|e| eyre!("Telegram getFile failed: {}", e.without_url()))?;
    if !info_http.status().is_success() {
        bail!("Telegram getFile failed (HTTP {})", info_http.status());
    }
    let info_resp = read_json_bounded(info_http).await?;
    let file_path = info_resp
        .pointer("/result/file_path")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| eyre!("Telegram getFile missing file_path"))?;
    let clean_path = file_path.trim_start_matches('/');
    if clean_path.is_empty()
        || clean_path.ends_with('/')
        || clean_path
            .chars()
            .any(|c| c.is_control() || matches!(c, '?' | '#' | '%' | '\\'))
        || clean_path
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        bail!("Telegram returned unsafe file_path");
    }

    let dl_url = format!("{base}/file/bot{bot_token}/{clean_path}");
    let resp = client
        .get(&dl_url)
        .send()
        .await
        .map_err(|e| eyre!("Telegram file download failed: {}", e.without_url()))?;
    if !resp.status().is_success() {
        bail!("Telegram file download failed (HTTP {})", resp.status());
    }
    let mime = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.split(';').next().unwrap_or(s).trim().to_string());
    let bytes = crate::mcp::read_bounded_response_bytes(resp, MAX_IM_MEDIA_BYTES).await?;
    Ok((bytes, mime))
}

/// Long-polling Telegram runner (no public webhook URL needed).
pub async fn run_telegram_poller(
    state: Arc<AppState>,
    channel_id: String,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    state
        .im
        .store
        .set_connection_state(&channel_id, "polling", true);
    info!(channel_id = %channel_id, "Telegram long-poller started");
    let poll_timeout = Duration::from_secs(TELEGRAM_POLL_TIMEOUT_SECS + 10);
    let allow_private = crate::mcp::allow_private_urls(state.config.solo_mode);

    let mut offset: i64 = 0;
    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        let Some(cfg) = state.im.store.get(&channel_id) else {
            break;
        };
        if !cfg.enabled || !cfg.polling_enabled {
            break;
        }
        let Some(bot_token) = cfg
            .credentials
            .bot_token
            .as_deref()
            .map(str::trim)
            .filter(|s| is_safe_telegram_token(s))
            .map(ToOwned::to_owned)
        else {
            break;
        };
        let raw_base = telegram_api_base(&cfg);
        let (client, base) =
            match build_safe_im_client(&raw_base, allow_private, poll_timeout).await {
                Ok(pair) => pair,
                Err(err) => {
                    state
                        .im
                        .store
                        .record_error(&channel_id, format!("Telegram poll blocked: {err}"));
                    state
                        .im
                        .store
                        .set_connection_state(&channel_id, "error", false);
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    continue;
                }
            };
        let timeout_str = TELEGRAM_POLL_TIMEOUT_SECS.to_string();
        let offset_str = offset.to_string();
        let Ok(url) = url_with_query(
            &format!("{base}/bot{bot_token}/getUpdates"),
            &[
                ("timeout", timeout_str.as_str()),
                ("offset", offset_str.as_str()),
            ],
        ) else {
            break;
        };

        let resp = tokio::select! {
            r = client.get(&url).send() => r,
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
                continue;
            }
        };

        match resp {
            Ok(r) if r.status().is_success() => {
                state
                    .im
                    .store
                    .set_connection_state(&channel_id, "polling", true);
                if let Ok(body) = read_json_bounded(r).await
                    && let Some(updates) = body.get("result").and_then(Value::as_array)
                {
                    for upd in updates {
                        if let Some(uid) = upd.get("update_id").and_then(Value::as_i64)
                            && uid >= offset
                        {
                            offset = uid + 1;
                        }
                        if let Some(cb) = parse_telegram_callback_query(upd) {
                            let st = state.clone();
                            let cid = channel_id.clone();
                            tokio::spawn(async move {
                                crate::approval::handle_telegram_callback(&st, &cid, cb).await;
                            });
                            continue;
                        }
                        if let Some(msg) = parse_telegram_update(upd) {
                            let st = state.clone();
                            let cid = channel_id.clone();
                            tokio::spawn(async move {
                                if let Err(err) =
                                    dispatch_inbound_message(&st, &cid, msg, true).await
                                {
                                    warn!(channel_id = %cid, error = %err, "Telegram IM turn failed");
                                }
                            });
                        }
                    }
                }
            }
            Ok(r) => {
                let status = r.status();
                warn!(channel_id = %channel_id, status = %status, "Telegram getUpdates non-success HTTP status");
                state.im.store.record_error(
                    &channel_id,
                    format!("Telegram getUpdates failed (HTTP {status})"),
                );
                state
                    .im
                    .store
                    .set_connection_state(&channel_id, "error", false);
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
            Err(err) => {
                state.im.store.record_error(
                    &channel_id,
                    format!("Telegram poll failed: {}", err.without_url()),
                );
                state
                    .im
                    .store
                    .set_connection_state(&channel_id, "error", false);
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        }
    }
    state
        .im
        .store
        .set_connection_state(&channel_id, "disconnected", false);
}

/// Split text cleanly on paragraph/line boundaries under `max_chars` per Telegram message.
pub fn split_telegram_chunks(text: &str, max_chars: usize) -> Vec<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if trimmed.chars().count() <= max_chars {
        return vec![trimmed.to_string()];
    }
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut cur_len = 0usize;
    for line in trimmed.lines() {
        let line_len = line.chars().count();
        if line_len > max_chars {
            if !current.is_empty() {
                chunks.push(std::mem::take(&mut current));
                cur_len = 0;
            }
            let mut slice = String::new();
            let mut sc = 0usize;
            for ch in line.chars() {
                if sc >= max_chars {
                    chunks.push(std::mem::take(&mut slice));
                    sc = 0;
                }
                slice.push(ch);
                sc += 1;
            }
            if !slice.is_empty() {
                current = slice;
                cur_len = sc;
            }
            continue;
        }
        let extra = usize::from(!current.is_empty()) + line_len;
        if cur_len + extra > max_chars && !current.is_empty() {
            chunks.push(std::mem::take(&mut current));
            cur_len = 0;
        }
        if !current.is_empty() {
            current.push('\n');
            cur_len += 1;
        }
        current.push_str(line);
        cur_len += line_len;
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// Convert standard Markdown into Telegram's supported HTML subset (`<b>`, `<i>`, `<s>`,
/// `<code>`, `<pre>`, `<a href>`, `<blockquote>`).
///
/// Tables (unsupported natively by Telegram HTML), horizontal rules, task lists, and
/// bullet lists are rendered into clean mobile-friendly Telegram typography so users never
/// see raw `|---|---|` pipes or markdown punctuation.
pub fn markdown_to_telegram_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + input.len() / 4);
    let lines: Vec<&str> = input.lines().collect();
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim_start();

        // Fenced code block: ```lang ... ```
        if trimmed.starts_with("```") {
            let indent = line.len() - trimmed.len();
            let lang = trimmed.trim_start_matches('`').trim();
            i += 1;
            let mut code = String::new();
            let mut closed = false;
            while i < lines.len() {
                if lines[i].trim_start().starts_with("```") {
                    closed = true;
                    i += 1;
                    break;
                }
                if !code.is_empty() {
                    code.push('\n');
                }
                let code_line = if lines[i].len() > indent {
                    let (prefix, rest) = lines[i].split_at(indent);
                    if prefix.chars().all(|c| c == ' ' || c == '\t') {
                        rest
                    } else {
                        lines[i]
                    }
                } else {
                    lines[i]
                };
                code.push_str(code_line);
                i += 1;
            }
            if closed {
                if lang.is_empty() {
                    out.push_str("<pre>");
                    out.push_str(&html_escape(&code));
                    out.push_str("</pre>\n");
                } else {
                    out.push_str("<pre><code class=\"language-");
                    out.push_str(&html_escape(lang));
                    out.push_str("\">");
                    out.push_str(&html_escape(&code));
                    out.push_str("</code></pre>\n");
                }
                continue;
            }
            out.push_str(&html_escape(line));
            out.push('\n');
            continue;
        }

        // Horizontal rule: ---, ***, ___
        if is_horizontal_rule(line) {
            out.push_str("———\n");
            i += 1;
            continue;
        }

        // Markdown table: consecutive lines starting with `|` (at least 2 rows)
        if trimmed.starts_with('|') && trimmed.matches('|').count() >= 2 {
            let mut table_lines = Vec::new();
            while i < lines.len() {
                let lt = lines[i].trim_start();
                if lt.starts_with('|') && lt.matches('|').count() >= 2 {
                    table_lines.push(lines[i]);
                    i += 1;
                } else {
                    break;
                }
            }
            render_markdown_table(&table_lines, &mut out);
            continue;
        }

        // Headings (# .. ######) → bold line (unwrapping redundant outer **bold**)
        if let Some(heading) = strip_heading(line) {
            out.push_str("<b>");
            out.push_str(&convert_inline_no_bold(&html_escape(heading)));
            out.push_str("</b>\n");
            i += 1;
            continue;
        }

        // Blockquote: > ...
        if trimmed.starts_with("> ") || trimmed == ">" {
            let mut quote = Vec::new();
            while i < lines.len() {
                let lt = lines[i].trim_start();
                if let Some(rest) = lt.strip_prefix("> ") {
                    quote.push(convert_inline(&html_escape(rest)));
                    i += 1;
                } else if lt == ">" {
                    quote.push(String::new());
                    i += 1;
                } else {
                    break;
                }
            }
            out.push_str("<blockquote>");
            out.push_str(&quote.join("\n"));
            out.push_str("</blockquote>\n");
            continue;
        }

        // Task lists & unordered bullet lists (- / * / +)
        if let Some((indent_level, bullet_prefix, rest)) = strip_unordered_list(line) {
            for _ in 0..indent_level {
                out.push_str("  ");
            }
            out.push_str(bullet_prefix);
            out.push_str(&convert_inline(&html_escape(rest)));
            out.push('\n');
            i += 1;
            continue;
        }

        out.push_str(&convert_inline(&html_escape(line)));
        out.push('\n');
        i += 1;
    }
    out.trim_end_matches('\n').to_string()
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn is_horizontal_rule(line: &str) -> bool {
    let t = line.trim();
    if t.len() < 3 {
        return false;
    }
    let first = t.as_bytes()[0];
    if first != b'-' && first != b'*' && first != b'_' {
        return false;
    }
    t.bytes().all(|b| b == first || b == b' ') && t.bytes().filter(|&b| b == first).count() >= 3
}

fn is_table_separator(line: &str) -> bool {
    let t = line.trim();
    t.starts_with('|')
        && t.contains('-')
        && t.bytes()
            .all(|b| matches!(b, b'|' | b'-' | b':' | b' ' | b'\t'))
}

fn parse_table_cells(line: &str) -> Vec<String> {
    let t = line.trim();
    let inner = t
        .strip_prefix('|')
        .unwrap_or(t)
        .strip_suffix('|')
        .unwrap_or(t);
    inner.split('|').map(|c| c.trim().to_string()).collect()
}

fn render_markdown_table(table_lines: &[&str], out: &mut String) {
    let mut header: Option<Vec<String>> = None;
    let mut rows: Vec<Vec<String>> = Vec::new();
    for &line in table_lines {
        if is_table_separator(line) {
            continue;
        }
        let cells = parse_table_cells(line);
        if header.is_none() {
            header = Some(cells);
        } else {
            rows.push(cells);
        }
    }
    let Some(header) = header else {
        return;
    };
    if rows.is_empty() {
        out.push_str("<b>");
        out.push_str(&convert_inline_no_bold(&html_escape(&header.join(" · "))));
        out.push_str("</b>\n");
        return;
    }
    if header.len() == 2 {
        for row in &rows {
            let key = row.first().map(String::as_str).unwrap_or("");
            let val = row.get(1).map(String::as_str).unwrap_or("");
            out.push_str("• <b>");
            out.push_str(&convert_inline_no_bold(&html_escape(key)));
            out.push_str("</b>：");
            out.push_str(&convert_inline(&html_escape(val)));
            out.push('\n');
        }
    } else {
        out.push_str("<b>");
        out.push_str(&convert_inline_no_bold(&html_escape(&header.join(" · "))));
        out.push_str("</b>\n");
        for row in &rows {
            out.push_str("• ");
            let rendered_cells: Vec<String> = row
                .iter()
                .map(|c| convert_inline(&html_escape(c)))
                .collect();
            out.push_str(&rendered_cells.join(" · "));
            out.push('\n');
        }
    }
}

fn strip_heading(line: &str) -> Option<&str> {
    let t = line.trim_start();
    let hashes = t.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes) {
        t[hashes..].strip_prefix(' ').map(str::trim)
    } else {
        None
    }
}

fn strip_unordered_list(line: &str) -> Option<(usize, &'static str, &str)> {
    let leading_spaces = line.bytes().take_while(|&b| b == b' ').count();
    let t = &line[leading_spaces..];
    let rest = t
        .strip_prefix("- ")
        .or_else(|| t.strip_prefix("* "))
        .or_else(|| t.strip_prefix("+ "))?;
    let indent_level = (leading_spaces / 2).min(3);
    if let Some(after) = rest
        .strip_prefix("[x] ")
        .or_else(|| rest.strip_prefix("[X] "))
    {
        return Some((indent_level, "☑ ", after));
    }
    if let Some(after) = rest.strip_prefix("[ ] ") {
        return Some((indent_level, "☐ ", after));
    }
    let bullet = if indent_level == 0 { "• " } else { "◦ " };
    Some((indent_level, bullet, rest))
}

/// Convert inline Markdown when already inside a `<b>...</b>` span (avoids nested `<b>`).
fn convert_inline_no_bold(escaped: &str) -> String {
    let stripped = strip_paired_marker(escaped, "**");
    let stripped = strip_paired_marker(&stripped, "__");
    convert_inline_impl(&stripped, false)
}

fn strip_paired_marker(input: &str, marker: &str) -> String {
    replace_paired(input, marker, "", "")
}

fn convert_inline(escaped: &str) -> String {
    convert_inline_impl(escaped, true)
}

fn convert_inline_impl(escaped: &str, allow_bold: bool) -> String {
    // 1. Protect inline code spans first so markers inside backticks stay verbatim.
    let mut parts = Vec::new();
    let mut rest = escaped;
    while let Some(start) = rest.find('`') {
        let before = &rest[..start];
        let after_start = &rest[start + 1..];
        if let Some(end) = after_start.find('`') {
            parts.push((false, before));
            parts.push((true, &after_start[..end]));
            rest = &after_start[end + 1..];
        } else {
            break;
        }
    }
    parts.push((false, rest));

    let mut out = String::with_capacity(escaped.len() + 16);
    for (is_code, segment) in parts {
        if is_code {
            out.push_str("<code>");
            out.push_str(segment);
            out.push_str("</code>");
        } else {
            out.push_str(&format_non_code_segment(segment, allow_bold));
        }
    }
    out
}

/// Format non-code inline text while protecting URLs inside `[label](url)` from italic/bold passes.
fn format_non_code_segment(segment: &str, allow_bold: bool) -> String {
    let mut out = String::with_capacity(segment.len() + 16);
    let mut rest = segment;
    while let Some(open_b) = rest.find('[') {
        let after_b = &rest[open_b + 1..];
        if let Some(mid) = after_b.find("](") {
            let label = &after_b[..mid];
            let after_mid = &after_b[mid + 2..];
            if let Some(close_p) = after_mid.find(')') {
                let url = &after_mid[..close_p];
                if url.starts_with("http://") || url.starts_with("https://") {
                    out.push_str(&apply_text_styles(&rest[..open_b], allow_bold));
                    out.push_str("<a href=\"");
                    out.push_str(&url.replace('"', "%22"));
                    out.push_str("\">");
                    out.push_str(&apply_text_styles(label, allow_bold));
                    out.push_str("</a>");
                    rest = &after_mid[close_p + 1..];
                    continue;
                }
            }
        }
        out.push_str(&apply_text_styles(&rest[..open_b + 1], allow_bold));
        rest = after_b;
    }
    out.push_str(&apply_text_styles(rest, allow_bold));
    out
}

fn apply_text_styles(segment: &str, allow_bold: bool) -> String {
    let s = if allow_bold {
        let s = replace_paired(segment, "**", "<b>", "</b>");
        replace_paired(&s, "__", "<b>", "</b>")
    } else {
        segment.to_string()
    };
    let s = replace_paired(&s, "~~", "<s>", "</s>");
    let s = replace_single_italic(&s, '*');
    replace_single_italic(&s, '_')
}

fn replace_paired(input: &str, marker: &str, open: &str, close: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find(marker) {
        let after = &rest[start + marker.len()..];
        if let Some(end) = after.find(marker)
            && end > 0
        {
            out.push_str(&rest[..start]);
            out.push_str(open);
            out.push_str(&after[..end]);
            out.push_str(close);
            rest = &after[end + marker.len()..];
        } else {
            break;
        }
    }
    out.push_str(rest);
    out
}

/// Convert single `*italic*` or word-bounded `_italic_` without corrupting `snake_case_ids`.
fn replace_single_italic(input: &str, delim: char) -> String {
    let chars: Vec<char> = input.chars().collect();
    let len = chars.len();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < len {
        if chars[i] == delim {
            let prev_is_word = i > 0 && chars[i - 1].is_alphanumeric();
            let next_is_space =
                i + 1 >= len || chars[i + 1].is_whitespace() || chars[i + 1] == delim;
            if !(delim == '_' && prev_is_word) && !next_is_space {
                let mut j = i + 1;
                let mut found = None;
                while j < len {
                    if chars[j] == delim && !chars[j - 1].is_whitespace() {
                        let after_is_word = j + 1 < len && chars[j + 1].is_alphanumeric();
                        if !(delim == '_' && after_is_word) {
                            found = Some(j);
                            break;
                        }
                    }
                    j += 1;
                }
                if let Some(end) = found
                    && end > i + 1
                {
                    out.push_str("<i>");
                    for &c in &chars[i + 1..end] {
                        out.push(c);
                    }
                    out.push_str("</i>");
                    i = end + 1;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

async fn post_telegram_message_once(
    client: &reqwest::Client,
    url: &str,
    payload: &Value,
) -> Result<(reqwest::StatusCode, Value)> {
    let resp = client
        .post(url)
        .json(payload)
        .send()
        .await
        .map_err(|e| eyre!("Telegram sendMessage request failed: {}", e.without_url()))?;
    let status = resp.status();
    let val = read_json_bounded(resp).await.unwrap_or_default();
    Ok((status, val))
}

async fn send_telegram_text_chunk(
    client: &reqwest::Client,
    base: &str,
    bot_token: &str,
    chat_id: &str,
    reply_to: Option<i64>,
    plain: &str,
) -> Result<()> {
    let url = format!("{base}/bot{bot_token}/sendMessage");
    let html = markdown_to_telegram_html(plain);
    let mut payload = json!({
        "chat_id": chat_id,
        "text": html,
        "parse_mode": "HTML",
    });
    if let Some(mid) = reply_to {
        payload["reply_to_message_id"] = json!(mid);
    }

    let (mut status, mut val) = post_telegram_message_once(client, &url, &payload).await?;

    // Handle 429 rate-limit once.
    if status.as_u16() == 429
        && let Some(wait) = val
            .pointer("/parameters/retry_after")
            .and_then(Value::as_u64)
    {
        tokio::time::sleep(Duration::from_secs(wait.min(MAX_RETRY_AFTER_SECS))).await;
        (status, val) = post_telegram_message_once(client, &url, &payload).await?;
    }

    if status.is_success() && val.get("ok").and_then(Value::as_bool) == Some(true) {
        return Ok(());
    }

    // Fall back cleanly to plain text if Telegram rejected HTML formatting.
    if status.as_u16() == 400 {
        let err_code = val.get("error_code").and_then(Value::as_i64);
        warn!(
            chat_id,
            error_code = ?err_code,
            "Telegram rejected HTML formatting; retrying as plain text"
        );
        let mut fallback = json!({
            "chat_id": chat_id,
            "text": plain,
        });
        if let Some(mid) = reply_to {
            fallback["reply_to_message_id"] = json!(mid);
        }
        let (fb_status, fb_val) = post_telegram_message_once(client, &url, &fallback).await?;
        if fb_status.is_success() && fb_val.get("ok").and_then(Value::as_bool) == Some(true) {
            return Ok(());
        }
        let fb_code = fb_val.get("error_code").and_then(Value::as_i64);
        bail!("Telegram sendMessage failed (HTTP {fb_status}, error_code={fb_code:?})");
    }

    let err_code = val.get("error_code").and_then(Value::as_i64);
    bail!("Telegram sendMessage failed (HTTP {status}, error_code={err_code:?})");
}

fn format_telegram_approval_html(
    approval: &octos_ui_protocol::PendingApproval,
    goal_title: Option<&str>,
    resolved_badge: Option<&str>,
) -> String {
    let esc = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    let title = match goal_title {
        Some(t) => format!("🔐 <b>后台任务「{}」请求审批</b>", esc(t)),
        None => "🔐 <b>Octos 请求操作审批</b>".to_string(),
    };
    let preview = crate::approval::format_approval_preview(approval);
    let mut text = format!(
        "{title}\n\n<b>工具</b>：<code>{}</code>\n<b>说明</b>：{}\n<b>参数</b>：\n<pre>{}</pre>",
        esc(&approval.tool_name),
        esc(&approval.summary),
        esc(&preview),
    );
    if let Some(badge) = resolved_badge {
        text.push_str(&format!("\n\n<b>状态</b>：{}", esc(badge)));
    }
    text
}

/// Send an interactive Telegram approval card with inline Approve / Allow Session / Deny buttons.
/// Returns the created Telegram `message_id` for later in-place editing.
pub async fn send_telegram_approval_card(
    cfg: &ImChannelConfig,
    chat_id: &str,
    approval: &octos_ui_protocol::PendingApproval,
    goal_title: Option<&str>,
    allow_private: bool,
) -> Result<Option<i64>> {
    let token = cfg
        .credentials
        .bot_token
        .as_deref()
        .filter(|t| is_safe_telegram_token(t))
        .ok_or_else(|| eyre!("Telegram bot_token missing or invalid"))?;
    let raw_base = telegram_api_base(cfg);
    let (client, base) = build_safe_im_client(&raw_base, allow_private, OUTBOUND_TIMEOUT).await?;
    let url = format!("{base}/bot{token}/sendMessage");
    let text = format_telegram_approval_html(approval, goal_title, None);
    let payload = json!({
        "chat_id": chat_id,
        "text": text,
        "parse_mode": "HTML",
        "reply_markup": {
            "inline_keyboard": [
                [
                    { "text": "✅ 允许一次", "callback_data": format!("ap:1:{}", approval.request_id) },
                    { "text": "❌ 拒绝", "callback_data": format!("ap:0:{}", approval.request_id) }
                ],
                [
                    { "text": "✅ 本会话允许", "callback_data": format!("ap:s:{}", approval.request_id) }
                ]
            ]
        }
    });
    let (status, val) = post_telegram_message_once(&client, &url, &payload).await?;
    if !status.is_success() || val.get("ok").and_then(Value::as_bool) != Some(true) {
        let code = val.get("error_code").and_then(Value::as_i64);
        bail!("Telegram approval card failed (HTTP {status}, error_code={code:?})");
    }
    Ok(val.pointer("/result/message_id").and_then(Value::as_i64))
}

pub async fn answer_telegram_callback_query(
    cfg: &ImChannelConfig,
    callback_query_id: &str,
    text: &str,
    allow_private: bool,
) -> Result<()> {
    let token = cfg
        .credentials
        .bot_token
        .as_deref()
        .filter(|t| is_safe_telegram_token(t))
        .ok_or_else(|| eyre!("Telegram bot_token missing or invalid"))?;
    let raw_base = telegram_api_base(cfg);
    let (client, base) = build_safe_im_client(&raw_base, allow_private, OUTBOUND_TIMEOUT).await?;
    let url = format!("{base}/bot{token}/answerCallbackQuery");
    let _ = client
        .post(&url)
        .json(&json!({
            "callback_query_id": callback_query_id,
            "text": text,
            "show_alert": false,
        }))
        .send()
        .await;
    Ok(())
}

pub async fn edit_telegram_approval_message(
    cfg: &ImChannelConfig,
    chat_id: &str,
    message_id: i64,
    approval: &octos_ui_protocol::PendingApproval,
    goal_title: Option<&str>,
    badge: &str,
    allow_private: bool,
) -> Result<()> {
    let token = cfg
        .credentials
        .bot_token
        .as_deref()
        .filter(|t| is_safe_telegram_token(t))
        .ok_or_else(|| eyre!("Telegram bot_token missing or invalid"))?;
    let raw_base = telegram_api_base(cfg);
    let (client, base) = build_safe_im_client(&raw_base, allow_private, OUTBOUND_TIMEOUT).await?;
    let url = format!("{base}/bot{token}/editMessageText");
    let text = format_telegram_approval_html(approval, goal_title, Some(badge));
    let _ = client
        .post(&url)
        .json(&json!({
            "chat_id": chat_id,
            "message_id": message_id,
            "text": text,
            "parse_mode": "HTML",
            "reply_markup": { "inline_keyboard": [] },
        }))
        .send()
        .await;
    Ok(())
}

async fn upload_telegram_file(
    client: &reqwest::Client,
    base: &str,
    bot_token: &str,
    chat_id: &str,
    file: &OutboundFile,
) -> Result<()> {
    let is_img = is_image_filename(&file.filename);
    let (method, field) = if is_img {
        ("sendPhoto", "photo")
    } else {
        ("sendDocument", "document")
    };
    let (ct, body) = build_multipart_body(
        &[("chat_id", chat_id)],
        (field, &file.filename, &file.mime_type, &file.bytes),
    );
    let resp = client
        .post(format!("{base}/bot{bot_token}/{method}"))
        .header(reqwest::header::CONTENT_TYPE, ct)
        .body(body)
        .send()
        .await
        .map_err(|e| eyre!("Telegram {method} failed: {}", e.without_url()))?;
    let status = resp.status();
    let val = read_json_bounded(resp).await.unwrap_or_default();
    if !status.is_success() || val.get("ok").and_then(Value::as_bool) != Some(true) {
        let err_code = val.get("error_code").and_then(Value::as_i64);
        bail!("Telegram {method} failed (HTTP {status}, error_code={err_code:?})");
    }
    Ok(())
}

/// Deliver a formatted reply and any outbound deliverable files to Telegram.
pub async fn send_telegram_reply(
    cfg: &ImChannelConfig,
    chat_id: &str,
    reply_to_message_id: Option<&str>,
    reply: &str,
    files: &[OutboundFile],
    allow_private: bool,
) -> Result<()> {
    let bot_token = cfg
        .credentials
        .bot_token
        .as_deref()
        .map(str::trim)
        .filter(|s| is_safe_telegram_token(s))
        .ok_or_else(|| eyre!("Telegram `bot_token` is not configured or invalid"))?;
    let raw_base = telegram_api_base(cfg);
    let (client, base) = build_safe_im_client(&raw_base, allow_private, OUTBOUND_TIMEOUT).await?;
    let reply_id = reply_to_message_id.and_then(|s| s.parse::<i64>().ok());

    for (idx, part) in split_telegram_chunks(reply, 3600).into_iter().enumerate() {
        let parent = if idx == 0 { reply_id } else { None };
        send_telegram_text_chunk(&client, &base, bot_token, chat_id, parent, &part).await?;
    }

    for file in files {
        upload_telegram_file(&client, &base, bot_token, chat_id, file).await?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, body::Bytes, routing::post};
    use tokio::net::TcpListener;

    #[test]
    fn markdown_to_telegram_html_formats_headings_bold_code_and_links() {
        let md = "# 日报\n**完成**：`octos-im` & [文档](https://example.com/a_b_c)\n- *重点* 与 snake_case_id\n- [x] 任务完成\n---\n| 项目 | 数值 |\n|---|---|\n| 最高 / 最低 | **-2℃** / **-12℃** |\n```rust\nlet x = 1 < 2;\n```";
        let html = markdown_to_telegram_html(md);
        assert!(html.contains("<b>日报</b>"));
        assert!(html.contains(
            "<b>完成</b>：<code>octos-im</code> &amp; <a href=\"https://example.com/a_b_c\">文档</a>"
        ));
        assert!(html.contains("• <i>重点</i> 与 snake_case_id"));
        assert!(html.contains("☑ 任务完成"));
        assert!(html.contains("———"));
        assert!(html.contains("• <b>最高 / 最低</b>：<b>-2℃</b> / <b>-12℃</b>"));
        assert!(!html.contains("|---|"));
        assert!(html.contains("<pre><code class=\"language-rust\">let x = 1 &lt; 2;</code></pre>"));
    }

    #[test]
    fn parse_telegram_update_extracts_voice_photo_and_document() {
        let voice_upd = json!({
            "update_id": 100,
            "message": {
                "message_id": 5,
                "from": { "id": 42, "first_name": "Alice" },
                "chat": { "id": 42, "type": "private" },
                "voice": { "file_id": "AwAC_voice_1", "mime_type": "audio/ogg" }
            }
        });
        let msg = parse_telegram_update(&voice_upd).expect("voice update");
        assert_eq!(msg.pending_media.len(), 1);
        assert_eq!(msg.sender_name.as_deref(), Some("Alice"));

        let doc_upd = json!({
            "update_id": 101,
            "message": {
                "message_id": 6,
                "from": { "id": 42 },
                "chat": { "id": 42, "type": "private" },
                "caption": "帮我分析这份表格",
                "document": {
                    "file_id": "BQAC_doc_1",
                    "file_name": "sales.xlsx",
                    "mime_type": "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
                }
            }
        });
        let dmsg = parse_telegram_update(&doc_upd).expect("doc update");
        assert_eq!(dmsg.text, "帮我分析这份表格");
        assert_eq!(dmsg.pending_media.len(), 1);
    }

    #[tokio::test]
    async fn send_telegram_reply_falls_back_to_plaintext_and_uploads_document() {
        let calls = Arc::new(tokio::sync::Mutex::new(Vec::<String>::new()));
        let calls_msg = calls.clone();
        let calls_doc = calls.clone();

        let app = Router::new()
            .route(
                "/bottok123/sendMessage",
                post(move |Json(body): Json<Value>| {
                    let c = calls_msg.clone();
                    async move {
                        if body.get("parse_mode").is_some() {
                            c.lock().await.push("html_rejected".into());
                            (
                                axum::http::StatusCode::BAD_REQUEST,
                                Json(json!({ "ok": false, "description": "can't parse entities" })),
                            )
                        } else {
                            c.lock().await.push("plain_ok".into());
                            (axum::http::StatusCode::OK, Json(json!({ "ok": true })))
                        }
                    }
                }),
            )
            .route(
                "/bottok123/sendDocument",
                post(move |body: Bytes| {
                    let c = calls_doc.clone();
                    async move {
                        let s = String::from_utf8_lossy(&body);
                        assert!(s.contains("filename=\"daily.pdf\""));
                        c.lock().await.push("doc_ok".into());
                        Json(json!({ "ok": true }))
                    }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cfg = super::super::store::ImChannelConfig {
            id: "im_tg".into(),
            owner_user_id: "u1".into(),
            profile_id: "u1".into(),
            provider: super::super::store::ImProvider::Telegram,
            name: "TG".into(),
            enabled: true,
            workspace_root: "/tmp".into(),
            permission_profile: octos_ui_protocol::PermissionProfile::Sandbox,
            require_mention_in_groups: true,
            polling_enabled: true,
            allowed_senders: vec![],
            credentials: super::super::store::ImCredentials {
                bot_token: Some("tok123".into()),
                api_base_url: Some(format!("http://{addr}")),
                ..Default::default()
            },
            recent_chats: vec![],
            generation: 1,
            webhook_secret_path: "s".into(),
            created_at: 0,
            updated_at: 0,
        };
        let file = OutboundFile {
            filename: "daily.pdf".into(),
            mime_type: "application/pdf".into(),
            bytes: b"%PDF-1.7".to_vec(),
        };
        send_telegram_reply(&cfg, "999", Some("12"), "**Hi**", &[file], true)
            .await
            .expect("telegram send with fallback and doc");
        assert_eq!(
            *calls.lock().await,
            vec!["html_rejected", "plain_ok", "doc_ok"]
        );
        server.abort();
    }
}

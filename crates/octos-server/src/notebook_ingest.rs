//! Source text extraction, SSRF-safe URL fetching, and page/line-aware chunking for Notebook mode.

use std::path::Path;
use std::time::Duration;

use octos_harness::net_guard::{
    allow_private_urls, build_pinned_http_client, read_bounded_response_bytes,
};
use octos_store::NewNotebookChunk;
use octos_ui_protocol::{
    NotebookPageInput, NotebookSourceAddParams, NotebookSourceKind, RpcError, SessionSummary,
};

use crate::AppState;
use crate::auth::AuthIdentity;
use crate::files::{resolve_under_root, resolve_upload_handle};

const MAX_SOURCE_TEXT_BYTES: usize = 10 * 1024 * 1024;
const MAX_URL_FETCH_BYTES: usize = 5 * 1024 * 1024;
const MAX_CHUNKS_PER_SOURCE: usize = 2_000;
const TARGET_CHUNK_CHARS: usize = 1_400;
const PDFTOTEXT_TIMEOUT: Duration = Duration::from_secs(20);

/// Normalized ingestion output ready for persistence in `octos-store`.
pub struct IngestedSource {
    pub title: String,
    pub mime_type: Option<String>,
    pub page_count: Option<u32>,
    pub word_count: usize,
    pub chunks: Vec<NewNotebookChunk>,
}

/// Extract text and structured page/line-indexed chunks for a new notebook source.
pub async fn ingest_source(
    state: &AppState,
    identity: &AuthIdentity,
    sess: &SessionSummary,
    params: &NotebookSourceAddParams,
) -> Result<IngestedSource, RpcError> {
    match params.kind {
        NotebookSourceKind::Note => ingest_inline_text(params),
        NotebookSourceKind::Upload => ingest_upload(state, identity, params).await,
        NotebookSourceKind::WorkspaceFile => ingest_workspace_file(sess, params).await,
        NotebookSourceKind::Url => ingest_url(state, params).await,
    }
}

fn ingest_inline_text(params: &NotebookSourceAddParams) -> Result<IngestedSource, RpcError> {
    if let Some(pages) = params.pages.as_deref().filter(|p| !p.is_empty()) {
        return build_from_pages(
            params
                .title
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("Untitled Note")
                .to_string(),
            params
                .mime_type
                .clone()
                .or_else(|| Some("text/plain".into())),
            pages,
        );
    }
    let text = params
        .text
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RpcError::invalid_params("text or pages is required for note source"))?;
    if text.len() > MAX_SOURCE_TEXT_BYTES {
        return Err(RpcError::invalid_params("source text exceeds 10 MiB limit"));
    }
    let title = params
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| derive_title_from_text(text));
    build_from_text(
        title,
        params
            .mime_type
            .clone()
            .or_else(|| Some("text/markdown".into())),
        text,
    )
}

async fn ingest_upload(
    state: &AppState,
    identity: &AuthIdentity,
    params: &NotebookSourceAddParams,
) -> Result<IngestedSource, RpcError> {
    let handle = params
        .file_handle
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RpcError::invalid_params("file_handle is required for upload source"))?;
    let path = resolve_upload_handle(
        &state.store.uploads_dir(),
        &identity.user.id,
        identity.is_admin(),
        handle,
    )
    .map_err(|status| match status {
        axum::http::StatusCode::FORBIDDEN => {
            RpcError::permission_denied("uploaded file does not belong to this user")
        }
        axum::http::StatusCode::NOT_FOUND => RpcError::not_found("uploaded file not found"),
        _ => RpcError::invalid_params("invalid upload handle"),
    })?;

    let fallback_title = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("Uploaded Document")
        .to_string();
    let title = params
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or(fallback_title);

    if let Some(pages) = params.pages.as_deref().filter(|p| !p.is_empty()) {
        return build_from_pages(title, params.mime_type.clone(), pages);
    }
    if let Some(text) = params
        .text
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if text.len() > MAX_SOURCE_TEXT_BYTES {
            return Err(RpcError::invalid_params("source text exceeds 10 MiB limit"));
        }
        return build_from_text(title, params.mime_type.clone(), text);
    }

    ingest_local_path(&path, title, params.mime_type.clone()).await
}

async fn ingest_workspace_file(
    sess: &SessionSummary,
    params: &NotebookSourceAddParams,
) -> Result<IngestedSource, RpcError> {
    let rel = params
        .workspace_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            RpcError::invalid_params("workspace_path is required for workspace_file source")
        })?;
    let path = resolve_under_root(Path::new(&sess.workspace_root), Some(rel))
        .map_err(|e| RpcError::invalid_params(e.to_string()))?;
    if !path.is_file() {
        return Err(RpcError::invalid_params(
            "workspace_path is not a regular file",
        ));
    }
    let title = params
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| rel.to_string());

    if let Some(pages) = params.pages.as_deref().filter(|p| !p.is_empty()) {
        return build_from_pages(title, params.mime_type.clone(), pages);
    }
    ingest_local_path(&path, title, params.mime_type.clone()).await
}

async fn ingest_local_path(
    path: &Path,
    title: String,
    mime_hint: Option<String>,
) -> Result<IngestedSource, RpcError> {
    let meta = tokio::fs::metadata(path)
        .await
        .map_err(|e| RpcError::internal(e.to_string()))?;
    if meta.len() > (MAX_SOURCE_TEXT_BYTES as u64) * 5 {
        return Err(RpcError::invalid_params(
            "file exceeds maximum supported size",
        ));
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    if ext == "pdf" || mime_hint.as_deref() == Some("application/pdf") {
        let pages = extract_pdf_pages_via_pdftotext(path).await?;
        return build_from_pages(title, Some("application/pdf".into()), &pages);
    }

    let raw = read_bounded_local_file(path, MAX_SOURCE_TEXT_BYTES).await?;
    if raw.starts_with(b"%PDF-") {
        let pages = extract_pdf_pages_via_pdftotext(path).await?;
        return build_from_pages(title, Some("application/pdf".into()), &pages);
    }

    let text = String::from_utf8_lossy(&raw).to_string();
    let is_html = matches!(ext.as_str(), "html" | "htm")
        || mime_hint
            .as_deref()
            .is_some_and(|m| m.to_ascii_lowercase().contains("html"));
    let clean = if is_html {
        strip_html_to_text(&text)
    } else {
        text
    };
    let mime = mime_hint.or_else(|| Some(guess_text_mime(&ext).to_string()));
    build_from_text(title, mime, &clean)
}

async fn read_bounded_local_file(path: &Path, max_bytes: usize) -> Result<Vec<u8>, RpcError> {
    use tokio::io::AsyncReadExt as _;

    let file = tokio::fs::File::open(path)
        .await
        .map_err(|e| RpcError::internal(e.to_string()))?;
    let mut buf = Vec::new();
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .await
        .map_err(|e| RpcError::internal(e.to_string()))?;
    if buf.len() > max_bytes {
        return Err(RpcError::invalid_params(format!(
            "source file exceeds {max_bytes} byte text limit"
        )));
    }
    Ok(buf)
}

async fn extract_pdf_pages_via_pdftotext(path: &Path) -> Result<Vec<NotebookPageInput>, RpcError> {
    use tokio::io::AsyncReadExt as _;

    let mut cmd = tokio::process::Command::new("pdftotext");
    cmd.env_clear();
    if let Some(p) = std::env::var_os("PATH") {
        cmd.env("PATH", p);
    }
    cmd.arg("-layout")
        .arg(path)
        .arg("-")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let mut child = cmd.spawn().map_err(|_| {
        RpcError::invalid_params(
            "PDF text extraction requires client-extracted pages or `pdftotext` on the server",
        )
    })?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| RpcError::internal("missing pdftotext stdout"))?;
    let mut buf = Vec::new();
    let timed = tokio::time::timeout(PDFTOTEXT_TIMEOUT, async {
        let mut limited = stdout.take(MAX_SOURCE_TEXT_BYTES as u64);
        let _ = limited.read_to_end(&mut buf).await;
        drop(limited);
        let _ = child.wait().await;
    })
    .await;
    if timed.is_err() {
        let _ = child.kill().await;
        return Err(RpcError::internal("PDF text extraction timed out"));
    }
    let decoded = String::from_utf8_lossy(&buf);
    let pages: Vec<NotebookPageInput> = decoded
        .split('\u{000c}')
        .enumerate()
        .filter_map(|(idx, raw_page)| {
            let trimmed = raw_page.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(NotebookPageInput {
                    page: (idx + 1) as u32,
                    text: trimmed.to_string(),
                })
            }
        })
        .collect();
    if pages.is_empty() {
        return Err(RpcError::invalid_params(
            "no extractable text found in PDF; supply OCR-extracted pages from the client",
        ));
    }
    Ok(pages)
}

async fn ingest_url(
    state: &AppState,
    params: &NotebookSourceAddParams,
) -> Result<IngestedSource, RpcError> {
    let raw_url = params
        .url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RpcError::invalid_params("url is required for url source"))?;
    let allow_private = allow_private_urls(state.config.solo_mode);
    let (client, canonical_url) = build_pinned_http_client(
        raw_url,
        allow_private,
        Duration::from_secs(10),
        Some(Duration::from_secs(15)),
        Some(Duration::from_secs(20)),
    )
    .await
    .map_err(RpcError::permission_denied)?;

    let resp = client
        .get(&canonical_url)
        .header(reqwest::header::USER_AGENT, "octos-notebook/3.0")
        .send()
        .await
        .map_err(|e| RpcError::invalid_params(format!("failed to fetch URL: {e}")))?;
    if !resp.status().is_success() {
        return Err(RpcError::invalid_params(format!(
            "URL returned HTTP {}",
            resp.status()
        )));
    }
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(ToOwned::to_owned);
    let body = read_bounded_response_bytes(resp, MAX_URL_FETCH_BYTES)
        .await
        .map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let raw_text = String::from_utf8_lossy(&body).to_string();
    let is_html = content_type
        .as_deref()
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("html"))
        || raw_text.trim_start().starts_with('<');
    let html_title = if is_html {
        extract_html_title(&raw_text)
    } else {
        None
    };
    let clean_text = if is_html {
        strip_html_to_text(&raw_text)
    } else {
        raw_text
    };
    let title = params
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or(html_title)
        .unwrap_or(canonical_url);
    build_from_text(title, content_type, &clean_text)
}

fn build_from_text(
    title: String,
    mime_type: Option<String>,
    text: &str,
) -> Result<IngestedSource, RpcError> {
    let chunks = chunk_plain_text(text, None, 0);
    if chunks.is_empty() {
        return Err(RpcError::invalid_params(
            "source contains no indexable text",
        ));
    }
    let word_count = count_words(text);
    Ok(IngestedSource {
        title,
        mime_type,
        page_count: None,
        word_count,
        chunks,
    })
}

fn build_from_pages(
    title: String,
    mime_type: Option<String>,
    pages: &[NotebookPageInput],
) -> Result<IngestedSource, RpcError> {
    let mut chunks = Vec::new();
    let mut word_count = 0usize;
    let mut max_page = 0u32;
    for page in pages {
        let trimmed = page.text.trim();
        if trimmed.is_empty() {
            continue;
        }
        max_page = max_page.max(page.page);
        word_count = word_count.saturating_add(count_words(trimmed));
        let mut page_chunks = chunk_plain_text(trimmed, Some(page.page), chunks.len() as u32);
        chunks.append(&mut page_chunks);
        if chunks.len() >= MAX_CHUNKS_PER_SOURCE {
            chunks.truncate(MAX_CHUNKS_PER_SOURCE);
            break;
        }
    }
    if chunks.is_empty() {
        return Err(RpcError::invalid_params(
            "source pages contain no indexable text",
        ));
    }
    Ok(IngestedSource {
        title,
        mime_type,
        page_count: Some(max_page.max(pages.len() as u32)),
        word_count,
        chunks,
    })
}

/// Split plain text or Markdown into line-bounded chunks while preserving Markdown headings.
pub fn chunk_plain_text(
    text: &str,
    page: Option<u32>,
    start_chunk_index: u32,
) -> Vec<NewNotebookChunk> {
    let normalized = text.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.lines().collect();
    let mut chunks = Vec::new();
    let mut next_index = start_chunk_index;
    let mut current_heading: Option<String> = None;
    let mut buf = String::new();
    let mut buf_start_line: Option<u32> = None;
    let mut buf_end_line: u32 = 1;

    let flush = |chunks: &mut Vec<NewNotebookChunk>,
                 next_index: &mut u32,
                 buf: &mut String,
                 start_line: &mut Option<u32>,
                 end_line: u32,
                 heading: &Option<String>| {
        let trimmed = buf.trim();
        if !trimmed.is_empty() && chunks.len() < MAX_CHUNKS_PER_SOURCE {
            chunks.push(NewNotebookChunk {
                chunk_index: *next_index,
                page,
                line_start: *start_line,
                line_end: Some(end_line),
                section_heading: heading.clone(),
                text: trimmed.to_string(),
            });
            *next_index = next_index.saturating_add(1);
        }
        buf.clear();
        *start_line = None;
    };

    for (idx, line) in lines.iter().enumerate() {
        let line_no = (idx + 1) as u32;
        let trimmed = line.trim();
        if let Some(heading) = parse_markdown_heading(trimmed) {
            if !buf.trim().is_empty() {
                flush(
                    &mut chunks,
                    &mut next_index,
                    &mut buf,
                    &mut buf_start_line,
                    buf_end_line,
                    &current_heading,
                );
            }
            current_heading = Some(heading);
        }

        if line.chars().count() > TARGET_CHUNK_CHARS {
            flush(
                &mut chunks,
                &mut next_index,
                &mut buf,
                &mut buf_start_line,
                buf_end_line,
                &current_heading,
            );
            let chars: Vec<char> = line.chars().collect();
            for piece in chars.chunks(TARGET_CHUNK_CHARS) {
                if chunks.len() >= MAX_CHUNKS_PER_SOURCE {
                    break;
                }
                let text_piece: String = piece.iter().collect();
                let clean = text_piece.trim();
                if !clean.is_empty() {
                    chunks.push(NewNotebookChunk {
                        chunk_index: next_index,
                        page,
                        line_start: Some(line_no),
                        line_end: Some(line_no),
                        section_heading: current_heading.clone(),
                        text: clean.to_string(),
                    });
                    next_index = next_index.saturating_add(1);
                }
            }
            continue;
        }

        let projected = buf.chars().count() + line.chars().count() + 1;
        if !buf.is_empty() && projected > TARGET_CHUNK_CHARS {
            flush(
                &mut chunks,
                &mut next_index,
                &mut buf,
                &mut buf_start_line,
                buf_end_line,
                &current_heading,
            );
        }
        if buf_start_line.is_none() && !trimmed.is_empty() {
            buf_start_line = Some(line_no);
        }
        if !buf.is_empty() {
            buf.push('\n');
        }
        buf.push_str(line);
        buf_end_line = line_no;
    }

    flush(
        &mut chunks,
        &mut next_index,
        &mut buf,
        &mut buf_start_line,
        buf_end_line,
        &current_heading,
    );
    chunks
}

fn parse_markdown_heading(line: &str) -> Option<String> {
    let hashes = line.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes) {
        let rest = line[hashes..].trim();
        if !rest.is_empty() {
            return Some(rest.to_string());
        }
    }
    None
}

pub fn count_words(text: &str) -> usize {
    let mut words = 0usize;
    let mut in_latin_word = false;
    for ch in text.chars() {
        if is_cjk(ch) {
            if in_latin_word {
                words += 1;
                in_latin_word = false;
            }
            words += 1;
        } else if ch.is_alphanumeric() {
            in_latin_word = true;
        } else if in_latin_word {
            words += 1;
            in_latin_word = false;
        }
    }
    if in_latin_word {
        words += 1;
    }
    words
}

fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0x3040..=0x30FF | 0xAC00..=0xD7AF
    )
}

fn derive_title_from_text(text: &str) -> String {
    let first_line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("Untitled Note")
        .trim_start_matches('#')
        .trim();
    let chars: Vec<char> = first_line.chars().take(60).collect();
    if chars.is_empty() {
        "Untitled Note".into()
    } else {
        chars.into_iter().collect()
    }
}

fn guess_text_mime(ext: &str) -> &'static str {
    match ext {
        "md" | "markdown" => "text/markdown",
        "csv" => "text/csv",
        "json" => "application/json",
        "html" | "htm" => "text/html",
        _ => "text/plain",
    }
}

fn extract_html_title(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let start = lower.find("<title")?;
    let after_open = html[start..].find('>')? + start + 1;
    let end = lower[after_open..].find("</title>")? + after_open;
    let raw = html[after_open..end].trim();
    let decoded = decode_basic_entities(raw);
    let clean: String = decoded.split_whitespace().collect::<Vec<_>>().join(" ");
    (!clean.is_empty()).then_some(clean)
}

/// Remove `<script>`/`<style>` blocks and HTML tags into readable plain text.
pub fn strip_html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len() / 2);
    let bytes = html.as_bytes();
    let mut i = 0usize;
    let mut in_tag = false;
    let mut skip_tag: Option<&'static str> = None;

    while i < bytes.len() {
        if let Some(close_name) = skip_tag {
            let needle = format!("</{close_name}");
            if html[i..].len() >= needle.len()
                && html[i..i + needle.len()].eq_ignore_ascii_case(&needle)
                && let Some(gt) = html[i..].find('>')
            {
                i += gt + 1;
                skip_tag = None;
                continue;
            }
            i += 1;
            continue;
        }
        if bytes[i] == b'<' {
            in_tag = true;
            let rest = &html[i + 1..];
            if rest.len() >= 6 && rest[..6].eq_ignore_ascii_case("script") {
                skip_tag = Some("script");
            } else if rest.len() >= 5 && rest[..5].eq_ignore_ascii_case("style") {
                skip_tag = Some("style");
            } else if rest.starts_with("br")
                || rest.starts_with("p>")
                || rest.starts_with("p ")
                || rest.starts_with("/p>")
                || rest.starts_with("/div>")
                || rest.starts_with("/li>")
                || rest.starts_with("/h")
            {
                out.push('\n');
            }
            i += 1;
            continue;
        }
        if in_tag {
            if bytes[i] == b'>' {
                in_tag = false;
            }
            i += 1;
            continue;
        }
        if let Some(ch) = html[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    let decoded = decode_basic_entities(&out);
    decoded
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn decode_basic_entities(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunking_preserves_headings_lines_and_pages() {
        let md = "# Intro\nFirst paragraph.\n\n## Financials\nARR reached $48M.\nGrowth was 62%.";
        let chunks = chunk_plain_text(md, None, 0);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].section_heading.as_deref(), Some("Intro"));
        assert_eq!(chunks[0].line_start, Some(1));
        assert_eq!(chunks[1].section_heading.as_deref(), Some("Financials"));
        assert!(chunks[1].text.contains("$48M"));

        let pages = vec![
            NotebookPageInput {
                page: 1,
                text: "Page one content".into(),
            },
            NotebookPageInput {
                page: 2,
                text: "第二页企业知识库内容".into(),
            },
        ];
        let ingested = build_from_pages("Deck.pdf".into(), None, &pages).unwrap();
        assert_eq!(ingested.page_count, Some(2));
        assert_eq!(ingested.chunks.len(), 2);
        assert_eq!(ingested.chunks[0].page, Some(1));
        assert_eq!(ingested.chunks[1].page, Some(2));
        assert!(ingested.word_count >= 12);
    }

    #[test]
    fn html_stripping_removes_scripts_and_extracts_title() {
        let html = "<html><head><title>Q3 &amp; Q4 Brief</title><style>body{color:red}</style></head><body><script>alert(1)</script><h1>Summary</h1><p>Revenue grew.</p></body></html>";
        assert_eq!(extract_html_title(html).as_deref(), Some("Q3 & Q4 Brief"));
        let text = strip_html_to_text(html);
        assert!(text.contains("Summary"));
        assert!(text.contains("Revenue grew."));
        assert!(!text.contains("alert(1)"));
        assert!(!text.contains("color:red"));
    }
}

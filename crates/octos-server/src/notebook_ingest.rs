//! Source text extraction (PDF, Office XML, CSV/TSV, Markdown, HTML, URL),
//! SSRF-safe fetching, and page/line/table-aware chunking for Notebook mode.

use std::path::{Path, PathBuf};
use std::time::Duration;

use octos_harness::net_guard::{
    allow_private_urls, build_pinned_http_client, read_bounded_response_bytes,
};
use octos_store::NewNotebookChunk;
use octos_ui_protocol::{
    NotebookPageInput, NotebookSourceAddParams, NotebookSourceKind, RpcError, SessionSummary,
    rpc_error_codes,
};
use serde_json::json;

use crate::AppState;
use crate::auth::AuthIdentity;
use crate::files::{resolve_under_root, resolve_upload_handle};
use crate::notebook_chunk::{
    MAX_CHUNKS_PER_SOURCE, chunk_plain_text_with_heading, derive_title_from_text,
    extract_html_title, guess_mime, strip_html_to_text,
};
pub use crate::notebook_chunk::{chunk_plain_text, count_words};
use crate::notebook_office::{
    OfficeExtracted, extract_office_document, format_delimited_as_markdown_table, looks_like_binary,
};

const MAX_SOURCE_TEXT_BYTES: usize = 10 * 1024 * 1024;
const MAX_URL_FETCH_BYTES: usize = 5 * 1024 * 1024;
const MAX_PAGES_PER_SOURCE: usize = 500;
const PDFTOTEXT_TIMEOUT: Duration = Duration::from_secs(20);

/// Scoped temporary PDF path removed automatically on drop (including cancellation/error).
struct TempPdfFile(PathBuf);

impl Drop for TempPdfFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

async fn write_private_temp_pdf(bytes: &[u8]) -> Result<TempPdfFile, RpcError> {
    let path = std::env::temp_dir().join(format!("octos-nb-{}.pdf", uuid::Uuid::now_v7().simple()));
    let data = bytes.to_vec();
    let write_path = path.clone();
    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        use std::io::Write;
        let mut opts = std::fs::OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&write_path)?;
        file.write_all(&data)?;
        Ok(())
    })
    .await
    .map_err(|e| RpcError::internal(format!("temp PDF write failed: {e}")))?
    .map_err(|e| RpcError::internal(e.to_string()))?;
    Ok(TempPdfFile(path))
}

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

fn validate_pages_bounds(pages: &[NotebookPageInput]) -> Result<(), RpcError> {
    if pages.len() > MAX_PAGES_PER_SOURCE {
        return Err(RpcError::invalid_params(format!(
            "source exceeds maximum {MAX_PAGES_PER_SOURCE} pages limit"
        )));
    }
    let total_bytes: usize = pages.iter().map(|p| p.text.len()).sum();
    if total_bytes > MAX_SOURCE_TEXT_BYTES {
        return Err(RpcError::invalid_params("source pages exceed 10 MiB limit"));
    }
    Ok(())
}

fn ingest_inline_text(params: &NotebookSourceAddParams) -> Result<IngestedSource, RpcError> {
    if let Some(pages) = params.pages.as_deref().filter(|p| !p.is_empty()) {
        validate_pages_bounds(pages)?;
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
        validate_pages_bounds(pages)?;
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
        validate_pages_bounds(pages)?;
        return build_from_pages(title, params.mime_type.clone(), pages);
    }
    ingest_local_path(&path, title, params.mime_type.clone()).await
}

fn is_internal_scratch_rel(rel: &str) -> bool {
    let normalized = rel.replace('\\', "/");
    let trimmed = normalized.trim_start_matches("./");
    let segs: Vec<&str> = trimmed.split('/').filter(|s| !s.is_empty()).collect();
    segs.iter().any(|s| matches!(*s, ".octos" | "__pycache__"))
        || matches!(segs.first().copied(), Some("tmp" | ".tmp"))
}

fn is_auto_indexable_deliverable_ext(ext: &str) -> bool {
    matches!(
        ext,
        "md" | "markdown"
            | "txt"
            | "html"
            | "htm"
            | "pdf"
            | "docx"
            | "pptx"
            | "xlsx"
            | "csv"
            | "tsv"
            | "json"
            | "yaml"
            | "yml"
    )
}

/// Extensions that represent user-facing deliverable artifacts suitable for
/// side-panel preview/download (excludes source-code edits like `.rs`/`.ts`/`.py`).
pub(crate) fn is_previewable_deliverable_ext(ext: &str) -> bool {
    matches!(
        ext,
        "html"
            | "htm"
            | "md"
            | "markdown"
            | "pdf"
            | "svg"
            | "png"
            | "jpg"
            | "jpeg"
            | "webp"
            | "gif"
            | "csv"
            | "pptx"
            | "designcraft"
            | "idml"
            | "docx"
            | "xlsx"
            | "mp3"
            | "wav"
            | "m4a"
            | "ogg"
            | "mp4"
            | "webm"
    )
}

fn extract_markdown_heading_title(raw: &str) -> Option<String> {
    let mut lines = raw.lines().peekable();
    if lines.peek().map(|l| l.trim()) == Some("---") {
        lines.next();
        for line in lines.by_ref() {
            if line.trim() == "---" {
                break;
            }
        }
    }
    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(heading) = trimmed.strip_prefix('#') {
            let clean = heading.trim_start_matches('#').trim();
            if !clean.is_empty() {
                let title: String = clean.chars().take(120).collect();
                return Some(title);
            }
        }
        break;
    }
    None
}

/// Normalize a deliverable path strictly inside `sess.workspace_root` into a
/// workspace-relative forward-slash path, rejecting internal scratch paths.
pub(crate) fn workspace_relative_deliverable(
    workspace_root: &Path,
    raw_path: &str,
) -> Option<(String, PathBuf)> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() || trimmed.starts_with("up/") || trimmed.starts_with("pf/") {
        return None;
    }
    let canon_root = workspace_root.canonicalize().ok()?;
    let candidate = Path::new(trimmed);
    let rel_input = if candidate.is_absolute() {
        let canon = candidate.canonicalize().ok()?;
        let rel = canon.strip_prefix(&canon_root).ok()?;
        rel.to_string_lossy().replace('\\', "/")
    } else {
        trimmed.replace('\\', "/")
    };
    let resolved = resolve_under_root(workspace_root, Some(&rel_input)).ok()?;
    if !resolved.is_file() {
        return None;
    }
    let rel = resolved
        .strip_prefix(&canon_root)
        .ok()?
        .to_string_lossy()
        .replace('\\', "/");
    if rel.is_empty()
        || rel.starts_with("up/")
        || rel.starts_with("pf/")
        || is_internal_scratch_rel(&rel)
    {
        return None;
    }
    Some((rel, resolved))
}

/// Auto-ingest a completed workspace deliverable (e.g. a `deep_research` Markdown report)
/// into structured Notebook chunks. Returns `Ok(None)` for scratch paths, out-of-workspace
/// paths, or non-indexable binary outputs (such as images/audio).
pub(crate) async fn ingest_workspace_deliverable(
    sess: &SessionSummary,
    raw_path: &str,
) -> Result<Option<(String, IngestedSource)>, RpcError> {
    let Some((rel, resolved)) =
        workspace_relative_deliverable(Path::new(&sess.workspace_root), raw_path)
    else {
        return Ok(None);
    };
    let ext = resolved
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if !is_auto_indexable_deliverable_ext(&ext) {
        return Ok(None);
    }
    let fallback_title = resolved
        .file_name()
        .and_then(|s| s.to_str())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| rel.clone());
    let title = if matches!(ext.as_str(), "md" | "markdown") {
        tokio::fs::read(&resolved)
            .await
            .ok()
            .and_then(|bytes| {
                let prefix_len = bytes.len().min(4096);
                let head = String::from_utf8_lossy(&bytes[..prefix_len]);
                extract_markdown_heading_title(&head)
            })
            .unwrap_or(fallback_title)
    } else {
        fallback_title
    };
    let ingested = ingest_local_path(&resolved, title, None).await?;
    Ok(Some((rel, ingested)))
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

    if is_audio_source(&ext, mime_hint.as_deref()) {
        let raw = read_bounded_local_file(path, crate::media_proxy::MAX_AUDIO_UPLOAD_BYTES).await?;
        let filename = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("audio.wav");
        let mime = mime_hint
            .clone()
            .unwrap_or_else(|| guess_audio_mime(&ext).to_string());
        let tr = crate::media_proxy::transcribe_audio_bytes(&raw, filename, &mime, None)
            .await
            .map_err(|e| {
                RpcError::invalid_params(format!("audio transcription failed: {}", e.message))
            })?;
        let transcript = crate::media_proxy::format_transcript_for_notebook(&tr);
        return build_from_text(title, Some(mime), &transcript);
    }

    let raw = read_bounded_local_file(path, MAX_SOURCE_TEXT_BYTES).await?;
    if raw.starts_with(b"%PDF-") {
        let pages = extract_pdf_pages_via_pdftotext(path).await?;
        return build_from_pages(title, Some("application/pdf".into()), &pages);
    }
    ingest_raw_bytes(raw, ext, title, mime_hint).await
}

async fn ingest_raw_bytes(
    raw: Vec<u8>,
    ext: String,
    title: String,
    mime_hint: Option<String>,
) -> Result<IngestedSource, RpcError> {
    let office_ext = detect_office_ext(&ext, mime_hint.as_deref());
    if let Some(kind) = office_ext {
        let kind_owned = kind.to_string();
        return tokio::task::spawn_blocking(move || {
            match extract_office_document(&kind_owned, &raw)? {
                OfficeExtracted::Pages(pages) => build_from_pages(
                    title,
                    mime_hint.or_else(|| Some(guess_mime(&kind_owned).into())),
                    &pages,
                ),
                OfficeExtracted::Markdown(md) => build_from_text(
                    title,
                    mime_hint.or_else(|| Some(guess_mime(&kind_owned).into())),
                    &md,
                ),
            }
        })
        .await
        .map_err(|e| RpcError::internal(e.to_string()))?;
    }

    if looks_like_binary(&raw) {
        return Err(RpcError::invalid_params(
            "unsupported binary file format; upload PDF, DOCX, PPTX, XLSX, CSV, Markdown, HTML, or plain text",
        ));
    }

    tokio::task::spawn_blocking(move || {
        let text = String::from_utf8_lossy(&raw).to_string();
        let is_html = matches!(ext.as_str(), "html" | "htm")
            || mime_hint
                .as_deref()
                .is_some_and(|m| m.to_ascii_lowercase().contains("html"));
        let is_csv = ext == "csv"
            || mime_hint
                .as_deref()
                .is_some_and(|m| m.to_ascii_lowercase().contains("text/csv"));
        let is_tsv = ext == "tsv"
            || mime_hint
                .as_deref()
                .is_some_and(|m| m.to_ascii_lowercase().contains("tab-separated"));
        let clean = if is_html {
            strip_html_to_text(&text)
        } else if is_csv {
            format_delimited_as_markdown_table(&text, ',')
        } else if is_tsv {
            format_delimited_as_markdown_table(&text, '\t')
        } else {
            text
        };
        let mime = mime_hint.or_else(|| Some(guess_mime(&ext).to_string()));
        build_from_text(title, mime, &clean)
    })
    .await
    .map_err(|e| RpcError::internal(e.to_string()))?
}

fn is_audio_source(ext: &str, mime: Option<&str>) -> bool {
    if matches!(
        ext,
        "wav" | "mp3" | "m4a" | "ogg" | "webm" | "flac" | "aac" | "opus"
    ) {
        return true;
    }
    mime.is_some_and(|m| m.to_ascii_lowercase().starts_with("audio/"))
}

fn guess_audio_mime(ext: &str) -> &'static str {
    match ext {
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "m4a" => "audio/mp4",
        "ogg" | "opus" => "audio/ogg",
        "webm" => "audio/webm",
        "flac" => "audio/flac",
        "aac" => "audio/aac",
        _ => "audio/octet-stream",
    }
}

fn detect_office_ext(ext: &str, mime: Option<&str>) -> Option<&'static str> {
    match ext {
        "docx" => return Some("docx"),
        "pptx" => return Some("pptx"),
        "xlsx" => return Some("xlsx"),
        _ => {}
    }
    let m = mime?.to_ascii_lowercase();
    if m.contains("wordprocessingml") {
        Some("docx")
    } else if m.contains("presentationml") {
        Some("pptx")
    } else if m.contains("spreadsheetml") {
        Some("xlsx")
    } else {
        None
    }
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

pub(crate) async fn extract_pdf_pages_via_pdftotext(
    path: &Path,
) -> Result<Vec<NotebookPageInput>, RpcError> {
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
        .stderr(std::process::Stdio::piped())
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
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| RpcError::internal("missing pdftotext stderr"))?;
    let mut buf = Vec::new();
    let mut err_buf = Vec::new();
    let timed = tokio::time::timeout(PDFTOTEXT_TIMEOUT, async {
        let mut limited_out = stdout.take(MAX_SOURCE_TEXT_BYTES as u64);
        let mut limited_err = stderr.take(16 * 1024);
        let _ = tokio::join!(
            limited_out.read_to_end(&mut buf),
            limited_err.read_to_end(&mut err_buf)
        );
        drop(limited_out);
        drop(limited_err);
        child.wait().await
    })
    .await;
    let status = match timed {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => return Err(RpcError::internal(format!("pdftotext failed: {e}"))),
        Err(_) => {
            let _ = child.kill().await;
            return Err(RpcError::internal("PDF text extraction timed out"));
        }
    };
    if !status.success() {
        let detail = String::from_utf8_lossy(&err_buf).trim().to_string();
        let lower = detail.to_ascii_lowercase();
        let reason = if lower.contains("password") || lower.contains("encrypted") {
            "pdf_encrypted"
        } else {
            "pdf_corrupt"
        };
        return Err(RpcError {
            code: rpc_error_codes::INVALID_PARAMS,
            message: if detail.is_empty() {
                "PDF text extraction failed".into()
            } else {
                format!("PDF text extraction failed: {detail}")
            },
            data: Some(json!({ "reason": reason })),
        });
    }

    let decoded = String::from_utf8_lossy(&buf);
    let raw_pages: Vec<&str> = decoded.split('\u{000c}').collect();
    let effective_total =
        if raw_pages.len() > 1 && raw_pages.last().is_some_and(|p| p.trim().is_empty()) {
            raw_pages.len() - 1
        } else {
            raw_pages.len()
        };
    let mut pages = Vec::new();
    let mut empty_pages = 0usize;
    for (idx, raw_page) in raw_pages.iter().take(effective_total).enumerate() {
        let trimmed = raw_page.trim();
        if trimmed.is_empty() {
            empty_pages += 1;
        } else {
            pages.push(NotebookPageInput {
                page: (idx + 1) as u32,
                text: trimmed.to_string(),
            });
        }
    }
    if pages.is_empty() {
        return Err(RpcError {
            code: rpc_error_codes::INVALID_PARAMS,
            message: "no extractable text found in PDF; run OCR and supply pages from the client"
                .into(),
            data: Some(json!({
                "reason": "pdf_needs_ocr",
                "total_pages": effective_total,
                "empty_pages": empty_pages
            })),
        });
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

    let url_ext = url::Url::parse(&canonical_url)
        .ok()
        .and_then(|u| {
            Path::new(u.path())
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase())
        })
        .unwrap_or_default();

    let is_pdf = body.starts_with(b"%PDF-")
        || content_type
            .as_deref()
            .is_some_and(|ct| ct.to_ascii_lowercase().contains("application/pdf"));
    if is_pdf {
        let tmp = write_private_temp_pdf(&body).await?;
        let pages = extract_pdf_pages_via_pdftotext(&tmp.0).await?;
        drop(tmp);
        let title = params
            .title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or(canonical_url);
        return build_from_pages(title, Some("application/pdf".into()), &pages);
    }

    if detect_office_ext(&url_ext, content_type.as_deref()).is_some() {
        let title = params
            .title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or(canonical_url);
        return ingest_raw_bytes(body, url_ext, title, content_type).await;
    }
    if looks_like_binary(&body) {
        return Err(RpcError::invalid_params(
            "URL returned binary content that cannot be indexed as text",
        ));
    }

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
    } else if url_ext == "csv" {
        format_delimited_as_markdown_table(&raw_text, ',')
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
    let mut carry_heading: Option<String> = None;
    for page in pages {
        let trimmed = page.text.trim();
        if trimmed.is_empty() {
            continue;
        }
        max_page = max_page.max(page.page);
        word_count = word_count.saturating_add(count_words(trimmed));
        let (mut page_chunks, last_heading) = chunk_plain_text_with_heading(
            trimmed,
            Some(page.page),
            chunks.len() as u32,
            carry_heading,
        );
        carry_heading = last_heading;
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

#[cfg(test)]
mod deliverable_tests {
    use super::workspace_relative_deliverable;

    #[test]
    fn rejects_reserved_up_and_pf_prefixes_after_normalization() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        std::fs::create_dir_all(ws.join("up/sub")).unwrap();
        std::fs::create_dir_all(ws.join("pf/sub")).unwrap();
        std::fs::create_dir_all(ws.join("reports")).unwrap();
        let up_file = ws.join("up/sub/a.pdf");
        let pf_file = ws.join("pf/sub/b.pdf");
        let ok_file = ws.join("reports/brief.pdf");
        std::fs::write(&up_file, b"%PDF-1.4").unwrap();
        std::fs::write(&pf_file, b"%PDF-1.4").unwrap();
        std::fs::write(&ok_file, b"%PDF-1.4").unwrap();

        assert!(workspace_relative_deliverable(ws, "./up/sub/a.pdf").is_none());
        assert!(workspace_relative_deliverable(ws, "./pf/sub/b.pdf").is_none());
        assert!(workspace_relative_deliverable(ws, &up_file.to_string_lossy()).is_none());
        assert!(workspace_relative_deliverable(ws, &pf_file.to_string_lossy()).is_none());
        assert_eq!(
            workspace_relative_deliverable(ws, "./reports/brief.pdf").map(|(rel, _)| rel),
            Some("reports/brief.pdf".to_string())
        );
    }
}

//! Shared IM attachment handling, safe RFC 7578 multipart encoding, workspace-confined
//! deliverable resolution, and OASP ASR voice transcription.

use std::path::{Path, PathBuf};

use eyre::{Result, WrapErr, bail};
use octos_ui_protocol::MediaAttachment;
use uuid::Uuid;

use crate::AppState;
use crate::files::{resolve_under_root, resolve_upload_handle, store_upload};

use super::store::ImChannelConfig;

pub const MAX_IM_MEDIA_BYTES: usize = 20 * 1024 * 1024; // 20 MiB

#[derive(Debug, Clone)]
pub struct OutboundFile {
    pub filename: String,
    pub mime_type: String,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone)]
pub enum InboundMediaKind {
    Image,
    Audio,
    Document,
}

#[derive(Debug, Clone)]
pub struct ProcessedInboundMedia {
    /// Image attachment passed directly into `TurnRequest.media` for VLM inspection.
    pub attachment: Option<MediaAttachment>,
    /// Context note appended to the user prompt (voice transcript or saved workspace path).
    pub prompt_note: String,
}

pub fn is_image_filename(name: &str) -> bool {
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    matches!(
        ext.as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp"
    )
}

pub fn is_audio_filename(name: &str) -> bool {
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    matches!(
        ext.as_str(),
        "ogg" | "oga" | "opus" | "mp3" | "wav" | "m4a" | "aac" | "flac" | "amr" | "webm"
    )
}

pub fn guess_mime_for_filename(name: &str) -> &'static str {
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "pdf" => "application/pdf",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "csv" => "text/csv",
        "md" | "markdown" => "text/markdown",
        "txt" => "text/plain",
        "json" => "application/json",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "m4a" => "audio/mp4",
        "mp4" => "video/mp4",
        _ => "application/octet-stream",
    }
}

pub fn sanitize_im_filename(raw: &str, fallback: &str) -> String {
    let base = Path::new(raw)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(fallback);
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') || !c.is_ascii() {
                if c == '/' || c == '\\' || c.is_control() {
                    '_'
                } else {
                    c
                }
            } else {
                '_'
            }
        })
        .take(120)
        .collect();
    let trimmed = cleaned.trim_matches('.');
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

pub struct InboundMediaInput<'a> {
    pub kind: InboundMediaKind,
    pub filename: &'a str,
    pub mime_type: Option<&'a str>,
    pub bytes: &'a [u8],
}

/// Process a downloaded inbound IM attachment:
/// - Images: stored via `files::store_upload` so vision models see them directly;
/// - Audio/Voice: transcribed via OASP ASR (`media_proxy::transcribe_audio_bytes`) when
///   configured, and saved in the session inbox directory if transcription is unavailable;
/// - Documents: saved safely under `<workspace>/.octos-im-inbox/<session_id>/` so tools
///   can read and analyze them directly.
pub async fn process_inbound_media(
    state: &AppState,
    cfg: &ImChannelConfig,
    workspace_root: &str,
    session_id: &str,
    input: InboundMediaInput<'_>,
) -> Result<ProcessedInboundMedia> {
    let InboundMediaInput {
        kind,
        filename,
        mime_type,
        bytes,
    } = input;
    if bytes.is_empty() {
        bail!("inbound IM media payload is empty");
    }
    if bytes.len() > MAX_IM_MEDIA_BYTES {
        bail!(
            "inbound IM media exceeds {} MiB limit",
            MAX_IM_MEDIA_BYTES / (1024 * 1024)
        );
    }

    let safe_name = sanitize_im_filename(
        filename,
        match kind {
            InboundMediaKind::Image => "image.png",
            InboundMediaKind::Audio => "voice.ogg",
            InboundMediaKind::Document => "attachment.bin",
        },
    );
    let mime = mime_type
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| guess_mime_for_filename(&safe_name));

    match kind {
        InboundMediaKind::Image => {
            let att = store_upload(
                &state.store.uploads_dir(),
                &cfg.owner_user_id,
                &safe_name,
                Some(mime.to_string()),
                bytes,
            )?;
            let rel_saved = save_to_workspace_inbox(workspace_root, session_id, &safe_name, bytes)
                .ok()
                .map(|rel| format!(" (saved to `{rel}`)"))
                .unwrap_or_default();
            Ok(ProcessedInboundMedia {
                attachment: Some(att),
                prompt_note: format!("[Attached image: {safe_name}{rel_saved}]"),
            })
        }
        InboundMediaKind::Audio => {
            match crate::media_proxy::transcribe_audio_bytes(bytes, &safe_name, mime, None).await {
                Ok(tr) if !tr.text.trim().is_empty() => Ok(ProcessedInboundMedia {
                    attachment: None,
                    prompt_note: format!("[Voice message transcript]: {}", tr.text.trim()),
                }),
                Ok(_) => {
                    let rel =
                        save_to_workspace_inbox(workspace_root, session_id, &safe_name, bytes)?;
                    Ok(ProcessedInboundMedia {
                        attachment: None,
                        prompt_note: format!(
                            "[Voice message received (empty transcript), saved to `{rel}`]"
                        ),
                    })
                }
                Err(err) => {
                    tracing::warn!(
                        channel_id = %cfg.id,
                        error = %err.message,
                        "IM voice ASR transcription failed; saving raw audio"
                    );
                    let rel =
                        save_to_workspace_inbox(workspace_root, session_id, &safe_name, bytes)?;
                    Ok(ProcessedInboundMedia {
                        attachment: None,
                        prompt_note: format!(
                            "[Voice message saved to `{rel}`; automatic transcription unavailable: {}]",
                            err.message
                        ),
                    })
                }
            }
        }
        InboundMediaKind::Document => {
            let rel = save_to_workspace_inbox(workspace_root, session_id, &safe_name, bytes)?;
            Ok(ProcessedInboundMedia {
                attachment: None,
                prompt_note: format!(
                    "[Attached file `{safe_name}` ({mime}, {} bytes) saved in workspace at `{rel}`]",
                    bytes.len()
                ),
            })
        }
    }
}

fn save_to_workspace_inbox(
    workspace_root: &str,
    session_id: &str,
    safe_name: &str,
    bytes: &[u8],
) -> Result<String> {
    let canon_ws = std::fs::canonicalize(workspace_root)
        .wrap_err_with(|| format!("canonicalize workspace {workspace_root}"))?;
    let inbox_root = canon_ws.join(".octos-im-inbox");
    if inbox_root.is_symlink() {
        bail!(".octos-im-inbox cannot be a symlink");
    }
    let safe_sid: String = session_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    let sess_dir = inbox_root.join(if safe_sid.is_empty() {
        "default"
    } else {
        &safe_sid
    });
    if sess_dir.is_symlink() {
        bail!("session inbox directory cannot be a symlink");
    }
    octos_store::ensure_private_dir(&inbox_root)?;
    octos_store::ensure_private_dir(&sess_dir)?;

    let unique = &Uuid::now_v7().simple().to_string()[..8];
    let target_name = format!("{unique}_{safe_name}");
    let target_path = sess_dir.join(&target_name);
    if target_path.is_symlink() {
        bail!("target inbox file cannot be a symlink");
    }
    std::fs::write(&target_path, bytes)?;
    let canon_target = std::fs::canonicalize(&target_path)?;
    if !canon_target.starts_with(&canon_ws) {
        let _ = std::fs::remove_file(&target_path);
        bail!("inbox file escaped workspace root");
    }
    let rel = canon_target
        .strip_prefix(&canon_ws)
        .unwrap_or(&canon_target)
        .to_string_lossy()
        .replace('\\', "/");
    Ok(rel)
}

/// Safely resolve a turn-emitted deliverable handle (either an `up/...` handle or a
/// workspace-relative file path) for outbound IM upload. Blocks path traversal and symlinks
/// outside `workspace_root` and enforces `MAX_IM_MEDIA_BYTES`.
pub fn resolve_outbound_file(
    state: &AppState,
    workspace_root: &str,
    owner_user_id: &str,
    owner_is_admin: bool,
    handle: &str,
    filename_hint: Option<&str>,
    mime_hint: Option<&str>,
) -> Result<OutboundFile> {
    let trimmed = handle.trim();
    if trimmed.is_empty() {
        bail!("empty file handle");
    }
    let path: PathBuf = if trimmed.starts_with("up/") {
        resolve_upload_handle(
            &state.store.uploads_dir(),
            owner_user_id,
            owner_is_admin,
            trimmed,
        )
        .map_err(|status| eyre::eyre!("upload handle rejected ({status})"))?
    } else {
        resolve_under_root(Path::new(workspace_root), Some(trimmed))?
    };

    let meta = std::fs::metadata(&path)?;
    if !meta.is_file() {
        bail!("deliverable is not a regular file");
    }
    if meta.len() as usize > MAX_IM_MEDIA_BYTES {
        bail!(
            "deliverable exceeds {} MiB IM upload limit",
            MAX_IM_MEDIA_BYTES / (1024 * 1024)
        );
    }
    let bytes = std::fs::read(&path)?;
    let raw_name = filename_hint
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| path.file_name().and_then(|s| s.to_str()))
        .unwrap_or("file.bin");
    let filename = sanitize_im_filename(raw_name, "file.bin");
    let mime_type = mime_hint
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| guess_mime_for_filename(&filename))
        .to_string();
    Ok(OutboundFile {
        filename,
        mime_type,
        bytes,
    })
}

/// Build an RFC 7578 `multipart/form-data` request body without requiring extra crates.
/// Returns `(content_type_header, body_bytes)`.
pub fn build_multipart_body(
    text_fields: &[(&str, &str)],
    file_field: (&str, &str, &str, &[u8]),
) -> (String, Vec<u8>) {
    let boundary = format!("----OctosImBoundary{}", Uuid::new_v4().simple());
    let mut body = Vec::with_capacity(file_field.3.len() + 512);
    for (name, value) in text_fields {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes(),
        );
        body.extend_from_slice(value.as_bytes());
        body.extend_from_slice(b"\r\n");
    }
    let (field_name, filename, content_type, data) = file_field;
    let safe_fn = filename.replace(['"', '\r', '\n'], "_");
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        format!(
            "Content-Disposition: form-data; name=\"{field_name}\"; filename=\"{safe_fn}\"\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(format!("Content-Type: {content_type}\r\n\r\n").as_bytes());
    body.extend_from_slice(data);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multipart_body_formats_fields_and_binary_file_cleanly() {
        let (ct, body) = build_multipart_body(
            &[("file_type", "stream"), ("file_name", "report.pdf")],
            ("file", "report.pdf", "application/pdf", b"%PDF-1.7\n"),
        );
        assert!(ct.starts_with("multipart/form-data; boundary=----OctosImBoundary"));
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("name=\"file_type\"\r\n\r\nstream\r\n"));
        assert!(text.contains("name=\"file\"; filename=\"report.pdf\""));
        assert!(text.contains("Content-Type: application/pdf"));
        assert!(text.contains("%PDF-1.7\n"));
    }

    #[test]
    fn sanitize_filename_blocks_path_separators() {
        assert_eq!(
            sanitize_im_filename("../../etc/passwd", "fallback.bin"),
            "passwd"
        );
        assert_eq!(sanitize_im_filename("...", "fallback.bin"), "fallback.bin");
        assert_eq!(
            sanitize_im_filename("2026_周报.docx", "fallback.bin"),
            "2026_周报.docx"
        );
    }

    #[test]
    fn resolve_outbound_file_blocks_workspace_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let secret = dir.path().join("outside.txt");
        std::fs::write(&secret, b"top secret").unwrap();
        let ok_file = ws.join("summary.md");
        std::fs::write(&ok_file, b"# OK").unwrap();

        let store = std::sync::Arc::new(octos_store::Store::open(dir.path()).unwrap());
        let backend = std::sync::Arc::new(crate::backend::StubTurnBackend::new());
        let cfg = crate::ServerConfig::new("127.0.0.1:0".parse().unwrap(), true, ws.clone());
        let state = crate::AppState::new(cfg, store, backend);

        let err = resolve_outbound_file(
            &state,
            ws.to_str().unwrap(),
            "u1",
            false,
            "../outside.txt",
            None,
            None,
        );
        assert!(err.is_err(), "traversal outside workspace must fail");

        let ok = resolve_outbound_file(
            &state,
            ws.to_str().unwrap(),
            "u1",
            false,
            "summary.md",
            None,
            None,
        )
        .expect("workspace file should resolve");
        assert_eq!(ok.filename, "summary.md");
        assert_eq!(ok.mime_type, "text/markdown");
        assert_eq!(ok.bytes, b"# OK");
    }
}

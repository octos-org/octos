//! Message preprocessing: media transcription, cron routing, and reply helpers.
//!
//! Extracted from the gateway main loop to keep `mod.rs` focused on
//! orchestration and dispatch.

use std::path::{Path, PathBuf};

use eyre::WrapErr;
use octos_bus::ChannelManager;
use octos_core::InboundMessage;
use tracing::warn;

const MAX_SCANNED_PDF_FALLBACK_BYTES: u64 = 25 * 1024 * 1024;
const MAX_SCANNED_PDF_FALLBACK_PAGES: u32 = 3;
const SCANNED_PDF_FALLBACK_DPI: u32 = 120;
const MIN_MEANINGFUL_PDF_ALNUM_CHARS: usize = 24;

/// Result of media preprocessing on an inbound message.
pub struct MediaResult {
    /// Image file paths extracted from `inbound.media`.
    pub image_media: Vec<String>,
    /// Non-image attachments copied into the workspace for tool access.
    pub attachment_media: Vec<String>,
    /// Transient attachment summary for the current turn only.
    pub attachment_prompt: Option<String>,
    /// All audio inputs returned a successful empty transcript, with no typed
    /// prompt or non-audio attachment to process. This is a normal ASR reject.
    pub rejected_audio_only: bool,
}

/// Transcribe audio, separate images, and tag voice metadata on an inbound message.
///
/// Mutates `inbound.content` (prepends transcript) and `inbound.metadata`
/// (inserts `voice_transcript` and `voice_message` keys).
pub async fn process_media(
    inbound: &mut InboundMessage,
    asr_binary: Option<&Path>,
    asr_language: Option<&str>,
    channel_mgr: &ChannelManager,
) -> MediaResult {
    let mut image_media = Vec::new();
    let mut attachment_media = Vec::new();
    let mut audio_filenames = Vec::new();
    let mut attachment_filenames = Vec::new();
    let mut attachment_notes = Vec::new();
    let mut all_audio_transcripts_rejected = asr_binary.is_some();

    for path in &inbound.media {
        let resolved_path = octos_bus::file_handle::resolve_upload_reference(path)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.to_string());
        if !octos_bus::media::is_audio(path) {
            if octos_bus::media::is_image(path) {
                image_media.push(resolved_path);
            } else {
                let display_name = attachment_display_name(path);
                maybe_add_scanned_pdf_fallback(
                    &resolved_path,
                    &display_name,
                    &mut image_media,
                    &mut attachment_notes,
                )
                .await;
                attachment_media.push(resolved_path);
                attachment_filenames.push(display_name);
            }
            continue;
        }

        audio_filenames.push(attachment_display_name(path));
        attachment_media.push(resolved_path.clone());
        let Some(asr_bin) = asr_binary else {
            continue;
        };
        // Show "listening" indicator while transcribing voice
        if let Some(ch) = channel_mgr.get_channel(&inbound.channel) {
            let _ = ch.send_listening(&inbound.chat_id).await;
        }
        let mut input = serde_json::json!({"audio_path": resolved_path});
        if let Some(lang) = asr_language {
            input["language"] = serde_json::Value::String(lang.to_string());
        }
        match transcribe_via_skill(asr_bin, &input.to_string()).await {
            Ok(text) if text.trim().is_empty() => {
                tracing::info!(audio = %resolved_path, "ASR rejected audio without speech");
            }
            Ok(text) => {
                all_audio_transcripts_rejected = false;
                if let Some(obj) = inbound.metadata.as_object_mut() {
                    obj.insert(
                        "voice_transcript".into(),
                        serde_json::Value::String(text.clone()),
                    );
                }
                inbound.content = if inbound.content.trim().is_empty() {
                    text
                } else {
                    format!("Transcribed audio:\n{text}\n\n{}", inbound.content)
                };
            }
            Err(e) => {
                all_audio_transcripts_rejected = false;
                warn!("transcription failed: {e}");
            }
        }
    }

    let attachment_prompt = [
        ("Attached audio files", &audio_filenames),
        ("Attached files", &attachment_filenames),
        ("PDF processing", &attachment_notes),
    ]
    .into_iter()
    .filter_map(|(h, list)| build_attachment_summary(h, list))
    .collect::<Vec<_>>()
    .join("\n\n");

    // Tag voice messages in metadata for auto-TTS downstream
    let has_audio = !audio_filenames.is_empty();
    if has_audio && let Some(obj) = inbound.metadata.as_object_mut() {
        obj.insert("voice_message".into(), serde_json::Value::Bool(true));
    }

    // A successful empty ASR result is only terminal when this message contains
    // no other user input. Mixed text/audio and attachment turns must proceed.
    let rejected_audio_only = has_audio
        && all_audio_transcripts_rejected
        && inbound.content.trim().is_empty()
        && image_media.is_empty()
        && attachment_filenames.is_empty();

    MediaResult {
        image_media,
        attachment_media,
        attachment_prompt: (!attachment_prompt.is_empty()).then_some(attachment_prompt),
        rejected_audio_only,
    }
}

async fn maybe_add_scanned_pdf_fallback(
    resolved_path: &str,
    display_name: &str,
    image_media: &mut Vec<String>,
    attachment_notes: &mut Vec<String>,
) {
    let path = Path::new(resolved_path);
    if !path.exists() || !has_pdf_magic(path) {
        return;
    }

    match path.metadata().map(|meta| meta.len()) {
        Ok(size) if size > MAX_SCANNED_PDF_FALLBACK_BYTES => {
            attachment_notes.push(format!(
                "{display_name}: PDF page-image fallback skipped: file size {size} bytes exceeds {MAX_SCANNED_PDF_FALLBACK_BYTES} byte limit"
            ));
            return;
        }
        Ok(_) => {}
        Err(error) => {
            attachment_notes.push(format!(
                "{display_name}: PDF page-image fallback skipped: failed to read file metadata: {error}"
            ));
            return;
        }
    }

    let reason = match octos_agent::tools::read_no_follow(path).await {
        Ok(text)
            if text
                .chars()
                .filter(|ch| ch.is_alphanumeric())
                .nth(MIN_MEANINGFUL_PDF_ALNUM_CHARS - 1)
                .is_some() =>
        {
            return;
        }
        Ok(_) => "PDF text extraction produced no meaningful text".to_string(),
        Err(error) => format!("PDF text extraction failed: {error}"),
    };

    let pdf_path = path.to_owned();
    let render_result =
        tokio::task::spawn_blocking(move || render_pdf_pages_as_images_blocking(&pdf_path))
            .await
            .unwrap_or_else(|error| Err(format!("renderer task failed: {error}")));
    match render_result {
        Ok(pages) if !pages.is_empty() => {
            let count = pages.len();
            let page_labels = (1..=count)
                .map(|page| format!("{display_name} page {page}"))
                .collect::<Vec<_>>()
                .join(", ");
            image_media.extend(pages);
            attachment_notes.push(format!(
                "{display_name}: {reason}; rendered first {count} page(s) as images for vision-capable models ({page_labels}; bounded to {MAX_SCANNED_PDF_FALLBACK_PAGES} page(s))"
            ));
        }
        Ok(_) => attachment_notes.push(format!(
            "{display_name}: {reason}; page-image fallback failed: renderer produced no pages"
        )),
        Err(error) => attachment_notes.push(format!(
            "{display_name}: {reason}; page-image fallback failed: {error}"
        )),
    }
}

fn has_pdf_magic(path: &Path) -> bool {
    use std::io::Read;

    if path.symlink_metadata().is_ok_and(|meta| meta.is_symlink()) {
        return false;
    }

    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut magic = [0u8; 5];
    matches!(file.read(&mut magic), Ok(n) if n >= 5 && &magic == b"%PDF-")
}

fn render_pdf_pages_as_images_blocking(pdf_path: &Path) -> Result<Vec<String>, String> {
    let upload_root = octos_bus::file_handle::temp_upload_root();
    let output_dir = upload_root.join("pdf-page-images");
    // PDF rendering can bypass the upload handlers. Validate the root first so
    // a foreign-owned root is rejected before creating any private page data.
    octos_bus::media::ensure_private_dir(&upload_root)
        .and_then(|()| octos_bus::media::ensure_private_dir(&output_dir))
        .map_err(|error| format!("failed to create rendered-page directory: {error}"))?;

    let prefix_name = format!("{}-{}-page", uuid::Uuid::now_v7(), safe_file_stem(pdf_path));
    let mut cmd = std::process::Command::new("pdftoppm");
    cmd.args([
        "-png",
        "-r",
        &SCANNED_PDF_FALLBACK_DPI.to_string(),
        "-f",
        "1",
        "-l",
        &MAX_SCANNED_PDF_FALLBACK_PAGES.to_string(),
    ])
    .arg(pdf_path)
    .arg(output_dir.join(&prefix_name));
    // R-17: a bare `.output()` waits forever; a stuck renderer parked the
    // preprocessing thread (and with it the inbound message) indefinitely.
    let (status, stderr) =
        crate::process_util::run_with_deadline(&mut cmd, crate::process_util::RENDERER_DEADLINE)
            .map_err(|error| match &error {
                crate::process_util::BoundedRunError::Io(e)
                    if e.kind() == std::io::ErrorKind::NotFound =>
                {
                    "pdftoppm not found (install poppler)".to_string()
                }
                _ => format!("failed to run pdftoppm: {error}"),
            })?;

    if !status.success() {
        return Err(format!(
            "pdftoppm failed: {}",
            String::from_utf8_lossy(&stderr).trim()
        ));
    }

    let mut pages: Vec<PathBuf> = std::fs::read_dir(&output_dir)
        .map_err(|error| format!("failed to list rendered pages: {error}"))?
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            let name = path.file_name()?.to_str()?;
            (name.starts_with(&prefix_name) && name.ends_with(".png")).then_some(path)
        })
        .collect();
    pages.sort_by(|left, right| left.file_name().cmp(&right.file_name()));
    Ok(pages
        .into_iter()
        .map(|path| {
            path.canonicalize()
                .unwrap_or(path)
                .to_string_lossy()
                .into_owned()
        })
        .collect())
}

fn safe_file_stem(path: &Path) -> String {
    let raw = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("pdf");
    let mut safe = raw
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '-'
            }
        })
        .take(40)
        .collect::<String>();
    if safe.trim_matches('-').is_empty() {
        safe = "pdf".to_string();
    }
    safe
}

fn attachment_display_name(path: &str) -> String {
    Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(path)
        .to_string()
}

fn build_attachment_summary(heading: &str, filenames: &[String]) -> Option<String> {
    if filenames.is_empty() {
        return None;
    }

    Some(format!(
        "[{heading}]\n{}",
        filenames
            .iter()
            .map(|name| format!("- {name}"))
            .collect::<Vec<_>>()
            .join("\n")
    ))
}

/// Resolve the reply channel and chat_id for an inbound message.
///
/// Cron/heartbeat messages arrive on the `"system"` channel and carry
/// `deliver_to_channel` / `deliver_to_chat_id` in metadata. For all other
/// channels the reply target is the same as the inbound source.
pub fn resolve_reply_target(
    inbound: &InboundMessage,
    default_cron_channel: &str,
    default_cron_chat_id: &str,
) -> (String, String) {
    if inbound.channel == "system" {
        let meta_str = |key: &str| {
            inbound
                .metadata
                .get(key)
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
        };
        let ch = meta_str("deliver_to_channel")
            .unwrap_or(default_cron_channel)
            .to_string();
        let cid = meta_str("deliver_to_chat_id")
            .unwrap_or(if default_cron_chat_id.is_empty() {
                &inbound.chat_id
            } else {
                default_cron_chat_id
            })
            .to_string();
        (ch, cid)
    } else {
        (inbound.channel.clone(), inbound.chat_id.clone())
    }
}

pub(crate) use crate::gateway_dispatcher::make_reply;

/// Transcribe audio by spawning the voice platform skill binary.
async fn transcribe_via_skill(voice_binary: &Path, input_json: &str) -> eyre::Result<String> {
    use tokio::io::AsyncWriteExt;

    let mut child = tokio::process::Command::new(voice_binary)
        .arg("voice_transcribe")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .wrap_err("failed to spawn voice skill binary")?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(input_json.as_bytes()).await?;
        drop(stdin);
    }

    let output = tokio::time::timeout(
        std::time::Duration::from_secs(120),
        child.wait_with_output(),
    )
    .await
    .map_err(|_| eyre::eyre!("voice transcription timed out"))??;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let result: serde_json::Value =
        serde_json::from_str(&stdout).wrap_err("invalid voice skill output")?;

    if result.get("success").and_then(|v| v.as_bool()) == Some(true) {
        Ok(result["output"].as_str().unwrap_or("").to_string())
    } else {
        let msg = result["output"].as_str().unwrap_or("unknown error");
        eyre::bail!("voice skill failed: {msg}")
    }
}

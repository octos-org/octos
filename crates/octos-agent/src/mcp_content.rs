//! Preserve MCP content through the native tool-result boundary.
use crate::tools::ToolResult;
use base64::Engine;
use rmcp::model::{CallToolResult, ContentBlock, ResourceContents};
use serde_json::json;
use std::path::Path;

pub(super) fn render(result: CallToolResult, workspace: &Path) -> ToolResult {
    let mut converted = ToolResult {
        success: !result.is_error.unwrap_or(false),
        ..Default::default()
    };
    let mut parts = Vec::new();
    let mut files = Vec::new();
    let mut remaining = octos_llm::vision::MAX_MEDIA_BYTES as usize;
    for item in &result.content {
        match item {
            ContentBlock::Text(text) => parts.push(text.text.clone()),
            ContentBlock::Image(image) => attach_binary(
                &image.data,
                &image.mime_type,
                "MCP image",
                workspace,
                &mut remaining,
                &mut converted,
                &mut parts,
                &mut files,
            ),
            ContentBlock::Resource(resource) => match &resource.resource {
                ResourceContents::TextResourceContents { uri, text, .. } => {
                    parts.push(format!("[Resource: {uri}]\n{text}"))
                }
                ResourceContents::BlobResourceContents {
                    uri,
                    mime_type,
                    blob,
                    ..
                } => attach_binary(
                    blob,
                    mime_type.as_deref().unwrap_or("application/octet-stream"),
                    uri,
                    workspace,
                    &mut remaining,
                    &mut converted,
                    &mut parts,
                    &mut files,
                ),
                other => parts.push(format!(
                    "[Unsupported MCP resource contents: {}]",
                    serde_json::to_string(other).unwrap_or_default()
                )),
            },
            ContentBlock::ResourceLink(link) => parts.push(format!(
                "[Resource link: {}] {}{}",
                link.name,
                link.uri,
                link.description
                    .as_ref()
                    .map(|d| format!("\n{d}"))
                    .unwrap_or_default()
            )),
            ContentBlock::Audio(audio) => attach_binary(
                &audio.data,
                &audio.mime_type,
                "MCP audio",
                workspace,
                &mut remaining,
                &mut converted,
                &mut parts,
                &mut files,
            ),
            other => parts.push(format!(
                "[Unsupported MCP content block: {}]",
                serde_json::to_string(other).unwrap_or_default()
            )),
        }
    }
    if let Some(value) = &result.structured_content {
        parts.push(format!("[Structured result]\n{value}"));
    }
    converted.output = parts.join("\n");
    converted.structured_metadata =
        Some(json!({"structuredContent":result.structured_content,"resource_files":files}));
    converted
}

#[allow(clippy::too_many_arguments)]
fn attach_binary(
    encoded: &str,
    mime: &str,
    label: &str,
    workspace: &Path,
    remaining: &mut usize,
    result: &mut ToolResult,
    parts: &mut Vec<String>,
    files: &mut Vec<serde_json::Value>,
) {
    let decoded = (|| -> eyre::Result<Vec<u8>> {
        eyre::ensure!(
            encoded.len() <= remaining.saturating_add(2) / 3 * 4,
            "binary attachment exceeds remaining size budget"
        );
        let bytes = base64::engine::general_purpose::STANDARD.decode(encoded)?;
        eyre::ensure!(
            bytes.len() <= *remaining,
            "binary attachment exceeds remaining size budget"
        );
        *remaining -= bytes.len();
        Ok(bytes)
    })();
    let outcome = decoded.and_then(|bytes| {
        if mime.starts_with("image/") {
            eyre::ensure!(
                result.model_media.len() < 16,
                "too many images in one tool result"
            );
            let path = octos_llm::vision::snapshot_image_bytes(&bytes)?;
            result.model_media.push(path);
            parts.push(format!("[Image attached: {label} ({mime})]"));
        } else {
            let capture = crate::tools::command_output::CommandOutput::new(workspace)?;
            capture.append(&bytes);
            capture.finish();
            let saved = capture.view(false);
            eyre::ensure!(
                saved.error.is_none(),
                "failed to save binary resource: {:?}",
                saved.error
            );
            files.push(json!({"uri":label,"mime_type":mime,"path":saved.path,"bytes":bytes.len()}));
            parts.push(format!(
                "[Binary resource: {label} ({mime}), {} bytes; saved to {}]",
                bytes.len(),
                saved.path.display()
            ));
        }
        Ok(())
    });
    if let Err(error) = outcome {
        parts.push(format!("[Attachment {label} not shown: {error}]"));
    }
}

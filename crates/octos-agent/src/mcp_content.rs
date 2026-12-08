//! Preserve MCP content through the native tool-result boundary.
use crate::tools::ToolResult;
use base64::Engine;
use rmcp::model::{CallToolResult, ContentBlock, ResourceContents};
use serde_json::json;
use std::path::Path;

pub(super) fn render(result: CallToolResult, workspace: &Path) -> ToolResult {
    let mut state = RenderState {
        workspace,
        remaining: octos_llm::vision::MAX_MEDIA_BYTES as usize,
        converted: ToolResult {
            success: !result.is_error.unwrap_or(false),
            ..Default::default()
        },
        parts: Vec::new(),
        files: Vec::new(),
    };
    for item in &result.content {
        match item {
            ContentBlock::Text(text) => state.parts.push(text.text.clone()),
            ContentBlock::Image(image) => {
                state.attach_binary(&image.data, &image.mime_type, "MCP image")
            }
            ContentBlock::Resource(resource) => match &resource.resource {
                ResourceContents::TextResourceContents { uri, text, .. } => {
                    state.parts.push(format!("[Resource: {uri}]\n{text}"))
                }
                ResourceContents::BlobResourceContents {
                    uri,
                    mime_type,
                    blob,
                    ..
                } => state.attach_binary(
                    blob,
                    mime_type.as_deref().unwrap_or("application/octet-stream"),
                    uri,
                ),
                other => state.parts.push(format!(
                    "[Unsupported MCP resource contents: {}]",
                    serde_json::to_string(other).unwrap_or_default()
                )),
            },
            ContentBlock::ResourceLink(link) => state.parts.push(format!(
                "[Resource link: {}] {}{}",
                link.name,
                link.uri,
                link.description
                    .as_ref()
                    .map(|d| format!("\n{d}"))
                    .unwrap_or_default()
            )),
            ContentBlock::Audio(audio) => {
                state.attach_binary(&audio.data, &audio.mime_type, "MCP audio")
            }
            other => state.parts.push(format!(
                "[Unsupported MCP content block: {}]",
                serde_json::to_string(other).unwrap_or_default()
            )),
        }
    }
    if let Some(value) = &result.structured_content {
        state.parts.push(format!("[Structured result]\n{value}"));
    }
    state.converted.output = state.parts.join("\n");
    state.converted.structured_metadata =
        Some(json!({"structuredContent":result.structured_content,"resource_files":state.files}));
    state.converted
}

struct RenderState<'a> {
    workspace: &'a Path,
    remaining: usize,
    converted: ToolResult,
    parts: Vec<String>,
    files: Vec<serde_json::Value>,
}

impl RenderState<'_> {
    fn attach_binary(&mut self, encoded: &str, mime: &str, label: &str) {
        let outcome = (|| -> eyre::Result<()> {
            eyre::ensure!(
                encoded.len() <= self.remaining.saturating_add(2) / 3 * 4,
                "binary attachment exceeds remaining size budget"
            );
            let bytes = base64::engine::general_purpose::STANDARD.decode(encoded)?;
            eyre::ensure!(
                bytes.len() <= self.remaining,
                "binary attachment exceeds remaining size budget"
            );
            self.remaining -= bytes.len();
            if mime.starts_with("image/") {
                eyre::ensure!(
                    self.converted.model_media.len() < 16,
                    "too many images in one tool result"
                );
                self.converted
                    .model_media
                    .push(octos_llm::vision::snapshot_image_bytes(&bytes)?);
                self.parts
                    .push(format!("[Image attached: {label} ({mime})]"));
            } else {
                let capture = crate::tools::command_output::CommandOutput::new(self.workspace)?;
                capture.append(&bytes);
                capture.finish();
                let saved = capture.view(false);
                eyre::ensure!(
                    saved.error.is_none(),
                    "failed to save binary resource: {:?}",
                    saved.error
                );
                self.files.push(
                    json!({"uri":label,"mime_type":mime,"path":saved.path,"bytes":bytes.len()}),
                );
                self.parts.push(format!(
                    "[Binary resource: {label} ({mime}), {} bytes; saved to {}]",
                    bytes.len(),
                    saved.path.display()
                ));
            }
            Ok(())
        })();
        if let Err(error) = outcome {
            self.parts
                .push(format!("[Attachment {label} not shown: {error}]"));
        }
    }
}

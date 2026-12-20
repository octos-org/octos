//! OASP `task.submit` wire encoding helpers (`instructions`, `tools`, and `delta` items).

use std::collections::HashMap;
use std::path::Path;

use octos_core::{Message, MessageRole};
use serde_json::{Value, json};

use super::prefix::restore_raw_call_id;
use crate::types::ToolSpec;

pub(super) fn extract_instructions(messages: &[Message]) -> Option<String> {
    let parts: Vec<&str> = messages
        .iter()
        .filter(|m| m.role == MessageRole::System && !m.content.is_empty())
        .map(|m| m.content.as_str())
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n\n"))
    }
}

pub(super) fn build_wire_tools(tools: &[ToolSpec]) -> Vec<Value> {
    tools
        .iter()
        .map(|t| {
            json!({
                "type": "function",
                "name": t.name,
                "description": t.description,
                "parameters": t.input_schema,
                "strict": false,
            })
        })
        .collect()
}

pub(super) fn build_oasp_input_items(
    all_messages: &[Message],
    start_index: usize,
    scope_root: Option<&Path>,
    raw_call_ids: &HashMap<String, String>,
) -> Vec<Value> {
    let mut input = Vec::new();
    let mut pending_media: Vec<Value> = Vec::new();
    let mut pending_notes: Vec<String> = Vec::new();

    for (index, msg) in all_messages.iter().enumerate().skip(start_index) {
        if msg.role == MessageRole::System {
            continue;
        }
        if msg.role == MessageRole::Assistant
            && msg.content.is_empty()
            && msg.tool_calls.as_ref().is_none_or(|tc| tc.is_empty())
        {
            continue;
        }
        if msg.role != MessageRole::Tool && !pending_media.is_empty() {
            input.push(media_turn_item(&mut pending_media, &mut pending_notes));
        }
        match msg.role {
            MessageRole::Tool => {
                // Restore raw upstream call_id when octos-agent/ContextManager rewrote it.
                let call_id = msg
                    .tool_call_id
                    .as_deref()
                    .map(|id| restore_raw_call_id(id, raw_call_ids))
                    .unwrap_or("unknown")
                    .to_string();
                let shown = crate::tool_media::for_tool_row(all_messages, index, false, true);
                let mut output = crate::tool_media::with_note(&msg.content, shown.note.as_deref());
                let mut rendered = Vec::new();
                for path in &shown.images {
                    match crate::vision::encode_image(path, scope_root) {
                        Ok((mime, data)) => {
                            pending_media.push(json!({
                                "type": "input_image",
                                "image_url": format!("data:{mime};base64,{data}"),
                            }));
                            rendered.push(path.clone());
                        }
                        Err(_) => {
                            output = crate::tool_media::with_note(
                                &output,
                                Some(&crate::tool_media::unreadable_note(path)),
                            );
                        }
                    }
                }
                if !rendered.is_empty() {
                    pending_notes.push(crate::tool_media::shown_note(&call_id, &rendered));
                }
                input.push(json!({
                    "type": "function_call_output",
                    "call_id": call_id,
                    "output": output,
                }));
            }
            MessageRole::User => {
                let mut parts = Vec::new();
                if !msg.content.is_empty() {
                    parts.push(json!({"type": "input_text", "text": msg.content}));
                }
                for path in &msg.media {
                    if crate::vision::is_image(path)
                        && let Ok((mime, data)) = crate::vision::encode_image(path, scope_root)
                    {
                        parts.push(json!({
                            "type": "input_image",
                            "image_url": format!("data:{mime};base64,{data}"),
                        }));
                    }
                }
                if parts.len() == 1 && parts[0]["type"] == "input_text" {
                    input.push(json!({"role": "user", "content": msg.content}));
                } else if !parts.is_empty() {
                    input.push(json!({"role": "user", "content": parts}));
                }
            }
            MessageRole::Assistant => {
                if let Some(reasoning) = msg.reasoning_content.as_deref().filter(|s| !s.is_empty())
                {
                    input.push(json!({
                        "type": "reasoning",
                        "content": [{"type": "reasoning_text", "text": reasoning}],
                    }));
                }
                if !msg.content.is_empty() {
                    input.push(json!({
                        "type": "message",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": msg.content}],
                    }));
                }
                if let Some(tcs) = msg.tool_calls.as_ref() {
                    for tc in tcs {
                        let args = serde_json::to_string(&tc.arguments)
                            .unwrap_or_else(|_| "{}".to_string());
                        input.push(json!({
                            "type": "function_call",
                            "call_id": restore_raw_call_id(&tc.id, raw_call_ids),
                            "name": tc.name,
                            "arguments": args,
                        }));
                    }
                }
            }
            MessageRole::System => {}
        }
    }
    if !pending_media.is_empty() {
        input.push(media_turn_item(&mut pending_media, &mut pending_notes));
    }
    input
}

fn media_turn_item(media: &mut Vec<Value>, notes: &mut Vec<String>) -> Value {
    let mut parts = std::mem::take(media);
    parts.push(json!({
        "type": "input_text",
        "text": std::mem::take(notes).join("\n"),
    }));
    json!({"role": "user", "content": parts})
}

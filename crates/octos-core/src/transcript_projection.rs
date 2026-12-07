//! User-transcript projection for media-view tool outputs (#3498).
//!
//! `view_image` / `view_video` tool payloads carry model-routing fields
//! (`shown_to_model`, `not_shown_because`, and the model-facing `note`)
//! that the next provider request needs but a user transcript must not
//! duplicate. One shared implementation serves every projection surface —
//! REST `session/messages_page` (standalone and gateway), OUP
//! `session/hydrate` (first page and cursor chunks), rollback records, and
//! the live/context previews — so the semantics cannot fork.

use crate::{Message, MessageRole};

/// The tool names whose JSON output carries the model-routing fields.
const MEDIA_VIEW_TOOLS: [&str; 2] = ["view_image", "view_video"];

/// Strip the model-internal media fields from a tool row's content for the
/// USER transcript; the model-visible history keeps them.
///
/// Identity is the REAL tool name (`None` or any other tool passes the
/// content through untouched) — never a payload-shape guess. Producers may
/// append hook/diagnostic suffixes after the JSON payload
/// (`\n\n[hook] …`, `[Image not shown: …]`): the leading JSON value is
/// parsed and projected, the suffix kept byte-identical. Content without
/// the marker key, or not JSON at all, passes through untouched.
pub fn strip_model_internal_media_fields(tool_name: Option<&str>, content: &str) -> String {
    if !tool_name.is_some_and(|name| MEDIA_VIEW_TOOLS.contains(&name)) {
        return content.to_string();
    }
    let mut stream = serde_json::Deserializer::from_str(content).into_iter::<serde_json::Value>();
    let Some(Ok(mut value)) = stream.next() else {
        return content.to_string();
    };
    let json_end = stream.byte_offset();
    let Some(object) = value.as_object_mut() else {
        return content.to_string();
    };
    if !object.contains_key("shown_to_model") {
        return content.to_string();
    }
    object.remove("shown_to_model");
    object.remove("not_shown_because");
    object.remove("note");
    let mut out = value.to_string();
    out.push_str(&content[json_end..]);
    out
}

/// Position/owner-aware tool identity resolution: pair each tool-role row
/// with the matching `tool_call` declared by an EARLIER assistant row, and
/// CONSUME the pair — a reused call id (adjacent or across turns, e.g.
/// DeepSeek's `call_0_120` repetition) binds each result to its own turn's
/// declaration, never a global last-write-wins map. Parallel results
/// resolve regardless of arrival order; a row whose call the window no
/// longer holds resolves to `None` and passes byte-identical. Returns one
/// entry per input row: the resolved tool name for tool rows, `None`
/// otherwise.
pub fn resolve_tool_names_positionally<'a>(
    history: impl IntoIterator<Item = &'a Message>,
) -> Vec<Option<&'a str>> {
    use std::collections::{HashMap, VecDeque};
    let mut pending: HashMap<&'a str, VecDeque<&'a str>> = HashMap::new();
    let mut out = Vec::new();
    for message in history {
        match message.role {
            MessageRole::Assistant => {
                if let Some(calls) = &message.tool_calls {
                    for call in calls {
                        pending
                            .entry(call.id.as_str())
                            .or_default()
                            .push_back(call.name.as_str());
                    }
                }
                out.push(None);
            }
            MessageRole::Tool => {
                let name = message
                    .tool_call_id
                    .as_deref()
                    .and_then(|id| pending.get_mut(id))
                    .and_then(|queue| queue.pop_front());
                out.push(name);
            }
            _ => out.push(None),
        }
    }
    out
}

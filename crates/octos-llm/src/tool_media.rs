//! Media a tool handed the model.
//!
//! A tool that wants the model to look at something (`view_image`,
//! `view_video`) returns paths as `ToolResult::model_media`; the agent loop
//! puts them on the tool row's `media`. Nothing else is added to the
//! transcript. Each provider then renders that media in its own correct
//! shape — Anthropic inside the `tool_result` block, Gemini as a multimodal
//! function response, the OpenAI-compatible and Responses protocols as a
//! user turn built at wire time after the batch's tool outputs.
//!
//! An image stays on the row that first showed it. Every later request renders
//! earlier rows byte for byte as before, so the provider's cached prefix keeps
//! matching: a repeat of the same bytes points at the earlier copy instead of
//! attaching it again, and a changed image is new bytes attached as new.
//! Pixels leave only in bulk — when the images kept since the last drop would
//! pass [`MAX_RETAINED_IMAGES`] or [`MAX_RETAINED_IMAGE_BYTES`], or when
//! compaction summarizes the rows — so a long task rebuilds its prefix once
//! per drop, not once per image read.
//!
//! This module is the one place that decides which rows render and what the
//! notes say, so the four builders agree.
use octos_core::{Message, MessageRole};

use crate::vision;
use std::collections::{HashMap, HashSet};

/// Most distinct images one request keeps. When a new tool batch would pass
/// it, every image before that batch is dropped together and the count starts
/// again from the batch: one cache rebuild instead of one per image group.
/// Pixels are sent unresized, and Anthropic refuses images over 2000 px a
/// side once a request carries more than 20, so a request stays at 20 unless
/// one batch alone returns more.
pub(crate) const MAX_RETAINED_IMAGES: usize = 20;

/// Most raw image bytes one request keeps across retained tool batches.
/// Base64 expands raw bytes by ~4/3 (12 MiB raw ≈ 16 MiB base64), staying
/// safely under provider HTTP request-body caps (Gemini 20 MiB, Anthropic
/// 32 MiB, DeepSeek/OpenAI gateways) with headroom for text and tool schemas.
/// Uses the same bulk-drop rule as [`MAX_RETAINED_IMAGES`].
pub(crate) const MAX_RETAINED_IMAGE_BYTES: u64 = 12 * 1024 * 1024;

/// Start of the rows whose images may still render: the first row of the
/// batch that last pushed the kept set past [`MAX_RETAINED_IMAGES`] or
/// [`MAX_RETAINED_IMAGE_BYTES`]. It moves only forward and only when a batch
/// crosses a cap, so between drops every earlier row renders the same bytes.
fn image_floor(messages: &[Message]) -> usize {
    fn close(
        start: usize,
        batch: &mut HashMap<String, u64>,
        floor: &mut usize,
        kept: &mut HashMap<String, u64>,
    ) {
        let mut new_count = 0usize;
        let mut new_bytes = 0u64;
        for (id, size) in batch.iter() {
            if !kept.contains_key(id) {
                new_count += 1;
                new_bytes = new_bytes.saturating_add(*size);
            }
        }
        let kept_bytes = kept.values().copied().fold(0u64, u64::saturating_add);
        if new_count > 0
            && (kept.len() + new_count > MAX_RETAINED_IMAGES
                || kept_bytes.saturating_add(new_bytes) > MAX_RETAINED_IMAGE_BYTES)
        {
            *floor = start;
            *kept = std::mem::take(batch);
        } else {
            for (id, size) in batch.drain() {
                kept.entry(id).or_insert(size);
            }
        }
    }
    let (mut floor, mut batch_start) = (0, 0);
    let (mut kept, mut batch) = (HashMap::new(), HashMap::new());
    for (i, message) in messages.iter().enumerate() {
        if message.role == MessageRole::Assistant
            && message.tool_calls.as_ref().is_some_and(|c| !c.is_empty())
        {
            close(batch_start, &mut batch, &mut floor, &mut kept);
            batch_start = i + 1;
        }
        if message.role == MessageRole::Tool {
            for (id, size) in image_entries(message) {
                batch
                    .entry(id)
                    .and_modify(|existing| *existing = (*existing).max(size))
                    .or_insert(size);
            }
        }
    }
    close(batch_start, &mut batch, &mut floor, &mut kept);
    floor
}

fn image_entries(message: &Message) -> impl Iterator<Item = (String, u64)> + '_ {
    message
        .media
        .iter()
        .filter(|p| vision::is_image(p))
        .map(|p| {
            let size = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
            (vision::image_identity(p), size)
        })
}

fn image_ids(message: &Message) -> impl Iterator<Item = String> + '_ {
    message
        .media
        .iter()
        .filter(|p| vision::is_image(p))
        .map(|p| vision::image_identity(p))
}

/// Whether this transcript has at least one tool-returned image from an
/// earlier batch that `retain_images = true` would currently inline.
pub(crate) fn has_retained_historical_images(messages: &[Message]) -> bool {
    let floor = image_floor(messages);
    messages.iter().enumerate().skip(floor).any(|(i, message)| {
        message.role == MessageRole::Tool
            && !is_current(messages, i)
            && message.media.iter().any(|p| vision::is_image(p))
    })
}

fn names(paths: &[String]) -> String {
    paths
        .iter()
        .map(|p| file_name(p))
        .collect::<Vec<_>>()
        .join(", ")
}

/// What a tool row shows the model on this request.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ToolMedia {
    /// Image paths to encode inline.
    pub images: Vec<String>,
    /// Video paths to encode inline, for the protocols that take video.
    pub videos: Vec<String>,
    /// Text appended to the tool output when something is NOT rendered:
    /// media from an earlier batch, or media this model cannot view.
    pub note: Option<String>,
}

impl ToolMedia {}

/// Index of the assistant row whose tool calls the transcript's trailing
/// tool rows answer. A later user or non-calling assistant closes the batch;
/// looking backwards for any historical call would resend its images on a
/// resumed turn even with current-batch-only media explicitly selected.
pub(crate) fn current_batch_start(messages: &[Message]) -> Option<usize> {
    let boundary = messages
        .iter()
        .rposition(|m| !matches!(m.role, MessageRole::Tool | MessageRole::System))?;
    let message = &messages[boundary];
    (message.role == MessageRole::Assistant
        && message.tool_calls.as_ref().is_some_and(|tc| !tc.is_empty()))
    .then_some(boundary)
}

/// Whether the tool row at `idx` belongs to the current batch.
pub fn is_current(messages: &[Message], idx: usize) -> bool {
    current_batch_start(messages).is_some_and(|start| idx > start)
}

fn file_name(path: &str) -> String {
    std::path::Path::new(path)
        .file_name()
        .map(|f| f.to_string_lossy().to_string())
        .unwrap_or_else(|| path.to_string())
}

/// The media of the tool row at `idx` to render on this request, given what
/// the model can take. `lacks_video` alone keeps the images.
pub(crate) fn for_tool_row(
    messages: &[Message],
    idx: usize,
    lacks_vision: bool,
    lacks_video: bool,
) -> ToolMedia {
    for_tool_row_with_image_history(messages, idx, lacks_vision, lacks_video, true)
}

/// Image history for providers that keep visual evidence across tool batches.
/// A row renders the same way on every request until a bulk drop (see the
/// module docs). The modality guards still apply; old videos stay omitted.
pub(crate) fn for_tool_row_with_image_history(
    messages: &[Message],
    idx: usize,
    lacks_vision: bool,
    lacks_video: bool,
    retain_images: bool,
) -> ToolMedia {
    let Some(msg) = messages.get(idx) else {
        return ToolMedia::default();
    };
    if msg.role != MessageRole::Tool {
        return ToolMedia::default();
    }
    let mut images: Vec<String> = msg
        .media
        .iter()
        .filter(|p| vision::is_image(p))
        .cloned()
        .collect();
    let videos: Vec<String> = msg
        .media
        .iter()
        .filter(|p| vision::is_video(p))
        .cloned()
        .collect();
    if images.is_empty() && videos.is_empty() {
        return ToolMedia::default();
    }
    let current = is_current(messages, idx);
    if !retain_images && !current {
        let all: Vec<String> = images.into_iter().chain(videos).collect();
        return ToolMedia {
            note: Some(format!(
                "[media this call returned was shown to you when it ran: {}]",
                names(&all)
            )),
            ..ToolMedia::default()
        };
    }
    let mut notes = Vec::new();
    if lacks_vision {
        if !images.is_empty() {
            notes.push(format!(
                "[image returned by this call cannot be shown to this model: {}. Say so; do not guess its contents. It can still be delivered as an attachment.]",
                names(&images)
            ));
            images.clear();
        }
    } else if retain_images {
        let floor = image_floor(messages);
        if idx < floor {
            notes.push(format!(
                "[image no longer attached; older images were dropped together to keep the request small: {}. Read it again only if you still need it.]",
                names(&images)
            ));
            images.clear();
        } else {
            // The first copy since the floor stays where it is. Attaching the
            // same bytes again, or moving them, would change the prefix.
            let mut seen: HashSet<String> = messages[floor..idx]
                .iter()
                .filter(|m| m.role == MessageRole::Tool)
                .flat_map(image_ids)
                .collect();
            images.retain(|p| {
                let first = seen.insert(vision::image_identity(p));
                if !first {
                    notes.push(format!(
                        "[same image already attached earlier in this request: {}]",
                        file_name(p)
                    ));
                }
                first
            });
        }
    }
    let mut shown_videos = Vec::new();
    if !videos.is_empty() {
        if lacks_vision || lacks_video {
            // Same words on every request, so the row never changes.
            notes.push(format!(
                "[video returned by this call cannot be viewed by this model: {}. Say so; do not guess its contents.]",
                names(&videos)
            ));
        } else if current {
            shown_videos = videos;
        } else {
            notes.push(format!(
                "[media this call returned was shown to you when it ran: {}]",
                names(&videos)
            ));
        }
    }
    ToolMedia {
        images,
        videos: shown_videos,
        note: (!notes.is_empty()).then(|| notes.join("\n")),
    }
}

/// The text that accompanies media rendered as a separate user turn (the
/// protocols with no media in tool outputs), naming the call it answers so
/// the model can tell a returned screenshot from a person's attachment.
pub(crate) fn shown_note(call_id: &str, paths: &[String]) -> String {
    format!(
        "[media returned by tool call {call_id}: {}]",
        paths
            .iter()
            .map(|p| file_name(p))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// The note for media that was to be shown but could not be read when the
/// request was built (deleted or replaced since the tool validated it).
pub(crate) fn unreadable_note(path: &str) -> String {
    format!(
        "[media returned by this call could not be read when this request was sent: {}; not shown]",
        file_name(path)
    )
}

/// Append `note` to tool output text, on its own line.
pub(crate) fn with_note(content: &str, note: Option<&str>) -> String {
    match note {
        Some(note) if content.is_empty() => note.to_string(),
        Some(note) => format!("{content}\n{note}"),
        None => content.to_string(),
    }
}

/// Rough token cost of inline media, for the context estimator: images cost
/// roughly (w × h) / 750 on the providers that publish a formula; a phone
/// screenshot lands near this. Video is billed per second; a short clip
/// is a few thousand tokens.
pub const IMAGE_TOKEN_ESTIMATE: u32 = 1_600;
pub(crate) const VIDEO_TOKEN_ESTIMATE: u32 = 8_000;

pub(crate) fn estimate_media_tokens(paths: &[String]) -> u32 {
    paths
        .iter()
        .map(|p| {
            if vision::is_image(p) {
                IMAGE_TOKEN_ESTIMATE
            } else if vision::is_video(p) {
                VIDEO_TOKEN_ESTIMATE
            } else {
                0
            }
        })
        .sum()
}

#[cfg(test)]
mod batch_boundary_tests {
    use super::*;

    fn push_image_batch(messages: &mut Vec<Message>, paths: &[&str]) {
        let mut assistant = Message::assistant("inspect");
        assistant.tool_calls = Some(vec![octos_core::ToolCall {
            id: format!("call_{}", messages.len()),
            name: "view_image".into(),
            arguments: serde_json::json!({}),
            metadata: None,
        }]);
        messages.push(assistant);
        let mut tool = Message::tool_with_thread(
            "ok",
            format!("call_{}", messages.len() - 1),
            octos_core::ThreadId("t1".into()),
        );
        tool.media = paths.iter().map(|p| (*p).to_string()).collect();
        messages.push(tool);
    }

    #[test]
    fn current_batch_only_does_not_resend_images_after_a_user_resume() {
        let mut messages = vec![];
        push_image_batch(&mut messages, &["source.png", "current.png"]);
        assert_eq!(
            for_tool_row_with_image_history(&messages, 1, false, true, false).images,
            ["source.png", "current.png"]
        );
        messages.push(Message::user("Continue from the recorded findings."));
        let shown = for_tool_row_with_image_history(&messages, 1, false, true, false);
        assert!(shown.images.is_empty());
        assert!(shown.note.is_some());
        // The default retained-image mode keeps images in place for prefix caching.
        assert_eq!(
            for_tool_row_with_image_history(&messages, 1, false, true, true).images,
            ["source.png", "current.png"]
        );
    }

    #[test]
    fn completed_assistant_closes_current_batch_but_system_note_does_not() {
        let mut messages = vec![];
        push_image_batch(&mut messages, &["source.png", "current.png"]);
        let mut note = Message::assistant("Runtime guidance.");
        note.role = MessageRole::System;
        messages.push(note);
        assert_eq!(
            for_tool_row_with_image_history(&messages, 1, false, true, false)
                .images
                .len(),
            2
        );
        messages.push(Message::assistant("Recorded the observations."));
        assert!(
            for_tool_row_with_image_history(&messages, 1, false, true, false)
                .images
                .is_empty()
        );
    }

    #[test]
    fn retained_images_bulk_drop_when_raw_bytes_exceed_cap() {
        let dir = tempfile::tempdir().expect("tempdir");
        let make_png = |name: &str, bytes: usize| -> String {
            let path = dir.path().join(name);
            let mut data = vec![0u8; bytes];
            data[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
            std::fs::write(&path, &data).expect("write png");
            path.to_string_lossy().into_owned()
        };
        let five_mib = 5 * 1024 * 1024;
        let a = make_png("a.png", five_mib);
        let b = make_png("b.png", five_mib);
        let c = make_png("c.png", five_mib);
        let d = make_png("d.png", five_mib);

        let mut messages = vec![];
        // Batch 1 (5 MiB) + Batch 2 (5 MiB) = 10 MiB <= 12 MiB: both stay retained.
        push_image_batch(&mut messages, &[&a]);
        let b1_tool = messages.len() - 1;
        assert!(!has_retained_historical_images(&messages));

        push_image_batch(&mut messages, &[&b]);
        let b2_tool = messages.len() - 1;
        assert_eq!(
            for_tool_row(&messages, b1_tool, false, true).images,
            [a.clone()]
        );
        assert_eq!(
            for_tool_row(&messages, b2_tool, false, true).images,
            [b.clone()]
        );
        assert!(has_retained_historical_images(&messages));

        // Re-reading an already-kept image must not double-count bytes or trigger a drop.
        push_image_batch(&mut messages, &[&a]);
        let b2_repeat = messages.len() - 1;
        assert_eq!(
            for_tool_row(&messages, b1_tool, false, true).images,
            [a.clone()]
        );
        assert_eq!(
            for_tool_row(&messages, b2_tool, false, true).images,
            [b.clone()]
        );
        assert!(
            for_tool_row(&messages, b2_repeat, false, true)
                .images
                .is_empty()
        );

        // Batch 3 adds 5 MiB (total 15 MiB > 12 MiB with only 3 distinct images):
        // earlier batches drop together while the new batch stays attached.
        push_image_batch(&mut messages, &[&c]);
        let b3_tool = messages.len() - 1;
        assert!(
            for_tool_row(&messages, b1_tool, false, true)
                .images
                .is_empty()
        );
        assert!(for_tool_row(&messages, b1_tool, false, true).note.is_some());
        assert!(
            for_tool_row(&messages, b2_tool, false, true)
                .images
                .is_empty()
        );
        assert_eq!(
            for_tool_row(&messages, b3_tool, false, true).images,
            [c.clone()]
        );
        assert!(!has_retained_historical_images(&messages));

        // Batch 4 adds another 5 MiB (c + d = 10 MiB <= 12 MiB): both stay retained.
        push_image_batch(&mut messages, &[&d]);
        let b4_tool = messages.len() - 1;
        assert_eq!(for_tool_row(&messages, b3_tool, false, true).images, [c]);
        assert_eq!(for_tool_row(&messages, b4_tool, false, true).images, [d]);
        assert!(has_retained_historical_images(&messages));
    }
}

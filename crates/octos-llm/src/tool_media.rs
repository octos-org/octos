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
//! pass [`MAX_RETAINED_IMAGES`], or when compaction summarizes the rows — so a
//! long task rebuilds its prefix once per drop, not once per image read.
//!
//! This module is the one place that decides which rows render and what the
//! notes say, so the four builders agree.
use octos_core::{Message, MessageRole};

use crate::vision;
use std::collections::HashSet;

/// Most distinct images one request keeps. When a new tool batch would pass
/// it, every image before that batch is dropped together and the count starts
/// again from the batch: one cache rebuild instead of one per image group.
/// Pixels are sent unresized, and Anthropic refuses images over 2000 px a
/// side once a request carries more than 20, so a request stays at 20 unless
/// one batch alone returns more.
pub const MAX_RETAINED_IMAGES: usize = 20;

/// Start of the rows whose images may still render: the first row of the
/// batch that last pushed the kept count past [`MAX_RETAINED_IMAGES`]. It
/// moves only forward and only when a batch crosses the cap, so between drops
/// every earlier row renders the same bytes.
fn image_floor(messages: &[Message]) -> usize {
    fn close(
        start: usize,
        batch: &mut HashSet<String>,
        floor: &mut usize,
        kept: &mut HashSet<String>,
    ) {
        let new = batch.iter().filter(|id| !kept.contains(*id)).count();
        if new > 0 && kept.len() + new > MAX_RETAINED_IMAGES {
            *floor = start;
            *kept = std::mem::take(batch);
        } else {
            kept.extend(batch.drain());
        }
    }
    let (mut floor, mut batch_start) = (0, 0);
    let (mut kept, mut batch) = (HashSet::new(), HashSet::new());
    for (i, message) in messages.iter().enumerate() {
        if message.role == MessageRole::Assistant
            && message.tool_calls.as_ref().is_some_and(|c| !c.is_empty())
        {
            close(batch_start, &mut batch, &mut floor, &mut kept);
            batch_start = i + 1;
        }
        if message.role == MessageRole::Tool {
            batch.extend(image_ids(message));
        }
    }
    close(batch_start, &mut batch, &mut floor, &mut kept);
    floor
}

fn image_ids(message: &Message) -> impl Iterator<Item = String> + '_ {
    message
        .media
        .iter()
        .filter(|p| vision::is_image(p))
        .map(|p| vision::image_identity(p))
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
pub struct ToolMedia {
    /// Image paths to encode inline.
    pub images: Vec<String>,
    /// Video paths to encode inline, for the protocols that take video.
    pub videos: Vec<String>,
    /// Text appended to the tool output when something is NOT rendered:
    /// media from an earlier batch, or media this model cannot view.
    pub note: Option<String>,
}

impl ToolMedia {
    pub fn is_empty(&self) -> bool {
        self.images.is_empty() && self.videos.is_empty()
    }
}

/// Index of the assistant row whose tool calls the transcript's trailing
/// tool rows answer: the last assistant row carrying tool calls. Tool rows
/// after it are the batch the model is about to see for the first time.
pub fn current_batch_start(messages: &[Message]) -> Option<usize> {
    messages.iter().rposition(|m| {
        m.role == MessageRole::Assistant && m.tool_calls.as_ref().is_some_and(|tc| !tc.is_empty())
    })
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
pub fn for_tool_row(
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
pub fn for_tool_row_with_image_history(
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
pub fn shown_note(call_id: &str, paths: &[String]) -> String {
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
pub fn unreadable_note(path: &str) -> String {
    format!(
        "[media returned by this call could not be read when this request was sent: {}; not shown]",
        file_name(path)
    )
}

/// Append `note` to tool output text, on its own line.
pub fn with_note(content: &str, note: Option<&str>) -> String {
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
pub const VIDEO_TOKEN_ESTIMATE: u32 = 8_000;

pub fn estimate_media_tokens(paths: &[String]) -> u32 {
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
mod working_set_tests {
    use super::*;
    use octos_core::ToolCall;

    fn batch(messages: &mut Vec<Message>, paths: &[&str]) {
        let id = format!("call-{}", messages.len());
        let mut assistant = Message::assistant("");
        assistant.tool_calls = Some(vec![ToolCall {
            id: id.clone(),
            name: "read_file".into(),
            arguments: serde_json::json!({}),
            metadata: None,
        }]);
        messages.push(assistant);
        let mut tool = Message::assistant("result");
        tool.role = MessageRole::Tool;
        tool.tool_call_id = Some(id);
        tool.media = paths.iter().map(|s| s.to_string()).collect();
        messages.push(tool);
    }
    fn images(messages: &[Message]) -> Vec<String> {
        render(messages)
            .into_iter()
            .flat_map(|r| r.images)
            .collect()
    }
    fn render(messages: &[Message]) -> Vec<ToolMedia> {
        (0..messages.len())
            .map(|i| for_tool_row(messages, i, false, true))
            .collect()
    }
    #[test]
    fn later_batches_never_change_how_earlier_rows_render() {
        let mut m = vec![];
        let mut before = render(&m);
        let steps: [&[&str]; 7] = [
            &["sha-a.png"],
            &[],
            &["sha-a.png"],
            &["sha-b.png"],
            &["sha-c.png", "sha-ref.png"],
            &[],
            &["sha-a.png", "sha-ref.png"],
        ];
        for paths in steps {
            batch(&mut m, paths);
            let now = render(&m);
            assert_eq!(now[..before.len()], before[..], "rewritten by {paths:?}");
            before = now;
        }
        // A re-read points at the first copy; a changed snapshot is new evidence.
        assert_eq!(
            images(&m),
            ["sha-a.png", "sha-b.png", "sha-c.png", "sha-ref.png"]
        );
        let reread = for_tool_row(&m, 5, false, true);
        assert!(reread.images.is_empty());
        assert!(reread.note.unwrap().contains("already attached earlier"));
    }
    #[test]
    fn passing_the_cap_drops_older_images_together_once() {
        let names: Vec<String> = (0..=MAX_RETAINED_IMAGES)
            .map(|i| format!("sha-{i}.png"))
            .collect();
        let mut m = vec![];
        for name in &names[..MAX_RETAINED_IMAGES] {
            batch(&mut m, &[name]);
        }
        assert_eq!(images(&m), names[..MAX_RETAINED_IMAGES].to_vec());
        batch(&mut m, &[&names[MAX_RETAINED_IMAGES]]);
        assert_eq!(images(&m), names[MAX_RETAINED_IMAGES..].to_vec());
        assert!(
            for_tool_row(&m, 1, false, true)
                .note
                .unwrap()
                .contains("dropped together")
        );
        // After the drop, a re-read attaches fresh pixels and nothing earlier moves.
        let settled = render(&m);
        batch(&mut m, &[&names[0]]);
        assert_eq!(render(&m)[..settled.len()], settled[..]);
        assert_eq!(
            images(&m),
            [names[MAX_RETAINED_IMAGES].clone(), names[0].clone()]
        );
    }
    #[test]
    fn identical_snapshots_in_different_private_directories_are_one_image() {
        let a = vision::snapshot_image_bytes(b"\x89PNG\r\n\x1a\n").unwrap();
        let b = vision::snapshot_image_bytes(b"\x89PNG\r\n\x1a\n").unwrap();
        assert_ne!(a, b);
        let mut m = vec![];
        batch(&mut m, &[a.to_str().unwrap()]);
        batch(&mut m, &[b.to_str().unwrap()]);
        assert_eq!(images(&m), vec![a.to_string_lossy().into_owned()]);
    }
    #[test]
    fn modality_guards_and_explicit_opt_out_still_apply() {
        let mut m = vec![];
        batch(&mut m, &["a.png", "v.mp4"]);
        let current = for_tool_row(&m, 1, false, true);
        batch(&mut m, &[]);
        assert_eq!(
            for_tool_row(&m, 1, false, true),
            current,
            "no-video row moved"
        );
        assert!(for_tool_row(&m, 1, true, true).images.is_empty());
        assert!(for_tool_row(&m, 1, false, false).videos.is_empty());
        assert!(
            for_tool_row_with_image_history(&m, 1, false, true, false)
                .images
                .is_empty()
        );
        let defaults: crate::openai::ModelHints = serde_json::from_str("{}").unwrap();
        assert!(defaults.retain_tool_images);
        let opt_out: crate::openai::ModelHints =
            serde_json::from_str(r#"{"retain_tool_images":false}"#).unwrap();
        assert!(!opt_out.retain_tool_images);
    }
}

//! Ordered system-prompt segments.
//!
//! The system prompt is a sequence of segments rendered by concatenation.
//! Two kinds exist:
//!
//! - **Anonymous** segments carry the legacy append stream: every
//!   [`PromptSegments::append`] writes `"\n\n" + text` into the current
//!   anonymous tail, so a prompt built purely from `append` calls renders
//!   byte-identically to the old single-`String` implementation.
//! - **Named** segments are replace-in-place slots (e.g. `"memory"`).
//!   They keep their insertion position when their content is refreshed,
//!   which is what lets a long-lived session see an updated memory block
//!   without disturbing the bootstrap-before / skills-after ordering.
//!
//! An `append` issued after a named segment starts a fresh anonymous tail
//! rather than mutating the named slot, so later appends never get wiped
//! by a segment refresh.

/// Provider for a named prompt segment that can refresh between turns
/// (e.g. the memory block re-read when `MEMORY.md` changes on disk).
///
/// [`crate::Agent::refresh_prompt_segments`] runs every registered
/// provider at conversation-turn start.
#[async_trait::async_trait]
pub trait PromptSegmentProvider: Send + Sync {
    /// Name of the segment this provider maintains (e.g. `"memory"`).
    fn segment_name(&self) -> &str;

    /// Return `Some(content)` when the segment changed since the last call
    /// (including the first call); `None` when unchanged. Implementations
    /// must keep the unchanged path cheap — typically a single `stat`.
    async fn refresh(&self) -> Option<String>;

    /// [`Self::refresh`] with the upcoming turn's user text, for providers
    /// that select content by relevance. Default ignores the query.
    async fn refresh_for(&self, query: Option<&str>) -> Option<String> {
        let _ = query;
        self.refresh().await
    }

    /// Optional stable text kept in the System prompt when this provider
    /// splits per-turn volatile payload out of System to preserve the
    /// prompt-cache prefix (#2389). Default `None` keeps the rendered
    /// segment verbatim in System.
    fn stable_system_replacement(&self) -> Option<String> {
        None
    }

    /// Optional non-System tail message carrying the volatile half of
    /// `rendered` when [`Self::stable_system_replacement`] returns `Some`.
    /// Default `None` emits no tail message.
    fn volatile_tail_message(&self, _rendered: &str) -> Option<octos_core::Message> {
        None
    }
}

/// One prompt segment: optional name + raw content.
///
/// Anonymous segments store their bytes exactly as rendered (including any
/// leading `"\n\n"` from `append`). Named segments store bare content; the
/// renderer adds the `"\n\n"` separator so replacements can't corrupt
/// spacing.
#[derive(Debug, Clone)]
struct PromptSegment {
    name: Option<String>,
    content: String,
}

/// Ordered segment list backing the agent system prompt.
///
/// Public for visibility reasons only (the `Agent.system_prompt` field
/// names it); construct and mutate exclusively through `Agent` methods.
#[derive(Debug, Clone)]
pub(crate) struct PromptSegments {
    segments: Vec<PromptSegment>,
}

impl PromptSegments {
    /// A prompt consisting of a single anonymous base segment.
    pub(super) fn from_base(base: String) -> Self {
        Self {
            segments: vec![PromptSegment {
                name: None,
                content: base,
            }],
        }
    }

    /// Replace the WHOLE prompt with a single anonymous base segment.
    ///
    /// This is the semantic of the legacy `set_system_prompt` /
    /// `with_system_prompt` full-replace: named segments are dropped and
    /// must be re-set by the caller afterwards if still wanted.
    pub(super) fn replace_all(&mut self, prompt: String) {
        self.segments = vec![PromptSegment {
            name: None,
            content: prompt,
        }];
    }

    /// Append to the current anonymous tail (legacy `append_system_prompt`
    /// semantics: `"\n\n"` separator + text). Starts a new anonymous
    /// segment when the tail is named, so named slots stay replaceable.
    pub(super) fn append(&mut self, extra: &str) {
        match self.segments.last_mut() {
            Some(seg) if seg.name.is_none() => {
                seg.content.push_str("\n\n");
                seg.content.push_str(extra);
            }
            _ => self.segments.push(PromptSegment {
                name: None,
                content: format!("\n\n{extra}"),
            }),
        }
    }

    /// Insert (first call) or replace in place (subsequent calls) the named
    /// segment. Content is stored bare; the renderer emits a `"\n\n"`
    /// separator before non-first, non-empty segments. Setting empty
    /// content effectively hides the segment while keeping its position.
    pub(super) fn set_named(&mut self, name: &str, content: String) {
        if let Some(seg) = self
            .segments
            .iter_mut()
            .find(|seg| seg.name.as_deref() == Some(name))
        {
            seg.content = content;
        } else {
            self.segments.push(PromptSegment {
                name: Some(name.to_string()),
                content,
            });
        }
    }

    /// Render the full prompt.
    pub(super) fn render(&self) -> String {
        self.render_with_named_replacements(&[])
    }

    /// Render a snapshot while replacing one named segment without mutating
    /// the live Agent. OUP uses this to keep stable memory policy in System
    /// while projecting the refreshed memory payload as tail context.
    pub(super) fn render_replacing_named(&self, name: &str, replacement: &str) -> String {
        self.render_with_named_replacements(&[(name, replacement)])
    }

    pub(super) fn named_content(&self, name: &str) -> Option<String> {
        self.segments
            .iter()
            .find(|segment| segment.name.as_deref() == Some(name))
            .map(|segment| segment.content.clone())
    }

    fn render_with_named_replacements(&self, replacements: &[(&str, &str)]) -> String {
        let mut out = String::new();
        for seg in &self.segments {
            let content = seg
                .name
                .as_deref()
                .and_then(|seg_name| {
                    replacements
                        .iter()
                        .find(|(name, _)| *name == seg_name)
                        .map(|(_, content)| *content)
                })
                .unwrap_or(&seg.content);
            if content.is_empty() {
                continue;
            }
            match seg.name {
                // Anonymous content carries its own separators verbatim.
                None => out.push_str(content),
                // Named content gets a separator unless it opens the prompt.
                Some(_) => {
                    if !out.is_empty() {
                        out.push_str("\n\n");
                    }
                    out.push_str(content);
                }
            }
        }
        out
    }
}

const MEMORY_SNAPSHOT_EVENT_PREFIX: &str =
    "<context_event kind=\"memory_update\" label=\"memory-snapshot\">";

fn should_append_volatile_tail(
    history: &[octos_core::Message],
    candidate: &octos_core::Message,
) -> bool {
    if candidate.role != octos_core::MessageRole::User
        || !candidate.content.starts_with(MEMORY_SNAPSHOT_EVENT_PREFIX)
    {
        return true;
    }
    !history
        .iter()
        .rev()
        .find(|m| {
            m.role == octos_core::MessageRole::User
                && m.content.starts_with(MEMORY_SNAPSHOT_EVENT_PREFIX)
        })
        .is_some_and(|prev| prev.content == candidate.content)
}

impl super::Agent {
    /// Compose the turn's System prompt and any volatile tail messages for
    /// providers that keep stable instructions in System while projecting
    /// per-turn volatile data (e.g. re-ranked memory) at the tail, keeping
    /// the prompt-cache prefix intact across turns (#2389).
    pub(super) fn compose_turn_system_prompt(
        &self,
        history: &[octos_core::Message],
    ) -> (String, Vec<octos_core::Message>) {
        let composed = super::execution::compose_system_prompt(self);
        let providers = self
            .segment_providers
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if providers.is_empty() {
            return (composed, Vec::new());
        }
        let segments = self.system_prompt.read().unwrap_or_else(|e| {
            tracing::warn!("system prompt lock was poisoned, recovering");
            e.into_inner()
        });
        let mut owned_replacements: Vec<(&str, String)> = Vec::new();
        let mut volatile_tail: Vec<octos_core::Message> = Vec::new();
        for provider in &providers {
            let Some(stable) = provider.stable_system_replacement() else {
                continue;
            };
            let name = provider.segment_name();
            if let Some(rendered) = segments.named_content(name) {
                if let Some(tail_msg) = provider.volatile_tail_message(&rendered) {
                    if should_append_volatile_tail(history, &tail_msg) {
                        volatile_tail.push(tail_msg);
                    }
                }
            }
            owned_replacements.push((name, stable));
        }
        if owned_replacements.is_empty() {
            return (composed, volatile_tail);
        }
        let full_snapshot = segments.render();
        let Some(suffix) = composed.strip_prefix(&full_snapshot) else {
            return (composed, Vec::new());
        };
        let replacement_refs: Vec<(&str, &str)> = owned_replacements
            .iter()
            .map(|(name, stable)| (*name, stable.as_str()))
            .collect();
        let stable_snapshot = segments.render_with_named_replacements(&replacement_refs);
        let mut system = String::with_capacity(stable_snapshot.len() + suffix.len());
        system.push_str(&stable_snapshot);
        system.push_str(suffix);
        (system, volatile_tail)
    }
}

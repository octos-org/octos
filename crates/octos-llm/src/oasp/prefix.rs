//! Structural prefix keys for OASP multi-turn `ctx_id` continuation.

use octos_core::{Message, ToolCall};
use std::collections::{HashMap, VecDeque, hash_map::DefaultHasher};
use std::hash::{Hash, Hasher};
use std::sync::Arc;

const MAX_RAW_CALL_ID_ENTRIES: usize = 2048;

pub(super) type RawCallIds = Arc<HashMap<String, String>>;

/// Bounded map from `octos-agent` / `ContextManager` rewritten tool-call IDs
/// (e.g. `call_Ol27h2Zu1`) back to the raw upstream ID emitted by the OASP
/// server (e.g. Mistral's 9-char `Ol27h2Zu1`).
#[derive(Default)]
pub(super) struct RawCallIdMap {
    map: HashMap<String, String>,
    order: VecDeque<String>,
}

impl RawCallIdMap {
    pub(super) fn record(&mut self, tool_calls: &[ToolCall]) {
        for tc in tool_calls {
            if tc.id.is_empty() {
                continue;
            }
            for rewritten in [sanitize_call_id(&tc.id), canonical_call_id(&tc.id)] {
                if rewritten != tc.id {
                    if !self.map.contains_key(&rewritten) {
                        if self.order.len() >= MAX_RAW_CALL_ID_ENTRIES
                            && let Some(oldest) = self.order.pop_front()
                        {
                            self.map.remove(&oldest);
                        }
                        self.order.push_back(rewritten.clone());
                    }
                    self.map.insert(rewritten, tc.id.clone());
                }
            }
        }
    }

    pub(super) fn snapshot(&self) -> RawCallIds {
        Arc::new(self.map.clone())
    }
}

pub(super) fn extend_anchor_raw_call_ids(base: &RawCallIds, tool_calls: &[ToolCall]) -> RawCallIds {
    let mut additions: Vec<(String, String)> = Vec::new();
    for tc in tool_calls {
        if tc.id.is_empty() {
            continue;
        }
        for rewritten in [sanitize_call_id(&tc.id), canonical_call_id(&tc.id)] {
            if rewritten != tc.id && base.get(&rewritten).map(String::as_str) != Some(&tc.id) {
                additions.push((rewritten, tc.id.clone()));
            }
        }
    }
    if additions.is_empty() {
        return Arc::clone(base);
    }
    let mut next = (**base).clone();
    for (rewritten, raw) in additions {
        if next.len() >= MAX_RAW_CALL_ID_ENTRIES && !next.contains_key(&rewritten) {
            break;
        }
        next.insert(rewritten, raw);
    }
    Arc::new(next)
}

pub(super) fn restore_raw_call_id<'a>(
    id: &'a str,
    raw_call_ids: &'a HashMap<String, String>,
) -> &'a str {
    raw_call_ids.get(id).map(String::as_str).unwrap_or(id)
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct MessageKey {
    role: String,
    content: String,
    reasoning: Option<String>,
    tool_call_id: Option<String>,
    tool_calls: Vec<(String, String)>,
    media: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PrefixNode {
    Root {
        model: String,
        instructions: Option<String>,
        tools_json: String,
    },
    Step {
        prev: Arc<PrefixNode>,
        message: MessageKey,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PrefixKey {
    tag: u64,
    node: Arc<PrefixNode>,
}

impl Hash for PrefixKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.tag.hash(state);
    }
}

impl PrefixKey {
    pub(super) fn root(model: &str, instructions: Option<&str>, tools_json: &str) -> Self {
        let mut hasher = DefaultHasher::new();
        "oasp-v1".hash(&mut hasher);
        model.hash(&mut hasher);
        instructions.hash(&mut hasher);
        tools_json.hash(&mut hasher);
        Self {
            tag: hasher.finish(),
            node: Arc::new(PrefixNode::Root {
                model: model.to_string(),
                instructions: instructions.map(str::to_string),
                tools_json: tools_json.to_string(),
            }),
        }
    }

    pub(super) fn extend(&self, msg: &Message) -> Self {
        // Align with octos-agent streaming normalization (strip_think_tags trims
        // leading/trailing whitespace and removes inline <think> blocks before the
        // assistant message is pushed back into `messages`).
        let (normalized_content, extracted_think) = crate::types::strip_think_tags(&msg.content);
        let reasoning = msg
            .reasoning_content
            .as_deref()
            .filter(|s| !s.is_empty())
            .or(extracted_think.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let message = MessageKey {
            role: msg.role.as_str().to_string(),
            content: normalized_content,
            reasoning,
            tool_call_id: msg.tool_call_id.as_deref().map(canonical_call_id),
            tool_calls: msg
                .tool_calls
                .as_ref()
                .map(|tcs| {
                    tcs.iter()
                        .map(|tc| (canonical_call_id(&tc.id), tc.name.clone()))
                        .collect()
                })
                .unwrap_or_default(),
            media: msg.media.clone(),
        };
        let mut hasher = DefaultHasher::new();
        self.tag.hash(&mut hasher);
        message.hash(&mut hasher);
        Self {
            tag: hasher.finish(),
            node: Arc::new(PrefixNode::Step {
                prev: Arc::clone(&self.node),
                message,
            }),
        }
    }

    pub(super) fn chain_assistant(
        &self,
        text: &str,
        reasoning: Option<&str>,
        tool_calls: &[ToolCall],
    ) -> Self {
        let mut msg = Message::assistant(text);
        msg.reasoning_content = reasoning.filter(|r| !r.is_empty()).map(str::to_string);
        if !tool_calls.is_empty() {
            msg.tool_calls = Some(tool_calls.to_vec());
        }
        self.extend(&msg)
    }
}

/// Character-level sanitization matching `octos-agent`'s `sanitize_tool_call_id`.
pub(super) fn sanitize_call_id(id: &str) -> String {
    id.chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '_' | '-' => c,
            _ => '_',
        })
        .collect()
}

/// Canonical tool-call ID matching `octos-agent`'s `normalize_tool_call_id`
/// (`message_repair.rs`) and `ContextManager` record-time normalization so
/// prefix keys stay identical whether a caller passes raw upstream IDs
/// (e.g. Mistral 9-char `Ol27h2Zu1`, Anthropic `toolu_...`) or `call_`-rewritten
/// IDs (`call_Ol27h2Zu1`).
pub(super) fn canonical_call_id(id: &str) -> String {
    if id.is_empty() {
        return String::new();
    }
    let sanitized = sanitize_call_id(id);
    if sanitized.starts_with("call_") || sanitized.starts_with("fc_") {
        sanitized
    } else {
        let stripped = sanitized
            .strip_prefix("toolu_")
            .or_else(|| sanitized.strip_prefix("chatcmpl-"))
            .unwrap_or(&sanitized);
        format!("call_{stripped}")
    }
}

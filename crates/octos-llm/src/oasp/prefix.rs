//! Structural prefix keys for OASP multi-turn `ctx_id` continuation.

use octos_core::{Message, ToolCall};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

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
            tool_call_id: msg.tool_call_id.as_deref().map(normalize_call_id),
            tool_calls: msg
                .tool_calls
                .as_ref()
                .map(|tcs| {
                    tcs.iter()
                        .map(|tc| (normalize_call_id(&tc.id), tc.name.clone()))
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

fn normalize_call_id(id: &str) -> String {
    id.chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '_' | '-' => c,
            _ => '_',
        })
        .collect()
}

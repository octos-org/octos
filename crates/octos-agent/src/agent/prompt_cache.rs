//! Redacted prompt-prefix hashing and `PromptCacheContext` construction.
//!
//! Prompt caches reuse the provider-normalized model-input prefix, not the
//! literal HTTP JSON body and not semantically-similar text. Only hashes,
//! roles, counts, and approximate token sizes leave this module.

use octos_core::{Message, MessageRole, ToolCall};
use octos_llm::{
    PromptCacheContext, SemanticCheckpointHint, ToolSpec, ToolSpecCacheSegment,
    cached_tool_spec_artifacts,
};
use serde::ser::{SerializeMap, SerializeSeq};
use serde::{Serialize, Serializer};
use serde_json::Value;
use sha2::{Digest, Sha256};

const PROMPT_FINGERPRINT_SCHEMA: &str = "octos.prompt-cache-fingerprint.v1";

#[derive(Default)]
struct HashingCounter {
    hasher: Sha256,
    bytes: usize,
}

impl std::io::Write for HashingCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.hasher.update(buf);
        self.bytes += buf.len();
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Stream any `serde_json::Value` with object keys sorted deeply, without
/// cloning the tree. Pins the digest to content regardless of `preserve_order`,
/// and preserves exact compact JSON byte length for token estimation.
struct CanonicalValue<'a>(&'a Value);

impl Serialize for CanonicalValue<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            Value::Object(map) => {
                let mut entries: Vec<(&str, &Value)> =
                    map.iter().map(|(k, v)| (k.as_str(), v)).collect();
                entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
                let mut obj = serializer.serialize_map(Some(entries.len()))?;
                for (k, v) in entries {
                    obj.serialize_entry(k, &CanonicalValue(v))?;
                }
                obj.end()
            }
            Value::Array(items) => {
                let mut seq = serializer.serialize_seq(Some(items.len()))?;
                for item in items {
                    seq.serialize_element(&CanonicalValue(item))?;
                }
                seq.end()
            }
            other => other.serialize(serializer),
        }
    }
}

#[derive(Serialize)]
struct CanonicalToolSpec<'a> {
    description: &'a str,
    input_schema: CanonicalValue<'a>,
    name: &'a str,
}

#[derive(Serialize)]
struct CanonicalToolCall<'a> {
    arguments: CanonicalValue<'a>,
    id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    metadata: Option<CanonicalValue<'a>>,
    name: &'a str,
}

#[derive(Serialize)]
struct CanonicalMessage<'a> {
    content: &'a str,
    media: &'a [String],
    reasoning_content: Option<&'a str>,
    role: &'a str,
    tool_call_id: Option<&'a str>,
    tool_calls: Option<Vec<CanonicalToolCall<'a>>>,
}

#[derive(Serialize)]
struct SegmentRef<'a> {
    hash: &'a str,
    kind: &'a str,
}

fn hash_canonical<T: Serialize>(value: &T) -> Option<(String, usize)> {
    let mut counter = HashingCounter::default();
    serde_json::to_writer(&mut counter, value).ok()?;
    Some((
        format!("sha256:{:x}", counter.hasher.finalize()),
        counter.bytes,
    ))
}

fn hash_canonical_lossy<T: Serialize>(value: &T) -> (String, usize) {
    hash_canonical(value).unwrap_or_else(|| (format!("sha256:{:x}", Sha256::digest([])), 0))
}

/// Hash a small JSON object whose `(key, value)` pairs are already sorted.
fn hash_pairs(pairs: &[(&str, &str)]) -> String {
    debug_assert!(pairs.windows(2).all(|w| w[0].0 < w[1].0));
    let mut counter = HashingCounter::default();
    let mut ser = serde_json::Serializer::new(&mut counter);
    if let Ok(mut map) = ser.serialize_map(Some(pairs.len())) {
        for (k, v) in pairs {
            let _ = map.serialize_entry(k, v);
        }
        let _ = SerializeMap::end(map);
    }
    format!("sha256:{:x}", counter.hasher.finalize())
}

fn segment_from_hash(kind: String, (hash, bytes): (String, usize)) -> ToolSpecCacheSegment {
    ToolSpecCacheSegment {
        kind,
        hash,
        estimated_tokens: bytes.div_ceil(4).max(1),
    }
}

fn fingerprint_message(message: &Message) -> ToolSpecCacheSegment {
    let tool_calls = message.tool_calls.as_ref().map(|calls| {
        calls
            .iter()
            .map(|call: &ToolCall| CanonicalToolCall {
                arguments: CanonicalValue(&call.arguments),
                id: &call.id,
                metadata: call.metadata.as_ref().map(CanonicalValue),
                name: &call.name,
            })
            .collect()
    });
    let hashed = hash_canonical_lossy(&CanonicalMessage {
        content: &message.content,
        media: &message.media,
        reasoning_content: message.reasoning_content.as_deref(),
        role: message.role.as_str(),
        tool_call_id: message.tool_call_id.as_deref(),
        tool_calls,
    });
    segment_from_hash(format!("message:{}", message.role.as_str()), hashed)
}

fn fingerprint_tool(tool: &ToolSpec) -> Option<ToolSpecCacheSegment> {
    let hashed = hash_canonical(&CanonicalToolSpec {
        description: &tool.description,
        input_schema: CanonicalValue(&tool.input_schema),
        name: &tool.name,
    })?;
    Some(segment_from_hash(format!("tool:{}", tool.name), hashed))
}

/// Precompute tool segments once per immutable registry snapshot; any
/// serialization error declines the cache so the fallback path handles it.
pub(crate) fn cacheable_tool_segments(tools: &[ToolSpec]) -> Option<Vec<ToolSpecCacheSegment>> {
    tools.iter().map(fingerprint_tool).collect()
}

fn hash_segments<'a>(segments: impl Iterator<Item = &'a ToolSpecCacheSegment>) -> String {
    let mut counter = HashingCounter::default();
    let mut ser = serde_json::Serializer::new(&mut counter);
    if let Ok(mut seq) = ser.serialize_seq(None) {
        for s in segments {
            let _ = seq.serialize_element(&SegmentRef {
                hash: &s.hash,
                kind: &s.kind,
            });
        }
        let _ = SerializeSeq::end(seq);
    }
    format!("sha256:{:x}", counter.hasher.finalize())
}

/// Cache identity is derived from SESSION identity only. `AdaptiveRouter`
/// re-runs slot selection on every call, so hashing `provider_name()` /
/// `model_id()` here made `prompt_cache_key` and the fallback epoch flap with a
/// circuit breaker and routed the request away from the server holding the
/// prefix (ADR, OpenAI-compatible adapters).
pub(super) fn build_prompt_cache_context(
    messages: &[Message],
    tools: &[ToolSpec],
    session_key: Option<&str>,
    authoritative_epoch_id: Option<&str>,
    emit_semantic_boundaries: bool,
) -> PromptCacheContext {
    // Only the LEADING run of System rows is stable prefix; a System row after
    // any non-System row is volatile tail data (hook note, checkpoint).
    let leading_system_rows = messages
        .iter()
        .take_while(|message| message.role == MessageRole::System)
        .count();
    let system_segments: Vec<ToolSpecCacheSegment> = messages[..leading_system_rows]
        .iter()
        .map(fingerprint_message)
        .collect();
    // Preserve registry order; reuse cached registry segments by reference.
    let cached_tools = cached_tool_spec_artifacts(tools);
    let uncached_tools;
    let tool_segments: &[ToolSpecCacheSegment] = match cached_tools.as_ref() {
        Some(artifacts) => artifacts.segments.as_slice(),
        None => {
            uncached_tools = tools
                .iter()
                .map(|tool| {
                    fingerprint_tool(tool).unwrap_or_else(|| {
                        segment_from_hash(
                            format!("tool:{}", tool.name),
                            (format!("sha256:{:x}", Sha256::digest([])), 0),
                        )
                    })
                })
                .collect::<Vec<_>>();
            &uncached_tools
        }
    };
    let stable_prefix_hash = hash_segments(system_segments.iter().chain(tool_segments.iter()));

    // Never put a raw session/channel/user id on the provider wire. Bounded
    // below OpenAI's documented 64-character `prompt_cache_key` limit.
    let session = session_key.unwrap_or("anonymous");
    let affinity_hash = hash_pairs(&[("schema", PROMPT_FINGERPRINT_SCHEMA), ("session", session)]);
    let affinity_hex = affinity_hash.trim_start_matches("sha256:");
    let affinity_key = format!("octos-{}", &affinity_hex[..58.min(affinity_hex.len())]);
    let epoch_id = authoritative_epoch_id
        .map(str::to_owned)
        .unwrap_or_else(|| {
            hash_pairs(&[
                ("schema", "octos.prompt-cache-epoch.v1"),
                ("session", session),
                ("stable_prefix_hash", &stable_prefix_hash),
            ])
        });

    let semantic_boundaries = if emit_semantic_boundaries {
        let conversation = &messages[leading_system_rows..];
        let conversation_segments: Vec<ToolSpecCacheSegment> =
            conversation.iter().map(fingerprint_message).collect();
        let stable_tokens: usize = system_segments
            .iter()
            .chain(tool_segments.iter())
            .map(|segment| segment.estimated_tokens)
            .sum();
        let total_tokens = stable_tokens
            + conversation_segments
                .iter()
                .map(|segment| segment.estimated_tokens)
                .sum::<usize>();
        let mut prefix_tokens = stable_tokens;
        let mut rolling_hash = stable_prefix_hash.clone();
        conversation_segments
            .iter()
            .zip(semantic_boundary_kinds(conversation))
            .enumerate()
            .filter_map(|(index, (segment, boundary_kind))| {
                prefix_tokens = prefix_tokens.saturating_add(segment.estimated_tokens);
                rolling_hash = hash_pairs(&[
                    ("kind", &segment.kind),
                    ("previous", &rolling_hash),
                    ("segment", &segment.hash),
                ]);
                let boundary_kind = boundary_kind?;
                let hex = rolling_hash.trim_start_matches("sha256:");
                Some(SemanticCheckpointHint {
                    boundary_id: format!("{boundary_kind}-{index}-{}", &hex[..16.min(hex.len())]),
                    boundary_kind: boundary_kind.to_owned(),
                    prefix_hash: rolling_hash.clone(),
                    prefix_token_estimate: prefix_tokens,
                    estimated_recompute_tokens: total_tokens.saturating_sub(prefix_tokens),
                    checkpoint_priority: match boundary_kind {
                        "tool_interaction" => 220,
                        "user_turn" | "context_event" => 200,
                        "assistant_final" => 160,
                        _ => 128,
                    },
                })
            })
            .collect()
    } else {
        Vec::new()
    };

    PromptCacheContext {
        affinity_key,
        epoch_id,
        stable_prefix_hash,
        semantic_boundaries,
    }
}

/// Mark only boundaries at which every preceding semantic interaction is
/// complete (parallel assistant tool-call batches emit a boundary only once
/// all expected results are present).
fn semantic_boundary_kinds(conversation: &[Message]) -> Vec<Option<&'static str>> {
    conversation
        .iter()
        .enumerate()
        .map(|(index, message)| match message.role {
            MessageRole::User => {
                if message.content.trim_start().starts_with("<context_event") {
                    Some("context_event")
                } else {
                    Some("user_turn")
                }
            }
            MessageRole::Assistant => message
                .tool_calls
                .as_deref()
                .is_none_or(<[_]>::is_empty)
                .then_some("assistant_final"),
            MessageRole::Tool => {
                let Some(call_index) = (0..index).rev().find(|candidate| {
                    conversation[*candidate]
                        .tool_calls
                        .as_ref()
                        .is_some_and(|calls| !calls.is_empty())
                        && conversation[*candidate + 1..index]
                            .iter()
                            .all(|row| row.role == MessageRole::Tool)
                }) else {
                    return Some("orphan_tool_output");
                };
                let calls = conversation[call_index]
                    .tool_calls
                    .as_deref()
                    .unwrap_or_default();
                calls
                    .iter()
                    .all(|call| {
                        conversation[call_index + 1..=index]
                            .iter()
                            .any(|row| row.tool_call_id.as_deref() == Some(call.id.as_str()))
                    })
                    .then_some("tool_interaction")
            }
            MessageRole::System => None,
        })
        .collect()
}

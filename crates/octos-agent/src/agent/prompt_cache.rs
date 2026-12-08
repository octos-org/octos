//! Redacted prompt-prefix hashing and `PromptCacheContext` construction.
//!
//! Prompt caches reuse the provider-normalized model-input prefix, not the
//! literal HTTP JSON body and not semantically-similar text. Only hashes,
//! roles, counts, and approximate token sizes leave this module.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock};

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
const PROMPT_CACHE_MAX_SESSIONS: usize = 32;
const PROMPT_CACHE_MAX_TOTAL_BYTES: usize = 8 * 1024 * 1024;
const PROMPT_CACHE_MAX_ENTRY_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone, PartialEq, Eq)]
struct CachedToolCallKey {
    id: String,
    name: String,
    arguments: Value,
    metadata: Option<Value>,
}

#[derive(Clone, PartialEq, Eq)]
struct MessageCacheKey {
    role: MessageRole,
    content: String,
    media: Vec<String>,
    reasoning_content: Option<String>,
    tool_call_id: Option<String>,
    tool_calls: Option<Vec<CachedToolCallKey>>,
}

impl MessageCacheKey {
    fn from_message(message: &Message) -> Self {
        Self {
            role: message.role,
            content: message.content.clone(),
            media: message.media.clone(),
            reasoning_content: message.reasoning_content.clone(),
            tool_call_id: message.tool_call_id.clone(),
            tool_calls: message.tool_calls.as_ref().map(|calls| {
                calls
                    .iter()
                    .map(|call| CachedToolCallKey {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        arguments: call.arguments.clone(),
                        metadata: call.metadata.clone(),
                    })
                    .collect()
            }),
        }
    }

    fn matches(&self, message: &Message) -> bool {
        self.role == message.role
            && self.content == message.content
            && self.media == message.media
            && self.reasoning_content == message.reasoning_content
            && self.tool_call_id == message.tool_call_id
            && match (&self.tool_calls, &message.tool_calls) {
                (None, None) => true,
                (Some(left), Some(right)) if left.len() == right.len() => {
                    left.iter().zip(right.iter()).all(|(l, r)| {
                        l.id == r.id
                            && l.name == r.name
                            && l.arguments == r.arguments
                            && l.metadata == r.metadata
                    })
                }
                _ => false,
            }
    }

    fn approx_bytes(&self) -> usize {
        let mut bytes = self.content.len();
        for item in &self.media {
            bytes += item.len();
        }
        if let Some(reasoning) = &self.reasoning_content {
            bytes += reasoning.len();
        }
        if let Some(call_id) = &self.tool_call_id {
            bytes += call_id.len();
        }
        if let Some(calls) = &self.tool_calls {
            for call in calls {
                bytes += call.id.len() + call.name.len() + 64;
            }
        }
        bytes.max(32)
    }
}

struct CachedSystemRow {
    key: MessageCacheKey,
    segment: ToolSpecCacheSegment,
    bytes: usize,
}

struct CachedConversationRow {
    key: MessageCacheKey,
    rolling_hash: String,
    prefix_tokens: usize,
    bytes: usize,
}

struct SessionPromptCacheEntry {
    session: String,
    affinity_key: String,
    system_rows: Vec<CachedSystemRow>,
    cached_tool_segments: Option<Arc<Vec<ToolSpecCacheSegment>>>,
    fallback_tool_segments: Option<Vec<ToolSpecCacheSegment>>,
    stable_prefix_hash: String,
    stable_tokens: usize,
    default_epoch_id: Option<String>,
    conversation: Vec<CachedConversationRow>,
    approx_bytes: usize,
}

impl SessionPromptCacheEntry {
    fn recompute_bytes(&mut self) {
        let sys_bytes: usize = self.system_rows.iter().map(|row| row.bytes).sum();
        let conv_bytes: usize = self.conversation.iter().map(|row| row.bytes).sum();
        self.approx_bytes = self.session.len() + sys_bytes + conv_bytes + 256;
    }
}

#[derive(Default)]
struct PromptCacheMemo {
    entries: VecDeque<SessionPromptCacheEntry>,
    total_bytes: usize,
}

impl PromptCacheMemo {
    fn take(&mut self, session: &str) -> Option<SessionPromptCacheEntry> {
        let pos = self.entries.iter().position(|e| e.session == session)?;
        let entry = self.entries.remove(pos)?;
        self.total_bytes = self.total_bytes.saturating_sub(entry.approx_bytes);
        Some(entry)
    }

    fn put(&mut self, mut entry: SessionPromptCacheEntry) {
        entry.recompute_bytes();
        if entry.approx_bytes > PROMPT_CACHE_MAX_ENTRY_BYTES {
            return;
        }
        if let Some(pos) = self
            .entries
            .iter()
            .position(|existing| existing.session == entry.session)
        {
            if let Some(old) = self.entries.remove(pos) {
                self.total_bytes = self.total_bytes.saturating_sub(old.approx_bytes);
            }
        }
        while self.entries.len() >= PROMPT_CACHE_MAX_SESSIONS
            || self.total_bytes.saturating_add(entry.approx_bytes) > PROMPT_CACHE_MAX_TOTAL_BYTES
        {
            let Some(evicted) = self.entries.pop_front() else {
                break;
            };
            self.total_bytes = self.total_bytes.saturating_sub(evicted.approx_bytes);
        }
        self.total_bytes = self.total_bytes.saturating_add(entry.approx_bytes);
        self.entries.push_back(entry);
    }
}

static PROMPT_CACHE_MEMO: OnceLock<Mutex<PromptCacheMemo>> = OnceLock::new();

fn prompt_cache_memo() -> &'static Mutex<PromptCacheMemo> {
    PROMPT_CACHE_MEMO.get_or_init(|| Mutex::new(PromptCacheMemo::default()))
}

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

fn fingerprint_tools_uncached(tools: &[ToolSpec]) -> Vec<ToolSpecCacheSegment> {
    tools
        .iter()
        .map(|tool| {
            fingerprint_tool(tool).unwrap_or_else(|| {
                segment_from_hash(
                    format!("tool:{}", tool.name),
                    (format!("sha256:{:x}", Sha256::digest([])), 0),
                )
            })
        })
        .collect()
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
    // Never put a raw session/channel/user id on the provider wire. Bounded
    // below OpenAI's documented 64-character `prompt_cache_key` limit.
    let session = session_key.unwrap_or("anonymous");
    let mut entry = prompt_cache_memo()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take(session)
        .unwrap_or_else(|| {
            let affinity_hash =
                hash_pairs(&[("schema", PROMPT_FINGERPRINT_SCHEMA), ("session", session)]);
            let affinity_hex = affinity_hash.trim_start_matches("sha256:");
            let affinity_key = format!("octos-{}", &affinity_hex[..58.min(affinity_hex.len())]);
            SessionPromptCacheEntry {
                session: session.to_owned(),
                affinity_key,
                system_rows: Vec::new(),
                cached_tool_segments: None,
                fallback_tool_segments: None,
                stable_prefix_hash: String::new(),
                stable_tokens: 0,
                default_epoch_id: None,
                conversation: Vec::new(),
                approx_bytes: 0,
            }
        });

    // Only the LEADING run of System rows is stable prefix; a System row after
    // any non-System row is volatile tail data (hook note, checkpoint).
    let leading_system_rows = messages
        .iter()
        .take_while(|message| message.role == MessageRole::System)
        .count();
    let system_unchanged = leading_system_rows == entry.system_rows.len()
        && messages[..leading_system_rows]
            .iter()
            .zip(entry.system_rows.iter())
            .all(|(msg, cached)| cached.key.matches(msg));

    // Preserve registry order; reuse cached registry segments by reference.
    let cached_tools = cached_tool_spec_artifacts(tools);
    let mut uncached_tools_owned: Option<Vec<ToolSpecCacheSegment>> = None;
    let tools_unchanged = match (&cached_tools, &entry.cached_tool_segments) {
        (Some(curr), Some(prev)) => Arc::ptr_eq(&curr.segments, prev),
        (None, prev_cached) => {
            let computed = fingerprint_tools_uncached(tools);
            let same = prev_cached.is_none()
                && entry
                    .fallback_tool_segments
                    .as_ref()
                    .is_some_and(|prev| prev == &computed);
            uncached_tools_owned = Some(computed);
            same
        }
        (Some(_), None) => false,
    };

    if !(system_unchanged && tools_unchanged && !entry.stable_prefix_hash.is_empty()) {
        if !system_unchanged {
            let mut updated_system = Vec::with_capacity(leading_system_rows);
            for (idx, msg) in messages[..leading_system_rows].iter().enumerate() {
                if let Some(prev) = entry.system_rows.get(idx)
                    && prev.key.matches(msg)
                {
                    updated_system.push(CachedSystemRow {
                        key: prev.key.clone(),
                        segment: prev.segment.clone(),
                        bytes: prev.bytes,
                    });
                } else {
                    let key = MessageCacheKey::from_message(msg);
                    let bytes = key.approx_bytes();
                    let segment = fingerprint_message(msg);
                    updated_system.push(CachedSystemRow {
                        key,
                        segment,
                        bytes,
                    });
                }
            }
            entry.system_rows = updated_system;
        }
        let tool_segments: &[ToolSpecCacheSegment] = match (&cached_tools, &uncached_tools_owned) {
            (Some(artifacts), _) => artifacts.segments.as_slice(),
            (None, Some(computed)) => computed.as_slice(),
            (None, None) => &[],
        };
        entry.stable_prefix_hash = hash_segments(
            entry
                .system_rows
                .iter()
                .map(|row| &row.segment)
                .chain(tool_segments.iter()),
        );
        entry.stable_tokens = entry
            .system_rows
            .iter()
            .map(|row| row.segment.estimated_tokens)
            .chain(tool_segments.iter().map(|s| s.estimated_tokens))
            .sum();
        entry.cached_tool_segments = cached_tools.as_ref().map(|a| Arc::clone(&a.segments));
        entry.fallback_tool_segments = uncached_tools_owned;
        entry.default_epoch_id = None;
        entry.conversation.clear();
    }

    let epoch_id = match authoritative_epoch_id {
        Some(authoritative) => authoritative.to_owned(),
        None => entry
            .default_epoch_id
            .get_or_insert_with(|| {
                hash_pairs(&[
                    ("schema", "octos.prompt-cache-epoch.v1"),
                    ("session", session),
                    ("stable_prefix_hash", &entry.stable_prefix_hash),
                ])
            })
            .clone(),
    };

    let semantic_boundaries = if emit_semantic_boundaries {
        let conversation = &messages[leading_system_rows..];
        let matched_len = entry
            .conversation
            .iter()
            .zip(conversation.iter())
            .take_while(|(cached, msg)| cached.key.matches(msg))
            .count();
        entry.conversation.truncate(matched_len);

        let mut cached_bytes: usize = entry
            .system_rows
            .iter()
            .map(|r| r.bytes)
            .chain(entry.conversation.iter().map(|r| r.bytes))
            .sum::<usize>()
            + entry.session.len()
            + 256;

        let (mut prefix_tokens, mut rolling_hash) = match entry.conversation.last() {
            Some(last) => (last.prefix_tokens, last.rolling_hash.clone()),
            None => (entry.stable_tokens, entry.stable_prefix_hash.clone()),
        };

        // Tail rows that exceed the per-session byte budget are still hashed
        // accurately for this call without being retained in the cache.
        let mut overflow_rows: Vec<(usize, String)> = Vec::new();
        let mut caching_enabled = true;
        for msg in &conversation[matched_len..] {
            let segment = fingerprint_message(msg);
            prefix_tokens = prefix_tokens.saturating_add(segment.estimated_tokens);
            rolling_hash = hash_pairs(&[
                ("kind", &segment.kind),
                ("previous", &rolling_hash),
                ("segment", &segment.hash),
            ]);
            if caching_enabled {
                let key = MessageCacheKey::from_message(msg);
                let bytes = key.approx_bytes();
                if cached_bytes.saturating_add(bytes) <= PROMPT_CACHE_MAX_ENTRY_BYTES {
                    cached_bytes = cached_bytes.saturating_add(bytes);
                    entry.conversation.push(CachedConversationRow {
                        key,
                        rolling_hash: rolling_hash.clone(),
                        prefix_tokens,
                        bytes,
                    });
                } else {
                    caching_enabled = false;
                    overflow_rows.push((prefix_tokens, rolling_hash.clone()));
                }
            } else {
                overflow_rows.push((prefix_tokens, rolling_hash.clone()));
            }
        }

        let total_tokens = prefix_tokens;
        let cached_count = entry.conversation.len();
        semantic_boundary_kinds(conversation)
            .into_iter()
            .enumerate()
            .filter_map(|(index, boundary_kind)| {
                let boundary_kind = boundary_kind?;
                let (row_prefix_tokens, row_rolling_hash) = if index < cached_count {
                    let row = &entry.conversation[index];
                    (row.prefix_tokens, row.rolling_hash.as_str())
                } else {
                    let row = &overflow_rows[index - cached_count];
                    (row.0, row.1.as_str())
                };
                let hex = row_rolling_hash.trim_start_matches("sha256:");
                Some(SemanticCheckpointHint {
                    boundary_id: format!("{boundary_kind}-{index}-{}", &hex[..16.min(hex.len())]),
                    boundary_kind: boundary_kind.to_owned(),
                    prefix_hash: row_rolling_hash.to_owned(),
                    prefix_token_estimate: row_prefix_tokens,
                    estimated_recompute_tokens: total_tokens.saturating_sub(row_prefix_tokens),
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

    let result = PromptCacheContext {
        affinity_key: entry.affinity_key.clone(),
        epoch_id,
        stable_prefix_hash: entry.stable_prefix_hash.clone(),
        semantic_boundaries,
    };
    prompt_cache_memo()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .put(entry);
    result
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

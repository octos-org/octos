//! Response IDs abbreviate an exact, session-scoped conversation prefix.
//! The caller always supplies full history, so edits, compaction, cache misses
//! and server restarts can recover without relying on server-side persistence.
use std::collections::HashMap;
use std::sync::Mutex;

use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{build_input_messages, normalize_call_id};
use crate::{ChatResponse, StopReason};

const MAX_SESSIONS: usize = 128;
const MAX_ITEMS: usize = 8192;
const MAX_CALL_ID_MAPPINGS: usize = 256;

#[derive(Default)]
pub(super) struct Continuations(Mutex<HashMap<String, Entry>>);

struct Entry {
    id: String,
    settings: [u8; 32],
    history: Vec<[u8; 32]>,
    /// Maps Octos's normalized `fc_...` call_id back to the exact `call_id`
    /// emitted by the Responses server so delta `function_call_output` items
    /// match the server's stored `function_call` item under `previous_response_id`.
    call_id_map: HashMap<String, String>,
}

pub(super) struct Pending {
    session: String,
    settings: [u8; 32],
    history: Vec<[u8; 32]>,
    call_id_map: HashMap<String, String>,
}

fn digest(value: &Value) -> [u8; 32] {
    Sha256::digest(value.to_string().as_bytes()).into()
}

fn settings_digest(body: &Value) -> Option<[u8; 32]> {
    let mut settings = body.clone();
    let obj = settings.as_object_mut()?;
    for transport_key in [
        "input",
        "stream",
        "generate",
        "store",
        "type",
        "stream_id",
        "background",
        "previous_response_id",
    ] {
        obj.remove(transport_key);
    }
    Some(digest(&settings))
}

fn restore_server_call_ids(delta: &mut [Value], call_id_map: &HashMap<String, String>) {
    if call_id_map.is_empty() {
        return;
    }
    for item in delta {
        if item.get("type").and_then(Value::as_str) != Some("function_call_output") {
            continue;
        }
        if let Some(norm) = item.get("call_id").and_then(Value::as_str)
            && let Some(server_id) = call_id_map.get(norm)
        {
            item["call_id"] = Value::String(server_id.clone());
        }
    }
}

impl Continuations {
    /// Prepare a request body for stateful `previous_response_id` continuation.
    ///
    /// When `set_store_true` is set (HTTP Responses mode), marks `store: true`
    /// so the server retains the response for the next turn. WebSocket mode
    /// can leave `store` unset or `false` when using connection-scoped state.
    pub fn prepare(
        &self,
        session: String,
        body: &mut Value,
        set_store_true: bool,
    ) -> Option<Pending> {
        let input = body.get("input")?.as_array()?;
        if input.is_empty() || input.len() > MAX_ITEMS {
            return None;
        }
        let history: Vec<_> = input.iter().map(digest).collect();
        let settings = settings_digest(body)?;
        let mut inherited_call_ids = HashMap::new();
        // Poisoning or eviction only disables this optional optimization.
        if let Ok(entries) = self.0.lock()
            && let Some(entry) = entries.get(&session)
            && entry.settings == settings
            && history.len() > entry.history.len()
            && history.starts_with(&entry.history)
        {
            let mut delta = input[entry.history.len()..].to_vec();
            restore_server_call_ids(&mut delta, &entry.call_id_map);
            body["input"] = Value::Array(delta);
            body["previous_response_id"] = entry.id.clone().into();
            inherited_call_ids = entry.call_id_map.clone();
        }
        if set_store_true && body.get("store").is_none() {
            body["store"] = true.into();
        }
        Some(Pending {
            session,
            settings,
            history,
            call_id_map: inherited_call_ids,
        })
    }

    /// Record a completed `EndTurn` or `ToolUse` response as the new session
    /// continuation checkpoint, preserving server-emitted tool `call_id`s so
    /// the next turn's `function_call_output` delta resolves cleanly.
    pub fn remember(&self, pending: Pending, id: &str, response: &ChatResponse) {
        if !id.starts_with("resp_")
            || !matches!(
                response.stop_reason,
                StopReason::EndTurn | StopReason::ToolUse
            )
        {
            return;
        }
        let content = response.content.as_deref().unwrap_or("");
        if content.is_empty() && response.tool_calls.is_empty() {
            return;
        }
        let mut assistant = octos_core::Message::assistant(content);
        if !response.tool_calls.is_empty() {
            assistant.tool_calls = Some(response.tool_calls.clone());
        }
        let mut history = pending.history;
        history.extend(
            // Assistant output carries no local media paths, so no scope root is needed.
            build_input_messages(&[assistant], None).iter().map(digest),
        );
        let mut call_id_map = pending.call_id_map;
        if call_id_map.len() + response.tool_calls.len() > MAX_CALL_ID_MAPPINGS {
            call_id_map.clear();
        }
        for tc in &response.tool_calls {
            let norm = normalize_call_id(&tc.id);
            if norm != tc.id {
                call_id_map.insert(norm, tc.id.clone());
            }
        }
        self.insert_entry(pending.session, id, pending.settings, history, call_id_map);
    }

    /// Record a `generate: false` warm-up response so the immediately following
    /// turn extends the warmed prefix via `previous_response_id`.
    pub fn remember_warmup(&self, pending: Pending, id: &str) {
        if !id.starts_with("resp_") {
            return;
        }
        self.insert_entry(
            pending.session,
            id,
            pending.settings,
            pending.history,
            pending.call_id_map,
        );
    }

    fn insert_entry(
        &self,
        session: String,
        id: &str,
        settings: [u8; 32],
        history: Vec<[u8; 32]>,
        call_id_map: HashMap<String, String>,
    ) {
        if let Ok(mut entries) = self.0.lock() {
            if entries.len() >= MAX_SESSIONS && !entries.contains_key(&session) {
                entries.clear();
            }
            entries.insert(
                session,
                Entry {
                    id: id.into(),
                    settings,
                    history,
                    call_id_map,
                },
            );
        }
    }

    pub fn forget_id(&self, id: &str) {
        if let Ok(mut entries) = self.0.lock() {
            entries.retain(|_, entry| entry.id != id);
        }
    }
}

/// Only a definite missing continuation is safe to retry automatically.
/// Other failures may follow inference or tool execution and must propagate.
pub(super) fn missing_response(status: u16, text: &str, id: &str) -> bool {
    if !matches!(status, 400 | 404) {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    (lower.contains("previous_response_id")
        || lower.contains("previous response")
        || text.contains(id))
        && (lower.contains("not found")
            || lower.contains("expired")
            || lower.contains("does not exist"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::TokenUsage;
    use serde_json::json;

    #[test]
    fn tool_use_continuation_preserves_server_call_id_and_sends_delta() {
        let cont = Continuations::default();
        let mut turn1 = json!({
            "model": "deepseek-v4.1-flash",
            "input": [
                {"role": "system", "content": "You are a coding assistant."},
                {"role": "user", "content": [{"type": "input_text", "text": "read main.rs"}]}
            ]
        });
        let pending = cont
            .prepare("sess-1".into(), &mut turn1, true)
            .expect("pending");
        assert!(turn1.get("previous_response_id").is_none());
        assert_eq!(turn1["store"], json!(true));

        let resp = ChatResponse {
            content: None,
            reasoning_content: None,
            tool_calls: vec![octos_core::ToolCall {
                id: "call_srv_42".into(),
                name: "read_file".into(),
                arguments: json!({"path": "src/main.rs"}),
                metadata: None,
            }],
            stop_reason: StopReason::ToolUse,
            usage: TokenUsage::default(),
            provider_index: None,
        };
        cont.remember(pending, "resp_tool_1", &resp);

        // Next turn after message_repair + normalize_call_id (`call_srv_42` -> `fc_srv_42`)
        let mut turn2 = json!({
            "model": "deepseek-v4.1-flash",
            "input": [
                {"role": "system", "content": "You are a coding assistant."},
                {"role": "user", "content": [{"type": "input_text", "text": "read main.rs"}]},
                {
                    "type": "function_call",
                    "id": "fc_srv_42",
                    "call_id": "fc_srv_42",
                    "name": "read_file",
                    "arguments": "{\"path\":\"src/main.rs\"}"
                },
                {
                    "type": "function_call_output",
                    "call_id": "fc_srv_42",
                    "output": "fn main() {}"
                }
            ]
        });
        let _pending2 = cont
            .prepare("sess-1".into(), &mut turn2, true)
            .expect("pending2");
        assert_eq!(turn2["previous_response_id"], json!("resp_tool_1"));
        let delta = turn2["input"].as_array().expect("delta array");
        assert_eq!(delta.len(), 1);
        assert_eq!(delta[0]["type"], json!("function_call_output"));
        assert_eq!(
            delta[0]["call_id"],
            json!("call_srv_42"),
            "server call_id must be restored on continuation delta"
        );
    }

    #[test]
    fn warmup_seeds_next_turn_continuation_despite_generate_flag() {
        let cont = Continuations::default();
        let mut warmup = json!({
            "model": "deepseek-v4.1-flash",
            "generate": false,
            "input": [
                {"role": "system", "content": "Shared deck prompt"}
            ]
        });
        let pending = cont
            .prepare("sess-warm".into(), &mut warmup, false)
            .expect("pending");
        assert!(warmup.get("store").is_none());
        cont.remember_warmup(pending, "resp_warm_1");

        let mut next = json!({
            "model": "deepseek-v4.1-flash",
            "input": [
                {"role": "system", "content": "Shared deck prompt"},
                {"role": "user", "content": [{"type": "input_text", "text": "Slide 7"}]}
            ]
        });
        cont.prepare("sess-warm".into(), &mut next, false)
            .expect("pending next");
        assert_eq!(next["previous_response_id"], json!("resp_warm_1"));
        assert_eq!(next["input"].as_array().unwrap().len(), 1);
    }
}

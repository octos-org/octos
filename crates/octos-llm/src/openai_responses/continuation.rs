//! Response IDs abbreviate an exact, session-scoped conversation prefix.
//! The caller always supplies full history, so edits, compaction, cache misses
//! and server restarts can recover without relying on server-side persistence.
use std::collections::HashMap;
use std::sync::Mutex;

use serde_json::Value;

use super::{build_input_messages, normalize_call_id};
use crate::{ChatResponse, StopReason};

const MAX_SESSIONS: usize = 32;
const MAX_ITEMS: usize = 8192;
const MAX_CALL_ID_MAPPINGS: usize = 256;

#[derive(Default)]
pub(super) struct Continuations(Mutex<HashMap<String, Entry>>);

struct Entry {
    id: String,
    settings: Value,
    history: Vec<Value>,
    /// Maps Octos's normalized `fc_...` call_id back to the exact `call_id`
    /// emitted by the Responses server so delta `function_call_output` items
    /// match the server's stored `function_call` item under `previous_response_id`.
    call_id_map: HashMap<String, String>,
}

pub(super) struct Pending {
    session: String,
    settings: Value,
    history: Vec<Value>,
    call_id_map: HashMap<String, String>,
}

fn request_settings(body: &Value) -> Option<Value> {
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
    Some(settings)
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
        let history = input.clone();
        let settings = request_settings(body)?;
        let mut inherited_call_ids = HashMap::new();
        // Poisoning or eviction only disables this optional optimization.
        if let Ok(entries) = self.0.lock()
            && let Some(entry) = entries.get(&session)
            && entry.settings == settings
            && history.len() > entry.history.len()
            && history.starts_with(&entry.history)
        {
            let mut delta = history[entry.history.len()..].to_vec();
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
        let mut pending = pending;
        // Assistant output carries no local media paths, so no scope root is needed.
        pending
            .history
            .extend(build_input_messages(&[assistant], None));
        if pending.call_id_map.len() + response.tool_calls.len() > MAX_CALL_ID_MAPPINGS {
            pending.call_id_map.clear();
        }
        for tc in &response.tool_calls {
            let norm = normalize_call_id(&tc.id);
            if norm != tc.id {
                pending.call_id_map.insert(norm, tc.id.clone());
            }
        }
        self.insert_entry(pending, id);
    }

    /// Record a `generate: false` warm-up response so the immediately following
    /// turn extends the warmed prefix via `previous_response_id`.
    pub fn remember_warmup(&self, pending: Pending, id: &str) {
        if id.starts_with("resp_") {
            self.insert_entry(pending, id);
        }
    }

    fn insert_entry(&self, pending: Pending, id: &str) {
        if let Ok(mut entries) = self.0.lock() {
            if entries.len() >= MAX_SESSIONS && !entries.contains_key(&pending.session) {
                entries.clear();
            }
            entries.insert(
                pending.session,
                Entry {
                    id: id.into(),
                    settings: pending.settings,
                    history: pending.history,
                    call_id_map: pending.call_id_map,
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

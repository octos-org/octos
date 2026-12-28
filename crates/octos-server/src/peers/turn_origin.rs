//! Turn origin markers and per-session origin tracking for shared peer conversations.
//!
//! Each turn on a host-owned app peer carries an origin (`person`, `system_agent`, or `app`),
//! sanitized and prepended to the prompt as `[from the person|system agent|app: <label>]`.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use super::capped_utf8;

pub const TURN_ORIGIN_LABEL_MAX_BYTES: usize = 64;
const TURN_ORIGINS_MAX: usize = 4_096;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnOriginKind {
    Person,
    SystemAgent,
    App,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnOrigin {
    pub kind: TurnOriginKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// Sanitize a speaker label: single line, no brackets or control chars, <= 64 UTF-8 bytes.
pub fn sanitize_origin_label(label: Option<&str>) -> Option<String> {
    let cleaned: String = label?
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '[' | ']') {
                ' '
            } else {
                c
            }
        })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let (capped, _) = capped_utf8(collapsed, TURN_ORIGIN_LABEL_MAX_BYTES);
    let capped = capped.trim().to_owned();
    (!capped.is_empty()).then_some(capped)
}

pub fn sanitized(origin: &TurnOrigin) -> TurnOrigin {
    TurnOrigin {
        kind: origin.kind,
        label: sanitize_origin_label(origin.label.as_deref()),
    }
}

/// Render the stable origin prefix `[from the person]`, `[from the system agent]`,
/// or `[from the app: <label>]`.
pub fn origin_marker(origin: &TurnOrigin) -> String {
    let who = match origin.kind {
        TurnOriginKind::Person => "the person",
        TurnOriginKind::SystemAgent => "the system agent",
        TurnOriginKind::App => "the app",
    };
    match sanitize_origin_label(origin.label.as_deref()) {
        Some(label) => format!("[from {who}: {label}]"),
        None => format!("[from {who}]"),
    }
}

/// Prefix `prompt` with the origin marker (empty prompts are returned unchanged).
pub fn label_prompt(origin: &TurnOrigin, prompt: &str) -> String {
    if prompt.trim().is_empty() {
        return prompt.to_owned();
    }
    format!("{} {prompt}", origin_marker(origin))
}

#[derive(Default)]
struct RegistryInner {
    by_session: HashMap<String, (String, TurnOrigin)>,
    order: VecDeque<String>,
}

/// Bounded in-memory tracker mapping `session_id -> (latest_turn_id, TurnOrigin)`.
#[derive(Default)]
pub struct TurnOriginRegistry {
    inner: Mutex<RegistryInner>,
}

impl TurnOriginRegistry {
    pub fn record(&self, session_id: &str, turn_id: &str, origin: TurnOrigin) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let origin = sanitized(&origin);
        if guard
            .by_session
            .insert(session_id.to_string(), (turn_id.to_string(), origin))
            .is_none()
        {
            guard.order.push_back(session_id.to_string());
            while guard.order.len() > TURN_ORIGINS_MAX {
                if let Some(oldest) = guard.order.pop_front() {
                    guard.by_session.remove(&oldest);
                }
            }
        }
    }

    pub fn clear(&self, session_id: &str) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.by_session.remove(session_id).is_some() {
            guard.order.retain(|k| k != session_id);
        }
    }

    pub fn get(&self, session_id: &str, turn_id: &str) -> Option<TurnOrigin> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (recorded_turn, origin) = guard.by_session.get(session_id)?;
        (recorded_turn == turn_id).then(|| origin.clone())
    }

    pub fn is_person_turn(&self, session_id: &str, turn_id: &str) -> bool {
        self.get(session_id, turn_id)
            .is_some_and(|o| o.kind == TurnOriginKind::Person)
    }
}

//! Octos 3.0 peer agents (Task Peers + Host-Owned App Peers) with native OASP lifecycle.

pub mod app_binding;
pub mod host_tools;
pub mod manager;
pub mod rpc;
pub mod shared_history;
pub mod tools;
pub mod turn_origin;
pub mod worktree;

#[cfg(test)]
mod tests;

pub use app_binding::{
    PEER_CONTEXT_TOPIC_PREFIX, SessionBindingPolicy, check_binding_conflict,
    context_memory_namespace, contexts_folder, host_token_matches, mint_host_token,
    namespaces_overlap, parse_context_topic, resolve_session_binding, validate_context_id,
    validate_memory_namespace, verify_bound_dir, workspaces_overlap,
};
pub use host_tools::{
    HostRoutedTools, HostToolCallOutcome, HostToolConfirm, HostToolDecl, HostToolRisk,
    HostToolRouter, PeerHostToolSet, ToolInput, ToolSetOptions,
};
pub use manager::{
    GatherPeerResult, PeerManager, PreparePeerRequest, PreparePeerResult, SendPeerInputResult,
};
pub use shared_history::{
    LiveTurnProbe, LiveTurnStatus, RunningTurnGuard, RunningTurnTracker, ShareHistory,
    ShareHistoryParams, SharedLane, SharedRow, TurnWaiting, render_block, select_rows,
    shared_history_for_turn,
};
pub use tools::{PEER_TOOL_NAMES, PeerTools};
pub use turn_origin::{
    TurnOrigin, TurnOriginKind, TurnOriginRegistry, label_prompt, origin_marker,
    sanitize_origin_label,
};

pub const PEER_SLUG_MAX_BYTES: usize = 32;

/// Validate a peer slug: `[a-z0-9][a-z0-9-]{0,31}`.
pub fn validate_peer_slug(raw: &str) -> Result<String, String> {
    let slug = raw.trim();
    let bytes = slug.as_bytes();
    if bytes.is_empty() || bytes.len() > PEER_SLUG_MAX_BYTES {
        return Err(format!("peer slug must be 1..={PEER_SLUG_MAX_BYTES} bytes"));
    }
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        || !bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
    {
        return Err("peer slug may only contain [a-z0-9-] and must start with [a-z0-9]".into());
    }
    Ok(slug.to_string())
}

pub fn peer_slug_is_safe(slug: &str) -> bool {
    validate_peer_slug(slug).is_ok()
}

/// Extract the base session key before any `#topic` suffix.
pub fn session_base_key(session_id: &str) -> &str {
    session_id.split('#').next().unwrap_or(session_id)
}

/// Extract the `#topic` suffix of a session ID, if present.
pub fn session_topic(session_id: &str) -> Option<&str> {
    session_id.split_once('#').map(|(_, topic)| topic)
}

/// Deterministic session ID for a peer (`<base>#peer-<slug>`).
pub fn peer_session_id(originator_session_id: &str, slug: &str) -> String {
    format!("{}#peer-{slug}", session_base_key(originator_session_id))
}

/// Deterministic session ID for a request context (`<base>#peerctx-<slug>.<context_id>`).
pub fn context_session_id(originator_session_id: &str, slug: &str, context_id: &str) -> String {
    format!(
        "{}#{PEER_CONTEXT_TOPIC_PREFIX}{slug}.{context_id}",
        session_base_key(originator_session_id)
    )
}

/// Truncate UTF-8 cleanly at or below `max_bytes`, returning `(text, was_truncated)`.
pub(crate) fn capped_utf8(mut text: String, max_bytes: usize) -> (String, bool) {
    if text.len() <= max_bytes {
        return (text, false);
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    (text, true)
}

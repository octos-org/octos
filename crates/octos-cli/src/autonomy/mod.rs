//! Goal / autonomy state engine.
//!
//! This cluster used to live under the `api`-gated `crate::api` tree even
//! though none of it touches axum, `AppState`, or the WebSocket transport —
//! it only ever shared a directory with them. Keeping it there meant the goal
//! tooling (`crate::goal_tool`) and the SessionActor's goal glue could not
//! compile unless the `api` feature was on, which blocked `octos chat` from
//! driving the same engine `octos serve` does.
//!
//! Nothing here is web/transport-specific, so the whole subgraph is
//! unconditionally compiled. `crate::api` consumes these modules through
//! their `crate::autonomy::…` paths.

pub(crate) mod agent_orchestrator;
pub(crate) mod escalation_notify;
pub(crate) mod fleet_wake;
pub(crate) mod goal_loop_runtime;
pub(crate) mod human_events;
pub(crate) mod master_continuation_scheduler;
pub(crate) mod monitor_runtime;
pub(crate) mod specialist_runner;
pub(crate) mod supervisor_store;
pub(crate) mod workspace_scope;

/// Stable, collision-resistant filename-safe hash of a session id.
/// Renders as 16 lowercase hex chars (64 bits) from `sha2::Sha256`,
/// matching `session_actor::hashed_session_sidecar_path` and deterministic
/// across Rust toolchain upgrades.
///
/// Lives here (rather than in `api::ui_protocol`, where it was defined)
/// because `monitor_runtime`'s durable note channel derives its filenames
/// from the SAME hash as the goal-notes channel, and `monitor_runtime` is no
/// longer `api`-gated. `api::ui_protocol` re-exports it so its own call sites
/// keep resolving unchanged.
pub(crate) fn hash_session_for_inbox(session_id: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(session_id.as_bytes());
    let mut hex = String::with_capacity(16);
    for byte in digest.iter().take(8) {
        hex.push_str(&format!("{byte:02x}"));
    }
    hex
}

#[cfg(test)]
mod t08_hash_tests {
    use super::*;

    #[test]
    fn t08_hash_session_for_inbox_matches_sha256_prefix() {
        use sha2::{Digest, Sha256};
        let input = "octos:local:tui#coding";
        let digest = Sha256::digest(input.as_bytes());
        let expected: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
        assert_eq!(hash_session_for_inbox(input), expected);
        assert_eq!(hash_session_for_inbox(input).len(), 16);
    }
}

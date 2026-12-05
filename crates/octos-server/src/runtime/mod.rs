// The per-field doc blocks on `ProfileRuntime` / `SessionRuntime` use
// multi-paragraph bullet items by design — they're the contract M11-B
// and M11-C implement against, and collapsing to single-line bullets
// would lose the rationale. `cargo doc` renders them correctly; the
// continuation-indent lints would otherwise force a rewrite that
// trades readability for lint silence.
#![allow(clippy::doc_overindented_list_items, clippy::doc_lazy_continuation)]

//! Runtime types for the M11 ProfileRuntime / SessionRuntime model.
//!
//! M11 replaces `octos serve`'s embedded server-wide `Agent` with two
//! first-class scopes, each backed by a long-lived runtime struct:
//!
//! - [`ProfileRuntime`] is the *profile scope*: one per `(host process,
//!   profile_id)` pair. It owns identity-shaped state — the LLM
//!   provider, credentials, registered skills, plugin-env template, tool
//!   policy, default sandbox, the base [`octos_agent::ToolRegistry`]
//!   template, and the per-profile memory stores. Anything that is an
//!   account property of the logged-in user lives here.
//! - [`SessionRuntime`] is the *session scope*: one per
//!   `(profile_id, session_key)` pair, cached by
//!   [`SessionRuntimeCache`]. It owns conversation-shaped state — the
//!   per-session `workspace_root`, the per-session plugin work dir, an
//!   effective sandbox config (which may override the profile default),
//!   a workspace-bound and policy-filtered clone of the profile's tool
//!   registry, the per-session [`octos_agent::Agent`], and the
//!   per-session [`octos_bus::SessionManager`]. Anything that can vary
//!   between two chats opened by the same logged-in user lives here.
//!
//! Every "is this thing per-profile or per-session?" question now has
//! one canonical answer. See `docs/M11-PROFILE-SESSION-RUNTIME-ADR.md`
//! for the architectural rationale, the worked examples (web rooms,
//! coding-agent N-isolated-sessions, multi-TUI, gateway subprocess),
//! and the end-state acceptance checklist.
//!
//! # Consolidation history
//!
//! M11-F finished the single-agent → profile-aware consolidation.
//! The pre-M11 entry points each ran their own ad-hoc per-profile
//! assembly; both `octos serve` and `octos gateway` now call
//! [`ProfileRuntime::bootstrap`] as the single per-profile
//! assembler. Per-session state — workspace_root, the workspace-
//! bound tool registry, the per-session Agent, the per-session
//! SessionManager — lives on [`SessionRuntime`] and is materialized
//! on demand via [`SessionRuntimeCache::get_or_init`].
//!
//! Every `/api/chat` and UI Protocol turn dispatcher resolves
//! through `state.profiles` + `state.session_cache` and fails
//! closed (503) on an unregistered profile — there is no server-
//! wide agent fallback. Gateway layers its gateway-specific
//! composition (`SwappableProvider`, `provider_router`,
//! `SwitchModelTool`, admin tools, auto-defer, `pipeline_factory`)
//! on top of the profile runtime; nothing duplicates the LLM/
//! credentials/skills/plugin/registry assembly the runtime owns.

pub mod cache;
mod chat_office;
pub mod chat_workspace;
pub mod embedder;
pub mod execution_environment;
pub mod host_scope;
pub mod launch;
#[cfg(feature = "api")]
pub mod local_oup;
pub mod memory_namespace;
pub mod profile;
pub mod profile_env;
pub mod profile_registry;
#[cfg(any(unix, feature = "api"))]
pub(crate) mod resource_rules;
pub mod session;
pub mod session_ownership;
pub mod session_permissions;
pub mod turn_engine;
pub(crate) mod turn_policy;
pub mod workspace_history;

pub use cache::SessionRuntimeCache;
pub use profile::{BootstrapRole, ProfileRuntime};
pub mod model_spend;
pub use profile_registry::ProfileRuntimeRegistry;
pub use session::SessionRuntime;
pub use turn_engine::{AgentRuntimeDeps, TurnEngine, TurnOutcome, TurnRequest};

#[cfg(test)]
mod layering_tests {
    /// Guardrail (T-18): `runtime/` and `api/` must NEVER depend upward on
    /// `crate::commands::`. Command handlers call downward into `runtime/` and
    /// `octos-services`, never the reverse.
    #[test]
    fn t18_no_upward_commands_imports_in_runtime_or_api() {
        fn scan_dir(dir: &std::path::Path, violations: &mut Vec<String>) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    scan_dir(&path, violations);
                } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                    let content = std::fs::read_to_string(&path).expect("read rs");
                    let prod = content.split("#[cfg(test)]").next().unwrap_or(&content);
                    for (idx, line) in prod.lines().enumerate() {
                        let trimmed = line.trim();
                        if trimmed.starts_with("//") {
                            continue;
                        }
                        if trimmed.contains("crate::commands::") {
                            violations.push(format!("{}:{}: {trimmed}", path.display(), idx + 1));
                        }
                    }
                }
            }
        }

        let src_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut violations = Vec::new();
        scan_dir(&src_dir.join("runtime"), &mut violations);
        scan_dir(&src_dir.join("api"), &mut violations);
        assert!(
            violations.is_empty(),
            "runtime/ and api/ must not import upward from crate::commands:::\n{}",
            violations.join("\n")
        );
    }
}

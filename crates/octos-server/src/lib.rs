//! Octos server, OUP transport, autonomy orchestrator, peers, and runtime library.
//!
//! Extracted from `octos-cli` (T-21) so `octos-cli` remains a thin clap and
//! subcommand wrapper while server, OUP, autonomy, gateway actor, and embedded
//! runtime code compiles as a standalone library crate.

#[cfg(feature = "api")]
pub use octos_store::admin_audit_store;
pub use octos_store::admin_token_store;
#[cfg(feature = "api")]
pub mod api;
#[cfg(feature = "api")]
pub mod embedded;
pub use octos_store::approvals_audit;
pub mod auth;
#[cfg_attr(not(feature = "api"), allow(dead_code))]
pub mod autonomy;
#[cfg(any(feature = "api", feature = "telegram", feature = "feishu"))]
pub mod bot_owner;
pub mod build_cache;
pub mod steer_return;
pub mod sysinfo_budget;
pub mod turn_loop;
pub mod turn_trace;
pub use octos_services::cli_agent_adapter;
pub use octos_services::config;
pub use octos_services::config_context;
pub mod config_watcher;
#[cfg(feature = "api")]
pub mod content_catalog;
#[path = "api/context_manager.rs"]
pub mod context_manager;
#[cfg_attr(not(feature = "api"), allow(dead_code))]
pub mod contracts;
#[path = "api/conversation_episode.rs"]
pub mod conversation_episode;
pub mod conversation_outcome;
pub mod cron_tool;
pub mod embed_model;
pub mod gateway_dispatcher;
pub mod goal_tool;
pub use octos_memory::consolidate as memory_consolidate;
pub use octos_services::memory_refresh;
#[cfg(feature = "api")]
pub use octos_store::login_allowlist;
#[cfg(feature = "api")]
pub mod monitor;
pub mod obs_events;
#[cfg(feature = "api")]
pub mod otp;
#[cfg_attr(not(feature = "api"), allow(dead_code))]
pub mod peers;
pub use octos_services::persona_service;
pub mod pending_messages;
#[cfg(feature = "api")]
pub mod process_manager;
pub use octos_runtime_support::process_util;
pub mod profile_qr;
pub mod profiles;
pub mod project_templates;
pub mod qos_catalog;
pub mod qos_history;
pub mod runtime;
pub mod session_actor;
pub mod session_ui;
pub mod skill_dev_tool;
pub mod skills_dev;
pub use octos_store::setup_state_store;
pub mod skills_scope;
pub use octos_services::soul_service;
pub use octos_store::smtp_secret_store;
pub mod status_indicator;
pub mod status_layers;
pub mod stream_reporter;
pub use octos_services::tenant;
pub mod tools;
#[cfg(feature = "api")]
pub use octos_services::updater;
pub use octos_store::usage_ledger;
#[cfg(feature = "api")]
pub use octos_store::user_store;
pub use octos_workflows::workflows;

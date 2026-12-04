//! octos-cli library surface.
//!
//! The crate is a thin clap/subcommand wrapper (`octos` binary) over
//! [`octos_server`]. Server, OUP transport, autonomy, peers, and runtime
//! modules are re-exported here so integration tests (`tests/serve_*.rs`) and
//! downstream callers keep resolving unchanged.

pub mod commands;
pub mod config_layer;

// Re-export the extracted `octos-server` runtime/server surface so CLI command
// handlers and integration tests keep resolving at `crate::*` / `octos_cli::*`.
#[cfg(feature = "api")]
pub use octos_server::admin_audit_store;
pub use octos_server::admin_token_store;
pub use octos_server::approvals_audit;
pub use octos_server::auth;
pub use octos_server::autonomy;
#[cfg(any(feature = "api", feature = "telegram", feature = "feishu"))]
pub use octos_server::bot_owner;
pub use octos_server::build_cache;
pub use octos_server::cli_agent_adapter;
pub use octos_server::config;
pub use octos_server::config_context;
pub use octos_server::config_watcher;
#[cfg(feature = "api")]
pub use octos_server::content_catalog;
pub use octos_server::context_manager;
pub use octos_server::contracts;
pub use octos_server::conversation_episode;
pub use octos_server::conversation_outcome;
pub use octos_server::cron_tool;
pub use octos_server::embed_model;
#[cfg(feature = "api")]
pub use octos_server::embedded;
pub use octos_server::gateway_dispatcher;
pub use octos_server::goal_tool;
#[cfg(feature = "api")]
pub use octos_server::login_allowlist;
pub use octos_server::memory_consolidate;
pub use octos_server::memory_refresh;
#[cfg(feature = "api")]
pub use octos_server::monitor;
pub use octos_server::obs_events;
#[cfg(feature = "api")]
pub use octos_server::otp;
pub use octos_server::peers;
pub use octos_server::pending_messages;
pub use octos_server::persona_service;
#[cfg(feature = "api")]
pub use octos_server::process_manager;
pub use octos_server::process_util;
pub use octos_server::profile_qr;
pub use octos_server::profiles;
pub use octos_server::project_templates;
pub use octos_server::qos_catalog;
pub use octos_server::qos_history;
pub use octos_server::runtime;
pub use octos_server::session_actor;
pub use octos_server::session_ui;
pub use octos_server::setup_state_store;
pub use octos_server::skill_dev_tool;
pub use octos_server::skills_dev;
pub use octos_server::skills_scope;
pub use octos_server::smtp_secret_store;
pub use octos_server::soul_service;
pub use octos_server::status_indicator;
pub use octos_server::status_layers;
pub use octos_server::steer_return;
pub use octos_server::stream_reporter;
pub use octos_server::sysinfo_budget;
pub use octos_server::tenant;
pub use octos_server::tools;
pub use octos_server::turn_loop;
pub use octos_server::turn_trace;
#[cfg(feature = "api")]
pub use octos_server::updater;
pub use octos_server::usage_ledger;
#[cfg(feature = "api")]
pub use octos_server::user_store;
pub use octos_server::workflows;

/// Re-exported `octos_server::api` surface, preserving the kept CI test paths
/// under `octos-cli --lib` (`.github/workflows/ci.yml`).
#[cfg(feature = "api")]
pub mod api {
    pub use octos_server::api::*;

    pub mod handlers {
        pub use octos_server::api::handlers::*;

        #[cfg(test)]
        pub mod session_mutation_tests {
            #[tokio::test]
            async fn session_mutation_unreachable_gateway_preserves_only_actual_local_success() {
                octos_server::api::handlers::session_mutation_tests::session_mutation_unreachable_gateway_preserves_only_actual_local_success().await;
            }
        }
    }

    pub mod ui_protocol_transport {
        pub use octos_server::api::ui_protocol_transport::*;

        #[cfg(test)]
        pub mod im_bridge {
            pub mod tests {
                #[tokio::test]
                async fn a_deleted_chat_runs_nothing_more() {
                    octos_server::api::ui_protocol_transport::im_bridge::tests::a_deleted_chat_runs_nothing_more().await;
                }
            }
        }

        #[cfg(test)]
        #[cfg(unix)]
        pub mod file_mutation_diff_toctou_tests {
            #[test]
            fn untracked_preview_never_follows_a_parent_swapped_after_validation() {
                octos_server::api::ui_protocol_transport::file_mutation_diff_toctou_tests::untracked_preview_never_follows_a_parent_swapped_after_validation();
            }
        }
    }
}

#[cfg(test)]
mod t21_crate_boundary_tests {
    use std::path::Path;

    fn count_rs_lines(dir: &Path) -> usize {
        let mut total = 0usize;
        for entry in std::fs::read_dir(dir).expect("read src dir") {
            let entry = entry.expect("dir entry");
            let path = entry.path();
            if path.is_dir() {
                total += count_rs_lines(&path);
            } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
                total += std::fs::read_to_string(&path)
                    .expect("read rs file")
                    .lines()
                    .count();
            }
        }
        total
    }

    #[test]
    fn t21_octos_cli_remains_thin_wrapper_under_25k_loc() {
        let cli_src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let loc = count_rs_lines(&cli_src);
        assert!(
            loc < 25_000,
            "octos-cli src must remain a thin CLI wrapper (<25,000 LOC); found {loc} LOC"
        );
    }
}

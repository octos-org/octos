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

    fn workspace_root() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("crates/")
            .parent()
            .expect("workspace root")
            .to_path_buf()
    }

    fn collect_rs_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).expect("read dir") {
            let entry = entry.expect("dir entry");
            let path = entry.path();
            if path.is_dir() {
                collect_rs_files(&path, out);
            } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                out.push(path);
            }
        }
    }

    #[test]
    fn t22_every_workspace_crate_inherits_workspace_lints() {
        let root = workspace_root();
        let root_toml =
            std::fs::read_to_string(root.join("Cargo.toml")).expect("read root Cargo.toml");
        let parsed: toml::Value = root_toml.parse().expect("parse root Cargo.toml");
        let members = parsed["workspace"]["members"]
            .as_array()
            .expect("workspace.members array");
        assert!(!members.is_empty());

        let mut missing = Vec::new();
        for member in members {
            let rel = member.as_str().expect("member string");
            let manifest_path = root.join(rel).join("Cargo.toml");
            let manifest: toml::Value = std::fs::read_to_string(&manifest_path)
                .unwrap_or_else(|e| panic!("read {}: {e}", manifest_path.display()))
                .parse()
                .unwrap_or_else(|e| panic!("parse {}: {e}", manifest_path.display()));
            let inherits = manifest
                .get("lints")
                .and_then(|v| v.get("workspace"))
                .and_then(|v| v.as_bool())
                == Some(true);
            if !inherits {
                missing.push(rel.to_string());
            }
        }
        assert!(
            missing.is_empty(),
            "every workspace crate must set `[lints] workspace = true` (unsafe_code = \"deny\"): missing in {missing:?}"
        );
    }

    #[test]
    fn t22_octos_server_has_zero_upward_commands_imports() {
        let server_src = workspace_root().join("crates/octos-server/src");
        let mut files = Vec::new();
        collect_rs_files(&server_src, &mut files);
        let mut violations = Vec::new();
        for path in files {
            // Skip layering_tests itself whose assertion message mentions the string.
            if path.ends_with("runtime/mod.rs") {
                continue;
            }
            let content = std::fs::read_to_string(&path).expect("read server file");
            for (idx, line) in content.lines().enumerate() {
                let trimmed = line.trim();
                if trimmed.starts_with("//") {
                    continue;
                }
                if trimmed.contains("crate::commands::") {
                    violations.push(format!("{}:L{}: {trimmed}", path.display(), idx + 1));
                }
            }
        }
        assert!(
            violations.is_empty(),
            "octos-server must never import upward from crate::commands:::\n{}",
            violations.join("\n")
        );
    }

    #[test]
    fn t22_octos_core_has_zero_os_io_regressions() {
        let core_src = workspace_root().join("crates/octos-core/src");
        let mut files = Vec::new();
        collect_rs_files(&core_src, &mut files);
        let mut violations = Vec::new();
        for path in files {
            let content = std::fs::read_to_string(&path).expect("read core file");
            let prod = content.split("#[cfg(test)]").next().unwrap_or(&content);
            for (idx, line) in prod.lines().enumerate() {
                let trimmed = line.trim();
                if trimmed.starts_with("//") {
                    continue;
                }
                if (trimmed.contains("std::fs::") && !trimmed.contains("std::fs::Metadata"))
                    || trimmed.contains("std::process::Command")
                {
                    violations.push(format!("{}:L{}: {trimmed}", path.display(), idx + 1));
                }
            }
        }
        assert!(
            violations.is_empty(),
            "octos-core must remain free of OS filesystem/process I/O:\n{}",
            violations.join("\n")
        );
    }

    #[test]
    fn t22_monolith_facades_remain_decomposed() {
        let root = workspace_root();
        let oup_facade = root.join("crates/octos-server/src/api/ui_protocol_transport.rs");
        let oup_loc = std::fs::read_to_string(&oup_facade)
            .expect("read ui_protocol_transport.rs")
            .lines()
            .count();
        assert!(
            oup_loc < 1_000,
            "ui_protocol_transport.rs facade must stay <1,000 LOC (found {oup_loc})"
        );

        let orch_dir = root.join("crates/octos-server/src/autonomy/agent_orchestrator");
        let orch_loc = std::fs::read_to_string(orch_dir.join("mod.rs"))
            .expect("read agent_orchestrator/mod.rs")
            .lines()
            .count();
        assert!(
            orch_loc < 1_500,
            "agent_orchestrator/mod.rs facade must stay <1,500 LOC (found {orch_loc})"
        );
        for sub in [
            "goal_engine.rs",
            "loop_engine.rs",
            "fleet_bridge.rs",
            "monitor_bridge.rs",
            "specialist_registry.rs",
            "rpc_adapter.rs",
        ] {
            assert!(
                orch_dir.join(sub).exists(),
                "expected decomposed orchestrator submodule {sub}"
            );
        }
    }
}

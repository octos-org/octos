//! Integration test: `octos serve` must reap its gateway children on SIGTERM
//! (#2086: a SIGINT-only shutdown watcher orphaned every auto-started gateway).
//! Drives the REAL octos binary: steady state, and a SIGTERM landing inside
//! the auto-start window (pins handler-registration-before-auto-start).
//! Unix-only (libc setsid/kill); serial CI step:
//! `cargo test -p octos-cli --features api --test serve_sigterm -- --test-threads=1`.

#[cfg(unix)]
#[path = "support/serve_process.rs"]
mod serve_process;

#[cfg(unix)]
#[allow(unsafe_code)]
mod serve_sigterm {
    use super::serve_process::{
        find_free_port, gateway_pids as gateway_orphan_pids, no_model_payload,
        read_dir_logs_concat, serial_guard, serve_command as base_serve_command,
        spawn_with_cleanup,
    };
    use std::process::Command;

    /// Add the environment needed by the SIGTERM scenarios to the base serve
    /// command (whose `setsid` makes `child.id()` the real octos PID).
    fn serve_command(port: u16, data_dir: &std::path::Path) -> Command {
        let mut cmd = base_serve_command(port, data_dir);
        cmd
            // A dummy key keeps the deepseek gateway child from crash-looping
            // before SIGTERM; nothing connects anywhere in this test.
            .env("DEEPSEEK_API_KEY", "sigterm-e2e-dummy")
            .env("OCTOS_HOME", data_dir)
            .env("RUST_LOG", "info")
            .env("OCTOS_NO_MODEL_DOWNLOAD", "1");
        cmd
    }

    /// Assert every gateway for `marker` is gone — and stays gone across a
    /// 3s settle (longer than the 2s auto-restart sleep), so a restart blip
    /// cannot fake a pass between two samples.
    fn assert_gateways_gone_and_stay_gone(marker: &str, phase: &str) {
        let drain_deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let mut orphans = gateway_orphan_pids(marker);
        while !orphans.is_empty() && std::time::Instant::now() < drain_deadline {
            std::thread::sleep(std::time::Duration::from_millis(300));
            orphans = gateway_orphan_pids(marker);
        }
        assert!(
            orphans.is_empty(),
            "gateway children survived serve's SIGTERM shutdown ({phase}): {orphans:?} (the #2086 orphan bug)"
        );
        let settle_deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < settle_deadline {
            std::thread::sleep(std::time::Duration::from_millis(300));
            orphans = gateway_orphan_pids(marker);
            assert!(
                orphans.is_empty(),
                "gateway children re-appeared after SIGTERM shutdown ({phase}): {orphans:?} — auto-restart blip"
            );
        }
    }

    /// Write `count` enabled deepseek profiles (with an LLM selection, the
    /// auto-start precondition) into `data_dir/profiles/`; nothing contacts
    /// the network.
    fn write_enabled_profiles(data_dir: &std::path::Path, prefix: &str, count: usize) {
        for i in 0..count {
            let profile_id = format!("{prefix}-{i}");
            std::fs::write(
                data_dir.join("profiles").join(format!("{profile_id}.json")),
                format!(
                    r#"{{"id":"{profile_id}","name":"sigterm probe {i}","enabled":true,"config":{{"llm":{{"primary":{{"family_id":"deepseek","model_id":"deepseek-chat"}}}},"env_vars":{{"DEEPSEEK_API_KEY":"sigterm-e2e-dummy"}},"plugins":{{"require_signed":true}}}},"created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z"}}"#
                ),
            )
            .unwrap();
        }
    }

    /// Wait for the serve child to exit and assert it exited via its
    /// shutdown path (exit code 0), not by signal.
    fn wait_for_clean_exit(child: &mut std::process::Child, data_dir: &std::path::Path) {
        let exit_deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let mut status = None;
        while std::time::Instant::now() < exit_deadline {
            match child.try_wait() {
                Ok(Some(s)) => {
                    status = Some(s);
                    break;
                }
                Ok(None) => std::thread::sleep(std::time::Duration::from_millis(200)),
                Err(e) => panic!("try_wait failed: {e}"),
            }
        }
        let stderr_log = std::fs::read_to_string(data_dir.join("stderr.log")).unwrap_or_default();
        let status = status.unwrap_or_else(|| {
            panic!("serve did not exit within 30s of SIGTERM; stderr:\n{stderr_log}")
        });
        #[cfg(unix)]
        let termsig = {
            use std::os::unix::process::ExitStatusExt;
            status.signal()
        };
        assert_eq!(
            status.code(),
            Some(0),
            "serve must run its shutdown path under SIGTERM (exit 0), not die by signal (signal={termsig:?}); stderr:\n{stderr_log}"
        );
    }

    /// Assert serve's tracing log recorded the `stop_all` cleanup, polling
    /// because the tracing writer's flush can trail process exit on a slow
    /// runner.
    fn assert_stop_all_logged(data_dir: &std::path::Path) {
        let log_dir = data_dir.join("logs");
        let marker_deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let mut tracing_log = read_dir_logs_concat(&log_dir);
        while !(tracing_log.contains("stopping all gateway child processes")
            || tracing_log.contains("gateways stopped"))
            && std::time::Instant::now() < marker_deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(200));
            tracing_log = read_dir_logs_concat(&log_dir);
        }
        assert!(
            (tracing_log.contains("stopping all gateway child processes")
                || tracing_log.contains("gateways stopped"))
                && no_model_payload(data_dir),
            "stop_all cleanup marker missing or model payload appeared; tracing:\n{tracing_log}"
        );
    }

    /// SIGTERM DURING the gateway auto-start window must also reap the
    /// gateways and stop starting the remaining ones. A test-only barrier
    /// holds the loop after the second real gateway startup, so the kill
    /// lands before axum::serve is polling.
    #[test]
    fn serve_sigterm_during_startup_reaps_gateways() {
        let _guard = serial_guard();
        let port = find_free_port();
        let data_dir =
            std::env::temp_dir().join(format!("octos_sigterm_startup_{}", std::process::id()));
        std::fs::create_dir_all(data_dir.join("profiles")).unwrap();

        let profile_prefix = format!("sigterm-startup-{}", std::process::id());
        write_enabled_profiles(&data_dir, &profile_prefix, 4);

        let mut cmd = serve_command(port, &data_dir);
        cmd.env(
            "OCTOS_TEST_GATEWAY_AUTO_START_GATE",
            format!("{profile_prefix}-1"),
        );
        let (marker, mut cleanup) = spawn_with_cleanup(cmd, &data_dir);
        run_startup_window_scenario(&marker, cleanup.child.as_mut().unwrap(), &data_dir);
        // Happy path: serve already exited and was waited inside the scenario.
        let _ = cleanup.child.take();
        drop(cleanup);
    }

    /// The startup-window scenario body (see the test above for why it
    /// exists). Split out for the same Drop-guard reason as
    /// `run_sigterm_scenario`.
    fn run_startup_window_scenario(
        marker: &str,
        child: &mut std::process::Child,
        data_dir: &std::path::Path,
    ) {
        // Boot barrier: the second gateway's real startup completed and the
        // auto-start loop is held before profile 3 (cannot slip on a
        // descheduled runner, unlike the old first-PID-plus-500ms check).
        let gate_dir = data_dir.join("test-gateway-auto-start-gate");
        let ready = gate_dir.join("ready");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(90);
        while !ready.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(
            ready.exists(),
            "second gateway did not reach the auto-start gate within 90s"
        );
        let gateways = gateway_orphan_pids(marker);
        assert_eq!(
            gateways.len(),
            2,
            "auto-start gate must observe exactly two live gateway children, got {gateways:?}"
        );

        // The act under test: real SIGTERM during auto-start, before axum is
        // polling. The production barrier waits for the actual shutdown latch
        // before the loop can advance to profile 3.
        let rc = unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
        assert_eq!(rc, 0, "kill(SIGTERM) failed");
        std::fs::write(gate_dir.join("release"), b"release\n").unwrap();

        // The gate releases only after the real shutdown latch is visible.
        // The next loop iteration must skip profiles 3–4, and the shutdown
        // future must fire immediately, well within the 30s window.
        wait_for_clean_exit(child, data_dir);

        // Every gateway that DID start must be gone — and stay gone.
        assert_gateways_gone_and_stay_gone(marker, "startup window");

        assert_stop_all_logged(data_dir);

        // Exactly the two gateways that completed before SIGTERM may start.
        // The gate makes profiles 3–4 unreachable after the latch, and the
        // explicit skip marker proves the production break was taken.
        let tracing_log = read_dir_logs_concat(&data_dir.join("logs"));
        let autostarts = tracing_log.matches("auto-starting gateway").count();
        assert_eq!(
            autostarts, 2,
            "auto-start loop must stop at the two pre-SIGTERM gateways; log:\n{tracing_log}"
        );
        let skip_markers = tracing_log
            .matches("stop signal latched during auto-start; skipping remaining gateways")
            .count();
        assert_eq!(
            skip_markers, 1,
            "latched-stop skip marker must appear exactly once after the second gateway; log:\n{tracing_log}"
        );
    }
}

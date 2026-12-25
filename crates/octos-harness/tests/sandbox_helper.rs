use std::process::Command;

use octos_harness::sandbox::SANDBOX_HELPER_ARG;

#[test]
fn sandbox_helper_rejects_malformed_args_before_cli_startup() {
    let bin = env!("CARGO_BIN_EXE_octos-chat");
    let out = Command::new(bin)
        .args([SANDBOX_HELPER_ARG, "--unknown-flag"])
        .output()
        .expect("spawn octos-chat helper");
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("octos sandbox helper"),
        "unexpected stderr: {stderr}"
    );
}

#[cfg(not(target_os = "linux"))]
#[test]
fn sandbox_helper_probe_linux_fails_cleanly_on_non_linux() {
    let bin = env!("CARGO_BIN_EXE_octos-chat");
    let out = Command::new(bin)
        .args([SANDBOX_HELPER_ARG, "--probe-linux"])
        .output()
        .expect("spawn octos-chat helper");
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("only supported on Linux"),
        "unexpected stderr: {stderr}"
    );
}

#[cfg(not(target_os = "windows"))]
#[test]
fn sandbox_helper_probe_windows_fails_cleanly_on_non_windows() {
    let bin = env!("CARGO_BIN_EXE_octos-chat");
    let out = Command::new(bin)
        .args([SANDBOX_HELPER_ARG, "--probe-windows"])
        .output()
        .expect("spawn octos-chat helper");
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("only supported on Windows"),
        "unexpected stderr: {stderr}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn linux_landlock_helper_confines_filesystem_env_and_network() {
    let bin = env!("CARGO_BIN_EXE_octos-chat");

    let probe = Command::new(bin)
        .args([SANDBOX_HELPER_ARG, "--probe-linux"])
        .output()
        .expect("spawn --probe-linux");
    if !probe.status.success() {
        // Skip enforcement assertions only when the host kernel lacks Landlock/seccomp.
        return;
    }

    let ws = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let fake_home = tempfile::tempdir().unwrap();
    let ssh_dir = fake_home.path().join(".ssh");
    std::fs::create_dir_all(&ssh_dir).unwrap();
    let secret_file = ssh_dir.join("id_rsa");
    std::fs::write(&secret_file, "top-secret-key").unwrap();

    let scratch = tempfile::Builder::new()
        .prefix("octos-sandbox-test-")
        .tempdir_in("/tmp")
        .unwrap();

    // 1. Inside workspace + scratch works, and secret env vars are stripped.
    let ok = Command::new(bin)
        .env("HOME", fake_home.path())
        .env("OPENAI_API_KEY", "sk-must-not-leak")
        .args([
            SANDBOX_HELPER_ARG,
            "--workspace",
            ws.path().to_str().unwrap(),
            "--cwd",
            ws.path().to_str().unwrap(),
            "--scratch",
            scratch.path().to_str().unwrap(),
            "--",
            "echo ok > inside.txt && echo tmp > \"$TMPDIR/t.txt\" && cat inside.txt && printf 'key=%s' \"$OPENAI_API_KEY\"",
        ])
        .output()
        .unwrap();
    assert!(
        ok.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let stdout = String::from_utf8_lossy(&ok.stdout);
    assert!(stdout.contains("ok"), "{stdout}");
    assert!(stdout.contains("key="), "{stdout}");
    assert!(!stdout.contains("sk-must-not-leak"), "{stdout}");

    // 2. Writing outside workspace is denied by Landlock.
    let escape_file = outside.path().join("escape.txt");
    let write_out = Command::new(bin)
        .env("HOME", fake_home.path())
        .args([
            SANDBOX_HELPER_ARG,
            "--workspace",
            ws.path().to_str().unwrap(),
            "--cwd",
            ws.path().to_str().unwrap(),
            "--scratch",
            scratch.path().to_str().unwrap(),
            "--",
            &format!("touch '{}'", escape_file.display()),
        ])
        .output()
        .unwrap();
    assert!(!write_out.status.success());
    assert!(!escape_file.exists());

    // 3. Reading sensitive files under $HOME is denied by Landlock.
    let read_secret = Command::new(bin)
        .env("HOME", fake_home.path())
        .args([
            SANDBOX_HELPER_ARG,
            "--workspace",
            ws.path().to_str().unwrap(),
            "--cwd",
            ws.path().to_str().unwrap(),
            "--scratch",
            scratch.path().to_str().unwrap(),
            "--",
            &format!("cat '{}'", secret_file.display()),
        ])
        .output()
        .unwrap();
    assert!(!read_secret.status.success());
    assert!(!String::from_utf8_lossy(&read_secret.stdout).contains("top-secret-key"));

    // 3b. Reading /proc/$PPID/environ (or /proc/self/environ) is denied by Landlock (/proc omitted).
    let read_proc_env = Command::new(bin)
        .env("HOME", fake_home.path())
        .args([
            SANDBOX_HELPER_ARG,
            "--workspace",
            ws.path().to_str().unwrap(),
            "--cwd",
            ws.path().to_str().unwrap(),
            "--scratch",
            scratch.path().to_str().unwrap(),
            "--",
            &format!("cat /proc/{}/environ", std::process::id()),
        ])
        .output()
        .unwrap();
    assert!(
        !read_proc_env.status.success(),
        "Landlock must block reading parent /proc/<pid>/environ"
    );

    // 3c. Signaling parent PID or broadcast kill(-1) is blocked by seccomp across all kernels.
    let kill_parent = Command::new(bin)
        .env("HOME", fake_home.path())
        .args([
            SANDBOX_HELPER_ARG,
            "--workspace",
            ws.path().to_str().unwrap(),
            "--cwd",
            ws.path().to_str().unwrap(),
            "--scratch",
            scratch.path().to_str().unwrap(),
            "--",
            &format!("kill -0 {}", std::process::id()),
        ])
        .output()
        .unwrap();
    assert!(
        !kill_parent.status.success(),
        "seccomp must block signaling parent PID"
    );
    let kill_broadcast = Command::new(bin)
        .env("HOME", fake_home.path())
        .args([
            SANDBOX_HELPER_ARG,
            "--workspace",
            ws.path().to_str().unwrap(),
            "--cwd",
            ws.path().to_str().unwrap(),
            "--scratch",
            scratch.path().to_str().unwrap(),
            "--",
            "kill -0 -1",
        ])
        .output()
        .unwrap();
    assert!(
        !kill_broadcast.status.success(),
        "seccomp must block broadcast kill(-1)"
    );
    if std::path::Path::new("/usr/bin/python3").is_file() {
        let tgkill_parent = Command::new(bin)
            .env("HOME", fake_home.path())
            .args([
                SANDBOX_HELPER_ARG,
                "--workspace",
                ws.path().to_str().unwrap(),
                "--cwd",
                ws.path().to_str().unwrap(),
                "--scratch",
                scratch.path().to_str().unwrap(),
                "--",
                &format!(
                    "/usr/bin/python3 -c \"import ctypes, sys; libc=ctypes.CDLL(None); ppid={}; sys.exit(0 if libc.syscall({}, ppid, ppid, 0)==0 else 1)\"",
                    std::process::id(),
                    libc::SYS_tgkill
                ),
            ])
            .output()
            .unwrap();
        assert!(
            !tgkill_parent.status.success(),
            "seccomp must block tgkill($PPID, $PPID, 0)"
        );
    }

    // 4. Rejects cwd outside workspace before exec.
    let bad_cwd = Command::new(bin)
        .args([
            SANDBOX_HELPER_ARG,
            "--workspace",
            ws.path().to_str().unwrap(),
            "--cwd",
            outside.path().to_str().unwrap(),
            "--",
            "echo should-not-run",
        ])
        .output()
        .unwrap();
    assert!(!bad_cwd.status.success());

    // 5. Outbound network is blocked by seccomp when --allow-network is not passed.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    if std::path::Path::new("/usr/bin/python3").is_file() {
        let net_out = Command::new(bin)
            .args([
                SANDBOX_HELPER_ARG,
                "--workspace",
                ws.path().to_str().unwrap(),
                "--cwd",
                ws.path().to_str().unwrap(),
                "--scratch",
                scratch.path().to_str().unwrap(),
                "--",
                &format!(
                    "/usr/bin/python3 -c \"import socket; s=socket.socket(); s.connect(('127.0.0.1',{port}))\""
                ),
            ])
            .output()
            .unwrap();
        assert!(
            !net_out.status.success(),
            "expected seccomp to block AF_INET socket to 127.0.0.1:{port}"
        );
    }
}

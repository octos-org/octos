use std::process::Command;

use octos_harness::sandbox::SANDBOX_HELPER_ARG;

#[test]
fn octos_binary_dispatches_sandbox_helper_before_clap() {
    let bin = env!("CARGO_BIN_EXE_octos");
    let out = Command::new(bin)
        .args([SANDBOX_HELPER_ARG, "--unknown-flag"])
        .output()
        .expect("spawn octos helper");
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("octos sandbox helper"),
        "expected sandbox helper stderr, got: {stderr}"
    );
}

#[cfg(not(target_os = "linux"))]
#[test]
fn sandbox_helper_probe_linux_fails_cleanly_on_non_linux() {
    let bin = env!("CARGO_BIN_EXE_octos");
    let out = Command::new(bin)
        .args([SANDBOX_HELPER_ARG, "--probe-linux"])
        .output()
        .expect("spawn octos helper");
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
    let bin = env!("CARGO_BIN_EXE_octos");
    let out = Command::new(bin)
        .args([SANDBOX_HELPER_ARG, "--probe-windows"])
        .output()
        .expect("spawn octos helper");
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
    let bin = env!("CARGO_BIN_EXE_octos");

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

    // 3b. Reading /proc/$PPID/environ is denied by Landlock (/proc omitted).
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

    // 3c. Signaling parent PID, PID 1 (Docker octos serve), broadcast kill(-1), sibling
    // same-UID processes, or abstract Unix sockets is blocked across all Linux kernels.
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
    let kill_pid1 = Command::new(bin)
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
            "kill -0 1",
        ])
        .output()
        .unwrap();
    assert!(
        !kill_pid1.status.success(),
        "seccomp must block signaling PID 1"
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
    let mut sibling = Command::new("sleep").arg("30").spawn().unwrap();
    let sibling_pid = sibling.id();
    let kill_sibling = Command::new(bin)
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
            &format!("kill -0 {sibling_pid}"),
        ])
        .output()
        .unwrap();
    let _ = sibling.kill();
    let _ = sibling.wait();
    assert!(
        !kill_sibling.status.success(),
        "seccomp/Landlock must block signaling sibling same-UID process"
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
            "seccomp/Landlock must block tgkill($PPID, $PPID, 0)"
        );

        // `setpgid(0, $PPID)` must fail on all Linux kernels (seccomp on <6.12, cross-session on >=6.12).
        let setpgid_bypass = Command::new(bin)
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
                    "/usr/bin/python3 -c \"import os, sys\ntry:\n os.setpgid(0, {})\n sys.exit(0)\nexcept OSError:\n sys.exit(1)\"",
                    std::process::id()
                ),
            ])
            .output()
            .unwrap();
        assert!(
            !setpgid_bypass.status.success(),
            "seccomp/session isolation must block setpgid(0, $PPID)"
        );

        // Async-I/O signal targeting (fcntl F_SETOWN/F_SETSIG/O_ASYNC & ioctl FIOASYNC),
        // controlling-TTY injection (ioctl TIOCSTI), and non-allowlisted socket families
        // (AF_SMC = 43 transparent TCP fallback) must all fail with EPERM across all kernels.
        let fcntl_ioctl_smc = Command::new(bin)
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
                    concat!(
                        "/usr/bin/python3 -c \"",
                        "import errno, fcntl, os, socket, struct, sys\n",
                        "r, w = os.pipe()\n",
                        "for fn in (\n",
                        "    lambda: fcntl.fcntl(r, {f_setown}, {ppid}),\n",
                        "    lambda: fcntl.fcntl(r, 15, struct.pack('ii', 1, {ppid})),\n",
                        "    lambda: fcntl.fcntl(r, 10, 15),\n",
                        "    lambda: fcntl.fcntl(r, {f_setfl}, {o_async}),\n",
                        "    lambda: fcntl.ioctl(r, 0x8901, struct.pack('i', {ppid})),\n",
                        "    lambda: fcntl.ioctl(r, 0x8902, struct.pack('i', {ppid})),\n",
                        "    lambda: fcntl.ioctl(r, {fioasync}, struct.pack('i', 1)),\n",
                        "    lambda: fcntl.ioctl(r, {tiocsti}, b'x'),\n",
                        "    lambda: fcntl.ioctl(r, {tioclinux}, b'\\x00'),\n",
                        "    lambda: socket.socket(43, socket.SOCK_STREAM, 0),\n",
                        "):\n",
                        "    try:\n",
                        "        fn()\n",
                        "        sys.exit(2)\n",
                        "    except OSError as e:\n",
                        "        if e.errno != errno.EPERM:\n",
                        "            sys.exit(3)\n",
                        "sys.exit(0)\""
                    ),
                    f_setown = libc::F_SETOWN,
                    ppid = std::process::id(),
                    f_setfl = libc::F_SETFL,
                    o_async = libc::O_ASYNC,
                    fioasync = libc::FIOASYNC,
                    tiocsti = libc::TIOCSTI,
                    tioclinux = libc::TIOCLINUX,
                ),
            ])
            .output()
            .unwrap();
        assert!(
            fcntl_ioctl_smc.status.success(),
            "fcntl(F_SETOWN/F_SETSIG/O_ASYNC), ioctl(FIOASYNC/TIOCSTI), and socket(AF_SMC) must all return EPERM; code={:?} stderr={}",
            fcntl_ioctl_smc.status.code(),
            String::from_utf8_lossy(&fcntl_ioctl_smc.stderr)
        );

        // On x86_64, x32 ABI syscall numbers (`0x4000_0000 | nr`) must be rejected with EPERM
        // by seccomp before kernel dispatch (never ENOSYS or Allow).
        #[cfg(target_arch = "x86_64")]
        {
            let x32_probe = Command::new(bin)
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
                        "/usr/bin/python3 -c \"import ctypes, errno, sys; libc=ctypes.CDLL(None, use_errno=True); rc=libc.syscall(0x40000000 | {}, 2, 1, 0); err=ctypes.get_errno(); sys.exit(0 if rc == -1 and err == errno.EPERM else 2)\"",
                        libc::SYS_socket
                    ),
                ])
                .output()
                .unwrap();
            assert!(
                x32_probe.status.success(),
                "x86_64 seccomp must reject x32 ABI syscalls with EPERM; code={:?} stderr={}",
                x32_probe.status.code(),
                String::from_utf8_lossy(&x32_probe.stderr)
            );
        }

        // Abstract Unix socket escape (both STREAM socket() and DGRAM socketpair() -> sendto()) must be blocked.
        let abstract_name = format!("octos-test-abstract-{}", std::process::id());
        let mut abstract_server = Command::new("/usr/bin/python3")
            .args([
                "-c",
                &format!(
                    "import socket, time; s=socket.socket(socket.AF_UNIX, socket.SOCK_STREAM); s.bind('\\0{abstract_name}'); s.listen(1); time.sleep(5)"
                ),
            ])
            .spawn()
            .unwrap();
        let abstract_dgram_name = format!("octos-test-dgram-{}", std::process::id());
        let mut abstract_dgram_server = Command::new("/usr/bin/python3")
            .args([
                "-c",
                &format!(
                    "import socket, time; s=socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM); s.bind('\\0{abstract_dgram_name}'); time.sleep(5)"
                ),
            ])
            .spawn()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(120));
        let abstract_client = Command::new(bin)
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
                    "/usr/bin/python3 -c \"import socket; s=socket.socket(socket.AF_UNIX, socket.SOCK_STREAM); s.connect('\\0{abstract_name}')\""
                ),
            ])
            .output()
            .unwrap();
        let abstract_dgram_client = Command::new(bin)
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
                    "/usr/bin/python3 -c \"import socket; a,b=socket.socketpair(socket.AF_UNIX, socket.SOCK_DGRAM); a.sendto(b'hi', '\\0{abstract_dgram_name}')\""
                ),
            ])
            .output()
            .unwrap();
        let _ = abstract_server.kill();
        let _ = abstract_server.wait();
        let _ = abstract_dgram_server.kill();
        let _ = abstract_dgram_server.wait();
        assert!(
            !abstract_client.status.success(),
            "seccomp/Landlock must block connecting to host abstract STREAM Unix sockets"
        );
        assert!(
            !abstract_dgram_client.status.success(),
            "seccomp/Landlock must block socketpair(AF_UNIX, SOCK_DGRAM) -> abstract Unix socket sendto"
        );

        // Anonymous SOCK_STREAM socketpair intra-process IPC still works cleanly.
        let stream_pair_ok = Command::new(bin)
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
                "/usr/bin/python3 -c \"import socket; a,b=socket.socketpair(socket.AF_UNIX, socket.SOCK_STREAM); a.sendall(b'ok'); assert b.recv(2)==b'ok'\"",
            ])
            .output()
            .unwrap();
        assert!(
            stream_pair_ok.status.success(),
            "anonymous SOCK_STREAM socketpair should remain usable: {}",
            String::from_utf8_lossy(&stream_pair_ok.stderr)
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

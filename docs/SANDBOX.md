# Command Sandbox (`next` / Octos 3.0)

`crates/octos-harness/src/sandbox.rs` confines shell commands invoked by `exec_command` when `sandbox = true`.
File tools (`read_file`, `write_file`, `edit_file`, `apply_patch`, `search`) independently enforce canonical workspace containment and reject symlink escapes.

## Fail-Closed Default

When `sandbox = true`, Octos **fails closed by default**: if no OS sandbox backend is available on the host, `exec_command` returns an error instead of silently executing an unsandboxed shell.

To explicitly opt out when running inside an already-isolated external environment (such as a dedicated container or benchmark harness):
- Pass `--dangerously-bypass-approvals-and-sandbox` (sets `sandbox = false`), or
- Set `OCTOS_SANDBOX_STRICT=0` (`false`, `no`, or `off`), which emits a stderr warning on every unsandboxed fallback invocation.

## Platform Backends

| Platform | Selection Order | Enforcement |
|---|---|---|
| **Linux** | 1. `bwrap` (bubblewrap)<br>2. Self-reexec Landlock (`ABI::V6`, best-effort) + seccomp-bpf (`__octos-sandbox-exec`) | Mount/PID/network namespaces (`--unshare-all`, `--new-session`, RO system mounts, RW workspace, tmpfs `/tmp`); or kernel Landlock FS rules (omitting `$HOME`, `/proc`, and `/dev/tty`, stripping `AccessFs::IoctlDev` on devices, per-invocation `0o700` scratch dir) + seccomp-bpf filter. Across **all** Linux kernels, seccomp blocks `x86_64` x32 ABI syscalls (`nr >= 0x4000_0000`), enforces a strict `SYS_socket` address-family allowlist (blocking all socket families including `AF_SMC` when network is disabled on `< 6.12`, allowing only `AF_UNIX` on `>= 6.12` without network, and `AF_INET`/`AF_INET6` when `--allow-network` is passed), restricts `SYS_socketpair` to `AF_UNIX`, blocks `SYS_fcntl` async-I/O signal targeting (`F_SETOWN`, `F_SETOWN_EX`, `F_SETSIG`, `F_SETFL \| O_ASYNC`), and blocks `SYS_ioctl` TTY injection (`TIOCSTI`, `TIOCLINUX`) and async signal ioctls (`FIOSETOWN`, `SIOCSPGRP`, `FIOASYNC`). On Linux `>= 6.12`, Landlock `ABI::V6` natively enforces `Scope::Signal` and `Scope::AbstractUnixSocket` (with defense-in-depth `SYS_kill` blocks on `1` and `-1`, while intra-sandbox child `raise()`/`abort()` work natively). On Linux `< 6.12` (where V6 scopes are unavailable), the helper establishes an isolated process group (`setsid`/`setpgid`) before installing seccomp, blocks `SYS_setpgid`, restricts `SYS_kill` strictly to `{self, -self}` (never `0`, PID `1`, `-1`, `$PPID`, or sibling same-UID processes), blocks `SYS_tgkill(tgid != self)` (note: this also restricts child-process `raise()`/`abort()` on `< 6.12`), restricts `SYS_socketpair(AF_UNIX, ...)` to `SOCK_STREAM` only, and blocks `SYS_bind` when network is disabled. |
| **macOS** | `/usr/bin/sandbox-exec` (Seatbelt SBPL) | `(deny default)` profile allowing RW only inside workspace + validated scoped temp dir, blocking outbound network, denying `/dev/tty` and `/dev/tty*` read/write/ioctl (hardening against `TIOCSTI`), and denying reads/writes to sensitive dirs (`~/.octos`, `~/.ssh`, `~/.aws`, `~/.gnupg`, etc.). |
| **Windows** | Self-reexec AppContainer (`rappct`, `__octos-sandbox-exec`) | Restricted AppContainer token with RWX ACLs scoped to workspace + dedicated scratch dir, outbound network blocked by default, kill-on-close Job Object. |
| **Other / Unavailable** | Fails closed (`SandboxMode::Unavailable`) | Errors unless `OCTOS_SANDBOX_STRICT=0` or `sandbox = false`. |

## Single-Binary Self-Reexec Dispatch

`octos` (`crates/octos-cli/src/main.rs`) calls `octos_harness::sandbox::maybe_run_sandbox_helper()` as the **very first statement in `main()`**, before Tokio runtime startup or CLI parsing, so Landlock `restrict_self` and seccomp filters execute in a clean single-threaded process.

## Environment Hygiene

Spawned agent shells strip secret credential variables (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `GEMINI_API_KEY`, `GOOGLE_API_KEY`, `OASP_API_KEY`, `OCTOS_API_KEY`, `AWS_*`, `DATABASE_URL`, `GITHUB_TOKEN`, `GH_TOKEN`, heuristic secret keys) and code-injection variables (`LD_PRELOAD`, `DYLD_*`, etc.). Confined shells additionally strip runtime path injection variables (`LD_LIBRARY_PATH`, `PYTHONPATH`, `RUBYLIB`, `NODE_OPTIONS`, `JAVA_TOOL_OPTIONS`).

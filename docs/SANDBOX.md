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
| **Linux** | 1. `bwrap` (bubblewrap)<br>2. Self-reexec Landlock (`ABI::V6`, best-effort) + seccomp-bpf (`__octos-sandbox-exec`) | Mount/PID/network namespaces (`--unshare-all`, RO system mounts, RW workspace, tmpfs `/tmp`); or kernel Landlock FS rules (omitting `$HOME` and `/proc`, per-invocation `0o700` scratch dir) + seccomp syscall/socket (`AF_INET`/`AF_INET6`/`AF_PACKET`/`AF_VSOCK`/`AF_NETLINK`) filter. On Linux `>= 6.12`, Landlock `ABI::V6` natively enforces `Scope::Signal` and `Scope::AbstractUnixSocket` (with defense-in-depth `SYS_kill` blocks on `1`, `-1`, `$PPID`, `-$PPID`, `-$PARENT_PGID`, while intra-sandbox child `raise()`/`abort()` work natively). On Linux `< 6.12` (where V6 scopes are unavailable), seccomp additionally enforces a strict `SYS_kill` allowlist (`{0, self, -self}` — blocking PID 1, `-1`, `$PPID`, and all sibling same-UID processes), `SYS_tgkill(tgid != self)`, and `SYS_socket(AF_UNIX)` (keeping `SYS_socketpair` allowed) to prevent cross-process signal and abstract Unix socket escapes. |
| **macOS** | `/usr/bin/sandbox-exec` (Seatbelt SBPL) | `(deny default)` profile allowing RW only inside workspace + validated scoped temp dir, blocking outbound network and reads/writes to sensitive dirs (`~/.octos`, `~/.ssh`, `~/.aws`, `~/.gnupg`, etc.). |
| **Windows** | Self-reexec AppContainer (`rappct`, `__octos-sandbox-exec`) | Restricted AppContainer token with RWX ACLs scoped to workspace + dedicated scratch dir, outbound network blocked by default, kill-on-close Job Object. |
| **Other / Unavailable** | Fails closed (`SandboxMode::Unavailable`) | Errors unless `OCTOS_SANDBOX_STRICT=0` or `sandbox = false`. |

## Single-Binary Self-Reexec Dispatch

`octos` (`crates/octos-cli/src/main.rs`) calls `octos_harness::sandbox::maybe_run_sandbox_helper()` as the **very first statement in `main()`**, before Tokio runtime startup or CLI parsing, so Landlock `restrict_self` and seccomp filters execute in a clean single-threaded process.

## Environment Hygiene

Spawned agent shells strip secret credential variables (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `GEMINI_API_KEY`, `GOOGLE_API_KEY`, `OASP_API_KEY`, `OCTOS_API_KEY`, `AWS_*`, `DATABASE_URL`, `GITHUB_TOKEN`, `GH_TOKEN`, heuristic secret keys) and code-injection variables (`LD_PRELOAD`, `DYLD_*`, etc.). Confined shells additionally strip runtime path injection variables (`LD_LIBRARY_PATH`, `PYTHONPATH`, `RUBYLIB`, `NODE_OPTIONS`, `JAVA_TOOL_OPTIONS`).

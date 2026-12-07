# Security Architecture

octos multi-tenant AI agent gateway security reference. Last updated: 2026-11-02.

---

## 1. Threat Model

octos runs multiple AI agent profiles on a single host, each with access to shell execution, file I/O, web requests, and LLM APIs.

**Same-host trust model:** users and profiles on the same machine are mutually trusted. OS process separation, per-profile directories, and protocol profile/scope checks provide correct routing and state ownership, not filesystem confidentiality. A same-host user can read another profile's session files through `read_file`, shell commands, or a shared workspace/cwd, and `session/open` does not turn a cwd into a security boundary. Solo and same-host gateway deployments do not promise multi-user content isolation.

The remaining threat model concerns external attackers and untrusted inputs: revoked or forged credentials, browser origins, prompt-driven tool use, SSRF, secret exfiltration, and host compromise. Optional OS/container isolation for deployments with different trust domains is discussed in §5, but is not a same-host product guarantee.

| Threat | Vector | Impact |
|--------|--------|--------|
| **Prompt injection** | Malicious user input causes the LLM to invoke dangerous tools | Arbitrary code execution, data exfiltration |
| **Tool abuse** | LLM-generated shell commands (`rm -rf /`, fork bombs, `dd`) | Host compromise, DoS |
| **Path traversal** | `../../etc/passwd` in tool arguments | Escape from working directory |
| **Symlink escape** | Symlink inside cwd points to `/etc/shadow` | Read/write outside sandbox |
| **SSRF** | `web_fetch` / `browser` to `169.254.169.254` or `localhost` | Cloud metadata theft, internal service access |
| **Secret leakage** | API keys in env vars leak into LLM context or tool output | Credential exposure |
| **Plugin tampering** | Modified plugin binary executed after manifest verification | Arbitrary code execution |
| **MCP tool shadowing** | Remote MCP server registers a tool named `shell` | Core tool replacement |
| **Env injection** | `LD_PRELOAD` or `NODE_OPTIONS` passed to child processes | Library injection, code execution |
| **Webhook spoofing** | Forged requests to `/webhook/feishu/{id}` or `/webhook/twilio/{id}` | Unauthorized message injection |
| **Admin API abuse** | Unauthorized access to profile management endpoints | Full platform control |

---

## 2. Security Boundary Classification

Not all defensive layers provide equal guarantees. This table classifies each layer as a **hard boundary** (kernel/crypto-enforced, not bypassable by application bugs) or a **soft boundary** (defense-in-depth, best-effort, bypassable by a determined attacker).

| Layer | Type | Enforcement | Bypass Resistance |
|-------|------|-------------|-------------------|
| **Sandbox** (bwrap, sandbox-exec, Docker, Windows AppContainer) | Hard | Kernel namespaces / SBPL / container / AppContainer | Requires kernel exploit |
| **SSRF filter** (`octos_research::net`) | Hard | DNS resolution + IP validation, fail-closed | Requires DNS rebinding race or redirect bypass (see known gaps) |
| **`O_NOFOLLOW` file I/O** | Hard | Kernel (atomic open flag) | No known bypass |
| **`BLOCKED_ENV_VARS`** | Hard | Process environment (set before exec) | Requires parent process compromise |
| **Tool Policy** (allow/deny lists) | Hard | Application (deny-wins, checked at dispatch) | Requires code bug in policy enforcement |
| **Auth middleware** (token, constant-time compare) | Hard | Application + crypto | Requires token leak or code bug |
| **Docker `--cap-drop ALL`, `--no-new-privileges`** | Hard | Kernel capabilities | Requires kernel exploit |
| **Plugin SHA-256 verification** | Hard | Crypto (verified copy executed) | Requires SHA-256 collision |
| **`SafePolicy`** (command deny list) | **Soft** | Regex on normalized string | **Trivially bypassed** — shell metacharacters, variable expansion, encoding tricks, any command not on the short list. See `policy.rs` doc comment. |
| **Prompt guard** (`prompt_guard.rs`) | **Soft** | Regex on plaintext | **Trivially bypassed** — base64, URL encoding, HTML entities, Unicode homoglyphs, zero-width chars, RTL overrides. See module doc comment. |
| **`resolve_path()`** (path containment) | Soft | Application (normalize + prefix check) | Requires code bug, but not kernel-enforced. Defense-in-depth behind sandbox. |

**Key takeaway:** Do not rely on `SafePolicy` or `prompt_guard` to stop a determined attacker. They catch accidental or naive attempts. The sandbox, tool policy, and SSRF filter are the real security boundaries.

---

## 3. Architecture Layers

### 3.1 Session Isolation

Session isolation operates at three levels: **profile** (OS process), **user** (per-actor `SessionHandle` + directory), and **session** (JSONL file). These are logical state-ownership boundaries, not confidentiality boundaries between mutually trusted same-host users.

#### Profile-level isolation (OS process boundary)

Each profile runs as a separate gateway child process with its own `data_dir` (typically `~/.octos/profiles/{id}/`). Profiles share no in-process state. Cross-profile file access is still possible for processes running as the same OS identity and is accepted under the same-host trust model; process separation limits shared-state bugs rather than preventing content reads.

#### User-level isolation (per-actor SessionHandle)

Within a profile, each user (identified by `channel:chat_id`) gets a dedicated `SessionActor` — a long-lived tokio task with its own inbox (`mpsc` channel). Each `SessionActor` owns a `SessionHandle` wrapped in `Arc<Mutex<SessionHandle>>`, scoped to that user's data only.

**Previous design**: All `SessionActor`s shared a single `Arc<Mutex<SessionManager>>`. This created cross-user contention and a shared-state bottleneck. The current design eliminates all cross-user lock contention — each actor's mutex protects only its own session data.

**Per-user directory layout**:
```
{data_dir}/
  users/
    telegram%3A12345/          # percent-encoded base_key (channel:chat_id)
      sessions/
        default.jsonl          # default session
        research.jsonl         # topic-specific session (#research)
    feishu%3A67890/
      sessions/
        default.jsonl
```

**SessionKey construction** (`octos-core/src/types.rs`): Keys are `{channel}:{chat_id}` (e.g., `telegram:12345`), optionally with topic suffix `#research`. The `base_key` (without topic) determines the user directory. Session filenames are percent-encoded with an FNV-1a hash suffix on truncation to prevent collisions.

**Backward compatibility**: `SessionHandle::open()` tries the new per-user path first, then falls back to the legacy flat path (`{data_dir}/sessions/{encoded_key}.jsonl`). On successful legacy load, the file is auto-migrated to the new path and the old file is removed.

#### Session-level isolation (JSONL store)

Each session is an independent JSONL store (an active file plus sealed `<name>.segments/` segments) with the following protections:

- Bounded memory without a size cliff: the active file seals into 8 MiB segments (`OCTOS_SESSION_SEGMENT_BYTES`), and loads read at most `OCTOS_SESSION_LOAD_BUDGET_BYTES` (32 MiB, 0 = unlimited) of newest-first history.
- Atomic write-then-rename for crash safety.
- No cross-session file access — `SessionHandle` only reads/writes within its `sessions_dir`.

#### Speculative overflow isolation

When queue mode is `speculative`, overflow tasks run as spawned tokio tasks within the same `SessionActor`, sharing the actor's `Arc<Mutex<SessionHandle>>`. The per-actor mutex serializes writes, preventing concurrent corruption. Overflow tasks do NOT create new actors or access other users' data.

**Limitation**: User isolation is directory-based and actor-scoped, not kernel-enforced. A shell in one session can read another user's directory within the same profile. Under the same-host trust model this is not treated as a confidentiality violation; sandbox policy still limits unintended writes and external attack paths. Kernel-enforced isolation is optional for different trust domains (§5.2).

#### Per-user workspace isolation (tool file access)

Each user gets a dedicated workspace directory for tool execution:

```
{data_dir}/
  users/
    telegram%3A12345/
      sessions/           # session history (JSONL)
      workspace/          # tool cwd — read_file, write_file, shell, etc.
        src/
        output.txt
    telegram%3A67890/
      sessions/
      workspace/
```

**Two-layer enforcement**:

1. **Application-level** (file tools): `resolve_path(base_dir, user_path)` checks that all paths stay within the per-user `workspace/` directory. Tools `read_file`, `write_file`, `edit_file`, `diff_edit`, `glob`, `grep`, `list_dir`, `git` all use this `base_dir`.

2. **Kernel-level** (shell tool on macOS): `sandbox-exec` SBPL restricts `file-write*` to `(subpath "{user_workspace}")`. The macOS kernel enforces this — even if the LLM generates a shell command writing to another user's workspace, the kernel denies it.

**Implementation** (`session_actor.rs`): `ActorFactory::spawn()` creates a per-user workspace path from the session key's `base_key`, then calls `ToolRegistry::rebind_cwd()` which re-registers all cwd-bound tools with the new path while preserving non-cwd tools (web_search, browser, MCP, plugins).

**Remaining limitations of per-user workspace isolation**:

1. **`file-read*` is globally allowed in SBPL** — the macOS sandbox allows reading any file on disk. Restricting reads to only the user workspace would break shell commands that need system binaries (`/usr/bin/*`, `/Library/*`). A tighter SBPL could allowlist system paths: `(allow file-read* (subpath "{user_workspace}")) (allow file-read* (subpath "/usr")) (allow file-read* (subpath "/bin")) ...` but this is fragile across macOS versions.

2. **Network is shared** — all users share the same network stack. Per-user network isolation requires containers (Docker with `--network none` per container) and is not achievable via `sandbox-exec` alone.

3. **Process visibility** — user A's shell can observe user B's processes via `ps`. macOS `sandbox-exec` does not support PID namespace isolation (unlike Linux bubblewrap `--unshare-pid`). Requires containers for process-level isolation.

### 3.2 File I/O Safety

The `/api/files` responses sandbox untrusted uploaded and delivered SVG files,
including top-level navigation, with scripts disabled and an opaque origin.
The response CSP also blocks external resources while permitting inline styles
and data images. `nosniff` and `no-referrer` complement this boundary. Normal
image previews, PDF viewers and file bytes remain available; applications needing an
interactive HTML/JavaScript preview must use the separate preview surface.

`resolve_path()` in `octos-agent/src/tools/mod.rs`:

1. **Rejects absolute paths** -- user-provided paths must be relative.
2. **Normalizes `..` components** without filesystem access (`normalize_path`).
3. **Verifies containment** -- resolved path must `starts_with(base_dir)`.

Symlink protection uses two layers:
- **`reject_symlink()`**: Async metadata check (used for directory operations like `list_dir`).
- **`read_no_follow()` / `write_no_follow()`**: Atomic rejection via `O_NOFOLLOW` flag on Unix. Opens the file with `libc::O_NOFOLLOW`, which returns `ELOOP` if the path is a symlink. This eliminates the TOCTOU race between check and open.

On non-Unix platforms, a fallback `symlink_metadata()` check is used (TOCTOU window exists but is narrow).

### 3.3 Sandbox Backends

Four sandbox backends, selectable via `SandboxConfig`:

- `octos-agent/src/sandbox/{bwrap,macos,docker,windows}.rs` — agent-side launcher logic
- `crates/octos-sandbox/src/main.rs` — Windows AppContainer helper binary (built on `rappct`)

**Bubblewrap (Linux)**:
- Read-only bind mounts for `/usr`, `/lib`, `/bin`, `/sbin`, `/etc`.
- Read-write bind for the working directory only.
- `--tmpfs /tmp`, minimal `/dev`, `/proc`.
- `--unshare-pid`, `--die-with-parent`.
- `--unshare-net` when `allow_network` is false.

**macOS sandbox-exec**:
- SBPL profile: `(deny default)` base policy.
- `(allow file-write*)` scoped to `(subpath "{cwd}")`, `/private/tmp`, `/private/var/folders`. With per-user workspace isolation, `{cwd}` is the user's own workspace directory (`{data_dir}/users/{base_key}/workspace/`), so write access is kernel-restricted to that user's files.
- `(allow file-read*)` globally (read-only access to system). See §3.1 limitation #1 for discussion.
- Path injection prevention: rejects paths containing control chars (`< 0x20`, `0x7F`), parentheses, backslash, and double-quote -- all SBPL metacharacters. Fails closed (error, not unsandboxed execution).

**Windows AppContainer**:
- Wraps the child in a per-process AppContainer via the `octos-sandbox` helper binary (`rappct`).
- Restricted token + low integrity level + per-AppContainer SID for the working directory.
- Network capabilities denied by default; granted only when `allow_network` is true.
- No standard Windows capabilities (`lpacAppExperience`, etc.) granted.
- Path validation rejects control characters, NUL, and drive-escape sequences.

**Docker**:
- Default image: `ubuntu:24.04` (configurable via `docker.image` in sandbox config).
- Per-user bind mount: each user's workspace directory is mounted as `/workspace` in the container. The container **only sees that user's files** — no other user's data or host filesystem is mounted.
- All users share the **same Docker image** (stored once, ~80MB). No per-user image duplication. Storage cost is only the user's workspace files on the host.
- `--security-opt no-new-privileges`, `--cap-drop ALL`.
- Configurable resource limits: `--cpus`, `--memory`, `--pids-limit`.
- `--network none` when `allow_network` is false.
- Mount mode: `none` (no host access), `ro` (read-only), `rw` (read-write).
- Path injection prevention: rejects paths containing `:`, `\0`, `\n`, `\r` (prevents volume mount injection).
- Blocked bind sources: `/var/run/docker.sock`, `/etc`, `/proc`, `/sys`, `/dev` rejected as cwd or extra bind mounts (prevents container escape).

**Sandbox backend comparison**:

| Feature | SBPL (macOS) | Bubblewrap (Linux) | Docker |
|---------|-------------|-------------------|--------|
| Startup overhead | ~6ms | ~10ms | **130-700ms** |
| Per-user isolation | SBPL `subpath` (kernel) | Bind mount (namespace) | Bind mount (container) |
| Write restriction | Yes (`subpath`) | Yes (bind mount) | Yes (only `/workspace` mounted) |
| Read restriction | Configurable (`read_allow_paths`) | Yes (`--ro-bind`) | **Strongest** — host FS not visible |
| Cross-user visibility | Reads allowed (same host FS) | Reads allowed (same host FS) | **No** — other users not mounted |
| Network isolation | Yes (`deny network*`) | Yes (`--unshare-net`) | Yes (`--network none`) |
| PID isolation | No | Yes (`--unshare-pid`) | Yes |
| CPU/memory limits | No | No | Yes (`--cpus`, `--memory`) |
| Process visibility | No | Yes (PID namespace) | Yes |
| Disk quota | No | No | Yes (storage driver) |
| Root required | No | No | No (but Docker daemon) |
| Image storage | N/A | N/A | Shared (one image, all users) |
| Persistent state | N/A (wraps single cmd) | N/A (wraps single cmd) | **No** — `--rm` per command |

**Measured performance** (Apple M-series, Colima/Docker on macOS, 2026-03-11):

| Workload | Bare (no sandbox) | macOS sandbox-exec | Docker (`--rm`) |
|----------|------------------|--------------------|-----------------|
| `echo` + `cat` | 7.0ms | 12.8ms (1.8×) | 134.8ms (19×) |
| Python JSON write | 29.4ms | 63.8ms (2.2×) | 707.0ms (24×) |

Key observations:
- **macOS sandbox-exec adds ~6ms** per command — nearly free. Kernel SBPL enforcement with no process/namespace creation overhead.
- **Docker adds 130-680ms** per command. Each invocation creates a full container (image layer mount → namespace creation → start → run → destroy).
- For an agent doing 5-10 tool calls per turn: sandbox-exec adds **30-60ms** total, Docker adds **0.7-7 seconds**.
- `mode: "auto"` correctly picks sandbox-exec on macOS, avoiding Docker overhead.
- Docker overhead is dominated by container lifecycle, not the actual command — heavier workloads see a lower *relative* overhead ratio.

**Recommendation**: Use `"mode": "auto"` (default) which selects macOS sandbox-exec on macOS and Docker on Linux. Only force `"mode": "docker"` when you need full OS-level isolation (different filesystem namespace, PID isolation, CPU/memory limits).

**Mitigation for Docker overhead** (planned): Adopt persistent container model — one container per session with `docker exec` for subsequent commands, auto-pruned after idle timeout. This amortizes startup cost (~130ms first command, ~5ms subsequent) and preserves filesystem state across commands within a session. See §5.6 for details.

**BLOCKED_ENV_VARS** (18 variables, shared across all backends + MCP + hooks + browser):
```
LD_PRELOAD, LD_LIBRARY_PATH, LD_AUDIT,
DYLD_INSERT_LIBRARIES, DYLD_LIBRARY_PATH, DYLD_FRAMEWORK_PATH,
DYLD_FALLBACK_LIBRARY_PATH, DYLD_VERSIONED_LIBRARY_PATH,
NODE_OPTIONS, PYTHONSTARTUP, PYTHONPATH, PERL5OPT, RUBYOPT, RUBYLIB,
JAVA_TOOL_OPTIONS, BASH_ENV, ENV, ZDOTDIR
```

All backends remove these from the child process environment before execution.

### 3.4 Tool Policy

`ToolPolicy` in `octos-agent/src/tools/policy.rs` provides allow/deny lists with **deny-wins** semantics:

- **Deny list checked first**. If a tool matches any deny entry, it is blocked regardless of allow list.
- **Empty allow list** = allow everything not denied.
- **Named groups** (`TOOL_GROUPS` in `tools/policy.rs:154-223`, 10 entries): `group:fs` (read/write/edit/diff_edit), `group:runtime` (shell), `group:web` (web_search/web_fetch/browser), `group:search` (glob/grep/list_dir), `group:sessions` (spawn), `group:memory` (recall_memory/save_memory), `group:research` (deep_search/synthesize_research/deep_crawl), `group:admin` (manage_skills/configure_tool/model_check), `group:media` (mofa_comic/mofa_slides/mofa_infographic/mofa_cards/fm_tts/fm_voice_list), `group:delegated` (the canonical deny list every DelegateTool child receives, gating re-delegation, background spawning, user messaging, and memory writes; it is a strict superset of `group:sessions` — every delegation/spawn/drive entry point — alongside message/save_memory/memory_note, and a drift-guard test enforces that superset). **`group:delegated` is not a confinement boundary**: command execution is intentionally left available to delegated children, which are universal replicas of the master and must be able to run the build and test they were asked to fix. The list enforces recursion and resource control (no unbounded delegate chains, no spawn storms) — a job a tool policy can actually do. Confinement is enforced by the outer sandbox (§3.3), where it can be guaranteed.
- **Wildcard matching**: `web_*` matches `web_search`, `web_fetch`.
- **Tag-based filtering**: `require_tags` restricts tool visibility by semantic tags (e.g., `code`, `web`, `gateway`). Tools with no tags FAIL a non-empty filter (fail closed). Plugin/MCP tools and any builtin that does not override `tags()` are untagged, so a non-empty `require_tags` hides them until they declare a matching tag. (Behavior change: they previously passed every filter, which made the gate a no-op for exactly the unaudited tool surface it exists to confine.)
- **Provider-specific policies**: `set_provider_policy()` filters both `specs()` and `execute()` -- an LLM cannot call a tool it cannot see.

**ShellTool SafePolicy** (soft boundary — see §2): Denies a small set of obviously dangerous commands (`rm -rf /`, `dd`, `mkfs`, fork bombs). Whitespace-normalized before matching. Timeout clamped to `[1, 600]` seconds. This is **not a security boundary** — it catches accidental mistakes but is trivially bypassed by shell metacharacters and encoding tricks. Sandbox isolation (§3.3) is the real protection layer.

**Tool argument size limit**: 1 MB (`estimate_json_size` -- non-allocating recursive walk of `serde_json::Value`, prevents OOM on deeply nested payloads).

### 3.5 SSRF Protection

`octos_research::net::check_url` is the workspace's one SSRF validation; `octos-agent/src/tools/ssrf.rs` adapts it for `web_fetch`, `browser`, `site_crawl`, and MCP HTTP transports, and adds the fleet host allowlist `web_fetch` enforces per redirect hop.

**Two-phase check** (`check_url`):
1. **Hostname validation** (`is_private_host`): Blocks `localhost`, `localhost.`, and any IP literal that resolves to a private range; non-http(s) schemes are refused outright.
2. **DNS resolution check**: After hostname passes, resolves via `tokio::net::lookup_host` and checks all returned addresses against `is_private_ip` — the answer set must be non-empty (fail closed) and every address public.

**Blocked IP ranges** (`is_private_ip`):
- IPv4: loopback (127/8), private (10/8, 172.16/12, 192.168/16), link-local (169.254/16 -- AWS metadata), unspecified (0.0.0.0).
- IPv6: loopback (::1), unspecified (::), multicast (ff00::/8), ULA (fc00::/7), link-local (fe80::/10), site-local (fec0::/10).
- IPv4-mapped (::ffff:x.x.x.x) and IPv4-compatible (::x.x.x.x) addresses are unwrapped and checked against IPv4 rules.

### 3.6 Plugin Integrity

`octos-agent/src/plugins/loader.rs` handles plugin loading with integrity verification:

1. **Manifest parsing**: `manifest.json` must exist and contain valid JSON with tool definitions.
2. **Executable discovery**: Tries manifest name, directory name, `main`, or any executable in directory. Must be executable (`mode & 0o111 != 0` on Unix). Symlinks rejected via `symlink_metadata()`.
3. **Size limit**: 100 MB maximum executable size (checked before reading into memory).
4. **SHA-256 verification**: If `sha256` is present in manifest, the executable bytes are hashed and compared. Mismatch = reject.
5. **TOCTOU-safe execution**: After verification, the exact bytes read are written to a `.{name}_verified` sibling file with `0o500` permissions (read+execute, no write). `PluginTool` executes this verified copy, not the original. This prevents swapping the binary after hash verification.
6. **Env sanitization**: `BLOCKED_ENV_VARS` are stripped from the plugin's environment.
7. **Execution timeout**: Configurable per-manifest (`timeout_secs`), default 30 seconds. On timeout, child process is killed (including process group kill on Unix via `kill -9 -{pid}`).

**Warning**: Plugins without `sha256` in manifest are loaded with a warning log. This is intentional for development but should be audited in production.

### 3.7 MCP Security

`octos-agent/src/mcp.rs` secures MCP server integration:

**Schema validation** (`validate_schema`):
- Maximum nesting depth: 10 levels (`MAX_SCHEMA_DEPTH`).
- Maximum serialized size: 64 KB (`MAX_SCHEMA_SIZE`).
- Tools with invalid schemas are rejected at registration.

**Env filtering** (stdio transport):
- `BLOCKED_ENV_VARS` are filtered case-insensitively from the `env` map in `McpServerConfig`.
- Blocked vars are logged as warnings.

**SSRF on HTTP transport**:
- `check_ssrf(url)` is called before connecting to any MCP HTTP server URL.
- Blocks connections to private/internal endpoints via DNS resolution check.

**Tool name protection**:
- `PROTECTED_NAMES` list (18 names) prevents MCP tools from shadowing built-in tools like `shell`, `read_file`, `write_file`, etc.
- Collisions are logged and the MCP tool is skipped.

**Response limits**:
- Stdio: `MAX_LINE_BYTES` = 1 MB per JSON-RPC response line.
- HTTP: 30-second timeout per request.
- MCP tool execution: 30-second timeout per tool call.

### 3.8 Auth Middleware

`octos-cli/src/api/router.rs` implements two-tier authentication:

**Token extraction**: Bearer header (`Authorization: Bearer {token}`) with query parameter fallback (`?token={token}`) for SSE/EventSource.

**Constant-time comparison** (`constant_time_eq`): XOR-based comparison that processes both strings fully regardless of where they differ. Also checks length equality separately to prevent length oracle.

**Two middleware layers**:
- `user_auth_middleware`: Accepts admin token OR authenticated user session. Required for chat, session, and self-service endpoints.
- `admin_auth_middleware`: Accepts admin token OR user with `Admin` role. Required for profile management, user management, system operations.

**Identity resolution** (`resolve_identity`):
1. Check admin token (constant-time).
2. Check user session via `AuthManager::validate_session()`.

**Unauthenticated routes**: Auth endpoints (`/api/auth/*`), webhook proxy (`/webhook/*`), static files.

**Session-ingress work secrets** (`/v1/session_ingress/ws/{session_id}`): external CLI agents attach to a single session with a short-lived work secret instead of a dashboard bearer (#296). This route sits outside the two middleware layers above and authenticates bearer-header-first against the SHA-256 grant hashes persisted in `work_secrets.json` (the token itself is never stored). Unlike the dashboard `?token=` fallback above, the ingress `?token=` form is a deprecated fallback for header-less WebSocket clients and is logged server-side once the grant validates; the former `_token` / `session_ingress_token` query aliases were removed, and a request that presents only a removed alias is rejected with a remediation message (#2410). The grant is revalidated before every client text frame (not ping/pong; no background watcher) — a grant that no longer validates (revoked, expired, or replaced) closes the live socket with close code `1008` — and the method surface is confined to the granted session (non-session global methods and raw non-session-routed requests are refused). Walkthrough: `docs/OCTOS_WORK_SECRET_SESSION_INGRESS.md`. Observed invalid-grant cleanup cancels the retired generation's recursive background task graph across private child supervisors, clears terminal/failure continuations across all workspaces of that profile/session, and interrupts already-admitted automatic continuations, even after parents end. Existing browser background work in that profile/session is conservatively included; other sessions/profiles are unaffected. Authenticated ingress binding validates and observes one grant snapshot, and interactive turn admission also observes grant revisions; both retire old background work before admitting a new generation. A post-handshake/pre-bind 1008 also cleans the presented token's still-active generation, using an atomic token-hash and grant-revision match so a delayed socket cannot cancel replacement-grant (including same-token reissue) or later browser work. A stale socket cannot cancel the new generation's work. Queue ticks do not poll grants: revocation followed by disconnect without text, disconnect followed by revocation, and an idle same-grant sibling do not independently trigger background cleanup. Only the detecting socket closes; a silent sibling's foreground turn retains its connection-bound lifetime. A valid-grant transport close preserves background tasks. Already-running native tools may continue until completion or their own timeout. Invalid-grant `1008` closes and `401` handshake failures require a newly issued work secret; retrying the same revoked/expired/replaced secret cannot restore access.

### 3.9 Hook Security

`octos-agent/src/hooks.rs` runs lifecycle hooks with multiple safety measures:

**Argv execution**: Commands are specified as an argv array (not shell strings). No shell interpretation -- prevents command injection via hook configuration.

**Env sanitization**: `BLOCKED_ENV_VARS` removed from hook process environment.

**Tilde expansion**: `~/` and `~username/` expanded safely to home directories.

**Circuit breaker**: Per-hook consecutive failure counter. After `failure_threshold` (default 3) consecutive failures, the hook is auto-disabled with a one-time warning log. Successful execution resets the counter.

**Timeout**: Configurable per-hook (`timeout_ms`, default 5000ms). On timeout, the child process is killed to prevent orphans.

**Deny semantics**: Before-hooks (before_tool_call, before_llm_call) can deny operations by exiting with code 1. Exit code 0 = allow, exit code >= 2 = error (logged, does not block).

**Payload**: JSON on stdin with event type, tool name, arguments, session context. Tool arguments are included in before_tool_call payloads (allows audit hooks to inspect commands before execution).

### 3.10 Per-Profile CWD Defaults and Authorization

When `octos serve` spawns a gateway subprocess for each profile, the child process receives `--cwd {data_dir}` (e.g., `~/.octos/profiles/{id}/data/`) instead of inheriting the parent's home directory. This narrows the default working directory from the entire user home to the profile's own data directory. It is a path-default and correctness measure, not a same-host content-isolation boundary.

#### CWD scoping

The gateway `--cwd` flag sets the process working directory before tool initialization. Builtin file tools (`read_file`, `write_file`, `edit_file`, `diff_edit`, `glob`, `grep`, `list_dir`, `git`) resolve relative user-supplied paths via `resolve_path(cwd, user_path)`, so the default relative-path root is the profile's data directory. This does not block same-host cross-profile content access: a caller can use another permitted cwd, local shell access, or another file path available to the shared OS identity. `resolve_path()` is not a cross-profile confidentiality boundary.

#### Optional shell sandbox read restriction

On macOS, the shell sandbox SBPL profile supports a `read_allow_paths` list. When `octos serve` populates `read_allow_paths` with `project_dir` (the `--octos-home` path, typically `~/.octos/`), the SBPL policy replaces the blanket `(allow file-read*)` with per-path rules:

```scheme
;; Instead of (allow file-read*), generate:
(allow file-read* (subpath "{data_dir}"))        ;; profile's own data
(allow file-read* (subpath "{octos_home}"))        ;; shared skills, configs
(allow file-read* (subpath "/usr"))               ;; system paths
(allow file-read* (subpath "/bin"))
;; ... other system paths
```

When configured, this restricts shell command reads at the kernel level to the listed paths. It is not inherently a per-profile boundary: the shared `octos_home` commonly contains every profile's data, and same-host users are mutually trusted. A deployment that needs mutually untrusted profiles must configure a separate OS/container or read boundary rather than relying on the default cwd or this shared-resource allowlist.

#### SendFileTool base_dir validation

`SendFileTool` validates file paths against `data_dir` using `canonicalize()` before sending files via chat channels. The canonical (symlink-resolved, absolute) path must start with `data_dir`. This prevents data exfiltration where an LLM is tricked into sending files from outside the profile's directory via a chat response.

#### Delivered-copy authorization

Downloads of agent-delivered external files use **profile-granularity authorization**. A caller must be authorized for the profile that owns the delivered session; the `(session, path)` request pair then selects the exact stored copy. The session id is a lookup key, not an independent authorization boundary, so clients in the same profile can name each other's delivered sessions. Cross-profile access is denied. Delivered copies currently have no TTL or garbage collection; choosing that retention policy is tracked separately in #2543-③.

#### Plugin symlink rejection

`is_executable()` in plugin loading now uses `symlink_metadata()` instead of `metadata()` to check the executable bit. `symlink_metadata()` inspects the symlink itself rather than following it to the target. If the plugin executable is a symlink, it is rejected. This is defense-in-depth against an attacker who places a symlink in the plugin directory pointing to an arbitrary binary.

#### project_dir decoupled from cwd

Shared resources such as deployment-scoped skills, platform skills, global config (`~/.octos/config.json`), and bundled app-skills are loaded from `--octos-home` (the `project_dir`) plus the active profile's `data/skills/` directory, not from `cwd`. This decoupling means narrowing `cwd` to the profile's data directory does not break access to shared pipelines and configurations.

#### Remaining gaps

- **SpawnTool and PipelineTool sub-agents**: These use `with_builtins()` without sandbox configuration. `resolve_path()` still enforces path containment, but the shell tool in sub-agents runs unsandboxed.
- **bwrap `read_allow_paths`**: The Bubblewrap (Linux) sandbox backend does not yet implement `read_allow_paths`. Only macOS SBPL applies read restrictions when `read_allow_paths` is populated.
- **SBPL read restriction is conditional**: The blanket `(allow file-read*)` is only replaced with per-path rules when `read_allow_paths` is non-empty. If the list is not populated (e.g., standalone `octos chat` without `octos serve`), the old permissive behavior remains.

---

## 4. Known Limitations & Mitigations

### 4.1 Global Environment Variables

**Issue**: All gateway child processes inherit the parent process environment. API keys set as env vars (e.g., `KIMI_API_KEY`) are visible to all profiles.

**Mitigation**: Use per-profile `env_vars` map in profile configuration. The gateway process sets only the profile's configured env vars. Avoid exporting shared API keys in the shell environment.

### 4.2 MCP Inherits Parent Env

**Issue**: MCP stdio servers inherit the full parent process environment minus `BLOCKED_ENV_VARS`. This may expose API keys or other secrets to MCP server processes.

**Mitigation**: MCP `env` config allows explicit env var injection. For sensitive deployments, run MCP servers with minimal env using the `env` field rather than relying on inheritance.

### 4.3 No Pre-LLM Secret Redaction

**Issue**: Tool output (e.g., `shell` reading `.env` files, `read_file` on config files) is passed directly to the LLM. There is no filter to redact secrets before they enter the LLM context window.

**Mitigation**: Use tool policies to restrict `read_file` access. Consider adding a `before_llm_call` hook that inspects message content for secret patterns (regex-based).

### 4.4 Unauthenticated Webhooks

**Issue**: `/webhook/feishu/{profile_id}` and `/webhook/twilio/{profile_id}` are unauthenticated by design -- external platforms (Feishu, Twilio) cannot authenticate with Bearer tokens.

**Mitigation**: Rely on platform-specific signature validation within each handler. The profile_id in the URL path provides routing but not access control.

### 4.5 Admin API Without Auth in Dev Mode

**Issue**: When no `auth_token` is configured and no `AuthManager` is present, all API routes (including admin) are accessible without authentication.

**Mitigation**: Always set an auth token in production. The router explicitly checks `has_auth` and only applies middleware when configured.

### 4.6 read_file Loads Full Content

**Issue**: `read_no_follow` reads the entire file into memory before any slicing or offset is applied. A large file (e.g., multi-GB log) can cause OOM.

**Mitigation**: Session files roll into segments at `OCTOS_SESSION_SEGMENT_BYTES` (8 MiB), so no single session file grows unbounded. For general file reads, the tool should implement streaming or size-check-before-read. Currently relies on the LLM not targeting excessively large files.

### 4.7 Sandbox Enabled by Default

`SandboxConfig::default()` has `enabled: true` with `SandboxMode::Auto`. Auto-detection selects the best available backend (bwrap on Linux, sandbox-exec on macOS, Windows AppContainer on Windows, Docker as fallback). If no backend is found, a prominent warning is logged and commands run unsandboxed.

Users can explicitly opt out with `"sandbox": {"enabled": false}` in config.

---

## 4b. Host-Managed Serve Token Model (2026-12, issue #3494)

A `octos serve --host-managed` instance authenticates with two distinct
tokens, and they must not be conflated with the plain-serve admin token:

- **serve admin token** (`--auth-token` / rotated admin token on a plain
  serve) is the operator credential for the whole API surface.
- **host token** (the FIRST stdin line of the serve process) gates the
  host's own admin operations (pairing control, host-only routes). It never
  enters the environment or a config file: `OCTOS_AUTH_TOKEN` is only the
  *rejected* env-var name shown in error text.
- **external token** (the SECOND stdin line; an empty line means none) is
  the limited credential the host hands to browser peers; it only opens the
  UI Protocol socket and nothing else. Its env var
  (`OCTOS_HOST_EXTERNAL_TOKEN`) is likewise refused.

URL-token compatibility (`?token=`/`?_token=`) can be disabled explicitly for
a host-managed serve via `--disable-query-token`, removing the credential
from URL surface (bookmarks, history, referrers); `Authorization` and the
`octos.bearer` subprotocol keep working and plain serve is unaffected.

## 4a. M8 Runtime Hardening (2026-04)

The M8.1–M8.10 milestones added runtime-level hardening that is security-relevant even though the bulk of the work was correctness/UX:

### 4a.1 Bounded Supervisor and Orphan-Task Reaper (#609, #610)

`crates/octos-agent/src/task_supervisor.rs` owns the lifecycle of agent tasks per profile and bounds total fan-out across `spawn`, pipeline, and swarm. This blocks a runaway agent (or a malicious prompt) from creating an unbounded number of background tasks and exhausting runner CPU/memory.

The orphan-task reaper sweeps tasks whose owning session has terminated and frees their resources. Without it, a profile crash mid-spawn could leak memory and tokio handles.

### 4a.2 Runtime Failure Recovery (M8.9)

When a `spawn_only` task fails, the supervisor re-engages the LLM with a structured-resume payload that names the failed task and surfaces its error. Earlier behaviour silently dropped the turn, which could leave a session in a state where work appeared to be in progress but had actually died. From a security perspective, this matters because dropped failure paths previously made it harder to audit what an agent had attempted.

### 4a.3 Sticky thread_id and committed_seq (M8.10)

Every SSE event now carries a `thread_id` bound before the first emission, and the `done` event additionally carries `committed_seq`. This eliminates a class of cross-thread leakage bugs where, in flight, an event could be misattributed to the wrong UI thread. Replay-harness fixtures (`crates/octos-agent/tests/`) assert binding correctness.

### 4a.4 Auto-Rotate Admin Token (#650)

On `octos serve` boot, the stored admin bearer token is rotated if it's stale or marked invalid. Rotated value is persisted to `~/.octos/auth.json` (mode 0600). This shortens the window in which a leaked admin token is valid and gives operators a non-disruptive recovery path after suspected compromise.

### 4a.5 Plugin Protocol v2 Contract Tests

Plugins that opt into protocol v2 emit structured events on stderr (`LogEvent`, `PhaseEvent`, `ProgressEvent`, `CostEvent`, `ArtifactEvent`). Contract tests at `crates/octos-plugin/tests/lifecycle_sandbox.rs` execute plugins under sandbox to verify the event stream — this is also the test point where we can assert that v2 plugins do not bypass the BLOCKED_ENV_VARS list.

### 4a.6 Audio Attachment Validation

`task_supervisor.rs` validates audio attachments (header + silence + duration) before persisting voice media. Prevents arbitrary-bytes-as-audio media files from being stored under `~/.octos/profiles/<id>/data/media/`.

---

## 5. Hardening Recommendations

Same-host users are mutually trusted, so octos does not require kernel-enforced content isolation between profiles. The recommendations below are optional hardening for deployments that host different trust domains or execute untrusted code; they are not commitments for solo or same-host gateway deployments. Application-level checks (`resolve_path()`, tool policy) still provide correctness and defense-in-depth against untrusted inputs.

### 5.1 ~~Enable sandbox by default~~ (DONE)

Completed. `SandboxConfig::default()` now has `enabled: true`. A warning is logged when no sandbox backend is found. See §3.7.

### 5.2 Optional per-profile UID isolation for different trust domains

This is not a same-host product goal. It applies only when an operator needs confidentiality between mutually untrusted profiles.

**LAMP equivalent**: Each PHP-FPM pool runs as a separate Unix user (`webA`, `webB`). The kernel enforces everything — file permissions, process visibility, signal delivery.

**Possible future deployment model (not currently implemented)**: a deployment could spawn each profile's gateway child process as a dedicated Unix user when that stronger boundary is required. Current `octos serve` does not provide the `run_as_user` configuration below; the snippets are design sketches, not supported configuration or an existing isolation capability.

```rust
// In process_manager.rs, when spawning a profile gateway:
pub struct ProfileProcess {
    pub run_as_user: Option<String>,  // e.g., "octos_profile_abc"
}

// Spawn with UID switch:
// Option A: sudo -u octos_profile_abc octos gateway --profile abc
// Option B: setuid() after fork (requires root parent)
// Option C: macOS launchd per-user plist
```

**What such an external UID boundary would provide (kernel-enforced)**:
- File isolation: `chmod 700 /home/octos_abc/` — other profiles can't read or write
- Process isolation: `kill()` fails across UIDs without root
- Signal isolation: can't `SIGKILL` another profile's processes
- Socket isolation: Unix sockets owned by UID
- `/proc` hiding: `hidepid=2` on Linux hides other UIDs' processes

**Illustrative profile user provisioning** (not current `octos serve` or admin API behavior):
```bash
# Create profile user (one-time, requires admin)
sudo useradd -r -m -d /home/octos_abc -s /usr/sbin/nologin octos_profile_abc
sudo chown -R octos_profile_abc:octos_profile_abc /home/octos_abc/
sudo chmod 700 /home/octos_abc/

# octos serve spawns:
sudo -u octos_profile_abc octos gateway \
  --data-dir /home/octos_abc/.octos \
  --cwd /home/octos_abc/workspace
```

**Illustrative future config** (`~/.octos/profiles/{id}.json`, not supported today):
```json
{
  "isolation": {
    "run_as_user": "octos_profile_abc",
    "data_dir": "/home/octos_abc/.octos",
    "cwd": "/home/octos_abc/workspace"
  }
}
```

**Implementation work that would be required**:
- `crates/octos-cli/src/process_manager.rs` — Add `run_as_user` to `Command::new()` via `sudo -u`
- `crates/octos-cli/src/profiles.rs` — Add `isolation` config section
- `crates/octos-cli/src/commands/gateway/mod.rs` — Read isolation config

### 5.3 Optional read isolation for different trust domains

**LAMP equivalent**: `open_basedir = /home/webA/:/tmp/` — PHP interpreter refuses to open files outside these paths.

**Optional boundary**: macOS SBPL allows `(file-read*)` globally. `resolve_path()` restricts file tools at the application level, but shell commands can `cat` anything readable by the OS identity. This is accepted for mutually trusted same-host users; stricter read isolation is only for deployments that need a different trust boundary.

**Linux — Landlock** (kernel 5.13+, no root):
```rust
// In ShellTool or sandbox, before exec:
use landlock::{Access, AccessFs, PathBeneath, Ruleset, RulesetAttr};

let ruleset = Ruleset::default()
    .handle_access(AccessFs::from_read(ABI))?
    .create()?;

// Allow reads only to: user workspace + system paths
for path in [&user_workspace, "/usr", "/bin", "/lib", "/etc", "/tmp"] {
    ruleset.add_rule(PathBeneath::new(
        File::open(path)?,
        AccessFs::from_read(ABI),
    ))?;
}

ruleset.restrict_self()?;
// Kernel now denies reads outside these paths
```

**macOS — tighter SBPL**:
```scheme
;; Replace (allow file-read*) with:
(allow file-read* (subpath "{user_workspace}"))
(allow file-read* (subpath "/usr"))
(allow file-read* (subpath "/bin"))
(allow file-read* (subpath "/sbin"))
(allow file-read* (subpath "/Library"))
(allow file-read* (subpath "/System"))
(allow file-read* (subpath "/private/tmp"))
(allow file-read* (subpath "/private/var/folders"))
(allow file-read* (subpath "/Applications"))  ;; for tool binaries
(allow file-read* (subpath "/opt/homebrew"))   ;; for Homebrew
```

**Risk**: Overly restrictive read lists break commands that need unexpected system paths. Needs a configurable allowlist with sensible defaults and an escape hatch (`sandbox.read_allow_paths` in config).

**Files to modify**:
- `crates/octos-agent/src/sandbox/mod.rs` — Add `read_paths: Vec<PathBuf>` to `SandboxConfig`, update SBPL generation and bwrap bind mounts
- New: Landlock backend in `sandbox.rs` (Linux 5.13+ detection via `prctl(PR_GET_NO_NEW_PRIVS)`)

### 5.4 Disk quotas (medium-term)

**LAMP equivalent**: `setquota -u webA 5G 5.5G 0 0 /home` — kernel-enforced storage limit per tenant.

**Current gap**: No disk quota. A malicious shell command (`dd if=/dev/zero of=big bs=1G count=100`) can fill the disk, affecting all profiles.

**With per-profile UID** (§5.2): Use standard Unix quotas.
```bash
# Enable quotas on the filesystem (one-time)
sudo quotaon -u /home

# Set per-profile quota
sudo setquota -u octos_profile_abc \
  5242880 5767168 \  # 5GB soft / 5.5GB hard (in KB)
  0 0 \              # no inode limit
  /home
```

**Without per-profile UID**: Application-level check before file writes.
```rust
// In WriteFileTool and ShellTool, check workspace size before execution
fn check_workspace_quota(workspace: &Path, max_bytes: u64) -> Result<()> {
    let usage = fs_extra::dir::get_size(workspace)?;
    if usage > max_bytes {
        eyre::bail!("workspace quota exceeded: {usage} > {max_bytes} bytes");
    }
    Ok(())
}
```

Application-level quota is bypassable (shell commands write directly), so per-profile UID + kernel quota is the real solution.

**Config** (`config.json`):
```json
{
  "isolation": {
    "workspace_quota_mb": 5120
  }
}
```

### 5.5 Dangerous bind mount blocking (short-term)

**Learned from OpenClaw**: Block dangerous Docker bind mount sources that could lead to container escape or host compromise.

**Blocked sources** (in `DockerSandbox`):
- `/var/run/docker.sock` — container escape via Docker API
- `/etc` — host configuration access
- `/proc` — kernel interface, process info leakage
- `/sys` — kernel parameters, device access
- `/dev` — raw device access

```rust
const BLOCKED_DOCKER_BIND_SOURCES: &[&str] = &[
    "/var/run/docker.sock",
    "docker.sock",
    "/etc",
    "/proc",
    "/sys",
    "/dev",
];

fn validate_bind_mount(source: &str) -> Result<()> {
    for blocked in BLOCKED_DOCKER_BIND_SOURCES {
        if source == *blocked || source.starts_with(&format!("{blocked}/")) {
            eyre::bail!("dangerous bind mount source blocked: {source}");
        }
    }
    Ok(())
}
```

**Files to modify**:
- `crates/octos-agent/src/sandbox/mod.rs` — Add validation in `DockerSandbox::wrap_command()`

### 5.6 Persistent Docker containers (medium-term)

**Current**: One container per shell command (`docker run --rm`). 200-500ms startup overhead per command, filesystem state lost between commands.

**Target**: One container per session, `docker exec` for subsequent commands.

```rust
pub struct DockerSessionContainer {
    container_id: String,
    session_key: String,
    created_at: Instant,
    last_used: Instant,
}

impl DockerSessionContainer {
    /// First command: docker run -d (detached, not --rm)
    async fn create(workspace: &Path, config: &DockerConfig) -> Result<Self> { ... }

    /// Subsequent commands: docker exec (no container startup)
    async fn exec(&self, cmd: &str) -> Result<Output> { ... }

    /// Cleanup: docker rm -f
    async fn destroy(&self) -> Result<()> { ... }
}

/// Prune idle containers (background task)
async fn prune_idle_containers(max_idle: Duration, max_age: Duration) { ... }
```

**Performance**: First command ~300ms (container creation), subsequent ~5ms (`docker exec`). Filesystem state (installed packages, build artifacts) persists across commands within a session.

**Files to modify**:
- `crates/octos-agent/src/sandbox/mod.rs` — Add `DockerSessionSandbox` alongside existing `DockerSandbox`
- `crates/octos-cli/src/session_actor.rs` — Tie container lifecycle to `SessionActor` lifetime

### 5.7 Optional profile containers for different trust domains

Currently each profile runs as a native OS process on the host. The per-profile container below is an **unimplemented future design sketch**, not supported `serve` configuration or an existing deployment option. Operators hosting mutually untrusted profiles must provision any kernel isolation (filesystem, PID, network, resource limits) outside Octos today; same-host profiles remain mutually trusted.

**Current model** (shell sandbox only):
```
Profile "sales" (host process, PID 1001, uid=alice)
└── shell("curl api.moonshot.ai") → docker run --rm alpine sh -c "curl ..."
    ↑ only shell commands are containerized
    ↑ profile process itself runs on host with full access
```

**Illustrative target model** (unimplemented profile container):
```
octos serve (host)
├── docker run -d --name octos-sales \
│     --network octos-internal \
│     -v /data/sales:/data \
│     --cpus 2 --memory 1g \
│     octos gateway --profile sales
│
├── docker run -d --name octos-support \
│     --network octos-internal \
│     -v /data/support:/data \
│     --cpus 1 --memory 512m \
│     octos gateway --profile support
```

#### The network problem

Profile containers need selective network access:
- **Must reach**: LLM APIs (api.moonshot.ai), channel APIs (api.telegram.org), control plane (octos serve)
- **Must NOT reach**: cloud metadata (169.254.169.254), local network (192.168.0.0/16), other profile containers

`--network none` blocks everything (broken). `--network bridge` allows everything (no isolation). Neither works.

#### Solution: host proxy with domain allowlist

Run a domain-allowlist HTTP proxy on the host. Profile containers route all traffic through it.

```
octos serve (host, port 50080)
├── allowlist proxy (host, port 8888)
│   ├── sales profile: allow api.moonshot.ai, api.telegram.org
│   ├── support profile: allow api.deepseek.com, api.telegram.org
│   └── deny all: 169.254.0.0/16, 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16
│
├── container "octos-sales" (--network=octos-internal)
│   └── HTTPS_PROXY=http://host.docker.internal:8888
│       → proxy allows api.moonshot.ai ✅
│       → proxy blocks 169.254.169.254 ❌
│       → proxy blocks octos-support container ❌
│
├── container "octos-support" (--network=octos-internal)
│   └── HTTPS_PROXY=http://host.docker.internal:8888
│       → proxy allows api.deepseek.com ✅
│       → proxy blocks octos-sales container ❌
```

**Why proxy over iptables**: DNS names resolve to multiple IPs that change. iptables requires static IPs. A domain-allowlist proxy checks the hostname in the HTTP CONNECT request — works regardless of IP changes.

**Proxy options**:
- **Squid** — mature, widely deployed, ACL-based domain filtering
- **Custom Rust proxy** — minimal, embedded in `octos serve`, per-profile config
- **Envoy sidecar** — strongest isolation (one proxy per container), but most complex

**Recommended**: Custom Rust proxy embedded in `octos serve`. Reads `allowed_domains` from each profile config. Single process, no external dependencies.

```rust
// In octos serve, spawn a lightweight HTTPS CONNECT proxy
pub struct AllowlistProxy {
    /// Per-profile domain allowlists, keyed by source IP or auth token.
    rules: HashMap<String, Vec<String>>,
    /// Always-blocked: private IPs (reuse ssrf.rs logic)
    ssrf_checker: SsrfChecker,
}

impl AllowlistProxy {
    async fn handle_connect(&self, profile_id: &str, target_host: &str) -> Result<()> {
        // 1. Check SSRF (private IPs) — always blocked
        self.ssrf_checker.check(target_host)?;
        // 2. Check profile allowlist
        let allowed = self.rules.get(profile_id)
            .map(|domains| domains.iter().any(|d| target_host.ends_with(d)))
            .unwrap_or(false);
        if !allowed {
            eyre::bail!("domain {target_host} not in allowlist for profile {profile_id}");
        }
        Ok(())
    }
}
```

**Illustrative future config only** — `isolation.run_in_container` is not implemented and must not be set in current profiles:
```json
{
  "isolation": {
    "run_in_container": true,
    "image": "octos:latest",
    "cpus": "2",
    "memory": "1g",
    "allowed_domains": [
      "api.moonshot.ai",
      "api.telegram.org",
      "api.openai.com"
    ]
  }
}
```

**What this gives us**:

| Aspect | Current (host process) | Profile container + proxy |
|--------|----------------------|--------------------------|
| Filesystem | Per-user workspace (SBPL writes) | Full container isolation |
| Network | Shared, SSRF check in app | Per-profile domain allowlist, kernel-enforced |
| CPU/memory | Unlimited | Docker `--cpus`, `--memory` |
| Process visibility | Shared on macOS | Full PID namespace isolation |
| Cross-profile access | Filesystem traversal possible | **Impossible** (separate containers) |

**SSRF protection upgrade**: With the proxy model, SSRF protection moves from application-level (`ssrf.rs` checking in every tool) to infrastructure-level (proxy rejects private IPs for all traffic). Defense in depth — `ssrf.rs` stays as a second check, but the proxy is the primary gate.

**Files to modify**:
- `crates/octos-cli/src/process_manager.rs` — Spawn profiles as Docker containers
- `crates/octos-cli/src/profiles.rs` — Add container isolation config
- New: `crates/octos-cli/src/proxy.rs` — Domain-allowlist HTTPS CONNECT proxy (~200 LOC)
- `crates/octos-cli/src/commands/serve.rs` — Start proxy alongside control plane

### 5.8 Additional hardening

**Webhook signature validation** (short-term, all profiles):
- Implement Twilio request signature verification (`X-Twilio-Signature`)
- Feishu event verification token checking in webhook proxy handlers

**Secret redaction filter** (short-term):
- Configurable regex-based filter scanning tool output for API keys, tokens, passwords before appending to LLM context
- Token prefixes: `sk-`, `ghp_`, `gho_`, `xox[bpas]-`, `AIza`, `AKIA`, `SG.`, `glpat-`
- PEM blocks: `-----BEGIN.*PRIVATE KEY-----`

**MCP env isolation** (short-term):
- Change MCP stdio spawning to `env_clear()` then explicitly set only the configured `env` map (plus `PATH`, `HOME`, `LANG`)

**Rate limiting** (medium-term):
- Per-session and per-profile rate limits on tool invocations (especially `shell`, `web_fetch`, `spawn`)
- Sliding window counter with configurable burst and sustained rates

**Audit logging** (medium-term):
- Structured audit log: session ID, profile ID, tool name, arguments hash, result status, timestamp
- Ship to external log aggregator for compliance and forensics

**Plugin signature requirement** (medium-term):
- Reject plugins without `sha256` in production mode
- Require `--allow-unsigned-plugins` flag to override

**Landlock/seccomp** (long-term):
- On Linux 5.13+, apply Landlock LSM for file access restriction (per-user read/write paths)
- Seccomp-bpf for syscall filtering (block ptrace, mount, setuid)
- See §5.3 for Landlock implementation details

**Encrypted session storage** (long-term):
- Encrypt session JSONL files at rest with per-profile keys
- Protects against disk-level data leakage (stolen disk, backup exposure)

**mTLS for MCP HTTP** (long-term):
- Require mutual TLS for MCP HTTP transports to prevent MITM attacks on tool execution

---

## 6. LAMP Stack Comparison

For operators deploying mutually untrusted domains, LAMP shared hosting is an optional hardening reference. It is not the same-host product model: same-host profiles intentionally run under a mutually trusted OS identity. The comparison below distinguishes accepted same-host behavior from optional isolation for different trust domains.

### Isolation model comparison

```
LAMP shared hosting (1990s):          octos (2026):

Apache/nginx (root)                    octos serve (control plane)
├── PHP-FPM pool for tenant A          ├── Profile A (child process)
│   ├── runs as Unix user "webA"       │   ├── same OS user (trusted host)
│   ├── chroot /home/webA/             │   ├── per-user workspace dir
│   ├── open_basedir restricted        │   ├── resolve_path() check
│   ├── MySQL user "dbA"               │   ├── episodes.redb (file-level)
│   └── disk quota: 5GB               │   └── no disk quota (gap)
├── PHP-FPM pool for tenant B          ├── Profile B (child process)
│   ├── runs as Unix user "webB"       │   ├── same OS user (trusted host)
│   ...                                │   ...
```

### Gap analysis

| LAMP Feature | Enforcement | octos Equivalent | Enforcement | Same-host status | Optional different-trust hardening |
|-------------|-------------|-------------------|-------------|-----|-------------|
| Per-tenant Unix UID | Kernel (DAC) | Per-profile OS process | Process boundary only | Accepted; no content-isolation claim | §5.2 per-profile UID |
| `chroot` / bind mount | Kernel | Per-user workspace | Application + SBPL writes | Reads by trusted users accepted | §5.3 read isolation (Landlock/SBPL) |
| `open_basedir` | PHP runtime | `resolve_path()` | Application code | Correctness/defense-in-depth | §5.3 + Landlock |
| `disable_functions` | PHP runtime | `ToolPolicy` deny list | Application code | External/untrusted input defense | Defense in depth |
| Disk quota (`setquota`) | Kernel | None | — | Resource-exhaustion gap remains | §5.4 with per-profile UID |
| `/proc` hiding (`hidepid=2`) | Kernel | None (macOS N/A) | — | Trusted-host visibility accepted | §5.7 profile containers |
| MySQL per-user grants | MySQL ACL | Per-profile redb file | Filesystem | Logical ownership, not confidentiality | §5.2/§5.7 if required |
| Network ACL (iptables) | Kernel | SSRF check in app | Application code | SSRF remains in scope | §5.7 proxy allowlist |
| Bandwidth metering | Kernel/iptables | None | — | Resource accounting gap remains | §5.7 proxy can meter |

### What octos already does better than LAMP

| Area | octos Advantage |
|------|-------------------|
| **SSRF protection** | DNS-resolved private IP blocking — PHP has no built-in SSRF guard |
| **Symlink safety** | `O_NOFOLLOW` atomic rejection — PHP historically vulnerable to symlink races |
| **Env sanitization** | 18-var blocklist — PHP-FPM relies on pool config |
| **Command filtering** | SafePolicy blocks `rm -rf /`, fork bombs — PHP's `disable_functions` is all-or-nothing |
| **Tool argument limits** | 1MB non-allocating size check — no PHP equivalent |
| **Per-user write isolation** | SBPL kernel-enforced per workspace — PHP relies on UID (stronger) but has no per-request sandboxing |

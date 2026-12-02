# CLAUDE.md

## Hard rules (Yao, 12-01)

- No Gate/Guard/Latch/Receipt/Evidence/Manifest/Contract/Proof/Attestation/Ledger wrappers around internal modules. Bad: `ReplyGate::check(&reply)?`. Call the function.
- No sha256/fingerprint/checksum/digest over internal state to detect drift or reconcile with yourself. Only auth, cryptography and external protocols hash.
- No fallback chains, repeated validation or self-proving logs for imagined failures. Trust the types; return a `Result` on error. Bad: validate, re-validate, log "validated", fall back.
- No new `scripts/` check scripts or process documents.
- No smoke tests: no fake-model or scripted smoke flows, no new smoke/smoketest files, scripts or CI jobs. Verify with a real model in real use.
- No padding the slimming numbers by deleting comments or doc comments, or squeezing code onto one line. Such PRs are closed.

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Build & Test Commands

```bash
cargo build --workspace          # Build all crates
cargo test --workspace           # Run all tests
cargo test -p octos-agent         # Test single crate
cargo test -p octos-agent test_name  # Run single test
cargo clippy --workspace         # Lint
cargo fmt --all                  # Format
cargo fmt --all -- --check       # Check formatting
cargo install --path crates/octos-cli \
    --features "api,telegram,discord,whatsapp,feishu,twilio,wecom,wecom-bot,audio_mp3"
                                          # Install CLI locally with the
                                          # canonical feature default
                                          # (matches scripts/milestone-ci.sh).
                                          # Default features include
                                          # `embed-llama` (the bundled
                                          # llama.cpp embedder): building
                                          # needs cmake + a C++ toolchain;
                                          # add `embed-llama-metal` on Apple
                                          # Silicon, or use
                                          # `--no-default-features --features api`
                                          # to skip it.
                                          # `api` is required for `octos serve`.
                                          # `audio_mp3` is required for the
                                          # `podcast_generate` workspace
                                          # contract to validate mp3 output
                                          # (see #1025).
```

## Architecture

octos is a Rust-native, API-first Agentic OS — multi-tenant AI agent platform. 8-crate workspace + bundled skills, layered:

```
octos-cli  (CLI: clap commands, config loading, config watcher)
    |
octos-agent  (Agent loop, tool system, sandbox, MCP, compaction, plugins)
    |          \
octos-memory   octos-llm  (hybrid search + memory store | LLM providers)
    \           /
    octos-core  (Task, Message, Error types, truncate_utf8 - no internal deps)
```

Alongside octos-agent:
- **octos-bus**: Message bus, 14 channels (Telegram/Discord/Slack/WhatsApp/Email/WeChat/...), sessions, coalescing, cron, heartbeat
- **octos-plugin**: Plugin SDK — manifest parsing, discovery, gating (binary/env/OS checks)

Bundled skills in `crates/app-skills/` (weather, time, news, deep-search, etc.) and `crates/platform-skills/` (voice).

Commands: chat, init, status, gateway, serve, clean, completions, cron, channels, auth (login/logout/status), skills (list/install/remove).

Three runtime modes: `octos chat` (interactive CLI), `octos gateway` (multi-channel), `octos serve` (web dashboard + 91 REST endpoints).

Auth module (`octos-cli/src/auth/`): OAuth PKCE + device code for OpenAI, paste-token for others. Stored in `~/.octos/auth.json`. `config.rs` checks auth store before env vars.

### Key Flow: Agent Loop (`octos-agent/src/agent.rs`)

1. Build messages (system prompt + conversation history + memory context)
2. Call LLM with tool specs (filtered by ToolPolicy + provider policy)
3. If tool calls returned -> execute tools -> append results -> loop
4. If EndTurn or budget exceeded -> return result
5. Context compaction kicks in when token budget fills (`compaction.rs`)

### Tool System (`octos-agent/src/tools/`)

All tools implement `Tool` trait (`spec() -> ToolSpec`, `execute(&Value) -> ToolResult`). Registered in `ToolRegistry` (HashMap). Tools: shell, read_file, write_file, edit_file, glob, grep, list_dir, web_search, web_fetch, message, spawn, cron, browser (feature-gated). Tool argument size limit: 1MB (non-allocating `estimate_json_size` with escape accounting). File tools use `O_NOFOLLOW` (Unix) for symlink-safe I/O. Shared SSRF protection in `tools/ssrf.rs`.

**Tool Policies** (`tools/policy.rs`): Allow/deny lists with deny-wins semantics, wildcard matching (`exec*`), and named groups (`group:fs`, `group:runtime`, `group:search`, `group:web`, `group:sessions`). Provider-specific policies via `tools.byProvider` in config.

### Sandbox (`octos-agent/src/sandbox/`)

Five sandbox backends: `Bwrap` (Linux), `Landlock` (Linux, octos-sandbox helper), `Macos` (sandbox-exec), `AppContainer` (Windows, octos-sandbox.exe helper), `Docker` (any OS). Resolution is a pure decision layer (`decide_sandbox` over `HostOs` + `HostBackendProbe` — every platform's matrix unit-tested from any host): an explicit mode that cannot be honored on this host FAILS CLOSED with a typed `SandboxUnavailable` refusal (`RefusingSandbox` — every command refuses with per-OS remediation; never a silent `NoSandbox`, never a blind ENOENT backend). `SandboxMode::Auto` picks the best available backend; with none it degrades to `NoSandbox` loudly (warned once per process, surfaced by `octos doctor`) unless `sandbox.fail_closed = true` (default false) turns the degradation into a refusal. `enabled = false` / `mode = "none"` remain the explicit unconfined opt-outs and beat `fail_closed`. Shared `BLOCKED_ENV_VARS` constant (18 env vars) across all backends and MCP server spawning. Docker supports mount modes (none/ro/rw), resource limits (CPU/memory/PIDs), network isolation. Path validation rejects injection characters (`:`, `\0`, `\n`, `\r` for Docker; control chars, `(`, `)`, `\`, `"` for macOS SBPL).

### MCP (`octos-agent/src/mcp.rs`)

JSON-RPC stdio transport for MCP servers. Env var sanitization via shared `BLOCKED_ENV_VARS`. Input schema validation: max depth 10, max size 64KB — tools with invalid schemas are rejected at registration.

### Context Compaction (`octos-agent/src/compaction.rs`)

Token-aware message compaction: estimates tokens, strips tool arguments, summarizes to first lines, preserves recent tool call/result pairs.

### LLM Providers (`octos-llm/src/`)

`LlmProvider` trait with `chat()` method. Four native providers: `AnthropicProvider`, `OpenAIProvider`, `GeminiProvider`, `OpenRouterProvider`. OpenAI-compatible families via `with_base_url()`, registered in `registry/` (one module per family + one line in `ALL`; `model_catalog.json` is the SSOT for model names/defaults and gates onboarding visibility). The unified `local` family (aliases: llamacpp/llama.cpp/llama-server/lmstudio/openai-compatible) covers any local OpenAI-compatible server — keyless, zero-config default `http://127.0.0.1:8080/v1`; `local_discovery.rs` holds candidate ports + `/v1/models` parsing, used by `octos doctor`. 3-layer failover: `RetryProvider` (exponential backoff on 429/5xx) → `ProviderChain` → `AdaptiveRouter` (hedge racing, lane scoring, circuit breakers).

### Plugin System (`octos-agent/src/plugins/`, `octos-plugin/`)

Skills are self-contained binaries with `manifest.json` declarations. Binary protocol: `./skill_binary <tool_name>` with JSON on stdin, JSON `{success, output, files_to_send}` on stdout. Discovery scans directories with precedence rules. Gating checks binary existence, env, and OS requirements.

**spawn_only tools**: Manifest field `spawn_only: true` marks tools for background execution. Auto-intercepted in the execution loop — wrapped in `tokio::spawn`, returns immediately. No LLM cooperation needed. SKILL.md auto-injected as system prompt for skills with spawn_only tools.

### Pipeline Engine

The unused `octos-pipeline` crate was removed in #3044; see git history.

### Tool Visibility (RFC-0, #1289)

All enabled tools are sent to the LLM every turn (full schema) — there is no LRU-by-recency deferral, no `activate_tools` meta-tool, and no config-driven group deferral. `spawn_only` tools still auto-redirect to background execution but remain visible in `specs()`. `internal_hidden` tools (mofa_make dispatcher targets) remain hidden from `specs()` but callable internally via `get()`. `provider_policy` and `context_filter` are the only remaining `specs()` filters.

### Memory (`octos-memory/src/`)

- `EpisodeStore`: redb database at `.octos/episodes.redb`, stores task completion summaries
- `MemoryStore`: Long-term memory (MEMORY.md), daily notes, recent memories (7-day window)
- `HybridSearch`: BM25 + vector (cosine similarity) hybrid ranking with HNSW index (`hnsw_rs`). Configurable weights via `with_weights()` (default 0.7 vector / 0.3 BM25). Named HNSW constants. BM25 epsilon prevents NaN. Falls back to BM25-only without embedding provider.

### Message Coalescing (`octos-bus/src/coalesce.rs`)

Splits long messages into channel-safe chunks (paragraph > newline > sentence > space > hard cut). Per-channel limits. MAX_CHUNKS (50) DoS limit. UTF-8 safe boundary detection.

### Session Management (`octos-bus/src/session.rs`)

JSONL persistence with LRU in-memory cache. Session forking (`/new` command) with parent_key tracking. Percent-encoded filenames with hash suffix on truncation (prevents collisions). Files roll into `<name>.segments/NNNNNN.jsonl` at `OCTOS_SESSION_SEGMENT_BYTES` (8 MiB); loads read the newest segments up to `OCTOS_SESSION_LOAD_BUDGET_BYTES` (32 MiB, 0 = all). Atomic write-then-rename for crash safety.

### Hooks (`octos-agent/src/hooks.rs`)

Lifecycle hook system for running shell commands at agent events. 4 events: `before_tool_call`, `after_tool_call`, `before_llm_call`, `after_llm_call`. Before-hooks can deny operations (exit code 1). Shell protocol: JSON payload on stdin, exit code semantics (0=allow, 1=deny, 2+=error). Circuit breaker auto-disables hooks after 3 consecutive failures (configurable via `HookExecutor::with_threshold()`). Commands use argv array (no shell interpretation). Environment sanitized via shared `BLOCKED_ENV_VARS`. Tilde expansion supports `~/` and `~username/`. Config: `hooks` array in config.json with `event`, `command`, `timeout_ms` (default 5000), `tool_filter`. Wired in chat.rs, gateway.rs, serve.rs. Hook changes trigger restart via config_watcher.

### Config Hot-Reload (`octos-cli/src/config_watcher.rs`)

SHA-256 hash-based change detection. Hot-reload for system prompt; restart-required for provider/model/hooks changes.

## Key Types

- `Task` (octos-core): UUID v7 ID, kind (Code/Plan/Review/Custom), status, context
- `Message` (octos-core): role (System/User/Assistant/Tool), content, tool_call_id. `MessageRole` has `as_str()` and `Display` impl.
- `ChatResponse` (octos-llm): content, tool_calls, stop_reason, token usage
- `AgentConfig` (octos-agent): max_iterations (default 0 = unlimited for interactive chat/ACP; unattended gateway/session actors fall back to `UNATTENDED_MAX_ITERATIONS_FALLBACK` = 50 when `gateway.max_iterations` is unset), max_tokens, save_episodes
- `truncate_utf8`/`truncated_utf8` (octos-core): Shared UTF-8 safe string truncation (in-place and copying variants)

## TDD - Test Driven Development

All code changes follow the RED -> GREEN -> REFACTOR cycle. See `.claude/rules/tdd.md` for full details.

- **New features/bug fixes**: Write a failing test first, then implement
- **Unit tests**: Inline `#[cfg(test)]` modules in the same file
- **Integration tests**: `crates/*/tests/` directory, `#[ignore]` for tests needing external services
- **Verify**: `cargo test -p <crate> <test_name>` after each step, full suite before done
- **Naming**: `should_<expected>_when_<condition>`

## Project Conventions

- Edition 2024, rust-version 1.85.0
- Pure Rust TLS via rustls (no OpenSSL dependency)
- `eyre`/`color-eyre` for error handling (not `anyhow`)
- `Arc<dyn Trait>` for shared providers/tools/reporters
- `AtomicBool` for shutdown signaling (Release on store, Acquire on load)
- API keys from env vars via `api_key_env` or OAuth via `octos auth login`
- Email channel feature-gated: `async-imap` + `lettre` + `mailparse`
- Browser tool feature-gated: headless Chrome via CDP over `tokio-tungstenite` + `which`
- `ShellTool` has `SafePolicy` that denies dangerous commands (rm -rf /, dd, mkfs, fork bomb). Whitespace-normalized before matching. Timeout clamped to [1, 600]s.
- `BLOCKED_ENV_VARS` shared across sandbox backends, MCP, hooks, and browser tool (18 vars: LD_PRELOAD, DYLD_*, NODE_OPTIONS, etc.)
- Shared SSRF protection (`tools/ssrf.rs`): blocks private IPs, IPv6 ULA/link-local, IPv4-mapped/compatible addresses
- Symlink-safe file I/O via `O_NOFOLLOW` on Unix (eliminates TOCTOU races); symlink-check fallback on Windows
- Cross-platform: shell via `cmd /C` on Windows, `sh -c` on Unix; process kill via `taskkill` on Windows, `kill` signals on Unix; `where` on Windows, `which` on Unix for binary discovery
- Plugin skills use binary protocol: `./binary <tool_name>` with JSON stdin/stdout
- `deny(unsafe_code)` workspace-wide lint
- API server (`octos serve`) binds to 127.0.0.1 by default (`--host` to override)

# Octos

[中文](README-zh.md)

> **Looking for legacy modules (`octos-bus`, `browser`, `research`, `office`, `voice`)?**  
> They were extracted into standalone opt-in repos or simplified. See **[`docs/EXTENSIONS.md`](docs/EXTENSIONS.md)** for the full accounting and one-line `octos ext install`. The pre-split codebase remains intact on the `main` branch.

Minimal, fast Rust coding agent harness, thin WebSocket/HTTP server, and CLI.

The `next` branch consolidates Octos into **7 focused crates (~20K LOC)** with a policy-free L1 kernel loop, L0/L1/L2 separation, minimal multi-user auth, and opt-in external extensions over MCP / OUP.

## Architecture (7 crates)

| Crate | Role |
|---|---|
| `crates/octos-llm` | L0 streaming client for OpenAI, OpenAI-compatible, Anthropic, Gemini, and OASP with retry, failover, prompt caching (`cache_read_tokens`), and `effort` passthrough. |
| `crates/octos-kernel` | L1 policy-free agent loop (`Agent::run`), `Tools` trait, `Hook` policy/telemetry interface, and `Budget`. |
| `crates/octos-harness` | L2 harness policy hooks, context compaction, core coding tools (`exec_command`, `read_file`, `write_file`, `edit_file`, `apply_patch`, `search`, `subagent`, `workflow_run`), cross-platform sandbox (Linux `bwrap` / macOS Seatbelt), and MCP client (`stdio` + Streamable HTTP). |
| `crates/octos-ui-protocol` | Minimal Octos UI Protocol (OUP) JSON-RPC 2.0 wire types and frame codec. |
| `crates/octos-store` | Unified SQLite + JSONL persistence for sessions, messages, users, one-time login links, team workspace grants, goals/cron, LLM routes, and MCP connectors. |
| `crates/octos-server` | Thin Axum HTTP + `/api/ui-protocol/ws` server driving `octos-harness` via `HarnessTurnBackend`, supporting solo loopback mode and minimal multi-user / team workspaces. |
| `crates/octos-cli` | Thin `octos` binary: `chat`, `serve`, `init`, `ext`, `skill`, `mcp`, `goal`, `cron`, `user`. |

## Quick Start

```bash
# Build and test the workspace
cargo test --workspace --locked

# Initialize local profile & default LLM route
octos init --provider openai --base-url https://api.openai.com/v1 --model gpt-5

# Install official on-demand extensions (builds binary, registers MCP, installs SKILL.md)
octos ext list
octos ext install web-tools office voice

# Optional: set encrypted env vars (e.g. search API keys) on a stdio MCP connector
octos mcp env web-tools TAVILY_API_KEY=... BRAVE_API_KEY=...

# Terminal coding agent (interactive or single-shot)
octos chat --prompt "Inspect this repo and run tests"

# Start local solo server for octoscode-web
octos serve --solo --port 8080

# Minimal multi-user server + one-time passwordless login link
octos user create alice@example.com --name "Alice" --admin
octos user create-login-link alice@example.com --base-url https://octos.example.com
octos serve --host 0.0.0.0 --port 8080
```

## Official Opt-In Extensions (Migrated Peripheral Features)

| Extension | Replaces (legacy `main`) | Standalone Repo | Install |
|---|---|---|---|
| `web-tools` | `tools/browser`, `octos-research`, `deep-search`, `deep-crawl` | [`octos-org/octos-web-tools`](https://github.com/octos-org/octos-web-tools) | `octos ext install web-tools` |
| `office` | `app-skills/office`, `pptx-runtime` | [`octos-org/octos-office`](https://github.com/octos-org/octos-office) | `octos ext install office` |
| `voice` | `octos-ext-voice`, `platform-skills/voice` | [`octos-org/octos-voice`](https://github.com/octos-org/octos-voice) | `octos ext install voice` |
| `channels` | `octos-bus` (Telegram, Discord, Feishu, WeCom, Matrix) | [`octos-org/octos-channels`](https://github.com/octos-org/octos-channels) | `octos ext install channels` |

See **[`docs/EXTENSIONS.md`](docs/EXTENSIONS.md)** for full migration notes, `octos skill install`, and custom MCP attachment.

# octos (`v3-slim`)

> **Looking for legacy modules (`octos-bus`, `browser`, `research`, `office`, `voice`, `oasp`)?**  
> They were extracted into standalone opt-in repos or simplified. See **[`docs/EXTENSIONS.md`](docs/EXTENSIONS.md)** for the migration map and one-line `octos ext install`. The full pre-split codebase remains intact on the `main` branch.

Minimal, fast Rust coding agent harness, thin WebSocket/HTTP server, and CLI.

`v3-slim` trims the legacy 490K-line monolith down to **6 focused crates (~14K LOC)** with a single agent loop, minimal multi-user auth, and opt-in external extensions over MCP / OUP.

## Architecture (6 crates)

| Crate | Role |
|---|---|
| `crates/octos-llm` | Unified streaming client for OpenAI, OpenAI-compatible, Anthropic, and Gemini with retry, prompt caching telemetry (`cache_read_tokens`), and `effort` passthrough. |
| `crates/octos-harness` | Single agent loop, context compaction, core coding tools (`exec_command`, `read_file`, `write_file`, `edit_file`, `apply_patch`, `search`, `subagent`), workspace sandbox, approval hook, and MCP client (`stdio` + Streamable HTTP). |
| `crates/octos-ui-protocol` | Minimal Octos UI Protocol (OUP) JSON-RPC 2.0 wire types and frame codec. |
| `crates/octos-store` | Unified SQLite + JSONL persistence for sessions, messages, users, one-time login links, team workspace grants, LLM routes, and MCP connectors. |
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

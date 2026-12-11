# octos (`v3-slim`)

Minimal, fast Rust coding agent harness, thin WebSocket/HTTP server, and CLI.

`v3-slim` strips the legacy 490K-line monolith down to **6 focused crates (~13.5K LOC)** with a single agent loop, minimal multi-user auth, and opt-in external tools over MCP / OUP.

## Architecture (6 crates)

| Crate | Role |
|---|---|
| `crates/octos-llm` | Unified streaming client for OpenAI, Anthropic, and Gemini with retry, prompt caching telemetry (`cache_read_tokens`), and `effort` passthrough. |
| `crates/octos-harness` | Single agent loop, context compaction, core coding tools (`exec_command`, `read_file`, `write_file`, `edit_file`, `apply_patch`, `search`, `subagent`), workspace sandbox, approval hook, and MCP client (`stdio` + Streamable HTTP). |
| `crates/octos-ui-protocol` | Minimal Octos UI Protocol (OUP) JSON-RPC 2.0 wire types and frame codec. |
| `crates/octos-store` | Unified SQLite + JSONL persistence for sessions, messages, users, one-time login links, team workspace grants, LLM routes, and MCP connectors. |
| `crates/octos-server` | Thin Axum HTTP + `/api/ui-protocol/ws` server driving `octos-harness` via `HarnessTurnBackend`, supporting solo loopback mode and minimal multi-user / team workspaces. |
| `crates/octos-cli` | Thin `octos` binary with 5 subcommands: `chat`, `serve`, `init`, `mcp`, `user`. |

## Quick Start

```bash
# Build and test the workspace
cargo test --workspace

# Initialize local profile & default LLM route
octos init --provider openai --base-url https://api.openai.com/v1 --model gpt-5

# Terminal coding agent (interactive or single-shot)
octos chat --prompt "Inspect this repo and run tests"

# Start local solo server for octoscode-web
octos serve --solo --port 8080

# Minimal multi-user server + one-time passwordless login link
octos user create alice@example.com --name "Alice" --admin
octos user create-login-link alice@example.com --base-url https://octos.example.com
octos serve --host 0.0.0.0 --port 8080
```

## Opt-In External Ecosystem

Peripheral features live in standalone repositories and attach on demand via `octos mcp add` or OUP HTTP/WS:

- **`octos-org/octos-channels`** — Standalone IM bridge (Telegram, Discord, Feishu, WeCom, Matrix) connecting to `octos serve` over OUP HTTP/WS.
- **`octos-org/octos-web-tools`** — Standalone MCP server for headless browser automation, web search, and web extraction (`octos mcp add web-tools --command octos-web-tools`).
- **`octos-org/octos-office`** — Standalone CLI / MCP server for DOCX, PPTX, and XLSX workflows (`octos mcp add office --command octos-office`).
- **`octos-org/octos-voice`** — Standalone voice / ASR / TTS MCP server (`octos mcp add voice --command octos-voice`).

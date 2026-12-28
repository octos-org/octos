# Octos

[中文](README-zh.md)

> **Looking for legacy modules (`octos-bus`, `browser`, `research`, `office`, `voice`)?**
> They were extracted into standalone opt-in repos or simplified. See **[`docs/EXTENSIONS.md`](docs/EXTENSIONS.md)** for the full accounting and one-line `octos ext install`. The previous server is preserved on [`release/v2`](https://github.com/octos-org/octos/tree/release/v2).

Minimal, fast Rust coding agent harness, thin WebSocket/HTTP server, and CLI.

Octos 3.0 consists of **7 crates** with a policy-free L1 kernel loop, L0/L1/L2 separation, minimal multi-user auth, and opt-in external extensions over MCP / OUP.

## Architecture (7 crates)

| Crate | Role |
|---|---|
| `crates/octos-llm` | L0 streaming client for OpenAI, OpenAI Responses, Anthropic, Gemini, Vertex AI, and OASP with retry, failover, prompt caching (`cache_read_tokens`), and `effort` passthrough. |
| `crates/octos-kernel` | L1 policy-free agent loop (`Agent::run`), `Tools` trait, `Hook` policy/telemetry interface, and `Budget`. |
| `crates/octos-harness` | L2 harness policy hooks, context compaction, core coding tools (`exec_command`, `read_file`, `write_file`, `edit_file`, `apply_patch`, `search`, `subagent`, `workflow_run`), cross-platform sandbox (Linux `bwrap` / Landlock+seccomp, macOS Seatbelt, Windows AppContainer), and MCP client (`stdio` + Streamable HTTP). |
| `crates/octos-ui-protocol` | Minimal Octos UI Protocol (OUP) JSON-RPC 2.0 wire types and frame codec. |
| `crates/octos-store` | Unified SQLite + JSONL persistence for sessions, messages, users, one-time login links, team workspace grants, goals/cron, LLM routes, and MCP connectors. |
| `crates/octos-server` | Thin Axum HTTP + `/api/ui-protocol/ws` server driving `octos-harness` via `HarnessTurnBackend`, supporting solo loopback mode and minimal multi-user / team workspaces. |
| `crates/octos-cli` | Thin `octos` binary: `chat`, `serve`, `init`, `ext`, `skill`, `mcp`, `goal`, `cron`, `user`, `migrate`. |

## Upgrading from 2.x

Update [Web](https://github.com/octos-org/octoscode-web) first. Current Web accepts both `octos-ui/v1alpha1` and `octos-ui/v2`. Octos 3.0 serves the latter. For a first import, keep the old directory and use a separate destination. Stop writers before applying the import.

```bash
cargo build --locked -p octos-cli
export OCTOS_DATA_DIR="$HOME/.octos-v3"
./target/debug/octos migrate --from "$HOME/.octos" --dry-run
# Review the plan, then confirm the import interactively.
./target/debug/octos migrate --from "$HOME/.octos"
```

The import reads profiles, routes, MCP connectors and transcripts, including root sessions without `config.json`. It backs up the configuration and existing destination database before writing. Review keychain warnings and re-enter those secrets. Regular files under each source's `media/` up to 50 MiB can be copied. Missing, external or linked files remain references. Keep the original data for rollback with the [2.x server](https://github.com/octos-org/octos/tree/release/v2) and [matching Web](https://github.com/octos-org/octoscode-web/tree/release/v2). New 3.0 conversations stay in the new directory.

## Quick Start

```bash
# Build and test the workspace
cargo test --workspace --locked
cargo install --locked --path crates/octos-cli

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

# Alternatively, use Docker Compose for the server or a single CLI turn
docker compose up -d
docker compose --profile chat run --rm octos-chat --prompt "Inspect this repo"
```

The server uses `OCTOS_ADMIN_TOKEN` for a static administrator token and `GET /healthz` for health checks. Use the installer from the same release as the binary.

At the start of each turn, `octos serve` gets the context window and output limit for the selected model. On OASP, the matching entry in `oasp/hello` supplies the deployment limits. [The model catalog](model_catalog.json) supplies defaults for fields the engine omits. With neither source, Octos uses a 65,536-token window and a 16,384-token output limit. Reasoning effort sets the initial output budget within those limits. The server ignores `OCTOS_CONTEXT_WINDOW` and `OCTOS_MAX_OUTPUT_TOKENS`. For a single CLI run, `octos chat` still accepts `--context-window` and `--max-output-tokens`.

## Official Extensions (Migrated Peripheral Features)

3.0 release bundles (`install.sh`, `install.ps1`, Docker, and Homebrew once `3.0.0` is tagged — `Formula/octos.rb` tracks the latest published stable release tag) ship **`office`** (`octos-office` + `office`, `pptx`, and `designcraft-editorial` skills) pre-bundled and auto-registered out of the box; all other extensions install on demand via `octos ext install`:

| Extension | Replaces (2.x) | Standalone Repo | Install / Upgrade |
|---|---|---|---|
| `web-tools` | `tools/browser`, `octos-research`, `deep-search`, `deep-crawl` | [`octos-org/octos-web-tools`](https://github.com/octos-org/octos-web-tools) | `octos ext install web-tools` |
| `office` | `app-skills/office`, `pptx-runtime` | [`octos-org/octos-office`](https://github.com/octos-org/octos-office) | Pre-bundled in releases (or `octos ext install office`) |
| `voice` | `octos-ext-voice`, `platform-skills/voice` | [`octos-org/octos-voice`](https://github.com/octos-org/octos-voice) | `octos ext install voice` |
| `channels` | `octos-bus` (Telegram, Discord, Feishu, WeCom, Matrix) | [`octos-org/octos-channels`](https://github.com/octos-org/octos-channels) | `octos ext install channels` |

See **[`docs/EXTENSIONS.md`](docs/EXTENSIONS.md)** for full migration notes, `octos skill install`, and custom MCP attachment. See [AGENTS.md](AGENTS.md) for development guidance.

## License

[Apache-2.0](LICENSE).

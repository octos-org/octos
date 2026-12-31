# Octos

[中文](README-zh.md) · [Architecture](docs/ARCHITECTURE.md) · [Configuration and usage](docs/CONFIGURATION.md) · [GAAC and OASP](docs/GAAC.md) · [Extensions](docs/EXTENSIONS.md)

The `next` branch contains Octos 3.0, a Rust coding agent with a terminal client and an HTTP/WebSocket server. The CLI and server share the same agent loop, coding tools and workspace policies.

## Quick start

From a checkout of `next` with the [Rust toolchain used by CI](docs/TESTING.md), install the CLI. For the GAAC example, provide `GAAC_API_KEY` through your secret manager and set `GAAC_MODEL` to a model ID available to your account.

```bash
cargo install --locked --path crates/octos-cli
OCTOS_DATA_DIR="$HOME/.octos-gaac-http" \
  octos chat --provider gaac \
  --model "${GAAC_MODEL:?}" --prompt 'Explain the layout of this repository.'
```

For native OASP, use `--provider gaac-oasp`. See [both examples](docs/GAAC.md) and [other providers](docs/CONFIGURATION.md). Omit `--prompt` in a terminal for an interactive session.

After configuring a profile, run `octos serve --solo --port 4173 --web-dir /path/to/octoscode-web/apps/web/dist` to serve the built Web client and API together. Omit `--web-dir` to serve only the API. See [server setup](docs/CONFIGURATION.md#serving-clients) for deployment details and [sandbox behavior](docs/SANDBOX.md) for command execution.

Octos 3.0 consists of **9 crates** with a policy-free L1 kernel loop, L0/L1/L2 separation, built-in three-tier core memory + pure-Rust local embedding engine, minimal multi-user auth, and opt-in external extensions over MCP / OUP.

## Architecture (9 crates)

| Crate | Role |
|---|---|
| `crates/octos-llm` | L0 streaming client for OpenAI, OpenAI Responses, Anthropic, Gemini, Vertex AI, and OASP with retry, failover, prompt caching (`cache_read_tokens`), `effort` passthrough, and pure-Rust HTTP `EmbeddingProvider`. |
| `crates/octos-embed` | Pure-Rust in-process GGUF embedding inference engine (`EmbeddingGemma-300M`, Q8_0/F16/F32, SentencePiece BPE, Matryoshka 256d, zero C++/CMake, `deny(unsafe_code)`). |
| `crates/octos-kernel` | L1 policy-free agent loop (`Agent::run`), `Tools` trait, `Hook` policy/telemetry interface, and `Budget`. |
| `crates/octos-memory` | Built-in three-tier personal memory engine: hot-tier `MEMORY.md`, warm knowledge bank (`bank/`), hybrid BM25 + HNSW `RecallStore`, `EpisodeStore`, injection screening, and locked LLM consolidation (`consolidate`). |
| `crates/octos-harness` | L2 harness policy hooks, context compaction, core coding & memory tools (`exec_command`, `read_file`, `write_file`, `edit_file`, `apply_patch`, `search`, `subagent`, `workflow_run`, `memory_search`, `memory_load`, `memory_note`, `record_memory_use`), cross-platform sandbox (Linux `bwrap` / Landlock+seccomp, macOS Seatbelt, Windows AppContainer), and MCP client (`stdio` + Streamable HTTP). |
| `crates/octos-ui-protocol` | Minimal Octos UI Protocol (OUP) JSON-RPC 2.0 wire types and frame codec. |
| `crates/octos-store` | Unified SQLite + JSONL persistence for sessions, messages, users, one-time login links, team workspace grants, goals/cron, LLM routes, and MCP connectors. |
| `crates/octos-server` | Thin Axum HTTP + `/api/ui-protocol/ws` server driving `octos-harness` via `HarnessTurnBackend`, supporting solo loopback mode, profile-isolated `memory/*` RPCs, and minimal multi-user / team workspaces. |
| `crates/octos-cli` | Thin `octos` binary: `chat`, `serve`, `init`, `ext`, `skill`, `memory`, `mcp`, `goal`, `cron`, `user`, `migrate`. |

## Upgrading from 2.x

Update [Web](https://github.com/octos-org/octoscode-web) first. Current Web accepts both `octos-ui/v1alpha1` and `octos-ui/v2`. Octos 3.0 serves the latter. For a first import, keep the old directory and use a separate destination. Stop writers before applying the import.

```bash
cargo build --locked -p octos-cli
export OCTOS_DATA_DIR="$HOME/.octos-v3"
./target/debug/octos migrate --from "$HOME/.octos" --dry-run
# Review the plan, then confirm the import interactively.
./target/debug/octos migrate --from "$HOME/.octos"
```

The import reads profiles, routes, MCP connectors and transcripts, including root sessions without `config.json`. It backs up the configuration and existing destination database before writing. Review keychain warnings and re-enter those secrets. Regular files under each source's `media/` up to 50 MiB can be copied. Missing, external or linked files remain references. For rollback, keep the original data and the matching 2.x server and Web versions. New 3.0 conversations stay in the new directory.

## Extensions

Use `octos ext list` to check the extensions installed with your build. The CLI can install missing extensions on demand.

| Extension | Replaces (2.x) | Standalone Repo | Install / Upgrade |
|---|---|---|---|
| `web-tools` | `tools/browser`, `octos-research`, `deep-search`, `deep-crawl` | [`octos-org/octos-web-tools`](https://github.com/octos-org/octos-web-tools) | `octos ext install web-tools` |
| `office` | `app-skills/office`, `pptx-runtime` | [`octos-org/octos-office`](https://github.com/octos-org/octos-office) | Pre-bundled in releases (or `octos ext install office`) |
| `voice` | `octos-ext-voice`, `platform-skills/voice` | [`octos-org/octos-voice`](https://github.com/octos-org/octos-voice) | `octos ext install voice` |
| `channels` | `octos-bus` (Telegram, Discord, Feishu, WeCom, Matrix) | [`octos-org/octos-channels`](https://github.com/octos-org/octos-channels) | `octos ext install channels` |

See **[`docs/EXTENSIONS.md`](docs/EXTENSIONS.md)** for full migration notes, `octos skill install`, and custom MCP attachment. See [AGENTS.md](AGENTS.md) for development guidance.

## License

[Apache-2.0](LICENSE).

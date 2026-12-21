# Octos (`next` Branch) Scope, Extensions & Migration Status

> **Status (`next` working branch — `main` is untouched):** `next` consolidates Octos into ~20K LOC across 7 crates (`octos-llm`, `octos-kernel`, `octos-harness`, `octos-ui-protocol`, `octos-store`, `octos-server`, `octos-cli`). **`main` will not be modified or replaced until maintainer alignment on [octos#4091](https://github.com/octos-org/octos/issues/4091) and benchmark/acceptance gates pass.** All legacy code remains intact on `main`.

## Legacy Feature Accounting (Honest Classification)

Each legacy module on `main` falls into one of three categories: **Extracted (core parity)**, **Simplified Replacement (reduced scope)**, or **Removed (not in `next` or split repos)**.

### 1. Extracted / Simplified into Standalone Repos (Install On Demand)

| Legacy Module (`main`) | Status | New Repo | What Is Included vs. Omitted |
|---|---|---|---|
| `crates/octos-bus` (Telegram, Discord, Feishu, WeCom, Matrix) | **Simplified replacement** | [`octos-org/octos-channels`](https://github.com/octos-org/octos-channels) | Standalone OUP WS bridge (`/api/ui-protocol/ws`) with Telegram polling, Discord Gateway, Feishu webhook, WeCom (SHA-1 + AES-256-CBC + group webhook), Matrix `/sync`. **Omitted:** Email channel, Matrix user-mode bridge, `wecom_bot` WS long-connection, embedded session store, cron. |
| `crates/octos-agent/src/tools/browser*`, `octos-research`, `deep-search`, `deep-crawl` | **Simplified replacement** | [`octos-org/octos-web-tools`](https://github.com/octos-org/octos-web-tools) | Standalone MCP Server (stdio + HTTP): `web_fetch` (fail-closed SSRF), `web_search` (Tavily/Brave/Serper/DDG), basic CDP browser (`browser_open`/`snapshot`/`act`). **Omitted:** multi-step research pipeline, browser human handoff, persistent profiles, download manager. |
| `crates/app-skills/office`, `crates/app-skills/pptx-runtime` | **Extracted (full parity via MCP)** | [`octos-org/octos-office`](https://github.com/octos-org/octos-office) | Pure-Rust OOXML + full native DeckCraft PPTX CLI & MCP Server (`pptx_tool` with native PNG slide rendering, Apple Vision OCR on macOS, `review_sheet`/`review_pack` MCP image return, QA/page gates, bundled craft-fonts; `workflow_driver` for `octos-harness`'s generic `workflow_run` Maker/Reviewer/Arbitrator loop; plus `create_docx/xlsx/pptx`, `extract`, `unpack`/`pack` and all PPTX skill references). |
| `crates/octos-ext-voice`, `crates/platform-skills/voice` | **Simplified replacement** | [`octos-org/octos-voice`](https://github.com/octos-org/octos-voice) | Standalone MCP Server: `voice_synthesize`, `voice_transcribe`, `voice_status` (OpenAI-compatible TTS/STT + local fallback). **Omitted:** real-time full-duplex voice turns, OminiX voice model management. |

### 2. Kept in `next` Core (Minimal Form)

- **LLM, Kernel & Harness** (`octos-llm`, `octos-kernel`, `octos-harness`): L1 policy-free loop (`octos-kernel`) + L2 policy hooks, core tools (`exec_command`, `read_file`, `write_file`, `edit_file`, `apply_patch`, `search`, `subagent`, `workflow_run`), MCP client (`workflow_driver` 3-verb generic workflow runner supporting both persistent role-isolated agentic turns and packed single-turn multimodal jobs with `attachments` / `fresh_session` / `output_path` / `effort` / `max_output_tokens` + OASP work-group `straggler_boost`), `AGENTS.md`/`SKILL.md`/`MEMORY.md` + multi-file skill reference loading, Linux `bwrap` / macOS Seatbelt sandbox, OpenAI/Anthropic/Gemini/OpenAI-compatible/OASP providers + `FallbackProvider` failover.
- **Server, Store & CLI** (`octos-store`, `octos-ui-protocol`, `octos-server`, `octos-cli`): Thin Axum HTTP + OUP WS, SQLite WAL + JSONL store, solo mode + minimal multi-user (one-time login links, team invite links, `owner`/`editor`/`reviewer` RBAC), minimal unified `goal` + 5-field `cron`, `usage/summary`, `session/search`, `octos ext` & `octos skill`.

### 3. Removed (Not Carried Forward in `next`)

- `octos-llm`: `vertex`, `openai_responses`, `credential_pool`, `adaptive`, `ominix`, billing/quota enforcement.
- `octos-server` / `octos-agent` / extra crates: `octos-fleet` & `octos-fleet-worker`, `peers` / `octos-ext-peers`, `octos-memory` vector/entity store & `octos-embed-llama`, `octos-plugin` legacy SDK, `octos-services`, `octos-workflows`, `octos-diagnostics`, `weather`, `smart-home`, `ominix_runtime`, mandatory SMTP OTP login, heavy admin audit/metrics dashboards, `scripts/export-minimal.py`, and runtime legacy data recovery layers. *(Offline one-shot migration tool proposal is tracked in [octos#4091](https://github.com/octos-org/octos/issues/4091).)*

---

## One-Line Extension Management (`octos ext`)

```bash
# Inspect available extensions and current installation state
octos ext list

# Install one or more extensions into ~/.octos/bin (auto-registers MCP + installs SKILL.md)
octos ext install web-tools office voice

# Install the standalone IM bridge (writes starter ~/.octos/channels.toml)
octos ext install channels
~/.octos/bin/octos-channels --config ~/.octos/channels.toml --octos-url http://127.0.0.1:8080

# Remove binary, unregister MCP connector, and delete SKILL.md cleanly
octos ext remove voice
```

## Skill Packages (`octos skill`) & Custom MCP Servers

```bash
octos skill list
octos skill install https://github.com/octos-org/octos-office --name office
octos skill remove office

octos mcp add my-tool -- /path/to/my-mcp-binary --flag
octos mcp add remote-tool --url http://127.0.0.1:9000/mcp
```

# Octos 3.0 extensions and migration

Octos 3.0 keeps the core runtime, memory, harness, server and CLI in [eight crates](../README.md#architecture-8-crates). The [upgrade instructions](../README.md#upgrading-from-2x) cover the data import. See [#4091](https://github.com/octos-org/octos/issues/4091) for the design discussion and benchmark history.

## 2.x feature migration

The tables describe which features moved to extensions, changed scope or were removed.

### 1. Extracted / Simplified into Standalone Repos (Install On Demand)

| Legacy module (2.x) | Status | New Repo | Scope |
|---|---|---|---|
| `crates/octos-bus` (Telegram, Discord, Feishu, WeCom, Matrix) | **Simplified replacement** | [`octos-org/octos-channels`](https://github.com/octos-org/octos-channels) | Standalone OUP WS bridge (`/api/ui-protocol/ws`) with Telegram polling, Discord Gateway, Feishu webhook, WeCom (SHA-1 + AES-256-CBC + group webhook), Matrix `/sync`. **Omitted:** Email channel, Matrix user-mode bridge, `wecom_bot` WS long-connection, embedded session store, cron. |
| `crates/octos-agent/src/tools/browser*`, `octos-research`, `deep-search`, `deep-crawl` | **Extracted via MCP** | [`octos-org/octos-web-tools`](https://github.com/octos-org/octos-web-tools) | Standalone MCP Server (stdio + HTTP): 18-engine sandboxed OctoScript metasearch (`octos-research` with `impersonate` enabled by default), `web_search` (metasearch → SearXNG / optional Agent Reach API via `AGENT_REACH_URL` → Tavily/Exa/Brave/Serper/You/Keenable/Perplexity with quota rotation → DDG/Bing SERP), `web_fetch` (DNS-pinned SSRF, per-host throttling, readability + headless Chrome render fallback), `deep_search` (multi-round search, reference chasing, site crawl, `items.json`), `deep_crawl` (BFS headless Chrome crawler with in-browser CDP `Fetch` SSRF blocking), interactive `browser_open`/`snapshot`/`act`, and `workflow_driver` (`workflow: "deep_research"` and `"synthesize_research"` for `octos-harness`'s `workflow_run`). Configure optional search providers & API keys in the connector's encrypted env via `octos mcp env web-tools KEY=VAL`. **Omitted:** browser human handoff, persistent profiles, download manager. |
| `crates/app-skills/office`, `crates/app-skills/pptx-runtime` | **Extracted via MCP** | [`octos-org/octos-office`](https://github.com/octos-org/octos-office) | Pure-Rust OOXML + full native DeckCraft PPTX & DesignCraft Editorial CLI & MCP Server (`pptx_tool` with native PNG slide rendering, Apple Vision OCR on macOS, `review_sheet`/`review_pack` MCP image return, QA/page gates, bundled craft-fonts; `designcraft_tool` embedding headless DesignCraft v0.23.0 for broadsheet/magazine/report `.dcs` layout, ISO PDF/X-4 / IDML / EPUB / HTML export, overset/preflight/bounds audits, native PNG gallery & region crop inspection; `workflow_driver` for `octos-harness`'s generic `workflow_run` Maker/Reviewer/Arbitrator loop; plus `create_docx/xlsx/pptx`, `extract`, `unpack`/`pack`, `pptx` and `designcraft-editorial` skill bundles). |
| `crates/octos-ext-voice`, `crates/platform-skills/voice` | **Simplified replacement** | [`octos-org/octos-voice`](https://github.com/octos-org/octos-voice) | Standalone MCP Server: `voice_synthesize`, `voice_transcribe`, `voice_status` (OpenAI-compatible TTS/STT + local fallback). **Omitted:** real-time full-duplex voice turns, OminiX voice model management. |

### 2. Kept in 3.0 Core (Minimal Form)

- **LLM, Kernel, Memory & Harness** (`octos-llm`, `octos-kernel`, `octos-memory`, `octos-harness`): L1 policy-free loop (`octos-kernel`) + built-in three-tier personal memory engine (`octos-memory`: hot `MEMORY.md`, warm `bank/` entity pages, hybrid BM25 + HNSW `RecallStore`, `EpisodeStore`, injection screening, locked LLM `consolidate`) + L2 policy hooks, core coding & memory tools (`exec_command`, `read_file`, `write_file`, `edit_file`, `apply_patch`, `search`, `subagent`, `workflow_run`, `memory_search`, `memory_load`, `memory_note`, `record_memory_use`), MCP client (`workflow_driver` 3-verb generic workflow runner supporting both persistent role-isolated agentic turns and packed single-turn multimodal jobs with `attachments` / `fresh_session` / `output_path` / `effort` / `max_output_tokens` + OASP work-group `straggler_boost`), `AGENTS.md`/`SKILL.md`/`MEMORY.md` + multi-file skill reference loading, Linux `bwrap` / Landlock+seccomp, macOS Seatbelt, Windows AppContainer sandbox, OpenAI (Chat Completions, Responses, and `/embeddings`), Anthropic, Gemini, Vertex AI, OpenAI-compatible and OASP providers + `FallbackProvider` failover.
- **Server, Store & CLI** (`octos-store`, `octos-ui-protocol`, `octos-server`, `octos-cli`): Thin Axum HTTP + OUP WS, SQLite WAL + JSONL store, solo mode + minimal multi-user (one-time login links, team invite links, `owner`/`editor`/`reviewer` RBAC), profile-isolated `memory/*` RPCs, minimal unified `goal` + 5-field `cron`, `usage/summary`, `session/search`, `octos memory`, `octos ext` & `octos skill`.

### 3. Removed (Not Carried Forward in 3.0)

- `octos-llm`: `credential_pool`, `adaptive`, `ominix`, billing/quota enforcement.
- `octos-server` / `octos-agent` / extra crates: `octos-fleet` & `octos-fleet-worker`, `peers` / `octos-ext-peers`, `octos-embed-llama` (local C++ llama.cpp embedder — 3.0 uses pure-Rust BM25 + optional HTTP `/embeddings`), `octos-plugin` legacy SDK, `octos-services`, `octos-workflows`, `octos-diagnostics`, `weather`, `smart-home`, `ominix_runtime`, mandatory SMTP OTP login, heavy admin audit/metrics dashboards, `scripts/export-minimal.py`, and runtime legacy data recovery layers. Use `octos migrate` to import 2.x data (including `memory/` and `recall.redb`).

---

## Pre-Bundled `office` Extension & One-Line Management (`octos ext`)

Official release bundles (`install.sh`, `install.ps1`, `deploy.ps1`, Homebrew, and `Dockerfile`) pre-bundle `octos-office` alongside `octos` together with a read-only `bundled-skills/` directory (`office`, `pptx`, and `designcraft-editorial`). On first startup (`octos init`, `octos chat`, or `octos serve`), `octos` automatically detects the co-located `octos-office` binary, registers the `office` MCP connector once (preserving any subsequent `octos mcp disable` / `octos mcp remove` / `octos ext remove`), and loads `bundled-skills/` at lower precedence than workspace (`.octos/skills`, `.agents/skills`) and user (`<data_dir>/skills`) skills.

Use `octos ext` to inspect bundled/installed extensions, install opt-in extensions, or upgrade/override `office` from source:

```bash
# Inspect available extensions and current installation state (installed / bundled / no)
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
octos mcp env web-tools TAVILY_API_KEY=... BRAVE_API_KEY=...
octos mcp env web-tools --unset TAVILY_API_KEY
```

## Building a Generic `workflow_driver` MCP Extension

Any standalone MCP server (PPTX, XLSX, DOCX, UI/code review, etc.) can plug into `octos-harness`'s domain-agnostic `workflow_run` tool without adding a single line of domain code to Octos core. Expose one MCP tool named `workflow_driver` (automatically hidden from direct LLM calls and invoked only by `WorkflowRunner`) supporting three verbs:

1. **`op: "prepare"`** — receives `{ workflow, coordinator, tool_prefix, input }`, validates/pins inputs, optionally precomputes deterministic drafts/previews, and returns `{ workflow_id, status: "ready", deliverable, items: [...], max_rounds, max_calls_per_turn }`.
2. **`op: "next"`** — receives `{ workflow, workflow_id, coordinator, tool_prefix }`. Consumes any finished worker outputs, advances domain state deterministically, and returns `{ done, blocked, jobs: [...], summary }`. Each job in `jobs` supports:
   - Required: `item`, `phase`, `role`, `identity` (injected into the worker's MCP env as `OCTOS_AGENT_IDENTITY` / `OCTOS_CONTINUATION_OWNER`), `prompt`.
   - Scheduling: optional `serial_group`, `state_key`, `max_model_calls` (`1..=256`), `allowed_tools` (`null` = default tools, `[]` = single-turn structured output with no tools).
   - **Packed single-turn mode (recommended for high speed & low context):** set `attachments: ["rel/img1.jpg", ...]` (workspace-confined images injected inline before `prompt`), `system_instructions` (shared role prompt for OASP system-root prefix caching), `allowed_tools: []`, `max_model_calls: 1`, `fresh_session: true` (drops KV context immediately on exit), `output_path: ".octos/.../reply.txt"` (atomically written by `WorkflowRunner` for `op: "next"` to parse and execute deterministically in pure code), plus optional `effort` (`off|low|medium|high|max`) and `max_output_tokens`.
3. **`op: "finalize"`** runs once `op: "next"` reports `done: true` with no workers in flight. The driver assembles the deliverable and returns its path, result, and any limitations. The parent receives these as ordinary tool data under `finalize`. The parent chooses `next` when it calls `workflow_run`, before the driver starts. With `reply`, successful finalization leaves a normal model answer without tools. With `continue`, the parent retains its authorized tools for other requested work. A blocked or failed workflow, or new user input, keeps tools available. The driver cannot end the parent turn.

When running on an OASP provider, `workflow_run` automatically opens a correlated `policy=all` work group with `straggler_boost=true`, binds all worker contexts to it, schedules items continuously via `FuturesUnordered` (no round barriers), and seals the group on exit. Reference implementations: `octos-office` (`src/workflow.rs` + `src/pptx_packed.rs`) and `octos-web-tools` (`src/workflow.rs`).

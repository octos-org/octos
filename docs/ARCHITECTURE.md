# Octos Architecture (`next` / 3.0)

Octos 3.0 (`next`) consolidates the workspace into **8 crates** with strict L0 / L1 / L2 layering, a built-in core three-tier memory engine (`octos-memory`), and opt-in external extensions over MCP / OUP.

> **2.x history**: The legacy 2.x multi-crate architecture (`octos-core`, `octos-agent`, `octos-bus`, `octos-services`, etc.) is preserved intact on the [`release/v2`](https://github.com/octos-org/octos/tree/release/v2) branch.

## Workspace Layering (8 Crates)

```
L2 / App:  octos-cli ──► octos-server ──► octos-store
                │             │       └──► octos-ui-protocol
                └──────► octos-harness ──► octos-memory
                              │                 │
L1 / Core:               octos-kernel           │
                              │                 │
L0 / LLM:                 octos-llm ◄───────────┘
```

| Layer | Crate | Responsibility |
|---|---|---|
| **L0** | `crates/octos-llm` | Streaming LLM providers (OpenAI Chat & Responses, Anthropic, Gemini, Vertex AI, OASP via `oasp-sdk`), failover (`FallbackProvider`), retries, prompt caching, reasoning `effort`, model catalog limits, and pure-Rust HTTP `EmbeddingProvider`. |
| **L1** | `crates/octos-kernel` | Policy-free agent execution loop (`Agent::run`), parallel read-only / serial mutating tool dispatch, `Tools` & `Hook` traits, `Budget` enforcement, telemetry timing. Depends **only** on `octos-llm`. |
| **Memory** | `crates/octos-memory` | Built-in three-tier personal memory engine: hot `MEMORY.md`, warm knowledge bank (`bank/`), hybrid BM25 + HNSW `RecallStore`, `EpisodeStore`, injection screening, and locked LLM consolidation (`consolidate`). Depends **only** on `octos-llm`. |
| **L2** | `crates/octos-harness` | Concrete coding & core memory tools (`exec_command`, `read_file`, `write_file`, `edit_file`, `apply_patch`, `search`, `subagent`, `workflow_run`, `ask_user`, `memory_search`, `memory_load`, `memory_note`, `record_memory_use`), context compaction, cross-platform OS sandbox (`sandbox.rs`), approval hooks, workspace/skill discovery, MCP client (`stdio` + Streamable HTTP). |
| **Wire** | `crates/octos-ui-protocol` | Octos UI Protocol (`octos-ui/v2`, JSON-RPC 2.0) wire types and frame codec. |
| **Store** | `crates/octos-store` | Unified SQLite (WAL + split read pool) + JSONL persistence for sessions, messages, users, login links, team workspaces, goals/cron, LLM routes, and MCP connectors, with AES-256-GCM at-rest secret encryption (`crypto.rs`). |
| **Host** | `crates/octos-server` | Thin Axum HTTP + `/api/ui-protocol/ws` and `--stdio` JSON-RPC server driving `octos-harness` via `HarnessTurnBackend`, supporting solo loopback mode, profile-isolated `memory/*` RPCs, and minimal multi-user / team workspaces. |
| **CLI** | `crates/octos-cli` | Unified `octos` binary (`chat`, `serve`, `init`, `ext`, `skill`, `memory`, `mcp`, `goal`, `cron`, `user`, `migrate`) and early `__octos-sandbox-exec` self-reexec dispatch. |

## Key Invariants

1. **Zero product leakage into L1**: `crates/octos-kernel` contains no OUP, SQLite, sandbox, MCP, browser, office, voice, or IM concepts.
2. **Peripheral features stay out-of-core**: Web research/browser, Office/PPTX/Editorial, Voice, and IM channels live in standalone extension repos installed via `octos ext install <name>` (see [`EXTENSIONS.md`](EXTENSIONS.md)).
3. **Hard security boundaries**:
   - Command execution confinement is OS-enforced and fail-closed by default (see [`SANDBOX.md`](SANDBOX.md)).
   - File tools validate canonical workspace containment and reject symlink escapes.
   - HTTP/WS server enforces origin checks (CORS/CSWSH), cross-tenant ownership isolation, SSRF blocking, and encrypted secret storage.

# Octos Architecture (`next` / 3.0)

Octos 3.0 (`next`) consolidates the workspace into **9 crates** with strict L0 / L1 / L2 layering, a built-in core three-tier memory engine (`octos-memory`) + pure-Rust local GGUF embedder (`octos-embed`), and opt-in external extensions over MCP / OUP.

## Workspace Layering (9 Crates)

```
L2 / App:  octos-cli ──► octos-server ──► octos-store
                │             │       └──► octos-ui-protocol
                ├──────► octos-embed ──────────────────────────┐
                └──────► octos-harness ──► octos-memory        │
                              │                 │              │
L1 / Core:               octos-kernel           │              │
                              │                 │              │
L0 / LLM:                 octos-llm ◄───────────┴──────────────┘
```

| Layer | Crate | Responsibility |
|---|---|---|
| **L0** | `crates/octos-llm` | Streaming LLM providers (OpenAI Chat & Responses, Anthropic, Gemini, Vertex AI, OASP via `oasp-sdk`), failover (`FallbackProvider`), retries, prompt caching, reasoning `effort`, model catalog limits, and pure-Rust HTTP `EmbeddingProvider`. |
| **Embed** | `crates/octos-embed` | Pure-Rust in-process GGUF embedding inference engine (`EmbeddingGemma-300M`, Q8_0/F16/F32, SentencePiece BPE, Matryoshka 256d, zero C++/CMake, `deny(unsafe_code)`). Depends **only** on `octos-llm`. |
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

## From prompt to response

1. [`octos chat`](../crates/octos-cli/src/main.rs) loads the local profile and session. For a UI request, [`HarnessTurnBackend`](../crates/octos-server/src/harness_backend.rs) selects the route and workspace for the requesting user.
2. The [harness](../crates/octos-harness/src/agent.rs) prepares the context, tools and policy hooks. The kernel runs model calls and dispatches tools within the turn budget.
3. The provider streams a response through the [HTTP client](../crates/octos-llm/src/http.rs) or [OASP adapter](../crates/octos-llm/src/oasp.rs). Tool results return to the loop as input for the next call.
4. The host persists the conversation. A remote inference context can reduce repeated input while the local transcript remains available for session resumption.

## Protocol boundaries

| Connection | Protocol | Purpose |
|---|---|---|
| UI to Octos | OUP v2 over WebSocket or stdio | Sessions, workspaces, turns and approvals |
| Octos to inference service | Provider HTTP APIs or OASP | Model generation, usage and context management |
| Harness to tools | MCP over stdio or Streamable HTTP | Tool discovery and invocation |

The UI socket at `/api/ui-protocol/ws` and the [GAAC OASP endpoint](GAAC.md) serve different clients. Configure the inference endpoint on the model route. See [configuration](CONFIGURATION.md) for CLI and server behavior.

See the [UI protocol reference](../api/README.md) for the client request sequence.

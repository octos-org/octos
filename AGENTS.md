# Working in Octos

## Hard rules (Yao, 12-01)

- No Gate/Guard/Latch/Receipt/Evidence/Manifest/Contract/Proof/Attestation/Ledger wrappers around internal modules. Bad: `ReplyGate::check(&reply)?`. Call the function.
- No sha256/fingerprint/checksum/digest over internal state to detect drift or reconcile with yourself. Only auth, cryptography and external protocols hash.
- No fallback chains, repeated validation or self-proving logs for imagined failures. Trust the types; return a `Result` on error. Bad: validate, re-validate, log "validated", fall back.
- No new `scripts/` check scripts or process documents.
- No smoke tests: no fake-model or scripted smoke flows, no new smoke/smoketest files, scripts or CI jobs. Verify with a real model in real use.
- No padding the slimming numbers by deleting comments or doc comments, or squeezing code onto one line. Such PRs are closed.

Start with [README.md](README.md) ([中文](README-zh.md)) and
[docs/EXTENSIONS.md](docs/EXTENSIONS.md).
See [.octos/AGENTS.md](.octos/AGENTS.md) for release rules.

## Build and test

CI pins Rust `1.97.1` with `--locked`:

```bash
cargo +1.97.1 fmt --all -- --check
cargo +1.97.1 check --workspace --all-targets --locked
cargo +1.97.1 clippy --workspace --all-targets --locked            # add -- -D warnings locally
cargo +1.97.1 test --workspace --locked
cargo +1.97.1 test -p octos-harness test_name   # one crate, one test
```

All 7 workspace crates build without extra feature flags or native C++ toolchains
(`rusqlite` bundles SQLite; TLS uses pure-Rust `rustls`). When running local
loopback tests in `octos-server` or `octos-llm` behind a shell proxy, unset
`http_proxy`/`https_proxy`/`all_proxy` so requests to `127.0.0.1` do not hit the
proxy.

## Architecture (7 crates, L0 / L1 / L2)

| Layer | Crate | Responsibility |
|---|---|---|
| L0 | `crates/octos-llm` | Streaming LLM wire clients (OpenAI, OpenAI Responses, Anthropic, Gemini, Vertex AI, OASP), overload/transient retry backoff, `FallbackProvider`, prompt cache breakpoints, and `Effort` encoding. No agent loop or tool knowledge. |
| L1 | `crates/octos-kernel` | Policy-free agent loop (`Agent::run`), `Tools` trait, `Hook` policy/telemetry interface, and `Budget`. Zero product policy and zero filesystem/shell/store coupling. |
| L2 | `crates/octos-harness` | Product policy hooks (context compaction, per-iteration `MaxTokens` recovery, repeated-call guard, plan-only nudge), built-in coding tools (`exec_command`, `read_file`, `write_file`, `edit_file`, `apply_patch`, `search`, `subagent`, `workflow_run`), cross-platform sandbox (Linux `bwrap` / Landlock+seccomp, macOS Seatbelt, Windows AppContainer), workspace/memory/skill loading (with read-only `skill_read_roots`), MCP client (`stdio` + Streamable HTTP), and `OCTOS_RECORD`. |
| Wire | `crates/octos-ui-protocol` | Minimal Octos UI Protocol (OUP) JSON-RPC 2.0 wire types, event constants, and frame codec. |
| Store | `crates/octos-store` | Unified SQLite + JSONL persistence for sessions, messages, usage, users, one-time login links, team workspace grants, goals/cron, LLM routes, and MCP connectors. |
| Server | `crates/octos-server` | Thin Axum HTTP + `/api/ui-protocol/ws` server driving `octos-harness` via `HarnessTurnBackend`, with solo loopback mode, minimal multi-user / team workspace auth, and unified `GoalRunner` (goals + cron). |
| CLI | `crates/octos-cli` | Thin `octos` binary (`chat`, `serve`, `init`, `ext`, `skill`, `mcp`, `goal`, `cron`, `user`, `migrate`). |

## Conventions

- Edition 2024. `eyre` for errors (not `anyhow`). Pure-Rust TLS (`rustls`, no OpenSSL).
- `deny(unsafe_code)` workspace-wide.
- Unit tests live inline in `#[cfg(test)]` modules; integration tests in
  `crates/*/tests/`, `#[ignore]` when they need external services.

## Boundaries

- Keep the L0 -> L1 -> L2 dependency direction strict: `octos-llm` does not know
  about loops or tools; `octos-kernel` stays policy-free; product policies and
  tools belong in `octos-harness`; persistence and transport belong in
  `octos-store` and `octos-server`.
- Octos owns agent execution and OUP runtime contracts. Product hosts
  (`octoscode-web`, `octoscode`) own UI, app records, and host authorization
  policy. Tool declarations or model text do not themselves authorize access.
- Peripheral capabilities (`web-tools`, `office`, `voice`, `channels`) live in
  standalone opt-in extension repositories attached via MCP / OUP (see
  [docs/EXTENSIONS.md](docs/EXTENSIONS.md)); do not re-embed them in the core
  7-crate workspace.
- Multi-role domain workflows (PPTX, XLSX, DOCX, code audits, etc.) MUST use
  `octos-harness`'s domain-agnostic 3-verb MCP protocol (`workflow_run` calling
  an extension's `workflow_driver` tool with `op: prepare | next | finalize` —
  see `crates/octos-harness/src/workflow.rs` and
  [docs/EXTENSIONS.md](docs/EXTENSIONS.md#building-a-generic-workflow_driver-mcp-extension)).
  Core owns only continuous `FuturesUnordered` scheduling, role-isolated OS env
  identities (`OCTOS_AGENT_IDENTITY` / `OCTOS_CONTINUATION_OWNER`), OASP
  work-group `straggler_boost`, and optional packed single-turn multimodal job
  execution (`attachments`, `system_instructions`, `allowed_tools: []`,
  `fresh_session`, `output_path`, `effort`, `max_output_tokens`). Never put
  domain workflow semantics into core crates.
- Protocol changes must align `crates/octos-ui-protocol`, `crates/octos-server`,
  capability/permission checks, and affected clients (OUP v2 types live in
  `crates/octos-ui-protocol/src/`).
- Run focused existing tests for changed behavior, including negative
  authorization and cancellation cases where relevant. For documentation
  changes, verify source links and symbols and run `git diff --check`.
- Keep [README.md](README.md) and [README-zh.md](README-zh.md) aligned. Preserve
  unrelated work and do not push to `main`, change consumer pins, or deploy
  services unless requested.

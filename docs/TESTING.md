# Testing (`next` / Octos 3.0)

CI behavior and governance are documented in [`CI_POLICY.md`](CI_POLICY.md).

## Workspace Checks (Exact CI Parity)

Run the same checks that [`.github/workflows/ci.yml`](../.github/workflows/ci.yml) runs on every `next` PR (Rust **`1.97.1`**):

```bash
cargo +1.97.1 fmt --all -- --check
cargo +1.97.1 check --workspace --all-targets --locked
cargo +1.97.1 clippy --workspace --all-targets --locked
cargo +1.97.1 test --workspace --locked
```

> **Clippy note**: `.github/workflows/ci.yml` runs `cargo clippy --workspace --all-targets --locked` (without `-D warnings`); running with `-- -D warnings` locally is recommended before opening a PR.

> **Local proxy note**: If your shell exports `HTTP_PROXY` / `HTTPS_PROXY` / `ALL_PROXY`, unset them before running `cargo test --workspace` so loopback HTTP/WebSocket tests in `octos-llm` and `octos-server` connect directly to `127.0.0.1`.

## Focused Crate Tests

```bash
# L0 LLM clients (OpenAI, Responses, Anthropic, Gemini, Vertex AI, OASP, Fallback)
cargo +1.97.1 test -p octos-llm --locked

# L1 policy-free agent loop
cargo +1.97.1 test -p octos-kernel --locked

# L2 harness (tools, context compaction, sandbox, MCP, workflow runner)
cargo +1.97.1 test -p octos-harness --locked

# Storage (SQLite WAL, at-rest secret encryption, goals/cron)
cargo +1.97.1 test -p octos-store --locked

# Server (OUP v2 WebSocket/stdio, CORS/CSWSH, multi-tenant RBAC, SSRF, goals)
cargo +1.97.1 test -p octos-server --locked

# CLI (chat, serve, ext, mcp, migrate)
cargo +1.97.1 test -p octos-cli --locked
```

## Sandbox Integration Tests

- `crates/octos-harness/tests/sandbox_helper.rs` and `crates/octos-cli/tests/sandbox_helper.rs` test single-binary self-reexec sandboxing (`__octos-sandbox-exec` for Linux Landlock+seccomp and Windows AppContainer).
- In restricted containers where `bwrap` cannot create user namespaces and `cargo test --lib` runs the `libtest` binary rather than `octos`/`octos-chat`, unit tests verify fail-closed rejection while the integration tests verify real Landlock+seccomp confinement against the compiled `octos-chat` and `octos` binaries.

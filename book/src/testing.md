# Testing

CI is described in `docs/CI_POLICY.md`. Every PR and the merge queue run
`cargo fmt --all -- --check`, a Linux compile of the workspace, the frontend
typecheck and builds, and the kept Rust tests (the `kept-tests` job of
`.github/workflows/ci.yml`). Behaviour is verified by real use with a real model. Windows and macOS compile after merge and nightly.

## Running locally

```bash
cargo fmt --all -- --check
cargo check --workspace --all-targets --locked
```

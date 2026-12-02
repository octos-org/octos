# Testing

CI is described in `docs/CI_POLICY.md`. Every PR and the merge queue run
`cargo fmt --all -- --check`, a Linux compile of the workspace, the frontend
typecheck and builds, the kept Rust tests (the `kept-tests` job of
`.github/workflows/ci.yml`) and the user flows in `e2e/smoke/smoke.mjs`
against a local mock model. Windows and macOS compile after merge and nightly.

## Running locally

```bash
cargo fmt --all -- --check
cargo check --workspace --all-targets --locked
cargo build -p octos-cli --bin octos --locked
npm install --no-save --no-package-lock --prefix e2e/smoke ws@8
node e2e/smoke/smoke.mjs --bin target/debug/octos
```

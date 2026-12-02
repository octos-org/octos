# Testing

CI is described in [CI_POLICY.md](CI_POLICY.md). In short, every PR and the
merge queue run:

- `cargo fmt --all -- --check` and a Linux compile of the workspace;
- the frontend typecheck and builds;
- the kept Rust tests, listed in the `kept-tests` job of
  `.github/workflows/ci.yml`;
- the user flows in `e2e/smoke/smoke.mjs` against a local mock model.

Windows and macOS compile after merge and nightly.

Run the same locally:

```bash
cargo fmt --all -- --check
cargo check --workspace --all-targets --locked
cargo build -p octos-cli --bin octos --locked
npm install --no-save --no-package-lock --prefix e2e/smoke ws@8
node e2e/smoke/smoke.mjs --bin target/debug/octos
```

To run one kept test, copy its line from the `Run the kept tests` step, e.g.
`cargo test -p octos-llm --lib -- --exact adaptive::tests::should_record_success_failure_attempts_with_run_attribution`.

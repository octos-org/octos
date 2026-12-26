# CI Policy (`next` / Octos 3.0)

Owner: repo maintainers. See also [`.github/BRANCH_LIFECYCLE.md`](../.github/BRANCH_LIFECYCLE.md) and [`AGENTS.md`](../AGENTS.md).

> **2.x history**: The legacy `main` / `release/v2` CI policy (`check-features`, `kept-tests`, `ci-budget-check.py`, `CI required`) lives on the [`release/v2`](https://github.com/octos-org/octos/tree/release/v2) branch. This document describes what actually runs on `next`.

## What CI Runs on `next`

### 1. Core CI ([`.github/workflows/ci.yml`](../.github/workflows/ci.yml))
Triggers on `push` and `pull_request` targeting `next`, plus manual `workflow_dispatch`.
Runs three `timeout-minutes: 10` jobs in parallel (`check`, `clippy`, `test`) on disposable ephemeral `octos-linux` runners with Rust **`1.97.1`** (`rustfmt`, `clippy`):

- `check`: `cargo fmt --all -- --check`, then `cargo check --workspace --all-targets --locked`
- `clippy`: `cargo clippy --workspace --all-targets --locked`
- `test`: `cargo test --workspace --locked`

### 2. Branch Naming ([`.github/workflows/ci-branch-naming.yml`](../.github/workflows/ci-branch-naming.yml))
Runs the `Branch name` job on pull requests to enforce `<type>/<slug>` branch naming (`feat/`, `fix/`, `docs/`, `refactor/`, `ci/`, `chore/`, `test/`, `perf/`, `hotfix/`, `release/`).

### 3. Release & Packaging Workflows
- [`.github/workflows/release.yml`](../.github/workflows/release.yml) builds the `octos` release binary across targets on release tags.
- [`.github/workflows/build-linux.yml`](../.github/workflows/build-linux.yml) builds Linux release binaries on demand.

## Contribution & Governance Rules

- **Use personal forks for PRs**: Push feature branches to your personal fork and open PRs against `octos-org/octos` (`base: next`). Do not create ad-hoc branches directly on the upstream repository.
- **Workflow approval gate**: Any PR modifying `.github/workflows/` requires an explicit review from `@BH3GEI` before merging.
- **Local verification before pushing**: Always run the full check sequence locally (see [`TESTING.md`](TESTING.md)) and record the executed commands in the PR description.
- **Keep `octos-kernel` policy-free**: `crates/octos-kernel` must depend only on `octos-llm` (never on `octos-harness`, `octos-store`, `octos-server`, `octos-cli`, or product features). See [`ARCHITECTURE.md`](ARCHITECTURE.md).

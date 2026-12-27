# Contributing to Octos (`next` / 3.0)

Thanks for helping. This file is intentionally short — the authoritative
rules live in the documents linked below, so they never have two sources.

## Before you start

- Read [AGENTS.md](AGENTS.md) for how to work in this repository
  (hard rules, build/test commands, layering boundaries, and documentation rules).
- CI and governance rules live in [docs/CI_POLICY.md](docs/CI_POLICY.md),
  local verification commands in [docs/TESTING.md](docs/TESTING.md), and the
  7-crate architecture in [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## Making a change

1. Push feature branches to your personal fork and open PRs against `octos-org/octos` (`base: next`).
2. Keep PRs small and single-purpose; verify with `cargo +1.97.1 fmt --all -- --check`,
   `cargo +1.97.1 check --workspace --all-targets --locked`,
   `cargo +1.97.1 clippy --workspace --all-targets --locked -- -D warnings`,
   `cargo +1.97.1 test --workspace --locked`, and `git diff --check`.
3. Record the executed checks in the PR description.
4. Keep English (`README.md`) and Chinese (`README-zh.md`) entry points aligned.

## Security

Do not open public issues for vulnerabilities — follow [SECURITY.md](SECURITY.md).

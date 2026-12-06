# Contributing to octos

Thanks for helping. This file is intentionally short — the authoritative
rules live in the documents linked below, so they never have two sources.

## Before you start

- Read [AGENTS.md](AGENTS.md) for how to work in this repository
  (boundaries, verification, and documentation rules) and
  [CLAUDE.md](CLAUDE.md) for build and test commands.
- Architecture changes go through the processes in
  [docs/CI_POLICY.md](docs/CI_POLICY.md) and the UPCR documents under
  `docs/upcr/` for UI Protocol changes.

## Making a change

1. Open an issue (or pick an existing one) before large changes.
2. Keep PRs small and single-purpose; verify with the focused tests and
   repository-wide checks listed in [README.md](README.md).
3. Run `cargo fmt --all -- --check`, `cargo clippy --workspace`, and
   `git diff --check`; record the executed checks in the PR description.
4. Keep English and Chinese documentation entry points aligned.

## Security

Do not open public issues for vulnerabilities — follow
[SECURITY.md](SECURITY.md).

## Code of conduct

There is currently no separate Code of Conduct document; the maintainers
set expectations in issues and reviews. Any adoption of a formal CoC is a
maintainer decision and will land as its own change.

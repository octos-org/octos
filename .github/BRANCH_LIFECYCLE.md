# Branch Lifecycle (Octos 3.0 / `main`)

This is the contributor-facing companion to [`docs/CI_POLICY.md`](../docs/CI_POLICY.md).

## Branch Naming

```
<type>/<description>
```

| type | use for | example |
| --- | --- | --- |
| `feat/` | new feature | `feat/oasp-context-reuse` |
| `feature/` | legacy spelling of `feat/` | `feature/ominix-runtime` |
| `fix/` | bug fix | `fix/sandbox-fail-closed` |
| `hotfix/` | urgent fix off a release | `hotfix/3.0.1` |
| `docs/` | documentation only | `docs/ci-policy` |
| `refactor/` | behaviour-preserving refactor | `refactor/fallback-cleanup` |
| `ci/` | CI/CD, workflows, tooling | `ci/ephemeral-runners` |
| `chore/` | maintenance, deps, cleanup | `chore/bump-office-ext` |
| `test/` | test-only change | `test/sandbox-confinement` |
| `perf/` | performance | `perf/prompt-cache` |
| `release/` | release branch (protected) | `release/v2` |

Rules: lower-case; the part after `/` starts with a letter or digit and may
contain only `[a-z0-9._-]`. Enforced on PRs by `.github/workflows/ci-branch-naming.yml`.

## Fork-First Workflow

- Push feature branches to your personal fork rather than creating ad-hoc branches on `octos-org/octos`.
- Branch from up-to-date `main` and open PRs targeting `main`.
- Any PR modifying `.github/workflows/` requires review from `@BH3GEI` before merging.

## Merge Gates (`main`)

- `Branch naming / Branch name` green
- `CI / check` and `CI / CI required` green (`cargo fmt --check`, `cargo check`, `cargo clippy`, `cargo test --workspace --locked`)
- Squash merge via merge queue to keep `main` history linear

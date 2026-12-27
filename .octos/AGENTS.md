# Agent Instructions

## Release Control First

When working on release-critical tasks, do not drift into broad refactoring,
adjacent infrastructure work, or speculative cleanup. Work from the synced
baseline and follow the active tracked contract.

Primary control documents:

- `AGENTS.md`
- `docs/ARCHITECTURE.md`
- `docs/CI_POLICY.md`
- `docs/EXTENSIONS.md`

## Baseline Discipline

- Prefer synced `origin/next` over stale or dirty local worktrees.
- Push feature branches to your personal fork and open PRs targeting `next`.
- Keep changes minimal, scoped, and backed by exact verification commands.

## Scope Discipline

For every change:

1. name the exact issue or requirement served
2. name the exact user-visible or security invariant improved
3. name the exact test that proves it

If a change cannot answer those three questions, cut it.

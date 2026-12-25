# CI policy

Owner: repo maintainers. See also
[`.github/BRANCH_LIFECYCLE.md`](../.github/BRANCH_LIFECYCLE.md).

See [CONTRIBUTING.md](../CONTRIBUTING.md) for the fork workflow and
[TESTING.md](TESTING.md) for the local checks.

## What CI runs

`.github/workflows/ci.yml` runs for PRs targeting `main` and `next`, in the merge queue, on pushes to both branches and nightly.

| job | what it checks |
| --- | --- |
| `check` | Rust formatting, locked workspace compilation and Clippy for all targets, then all workspace tests on Linux |
| `check-windows` | Locked workspace compilation on Windows after merges to `main`, nightly and on manual runs |
| `check-darwin` | The same compilation on macOS |
| `CI required` | Requires `check` to succeed and runs `scripts/ci-budget-check.py` |

A PR waits on Linux only. A red `check-windows` or `check-darwin` on `main`
is fixed at once, or the commit that broke it is reverted.

The 3.0 CLI ships with the workspace defaults. The full suite replaces the
short list of 2.x tests. See [the 2.x policy](https://github.com/octos-org/octos/blob/release/v2/docs/CI_POLICY.md)
for its release features and test selection.

### Duration budget

A PR and its merge-queue run must finish within 10 minutes. `CI required`
runs `scripts/ci-budget-check.py`, which fails when:

- `ci.yml` runs PR jobs beyond `check` and `CI required`, or `CI required`
  does not depend on `check`
- any job that runs for PRs (in any workflow) has no `timeout-minutes` or one
  above 10

The same script checks the kernel. It fails when:

- the kernel depends on an Octos crate other than `octos-llm`
- the kernel has default features or `octos-llm` depends on it
- its sources exceed 3,500 non-blank lines
- a kernel source line names a product concept (team, pptx, browser, voice,
  autonomy, OUP, or an IM channel)

Product policy enters the loop through the `Tools` and `Hook` traits.

A PR that changes `.github/workflows/` or the budget check must be authored by @BH3GEI or carry an APPROVED review
from @BH3GEI; after the approval, re-run the failed `CI required` job. This
check lives in CI rather than in a code-owner rule so that ordinary PRs
still merge with no review.

### PR rules

`scripts/ci-budget-check.py` also reads the PR itself (on `pull_request` and
in the merge queue). "Source" means every file except lockfiles, Markdown,
JSON, images and `crates/octos-cli/static/`.

1. Tests do not grow: net added test lines (test files, `*_tests.rs`, lines
   after a `#[cfg(test)]`) above 0 fail. Remove as many as you add; only
   @BH3GEI adds the `keep-test` label for a test that must stay.
2. Size: net source growth above 600 lines or more than 20 changed files
   fails, unless the PR is a net source deletion or has `large-pr-ok`.
3. Body: a "What and why" (or an opening paragraph), a "How it was verified"
   section, and "How to Revert / Restore" when the PR deletes anything (see
   `.github/pull_request_template.md`).
4. New crates and new dependencies are not restricted.
5. More than 100 net added Markdown lines fail. Added `todo!()`,
   `unimplemented!()`, `#[allow(dead_code)]`, `#[allow(unused…)]` or
   `#[allow(clippy::…)]` fail, unless @BH3GEI adds `allow-lint-ok`.
6. A source file that already has more than 1,500 lines may grow by at most
   30 lines; a new source file has at most 800 lines.
7. A PR that grows the source and is not authored by @BH3GEI, @anantheparty
   or @ymote needs an APPROVED review on its current head from @BH3GEI,
   @anantheparty, @ymote or @alan0x. Their own PRs and net-deletion PRs
   merge with no review.

8. Added lines in source files must not mention sha256, fingerprint,
   checksum or digest outside auth, crypto, signature, updater, download or
   release code (`crypto-ok` label only for real external cryptography).
   The same paths are the only ones that may add inode checks (`.ino()`,
   `inode`) or confirm/authorized/marker files (`*.confirm`, `*.authorized`,
   `*.approved`, `*.marker` names, `marker_file`).
9. No new file, struct, enum, trait or mod named with Gate, Latch, Receipt,
   Evidence, Attestation, Provenance, Contract, Enforcer, Preflight, Ratchet,
   Sentinel, Proof or Invariant (plurals too). No label exempts it: rename
   or delete and resubmit. Names such as Guard, Manifest, Checkpoint, Audit,
   Ledger, Verifier, Barrier and Fence are judged in review by what the code
   does (an RAII guard, a plugin manifest, a session checkpoint, an audit log
   are fine).
10. Only @BH3GEI, @anantheparty, @ymote and @alan0x add new files under
    `scripts/` or `.github/`.
11. No smoke tests (Yao 12-01): no new file, CI job, test or function named
    smoke or smoketest. Behaviour is verified by real use with a real model.
12. A PR that deletes more than 300 comment lines (`//`, `///`, `/*`) and
    more comment lines than code lines fails: deleting comments is not
    slimming (core maintainers can add `comment-cut-ok`).

`core-review-ok` exempts only the size limits: Markdown over 100 lines
(rule 5), files over 1,500 lines and new files over 800 lines (rule 6). It
counts only when @BH3GEI added it and the author is @BH3GEI, @anantheparty
or @ymote. Rules 8, 9 and 11 have no label exemption.

Rules 8–10 skip net-deletion PRs. See also the hard rules at the top of
`AGENTS.md`.

After editing the body, labels or reviews, re-run the failed `CI required`
job.

## Rules

### 1. Required checks

`main` requires one status check: **`CI required`**. The merge queue waits on
it. When a job is renamed or removed, update the required check list first
and the workflow second, so no PR waits on a status that will never report.

### 2. Branch naming

`.github/workflows/ci-branch-naming.yml` fails a PR whose head branch does not
match `<type>/<description>` (lower-case). Valid types: `feat`, `feature`,
`fix`, `hotfix`, `docs`, `ci`, `chore`, `refactor`, `release`, `test`, `perf`,
`review`, `codex`, `appcard`. Bots (`dependabot/`, `renovate/`,
`gh-readonly-queue/`) are exempt. Legacy open branches are listed in
`.github/branch-name-allowlist.txt`, which should only ever shrink.

### 3. Branch cleanup

`.github/workflows/cleanup-stale-branches.yml` runs
`scripts/branch-cleanup.sh` every Sunday. It deletes a branch **only if**

- it is an ancestor of `main`, **or** every patch on it is already in `main`
  (squash/rebase-merged — checked with `git cherry`),
- it does not match a protected pattern (`main`, `next`, `develop`, `master`,
  `release/*`, `hotfix*`, `chore/release*`, `appcard/*`), and
- it has no open PR.

Every deletion is recoverable: the job uploads a SHA manifest and a
self-contained `git bundle` (90-day artifact). To restore a branch, fetch the
bundle and push its SHA:
`git fetch <bundle> 'refs/remotes/origin/*:refs/remotes/origin/*' && git push origin <sha>:refs/heads/<branch>`.

Branches with **unmerged** work are never deleted automatically — they are
listed by `scripts/branch-audit.sh` for a human to review.

## Escape hatches

| situation | do this |
| --- | --- |
| legacy branch name on an open PR | add to `.github/branch-name-allowlist.txt` (reviewed, temporary) |
| keep a branch that would be swept | ensure it has an open PR, or add its prefix to `--protect` in the workflow |
| restore a swept branch | `git push origin <sha>:refs/heads/<name>` from the artifact manifest |
| one-off audit | `scripts/branch-audit.sh --deep` |

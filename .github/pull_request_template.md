<!-- `CI required` checks this body: the first two sections are mandatory,
the third whenever the PR deletes anything. Small, single-purpose PRs. -->

## What and why

<!-- What changed and the problem it solves. -->

## How it was verified

<!-- Real verification: commands run, real-model use, CI run links. -->

## How to Revert / Restore

<!-- Required if this PR deletes anything:
1. git revert --no-edit <squash-commit>
2. git checkout <squash-commit>^ -- <every deleted path>
3. where it hooks back in: Cargo.toml members/deps, mod, routes/registration, CI job (file:line) -->

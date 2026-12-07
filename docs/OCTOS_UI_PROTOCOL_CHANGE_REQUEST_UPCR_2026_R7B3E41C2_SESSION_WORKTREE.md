# UPCR-2026-R7B3E41C2 — Optional per-session isolated Git worktree

Status: proposed

An authenticated Code session (including forked sessions and coding automations bound to a dedicated session) can opt into an isolated Git worktree so parallel sessions and background automations edit code without overwriting each other or the user's main workspace. Isolation is **off by default**; existing sessions and clients without opt-in behave identically to today.

## Capability discovery

- Core advertises feature `session.worktree.v1` in `capabilities.supported_features` and methods `session/worktree/create`, `session/worktree/status`, `session/worktree/handoff`, and `session/worktree/cleanup` in `capabilities.supported_methods` only on opened, server-owned Code sessions backed by a readable workspace directory.
- Core does not advertise `session.worktree.v1` or its methods on Chat workspaces, external/host-managed transports, or `session_ingress` connections.
- Older Core servers omit `session.worktree.v1`; clients hide all worktree toggles and handoff controls when the feature is absent.

## Request and response

| Method | Parameters | Result |
| --- | --- | --- |
| `session/worktree/create` | `session_id` (required), `session_ref` (optional), `branch` (optional) | `status: "ok"`, `worktree` (`SessionWorktreeInfo`) |
| `session/worktree/status` | `session_id` (required), `session_ref` (optional) | `status: "ok"`, `worktree` (`SessionWorktreeInfo \| null`) |
| `session/worktree/handoff` | `session_id` (required), `session_ref` (optional), `mode` (`"merge" \| "keep_branch"`), `commit_message` (optional), `cleanup` (optional bool, default `false`) | `status: "ok"`, `mode`, `branch`, `commit` (nullable string), `merged` (bool), `cleaned` (bool), `worktree` (`SessionWorktreeInfo`) |
| `session/worktree/cleanup` | `session_id` (required), `session_ref` (optional), `force` (optional bool, default `false`), `delete_branch` (optional bool, default `false`) | `status: "ok"`, `cleaned` (bool), `branch_deleted` (bool), `worktree` (`SessionWorktreeInfo`) |

`SessionWorktreeInfo` contains: `active` (bool), `state` (`"active" | "handed_back" | "cleaned"`), `branch` (string), `base_branch` (nullable string), `base_commit` (string), `parent_root` (string), `worktree_path` (string), `ahead_commits` (u32), `staged_count` (u32), `unstaged_count` (u32), `untracked_count` (u32), `dirty` (bool), `handed_back_mode` (nullable `"merge" | "keep_branch"`), and `last_handoff_commit` (nullable string).

## Isolation, handoff, and cleanup semantics

- **Creation**: Reuses the server's peer isolated-checkout helper (`git clone --quiet --no-hardlinks` + `checkout -q -b <branch>` under `<profile_data_dir>/session-worktrees/<key>/wt`, default branch `octos/wt-<short-id>`) so `.git` stays inside the checkout without widening sandboxes and concurrent sessions never share working files or index state. Calling `create` on a session that already has an active worktree returns its current status idempotently.
- **Session binding**: While `active` is `true`, the session's agent tools, `diff/workspace/get`, and `session/turn_commit` run inside the isolated checkout (preserving subdirectory prefixes when the workspace is a repo subdir), while session transcripts and workspace registration remain under the parent workspace so sidebar grouping, `/fork`, and post-cleanup history stay intact.
- **Handoff**: Rejected while a turn is running. If the isolated checkout has uncommitted changes, Core stages and commits them onto the session's branch inside the checkout, then fetches `+<branch>:<branch>` into the parent repository. In `keep_branch` mode, the parent working tree is untouched and `<branch>` is ready for manual review or merge. In `merge` mode, Core verifies the parent working tree is clean and runs `git merge --no-edit <branch>`; on dirty parent or merge conflict, Core leaves the parent tree clean (`git merge --abort` on conflict), keeps `<branch>` fetched in the parent repo so no work is lost, and returns a typed error carrying `branch`.
- **Cleanup**: Rejected while a turn is running. Refuses to delete a checkout with uncommitted changes or un-handed-back commits unless `force: true`. Removes the checkout directory via the shared peer cleanup helper, optionally deletes `<branch>` when `delete_branch: true`, marks `state: "cleaned"`, and returns the session runtime to its parent workspace.

## Typed errors

| Condition | Code | `data.kind` |
| --- | --- | --- |
| Workspace is not a Git repo / has no commits / `git` unavailable | `-32004` | `not_git_repository` / `empty_git_repository` / `git_unavailable` |
| No worktree exists for this session / turn currently running | `-32004` | `worktree_not_found` / `turn_in_progress` |
| Parent workspace dirty or merge conflicted during `handoff(merge)` | `-32004` | `parent_dirty` / `merge_conflict` (includes `branch`) |
| Cleanup refused due to uncommitted or un-handed-back work | `-32004` | `worktree_dirty` |
| Invalid branch name or ambiguous bare `session_id` | `-32602` | `invalid_branch` / `ambiguous_session` |
| Chat workspace, external/ingress transport, or unauthorized caller | `-32003` | `workspace_unavailable` / `permission_denied` |

## Verification

Verify on real Core + `octoscode-web`: open two Code sessions on the same Git repo with isolated worktrees enabled, edit the same file in both without overwriting each other or the main workspace, hand back session 1 with `merge` so the main workspace receives its edit, and verify session 2's conflict/keep-branch preserves its branch cleanly. Also verify `/fork` and a coding automation with isolated worktree enabled, default-off unchanged behavior, and an older Core hiding all worktree controls.

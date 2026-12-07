# UPCR-2026-R567F4F83 — Read-only workspace Git status and uncommitted diff

Status: proposed

An authenticated Code session can read the uncommitted Git status and unified diff of its bound workspace via `diff/workspace/get`. This lets clients show terminal edits and multi-turn changes alongside per-turn previews without mutating the repository.

## Capability discovery

- Core advertises feature `diff.workspace.v1` in `capabilities.supported_features` and method `diff/workspace/get` in `capabilities.supported_methods` only on opened Code sessions backed by a readable workspace directory.
- Core does not advertise `diff.workspace.v1` or `diff/workspace/get` for Chat hidden workspaces, shared snapshots, or transports without workspace access.
- Older Core servers omit `diff/workspace/get`; clients keep the "Uncommitted (Git)" view disabled when the method is absent.

## Request and response

| Method | Parameters | Result |
| --- | --- | --- |
| `diff/workspace/get` | `session_id` (required), `session_ref` (optional), `profile_id` (optional) | `status: "ok"`, `source: "workspace_git"`, `preview` (`DiffPreview` shape: `session_id`, `preview_id` UUID, `title`, `files` with `path`, optional `old_path`, `status`, `hunks`), and `git` (`branch` nullable string, `detached` bool, `staged_count`, `unstaged_count`, `untracked_count`, `truncated` bool) |

- **Scope resolution**: Core resolves the bound workspace from the authenticated connection and `(session_id, session_ref)`. An ambiguous bare `session_id` bound to multiple workspaces fails closed with `-32602` and `data.kind = "ambiguous_session"`. A missing binding, foreign session, or Chat hidden workspace fails closed with `data.kind = "workspace_unavailable"` or `"permission_denied"`.
- **Clean repository**: A Git workspace with no uncommitted changes returns `status: "ok"`, `preview.files: []`, and zero counts in `git`.
- **Unborn `HEAD`**: A newly initialized Git repository with no commits yet diffs staged and untracked files against the empty tree without failing.

## Read-only and path boundaries

- Every Git invocation is strictly read-only (`--no-optional-locks` / `GIT_OPTIONAL_LOCKS=0`); Core never stages, commits, writes `.git/index.lock`, or modifies worktree files.
- Queries are path-scoped to the session's canonical workspace root (`-- .`). When the session workspace is a subdirectory of a larger Git repository, paths are reported relative to the session workspace root and changes outside that root are excluded.
- Untracked non-ignored files inside the workspace root are reported as `status: "added"`; small UTF-8 text files include a synthetic added hunk, while binary files and symlinks escaping the workspace root omit hunk content and are never followed outside the root.
- Output is bounded (at most 200 files and 256 KiB of diff text; at most 64 KiB per untracked file). When a limit is reached, Core sets `git.truncated = true` instead of failing or streaming unbounded output.

## Typed errors

| Condition | Code | `data.kind` |
| --- | --- | --- |
| Workspace is not inside a Git work tree | `-32004` | `not_git_repository` |
| `git` executable is unavailable on the server | `-32004` | `git_unavailable` |
| Bare `session_id` matches multiple bound workspaces | `-32602` | `ambiguous_session` |
| Chat hidden workspace, missing binding, or unauthorized caller | `-32003` | `workspace_unavailable` / `permission_denied` |

## Verification and rollout

Verify on an isolated real Core + `octoscode-web` session: edit one tracked file in the terminal and another via an agent turn, call `diff/workspace/get`, and confirm both appear with hunks matching `git diff`. Also verify a non-Git workspace returns `not_git_repository`, a subdirectory workspace excludes sibling repo files, a Chat session is refused, and an older Core without `diff/workspace/get` leaves the Web tab disabled.

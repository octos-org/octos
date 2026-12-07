# UPCR-2026-RF89F478A — Confirm a local Git commit for one Code turn

Status: accepted in [#3426](https://github.com/octos-org/octos/pull/3426)

## Decision record

N42 adds a local Git commit to the Changes panel. Today the [Git pane snapshot](../crates/octos-cli/src/api/ui_protocol_transport.rs) contains branch, HEAD and porcelain status. Workspace diff describes the entire checkout. The [mutation notice](../crates/octos-core/src/ui_protocol.rs) identifies individual tool writes and optional previews. A session-wide list of paths, the checkout's current diff, and a truncated preview cannot establish what a particular turn wrote. Core owns that attribution and the commit. Opening a diff is read-only.

## Negotiation and operations

A connection requests `session.turn_commit.v1`. A supporting Core advertises the negotiated feature and both methods to the authorized Code client. Existing v1 hosts continue using their current read-only diff surfaces. Neither operation starts a model turn.

| Method | Request | Result |
| --- | --- | --- |
| `session/turn_commit/prepare` | `{session_id, turn_id}` | `{session_id, turn_id, review_id, branch, head, files:[{path, patch}], suggested_message}` |
| `session/turn_commit/apply` | `{session_id, turn_id, review_id, message, new_branch}` | `{session_id, turn_id, review_id, branch, commit}` |

If this turn has already published a commit, prepare returns its apply receipt instead of another review. Recover any pending publication intent before deciding which result to return, including after restart. A receipt contains no files; a review contains no commit.

IDs are opaque. HEAD and commit are full Git object IDs. Paths are exact repository-relative names. Each patch is the complete change that entering the commit will publish, including creates, deletes and mode changes where supported. Prepare returns a nonempty bounded review of at most 100 paths and 256 KiB of UTF-8 patch text in total; refuse larger, binary, or incomplete diffs. The server derives a short editable subject locally. Apply takes the edited message and either null for the reviewed current branch or an unused local branch name. A new branch points at the new commit. The user's current checkout stays on its original branch. No network operation is part of this feature.

## Scope and confirmation

1. Bind the review to the authenticated principal, selected profile, admitted session workspace, terminal turn, repository identity, current symbolic branch and HEAD. V1 accepts an idle, locally writable Code session at the repository root with a born attached HEAD. Refuse Chat, a read-only or retired authority, unfinished merge/rebase operations and unsupported workspace bindings. Recheck when applying. A denied request cannot create a branch or update the index.
2. Resolve paths from durable, complete server evidence of *this turn's recorded file mutations*. Capture its first before-image and last after-image, operation and mode, including explicit absence, at the actual writer. A missing snapshot, a shell-only change or a truncated textual diff grants no inclusion. Show the scope to the user. If a recorded change lacks proof, refuse the review instead of silently omitting it. Coalesce repeated writes and omit net-zero changes.
3. For each reviewed path, require the before-image to equal the parent tree, the relevant index entry to equal the parent, and the working file to equal the recorded after-image. Refuse same-file changes of mixed ownership. Other dirty or staged paths are permitted and never enter the commit. Reject unsupported modes, symlinks, submodules, unmerged entries, and out-of-scope or Git-internal paths. A Git worktree outside the session root cannot be selected by a browser path.
4. Only a distinct user action after seeing the branch, complete patch, final message and destination may apply. Review carries no future authority. Cap the UTF-8 message at 4 KiB, require nonblank text, and reject NUL. Validate a new branch as an available local heads ref, never overwrite or force-update it. Recheck the binding, branch tip, relevant index entries and after-images under the publication locks. Commit from reviewed object IDs. Do not run repository hooks, filters, signing helpers or user-controlled external programs.
5. Publish refs with Git's compare-and-swap semantics. On the current branch refresh only the committed paths in the real index, preserving unrelated staged content, worktree bytes and index flags. On a new branch publish a new ref only; preserve HEAD, the index, and working files. Support linked worktrees only when object store, common refs, per-worktree index and checked-out branch ownership are resolved correctly; otherwise refuse.
6. Persist the operation intent before publishing and the receipt before acknowledging. A retry with the same review, principal and arguments retrieves the same commit, including after disconnect or restart. Reuse with different arguments fails. Serialize concurrent applies, keep new refs and current-branch index/ref updates recoverable after a crash, and never overwrite intervening user changes in recovery. A successful apply consumes this turn's state. Subsequent prepare cannot offer the same change twice.

## Native implementation limits

The native recorder supports write_file, edit_file, diff_edit and apply_patch. Each before/after file image is limited to 256 KiB, with at most 4 MiB of captured file content per turn. A shell or extension call that could write without recording the bytes disqualifies the entire turn. Simple foreground inspection can retain eligibility when the execution backend enforces a read-only workspace.

The initial implementation supports ordinary, attached local repositories with a configured Git user name and email. Git prepares objects and the proposed tree in private storage. The object snapshot is bounded to 512 MiB and 32,768 entries. Shared object stores, split indexes, linked worktrees, required signing and unsupported path conversions return `turn_commit_unavailable`.

Confirmation uses `git commit-tree` and `git update-ref` with the reviewed old object ID, or an all-zero old ID for a new branch. Git uses Core's private configuration and hooks directory. Its ref transaction writes the normal branch reflog and, on the current branch, the HEAD reflog, following the checkout's reflog policy. On the current branch Git locks HEAD while checking the checkout and running a two-tree `git read-tree -i -m` on the live index. The merge applies the reviewed paths and preserves unrelated staging. A new branch leaves the index and checkout alone.

The turn keeps one private review file with the confirmed message, destination and commit ID. If the reply is lost, retry the same request. If the branch already points at that commit after a restart, Core can finish the index merge and return the original commit. If the user has switched branches, Core returns the original commit without updating that checkout's index. A competing staged edit that prevents the merge is preserved. If Git reports a lock conflict, let the other Git operation finish before retrying.

## Errors and rollout

Use structured error kinds `turn_commit_no_repo`, `turn_commit_unavailable`, `turn_commit_no_changes`, `turn_commit_stale`, `turn_commit_branch_exists`, `turn_commit_invalid_branch`, `turn_commit_invalid_message`, `turn_commit_identity_missing` and `turn_commit_denied`. Denied callers receive no repository details. A stale preview requires re-reading and another explicit confirmation. Rejected new-branch names or existing destinations leave the review editable. When acknowledgement is lost, retain the exact attempted request for retry.

After acceptance, update the v1 spec, inventory, literal contract gates, negotiation and dispatcher together. Validate against real temporary repositories with unrelated staged and unstaged files, same-path pre-existing changes, branch movement, deleted/created paths, expired permissions, two simultaneous confirmations, restart/retry, detached HEAD and missing Git identity. Check the actual commit tree, refs, index and worktree, plus the browser's pre-confirmation and old-Core behavior. Keep the Web control gated until a real Core passes end-to-end verification.

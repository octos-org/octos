# UPCR-2026-R8E4C2A91 — Per-workspace undo snapshot estimation and hot toggle

Status: proposed

An authenticated Code session can estimate the size and wall-clock cost of its first automatic undo snapshot and hot-enable or hot-disable automatic snapshots **for that workspace** without editing server configuration or restarting `octos serve`. Automatic snapshots remain **off by default**; existing workspaces and older clients behave identically to today.

## Capability discovery

- Core advertises feature `snapshot.toggle.v1` in `capabilities.supported_features` and methods `snapshot/estimate`, `snapshot/configure`, and `snapshot/cancel` in `capabilities.supported_methods` only on opened, server-owned Code sessions backed by a readable workspace directory when `git` is available.
- Core does not advertise `snapshot.toggle.v1` or its methods on Chat workspaces, external/host-managed transports, or `session_ingress` connections.
- Older Core servers omit `snapshot.toggle.v1`; clients keep the existing read-only "How to turn them on" guidance when the feature is absent.

## Request and response

| Method | Parameters | Result |
| --- | --- | --- |
| `snapshot/estimate` | `session_id` (required), `session_ref` (optional) | `status: "ok"`, `enabled` (bool), `available` (bool), `max_bytes` (u64), `file_count` (u64), `estimated_bytes` (u64), `estimated_ms` (u64), `exceeds_limit` (bool), `sampled` (bool), `has_gitignore` (bool), `warning` (nullable string) |
| `snapshot/configure` | `session_id` (required), `session_ref` (optional), `enabled` (bool), `take_initial` (optional bool, default `true` when enabling), `max_bytes` (optional u64) | `status: "ok"`, `enabled` (bool), `max_bytes` (u64), `initial_snapshot_id` (nullable string), `duration_ms` (nullable u64), `snapshots` (array, same row shape as `snapshot/list`) |
| `snapshot/cancel` | `session_id` (required), `session_ref` (optional) | `status: "ok"`, `cancelled` (bool) |

## Semantics and safety invariants

- **Read-only estimation**: `snapshot/estimate` walks the workspace without modifying any file or index, honoring workspace `.gitignore`, `.git/info/exclude`, sensitive credential exclusions (`.env*`, private keys, `*.pem`, `*.key`), and reserved chat folders, and never following symlinks. Enumeration is bounded in entry count and wall-clock time (`sampled: true` when cut short) and includes non-sensitive tracked-but-ignored files when the workspace is a Git repository.
- **Hot toggle without restart**: `snapshot/configure` persists the per-workspace override under the profile data directory (keyed by canonical workspace root, overriding the profile default for that workspace only) and immediately refreshes cached session runtimes so the next turn records undo points without restarting `octos serve`. `snapshot/list` immediately reflects the updated `enabled` state.
- **Disk budget, temp cleanup, and cancellation**: When `enabled: true` and `take_initial` is true, Core takes an initial baseline snapshot bounded by `max_bytes` (default 512 MiB, clamped to the server ceiling). Calling `snapshot/cancel` terminates an in-flight baseline capture promptly. On disk-limit refusal, cancellation, or any capture error, Core keeps snapshots **disabled** for the workspace (fail-closed), deletes any temporary pack/object/lock files (`tmp_pack*`, `tmp_obj*`, `index.lock`) and incomplete initial snapshot directory, and returns a typed error.
- **Correctness and concurrency**: Snapshot operations on the same workspace are serialized across sessions/processes via an exclusive lock; `take_snapshot` stages non-sensitive tracked-but-ignored files so `snapshot/restore` restores them faithfully; `prune` preserves `pre-turn` undo points ahead of `pre-tool:` bursts.

## Typed errors

| Condition | Code | `data.kind` |
| --- | --- | --- |
| Workspace exceeds `max_bytes` disk limit | `-32004` | `snapshot_limit_exceeded` (includes `estimated_bytes` / `actual_bytes`, `max_bytes`) |
| In-flight initial snapshot cancelled by `snapshot/cancel` | `-32004` | `snapshot_cancelled` |
| Snapshot capture failed (permissions, disk, git error) / `git` unavailable | `-32004` | `snapshot_failed` / `git_unavailable` |
| Turn currently running while toggling | `-32004` | `turn_in_progress` |
| Invalid parameters or ambiguous bare `session_id` | `-32602` | `invalid_params` / `ambiguous_session` |
| Chat workspace, external/ingress transport, or unauthorized caller | `-32003` | `workspace_unavailable` / `permission_denied` |

## Verification

Verify on real Core + `octoscode-web`: on a medium Git repository, click the bottom-bar one-click snapshot toggle (showing estimated size/time) without restarting `octos serve`, run a file-editing turn, undo and redo it cleanly (including a tracked-but-ignored file), verify cancellation and disk-limit refusal report honestly and leave zero temporary files on disk, verify concurrent sessions do not collide on `index.lock`, and verify older Core servers keep the existing fallback guidance.

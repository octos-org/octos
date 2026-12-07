# UPCR-2026-R9F618644 — Storage accounting and confirmed cleanup

Status: proposed

## Decision record

Web N67 needs storage sizes for workspaces, snapshots, attachments, session histories and residual data from deleted sessions. The current file list describes visible files, not filesystem allocation. It may omit depth- or count-limited entries and internal directories. Snapshot list returns restore points but no sizes. Snapshot restore changes user files. Neither restore nor session deletion is a storage cleanup API.

## Inspection

Advertise `storage/usage` only to an authenticated operator with the selected profile in scope. Input is `profile_id` and an optional existing `session_id`. Without a session, report only profile-wide deleted-session residue. With a session, return its profile and session identifiers, a scan timestamp and category byte counts for its workspace, snapshot store, owned attachments and session history. Include the profile's deleted-session residue separately. Return whole nonnegative logical file bytes or null with the reason when unknown, including incomplete scans. A genuine empty category is zero. The operation returns no filenames or message content.

Charge shared workspaces and snapshot stores to a workspace identity. Sessions referencing them see the same measurement and a shared-scope indicator. Never add their rows into a profile total. Exclude separately counted, positively owned attachments and Octos metadata from workspace totals. De-duplicate hard links within each category. Report shared or unassignable bytes separately where attribution is ambiguous. Bound the work per call, support incomplete measurements, and never follow external links. The client reads the selected session on demand.

## Cleanup plan and confirmation

Two further methods are independently advertised to authorized operators. `storage/cleanup/preview` accepts profile ID and exactly one target: `old_snapshots` for a selected session's workspace, or `deleted_session_residue` for the profile. Its short-lived response identifies the target and owner, the eligible item count, any estimated reclaimable bytes (null when unknown), and an opaque plan ID. Never accept a client path, ref name or user-supplied list of targets. The client shows the scope, candidate count and estimate, then offers Cancel and Confirm. Cancellation makes no apply call.

`storage/cleanup/apply` accepts only the returned plan ID, under the same authenticated identity. Bind it to the scope, plan contents, ownership generations and expiry. Revalidate under the same lifecycle and restore locks before removing anything. Protect active/pinned/in-progress work, retain the newest restore point, and by default only consider points older than 30 days. An old or changed plan requires a new preview; never silently broaden the target. Reusing an applied plan returns its original result, including any partial cleanup. Return removed/skipped counts, actual released bytes when measurable, and per-category failures. Logical file lengths alone cannot establish reclaimed disk space when Git objects, links or reflinks are shared.

For snapshots, reuse the isolated snapshot store, its restore pins and object-reclamation grace. Never use a working tree or the user's Git repository. For residue, require an authoritative deletion tombstone **and** server ownership of each candidate. Keep tombstones needed to prevent session resurrection. Unmatched folders, shared attachments, externally selected cwd paths and files under the user's workspace are ineligible. Concurrent session recreation or inability to verify a candidate excludes it. Opening Settings, inspecting a category and previewing cleanup must leave all files unchanged.

## Compatibility and verification

Servers can support reads without cleanup. Older connections retain a read-only listing subtotal and snapshot count. New clients show unknown for unavailable sizes and never approximate them from message count or encoded content. Gate mutation both at dispatch and in the client.

Test two sessions sharing a workspace, a separate profile, attached data with shared ownership, a real zero and a failed measurement. Exercise cancellation, double submission, a stale plan, partial failure, pinned snapshots, active-session recreation and a retained user-file sentinel on Linux and macOS. Verify ordinary files are byte-identical, the latest restore point still works and retry cannot remove newly eligible items.

## Wire freeze (T-0988 implementation)

Methods advertised independently: `storage/usage`, plus capability features `storage.usage.v1` and `storage.cleanup.v1` (preview/apply ship together or not at all).

`storage/usage` params `{profile_id?: string, session_id?: string}`. Result:
```
{ "profile_id": string, "session_id": string|null, "scanned_at": unix_seconds,
  "categories": {
    "workspace": Cat, "snapshots": Cat, "attachments": Cat,
    "history": Cat, "deleted_session_residue": Cat } }
Cat = { "bytes": u64|null, "reason": string|null, "shared": bool, "incomplete": bool }
```
`bytes: null` carries a machine-snake `reason` (`no_session`, `snapshots_disabled`, `no_workspace`, `scan_failed`); a genuine empty category is `0` with `reason: null`. No filenames or content anywhere.

`storage/cleanup/preview` params `{profile_id?: string, target: "old_snapshots"|"deleted_session_residue", session_id?: string}` (`session_id` required for `old_snapshots`). Result `{target, owner_profile_id, session_id, eligible_count, estimated_bytes: u64|null, plan_id, expires_at}`. No client-supplied paths/refs/lists are accepted (400-invalid-params otherwise).

`storage/cleanup/apply` params `{plan_id: string}` only. Result `{target, removed, skipped, released_bytes: u64|null, failures: [{"item": string, "reason": string}]}`. Error reasons in `error.data.reason`: `plan_unknown`, `plan_expired`, `plan_profile_mismatch`, `plan_stale`, `target_changed`. Reusing an applied plan returns its original result verbatim. Plans live 10 minutes server-side and are never persisted.

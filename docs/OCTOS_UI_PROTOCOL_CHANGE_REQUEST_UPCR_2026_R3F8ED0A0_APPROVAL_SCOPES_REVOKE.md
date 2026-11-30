# UPCR-2026-R3F8ED0A0 — `approval/scopes/revoke`: revoke one remembered approval scope

Status: proposed
PR: T-0851

## What changes

New first-server command `approval/scopes/revoke` (N60 / T-0850 web
follow-up). `approval/scopes/list` (UPCR-2026-001) can READ the session's
remembered approval decisions; there was no way to forget one entry.

### Params

```json
{ "session_id": "<session>", "scope": "<scope>", "scope_match": "<match>" }
```

`scope`/`scope_match` are the exact pair a `approval/scopes/list` entry
carried (`scope` accepts the same aliases as `approval/respond`).

### Result and semantics

- Success receipt: `{ "revoked": true }` when the entry existed and is now
  removed; `{ "revoked": false }` when no matching entry exists (already
  revoked or never recorded) — retries stay safe, an absent entry is NOT
  an error.
- A malformed pair — a scope whose match key cannot exist (e.g. `turn`
  without a valid turn id, `session` with a match other than `*`, or the
  one-shot `request` scope) — fails with `invalid_params`.
- Session ownership validation is identical to `approval/scopes/list` (a
  profile-scoped connection revokes only its own sessions).
- After a revoke, the next matching request asks again (no auto-resolve);
  other entries, other sessions and already-completed approvals are
  untouched. Revocations are in-memory like the table itself —
  `session/close` semantics are unchanged.

Cite this record elsewhere as `UPCR-2026-R3F8ED0A0`.

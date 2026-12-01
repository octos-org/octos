# UPCR-2026-R0277F2E5 — Hot-installed skills refresh the profile runtime (no protocol change)

Status: proposed
PR: #3390

## Decision record

T-0718 fixes stale skill visibility: a skill installed by an external
process (`octos skills` CLI) was invisible to chats opened afterwards,
because the profile runtime cached at bootstrap was never re-examined. The
session-open path now compares the cached runtime's skill-layer
fingerprint against a fresh scan and rebuilds the plugin layer when they
differ; a rebuild whose inputs move mid-build is retried (bounded) and a
still-moving rebuild is refused rather than cached.

Nothing on the wire changes:

- No method, params, result, error code, message, `data`, capability,
  feature token or event shape is added, removed or altered. `session/open`
  keeps its exact request/response contract; the change is WHEN the
  server-side runtime behind it is considered fresh.
- `ui_protocol_transport.rs` only calls the profile-runtime refresh before
  serving an open; every observable field of the open result is computed
  exactly as before.
- Clients see the already-documented behavior — a newly opened chat has
  the currently installed skills — instead of a stale snapshot. No client
  change is required.

Cite this record elsewhere as `UPCR-2026-R0277F2E5`.

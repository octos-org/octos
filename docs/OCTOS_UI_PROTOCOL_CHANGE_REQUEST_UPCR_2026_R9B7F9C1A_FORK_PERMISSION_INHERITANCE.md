# UPCR-2026-R9B7F9C1A — `session/fork` inherits the parent's explicit permission profile

Status: proposed
PR: #3396

## Decision record

T-0751 (N13/T-0746 P1) closes a silent widening: a forked session's fresh
key fell through to the Code defaults (workspace_write/allow) even when the
parent had an explicit read_only/deny selection. `session/fork` now
persists the parent's explicit selection for the child BEFORE the forked
transcript is published, loading the durable record when the in-memory
cache is cold (after a restart). A poisoned (corrupt/unreadable) parent
record refuses the fork; a failed inherit fails the fork rather than
shipping a widened session.

Wire impact: none in shape — `session/fork` keeps its exact
params/result/error contract. The change is a semantic guarantee about the
child's effective permissions:

- The child's permission state equals the parent's explicit selection at
  fork time (or the defaults when the parent never chose one — unchanged).
- A fork that cannot preserve the parent's restriction fails with the
  existing `internal_error` shape plus `data.kind =
  "fork_permission_inherit_failed"`, instead of succeeding with widened
  permissions. Clients already handle `internal_error`; the `kind` is
  additive diagnostic data.

Cite this record elsewhere as `UPCR-2026-R9B7F9C1A`.

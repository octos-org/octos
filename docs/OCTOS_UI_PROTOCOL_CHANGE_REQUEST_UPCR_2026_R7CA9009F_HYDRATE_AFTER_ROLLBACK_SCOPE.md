# UPCR-2026-R7CA9009F — `session/hydrate` scopes ledger-derived sections to surviving threads after a rollback

Status: proposed
PR: #3397

## Decision record

T-0752 (T-0746 F-02): after `session/rollback`, a full `session/hydrate`
replayed every ledger-derived section — turns, replayed projection/tool
envelopes and file mutations — including the trimmed turns, so a client
rebuilding from hydrate resurrected content the user had rolled back. The
hydrate now scopes those sections to the threads that survive the
rollback-folded transcript:

- `turns` keeps live-registry turns whose thread survives; a live turn with
  no persisted thread yet (`thread_id: None`) is kept — it cannot be a
  rolled-back turn.
- Replayed projection/tool envelopes are filtered to surviving threads.
- `file_mutations` keeps a mutation whose tool call resolves — by the
  latest tool start BEFORE the mutation row in the retained, seq-ordered
  scan — to a surviving thread; a reused call id attributes each
  occurrence to its own turn. A session-level mutation (no start row)
  stays.

Wire impact: no shape change — `session/hydrate` keeps its exact
params/result contract and every section's element type. The change is
which existing entries appear after a rollback, matching the transcript
the server itself folded. No client change is required; clients that
never rollback observe identical results.

Cite this record elsewhere as `UPCR-2026-R7CA9009F`.

# UPCR-2026-R73E6824E — Expose durable session fork provenance

Status: accepted

## Decision record

An authorized reader of a workspace session list can recover the parent and the creation-time checkpoint of a fork created by another client. The relationship remains meaningful after either session changes or Core restarts.

## Existing behavior

The [protocol](../api/OCTOS_UI_PROTOCOL_V1_SPEC_2026-04-24.md) exposes `session/fork`. Its [result](../crates/octos-core/src/ui_protocol.rs) identifies the parent and child and reports the copied message count. Only the requesting client receives that response. The [session store](../crates/octos-bus/src/session.rs) records a parent key on the child. Other child-session mechanisms also use this field. The [list projection](../crates/octos-cli/src/api/handlers.rs) exposes neither a fork-specific origin nor a creation-time checkpoint. Conversation titles, similar transcripts and session key spelling do not establish a fork.

## Proposed read contract

Add an optional `fork_origin` object to a row in an authorized, workspace- and profile-scoped `session/list` response. The enclosing row identifies the child. Return an origin only when the parent is also visible in the same authorized scope. Keep legacy global lists and profile-wide listings outside this extension.

```json
{
  "id": "coding:local:review",
  "fork_origin": {
    "parent_session_id": "coding:local:planning",
    "copied_messages": 18,
    "after_turn": 4
  }
}
```

`parent_session_id` is the parent session’s wire ID. `copied_messages` is the count acknowledged at creation. `after_turn` is the one-based ordinal of the parent user-rooted turn at the fork boundary. Zero identifies a fork before any user turn. Omit the ordinal when the store cannot establish it, including historical data without a proven checkpoint. The copied count remains valid independently of the ordinal.

Record fork-specific origin atomically with successful child creation and preserve it through later turns, rewind, rename, store migration and restart. The [fork operation](../crates/octos-bus/src/session.rs) copies the last requested messages. For a nonempty partial copy, the ordinal refers to the end of that suffix in the original parent history. For example, copying the last two messages of a six-user-turn parent can yield `copied_messages: 2` and `after_turn: 6`. Do not count just the turns visible in the child. An empty copy alone does not prove an ordinal of zero. A fork can itself be a parent. Never infer or backfill a fork from a generic parent key used for agents, a title, a session ID pattern, matching text, or the current message count. Without fork-specific evidence omit the object. A deleted or inaccessible parent must not be exposed, including when the same textual ID later belongs to another session.

The addition is read-only. Field presence on an attested row is sufficient for discovery. Older clients can ignore the field. An absent field conveys no fork provenance. Existing authorization, opening, copying, rollback and deletion semantics apply.

For backwards compatibility a workspace list that evaluated provenance sets
`fork_origins_complete: true` on the result. This lets a client distinguish
the removal of the last visible parent from an older server that cannot report
origins. An explicit origin on a scoped row is sufficient to consume that row.

## Verification

Create siblings and a grandchild using one client. From an independently authenticated connection in the same workspace, list the sessions and verify their persisted origins before and after a parent rewind and a server restart. Check full and partial copies, zero copied messages, an unknown ordinal and a legacy child with only a generic parent key. Verify that deletion, parent ID reuse and a different workspace or profile never disclose a parent. These checks need only the list response, without fetching either transcript.

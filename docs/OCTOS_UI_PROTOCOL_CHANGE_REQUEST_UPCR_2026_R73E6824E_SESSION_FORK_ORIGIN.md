# UPCR-2026-R73E6824E — Show conversation forks across clients

Status: proposed

## User-visible behavior

A user who forks on one device can open the same workspace on another device, see which conversations branched from the current one and at which turn, and select a branch using the normal session-open flow. Each sibling retains its own subsequent history. A client can show the origin after either conversation has changed.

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

`parent_session_id` is the actual wire identity used by session navigation. `copied_messages` is the count acknowledged at creation. `after_turn` is the one-based ordinal of the parent user-rooted turn at the fork boundary. Zero identifies a fork before any user turn. Omit the ordinal when the store cannot establish it, including historical data without a proven checkpoint. A client may show the copied count in that case.

Record fork-specific origin atomically with successful child creation and preserve it through later turns, rewind, rename, store migration and restart. Count the boundary against the parent history at the point of the copy, including partial-copy requests. A fork can itself be a parent. Never infer or backfill a fork from a generic parent key used for agents, a title, a session ID pattern, matching text, or the current message count. Without fork-specific evidence omit the object. A deleted or inaccessible parent must not be exposed, including when the same textual ID later belongs to another session. Clients may omit a relationship when its parent row is unavailable.

The addition is read-only. Field presence on an attested row is sufficient for discovery. An older client ignores it, and an older server can still support a local view of forks confirmed to the current tab. Existing authorization, opening, copying, rollback and deletion semantics apply.

## Verification

Using two separately authenticated clients, fork twice from a parent, fork a grandchild, add turns and rewind one sibling. From a fresh tab verify the original fork points, current selection and ordinary branch navigation. Restart Core and repeat. Cover same textual IDs in different workspace/profile scopes, a removed parent, legacy sessions, a partial copy and an unavailable ordinal. Confirm no additional conversation history or prompt content is needed to render the relationship.

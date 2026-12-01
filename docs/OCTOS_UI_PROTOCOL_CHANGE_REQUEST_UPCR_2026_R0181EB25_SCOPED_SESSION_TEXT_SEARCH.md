# UPCR-2026-R0181EB25 — Find a session by text in its conversation

Status: implemented as the optional raw AppUI method `session/history/search`

## User need

A person who remembers a phrase from a reply should be able to reopen the
conversation that contains it. In a 125-session project on Core `9ad4290e2`,
the catalog returned the target's title and a preview of its last user prompt.
A distinctive phrase in an earlier message was present after opening the
conversation but absent from the catalog. Fetching every transcript as a side
effect of typing in the sidebar would send the history of many unrelated
conversations to the browser.

## Proposed read

Add a read-only AppUI method `session/history/search`. Advertise it in
`supported_methods` only on transports and for identities that can perform the
read. Callers on older servers can filter the catalog's titles and its
`last_prompt` previews. Ordinary catalog reads keep their current cost.

The request selects one profile and either one Code workspace or that profile's
Chat catalog. A Code search uses a canonical workspace accepted by the same
gate as a scoped listing. A Chat search uses the server's chat membership and
workspace bindings. The UI can search several visible project groups by sending
one scoped request per group with bounded concurrency.

```json
{"profile_id":"work","scope":{"work_mode":"code","cwd":"/work/reports"},"query":"saffron","limit":25}
```

For the Chat scope use `{"work_mode":"chat"}`. The query is a trimmed,
case-insensitive literal substring of 1–256 UTF-8 bytes. Match the title or
displayable text of a visible user or assistant message. Apply the same
content-part projection, sealed history and rollback rules used to reopen the
conversation. Exclude system text, hidden reasoning, tool payloads and
attachment bytes. Return each matching conversation once. Prefer a title match,
otherwise the newest matching message, with a short plain-text excerpt around
the hit bounded to 240 UTF-8 bytes on character boundaries.

```json
{
  "matches": [{
    "id": "work:api:web-007", "profile_id": "work",
    "workspace_root": "/work/reports", "work_mode": "code",
    "title": "November inventory", "matched": "assistant",
    "excerpt": "The saffron invoice was reconciled."
  }],
  "next_cursor": null,
  "incomplete": false
}
```

Use the full catalog identity to open a result. The default limit is 25, the
maximum is 50. Order by descending catalog update time and break ties by
canonical session identity. Each request inspects a bounded amount of storage
work, including when there are zero hits. A continuation means more candidates
remain and may accompany an empty page. Bind that cursor to the same authorized
profile, scope and query and recheck access on each request. Surface incomplete
coverage if a store or any authorized candidate cannot be read. Only a final
complete page without a continuation can establish that no further hits exist.

## Authority and compatibility

Resolve candidate membership and effective read permission before reading
content. Preserve the frozen connection profile, workspace authorization and
the internal-child and host-bound peer exclusions of the
[history catalog](../api/OCTOS_UI_PROTOCOL_V1_SPEC_2026-04-24.md#sessionhistorylist).
Keep session-ingress and host-managed external identities outside this method.
Never use a client-supplied session id as authority. Denied scopes return an
error without matching rows or counts. A search must not open a session, mark
it recent, create a workspace, run a model or write to a transcript. Scope
errors, unreadable history and unsupported methods have distinct outcomes.

## Acceptance for implementation

- Search at least 125 sessions. Exercise title, older user and assistant text,
  UTF-8, rollback and sealed history. Reopen the exact result.
- Confirm identical wire ids in different stores stay distinct, and that
  excluded histories cannot contribute hits, counts or excerpts.
- Check continuation after a page with zero hits, changes to a query or scope,
  partial reads and the old-server fallback. Keep search off the async
  transport thread and bound storage work independently of the hit count.

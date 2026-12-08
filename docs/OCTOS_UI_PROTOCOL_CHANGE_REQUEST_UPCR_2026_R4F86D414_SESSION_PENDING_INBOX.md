# UPCR-2026-R4F86D414 — Cross-session inbox: `session/pending/list` and `session/pending/updated`

Status: proposed (additive, opt-in via `session.pending.v1`)

## Decision record

A client that negotiates `session.pending.v1` can ask once for everything that waits on a person across all sessions it may open, instead of opening each session.

`session/pending/list {since_cursor?, limit?}` (default limit 50, max 200) returns:

```json
{ "sessions": [ { "session_id": "…", "profile_id": "…", "workspace_root": "…" | null,
    "latest_ms": 0,
    "approvals": [ { "approval_id": "…", "turn_id": "…", "tool_name": "…", "title": "…" } ],
    "questions": [ { "question_id": "…", "turn_id": "…", "title": "…" } ],
    "failed": { "turn_id": "…", "code": "…", "message": "…", "at_ms": 0 } | null,
    "files": [ { "turn_id": "…", "path": "…", "at_ms": 0 } ] } ],
  "next_cursor": 0 }
```

- Only sessions with something pending appear, newest `latest_ms` first.
- **approvals / questions**: still-pending prompts from the server's prompt stores, with the ids `approval/respond` and `user_question/respond` take.
- **failed**: the session's last turn ended in `turn/error` (an `interrupted` turn is not a failure). A later successful turn or a `session/open` of the session clears it.
- **files**: files delivered (`file/attached`) after `since_cursor`; at most 20 per session. `session/open` clears them.
- Failures and files live in server memory; a restart forgets the ones recorded before it. Approvals and questions follow the prompt stores.
- Visibility: a session is listed only when this connection could `session/open` it (the same scope check), and a host-peer session only for its controlling connection.

After a connection has called `session/pending/list`, the server sends `session/pending/updated {revision, session_ids}` on its housekeeping tick when any of its visible sessions changed. `session_ids: null` means "re-list everything". The client re-runs `session/pending/list`. Notifications are ephemeral; a client that reconnects lists again.

Not advertised to no-header clients, session-ingress credentials or host-managed external clients.

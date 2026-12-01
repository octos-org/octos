# UPCR-2026-R69DCBC9B — Read complete message bodies from bounded hydrate replies

Status: proposed

## Motivation

A 60-turn session with 350 tool results reproduced two independent losses. A structural marker accounted for 410 omitted rows. A further 205 of the 410 surviving rows contained shortened body text. The last assistant reply (seq 819) lost 3,075 bytes including its Markdown table and opening code fence. Tool results in that turn were shortened too.

## Response and compatibility

The existing `state.session_hydrate.v1` gate and session/profile/workspace checks apply. An ordinary result that fits the 1 MiB transport limit retains all requested fields. On overflow Core may omit optional canonical replay together with its continuation checkpoints. If more space is needed, whole conversation and replay records can be omitted with the existing `__octos_preview_omitted__` count and position. Every retained record is exact. Core preserves every selected transcript row from the most recent user message to the end, including tool responses. When the final row belongs to an earlier interleaved thread, that thread’s root and following rows are also preserved. File changes and pending approvals/questions remain authoritative.

A message omission marker additionally contains `message_cursor` for the omitted interval. If even the latest turn cannot fit, the server returns a same-id JSON-RPC error (-32005) with `data.kind = "hydrate_message_content_required"`, `truncated = true`, `method = "session/hydrate"` and `message_cursor` for that turn. An older client receives an ordinary marked preview or an error. A fixed-section budget failure retains its existing error contract.

## Read the advertised range

Send `session/hydrate {session_id, message_cursor}` with the cursor supplied by Core. Omit `include` and `after`. The cursor binds a ledger snapshot stream to a transcript range using its ending seq and persistence timestamp. It carries the current seq and UTF-8 byte offset. The scoped session manager reads the original row; a changed range is an error. Appending later rows leaves the requested range intact.

Each result carries the session id, original snapshot cursor and `message_chunk` with `seq`, `offset`, `role`, `persisted_at`, optional `thread_id` and `tool_call_id`, exact UTF-8 `content`, and `next`. Append only successive offsets of the same row. Empty tool-call rows advance too. Follow the returned cursor until `next: null`. A body-only page supplies no new live replay checkpoint. Consumers must require the typed chunk before consuming a continuation reply. They can discover this extension directly from the structural marker or error; content text plays no part in discovery.

Each response includes at most 64 KiB of raw body text, ends on a character boundary and must still fit the complete encoded frame budget. Recovering bodies reads neither a disk spool nor a model. Message sequences address the resident hydrate projection under its existing retention contract. The separate sealed-history export proposal (#3413) addresses a different selection.

# UPCR-2026-R2B71E5ED — Complete message history for conversation exports

Status: proposed (implemented for review)

## Contract

A client may request `session/hydrate` with `include: ["complete_messages"]`
and no cursor to export the current session. A supporting server returns the
usual `messages` array in canonical order, including visible rows from sealed
segments. The normal role, media and message identity projections apply. The
existing `after` filter, if supplied, applies to the complete sequence.

The request uses the current session and profile authorization. If the resident
history has a missing prefix, the server opens a read-only full-history snapshot
for this request. A missing or still partial snapshot produces a runtime error.
The resident cache keeps its bounded window for subsequent reads. If the encoded complete response exceeds the transport frame limit, Core returns `FRAME_TOO_LARGE` (-32005) with `data.limit_bytes` and no partial result.

Under UPCR-2026-009, a server that does not recognize the sole include token
omits the `messages` field. A client can distinguish this from a complete empty
history (`messages: []`). Clients that offer a fallback to regular `messages`
should identify the result as loaded history, which can omit archived messages.

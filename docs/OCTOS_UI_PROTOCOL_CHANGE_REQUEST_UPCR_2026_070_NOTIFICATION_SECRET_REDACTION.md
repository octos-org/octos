# UPCR-2026-070 — Declare the always-on notification secret redaction

Status: accepted (implemented)
Task: T-1106 (issue #3494)
Capability: `notifications.secret_redaction.v1`

## Problem

The server scrubs known secret shapes from every UI notification before
emitting it — live frames and ledger replay alike — but clients had no way
to DISCOVER that guarantee: the feature registry carried no flag, so a
client could not know whether it must also scrub notification text locally
or may trust the payload.

## Contract

Additive capability declaration only. `notifications.secret_redaction.v1`
appears in the server's known feature registry and is reflected back to
clients that negotiate it. The redaction behaviour itself is unchanged and
unconditional:

- identical scrubbing for unnegotiated and negotiated clients;
- identical scrubbing for live frames and durable-ledger replay/hydrate;
- no off switch and no per-notification toggle; approvals are unaffected;
- the redaction marker shape is unchanged.

## Compatibility

Old clients ignore the unknown feature name and keep receiving the same
scrubbed payloads. No migration.

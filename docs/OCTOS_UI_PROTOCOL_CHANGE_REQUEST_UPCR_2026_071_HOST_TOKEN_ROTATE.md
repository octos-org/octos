# UPCR-2026-071 — Owner-serialized host-token rotation for app peers

Status: accepted (implemented)
Task: T-1096 (issue #3494)

## Problem

A host-owned app peer's host token (`peer/prepare`, UPCR-2026-034) is
minted once at creation and never rotated: a leaked or expiring credential
can only be retired by staging a new peer and losing the bound workspace,
transcript and memory namespace. Owners need a minimal rotation that keeps
the binding.

## Contract

`peer/host/rotate` with `{name, session_id, profile_id, old_token}`:

- The caller must be the recorded originator session presenting the CURRENT
  host token (`peer_originator_mismatch` /
  `peer_host_token_mismatch` otherwise).
- The rotate runs inside the same host-peer staging lock as `peer/prepare`;
  the binding is re-read under the lock, so a concurrent rotate loses with
  a mismatch — exactly one winner.
- On success the kernel mints a fresh 256-bit token, persists its SHA-256
  digest atomically (durable write-then-rename), and returns the token ONCE
  in the result. The old token stops matching immediately; the new one is
  available after restart. The token is never written to tool arguments,
  logs, events or approvals.
- `profile_id` is bound to the connection's profile by the same scope guard
  as `peer/tools/register` (`auth_scope_violation` across profiles).
- A closed peer refuses (`peer_closed`). The rename is the commit point: a
  write that fails before it returns `peer_binding_write_failed` with the
  previous digest intact; a directory-sync error after it returns success,
  because the new digest is already live.
- Workspace and memory-namespace bindings are unchanged; no scope
  extension.

## Compatibility

Additive method; old clients never call it. The one-token-display rule
matches the create-time mint.

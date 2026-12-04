# UPCR-2026-R6E885387 — Re-read a saved permission after a failed replacement

Status: proposed. Extends [durable session permissions](OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_R2E4C10A7_SESSION_PERMISSION_DURABILITY.md).

A failed `permission/profile/set` can leave the previous record intact. An authorized caller can already ask for `permission/profile/list` to refresh the session's current selection. Today that request returns the cached write error even after storage recovers.

When replacement failed before the new selection reached its destination, LIST may read the existing record again. Recovery succeeds only if Core validates a complete record for that exact profile and canonical session. A missing record leaves the failure in effect. A malformed, unreadable or mismatched record returns an error. An ordinary turn, status read or SET cannot acknowledge recovery on the caller's behalf. Errors during deletion, post-replacement durability or session anchoring keep their existing failure semantics.

A successful re-read reports the durable selection, including its existing approval policy in Core. It cannot apply the failed change, change a related session, or start a turn. A concurrent SET or DELETE takes precedence over an older read. The user can then retry SET and, after its acknowledgement, use the new selection. The wire methods, feature negotiation and result fields stay the same.

For acceptance, save a selection in each of two chats, make one record's directory unwritable, and ask to change that selection. Restore directory access and re-read from the same server process. Confirm that the first chat recovers its saved selection before the manual retry, the second keeps its own selection, and both turn counts stay unchanged.

# UPCR-2026-R523FBCDA — Reuse a verified context checkpoint during inspection

Status: internal implementation change

Opening a 720-message session followed by `session/hydrate` spent time recomputing the same semantic state for two response fields and serializing a verified checkpoint again. Both the typed context state and legacy status now derive from one snapshot of the locked manager. Reading the semantic head visits the same groups as full checkpoint construction and only materializes the final identity and kind. Inspection leaves a loaded, unchanged checkpoint on disk. A missing, invalid, stale or newly migrated checkpoint still goes through persistence. A normalized ledger, repaired active projection or discarded uncommitted row also requires persistence. The journal loader validates the checkpoint before replay, and the coverage check reuses the digest it just proved. An open-time compaction failure still returns the updated failure state.

The [session hydration contract](OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_009_SESSION_HYDRATE.md) keeps its existing methods, fields, capabilities, cursor and message ordering. The regression test checks matching transcript hashes, an unchanged checkpoint across repeated inspection a persisted repair of an invalid active projection, and a new checkpoint after a message edit.

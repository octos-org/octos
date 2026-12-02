# UPCR-2026-R8B7DC5D5 — Read and update scoped session instruction sources

Status: proposed
PR: pending

## Decision requested

Expose the user-maintained instruction sources that a session will use on its next turn. Give an authorized client a conditional update operation for the same sources. A terminal, browser or desktop client uses the same contract.

On Core `2a0be5360`, serve builds its bootstrap prompt from the profile data directory and gives the resulting parts to each session. A loopback provider received the profile's AGENTS.md marker on three actual first turns, one Code session and two independently created chats. Each workspace had a different AGENTS.md marker. None of those three markers appeared in the corresponding system messages. Existing session file reads can establish the bytes on disk but cannot attest to prompt inclusion. Delivered-file editing also cannot identify an instruction file which has never been delivered.

## Sources and prompt assembly

Keep existing operator-owned bootstrap, persona and profile template behavior. Add a plain UTF-8 AGENTS.md source at the bound workspace root, including a chat's private folder. Add an optional, separately managed instruction document for chats belonging to the same profile. The latter lives outside all chat folders, in profile-owned state, and never enters Code or another profile's sessions. Opening two chats gives two workspace sources and one shared source. A chat workspace write grant alone cannot authorize changing other chats.

Resolve these sources on the server from the authenticated session binding. Use one loader for the inventory and turn assembly. Append eligible shared-chat guidance, then workspace guidance, as user-maintained context subordinate to runtime policy. Read at each turn boundary, including after restart or resume. A save controls future turns; an in-flight turn keeps the input it started with. Avoid adding the same physical file twice if the profile bootstrap and workspace root coincide. Preserve each source's existing ownership and editing authority in that case. Empty or whitespace-only documents contribute no prompt text.

## Optional methods

Advertise the following methods independently on supporting sessions. They require no mandatory handshake change. Old clients continue with existing operations.

- `session/instructions/read {session_id}` returns `{sources: [{scope, content, revision, writable}]}` in application order. The known scopes are `profile_chats` and `workspace`. Each eligible scope occurs once. A missing creatable source has `content: null` and a revision for its absent state; an existing text file has a string, including the empty string. The snapshot describes the sources resolved for the next turn at read time. Return only sources the caller can read. Never return raw system prompts, operator bootstrap text, credentials or absolute profile paths.
- `session/instructions/update {session_id, scope, expected_revision, content}` conditionally creates or replaces that document and returns `{source: {scope, content, revision, writable}}` after commit. The revision is opaque and bound to the resolved source. No caller-supplied path or profile id is accepted. An empty string saves an empty file. Clients with no update method can still read.
- Return a structured conflict (`data.kind: instruction_revision_conflict`) when the expected snapshot is stale, including a concurrent creation. Leave the current file intact. On an uncertain result, read the source again before offering another save. A repeated save of identical bytes must not duplicate any observable effects.

## Authority and limits

Both calls recheck authenticated subject, current session ownership, live binding and applicable read/write grants. Workspace edits require the existing session's workspace write permission. Shared chat edits additionally require profile-owner or equivalent management authority; an IM sender, agent tool, or delegated read-only viewer cannot gain it from the session id. Revoked access, read-only sessions and deleted sessions fail before mutation. The optional writable flag is a point-in-time hint only.

Use the same admissible files/roots, confinement, size bound, decoding and revision semantics for reads, writes and prompt assembly. Handle a missing file separately from a denied, nonregular, invalid or oversized file. Reject redirected targets outside the bound source. Provide a bounded UTF-8 size (proposed 64 KiB per source); report unreadable or ineligible source errors truthfully. A check followed by an unconditional truncate is insufficient: the write must preserve concurrent user edits, including edits outside the service, or refuse when safe replacement cannot be provided.

## Acceptance

Capture the provider's system input for two separate Code workspaces, two chats in one profile and a chat in a second profile. Verify scope, ordering, absence, clearing and the next-turn boundary. Check owner versus read-only/delegated callers, a permission downgrade between read and save, concurrent local creation/change, invalid size and denied file targets. Restart before repeating the reads and a turn. Older clients and servers continue to negotiate without these methods.

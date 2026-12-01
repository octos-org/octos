# UPCR-2026-R36BA863C — Edit a delivered Markdown or CSV file

- Status: proposed
- Target: octos-ui/v1alpha1
- Feature: `session.delivered_text.edit.v1`

## User action and existing contracts

A user chooses a file that Octos delivered in the open session, changes its text or a CSV cell in the output panel, and saves it. A successful save updates the original workspace file and adds a user edit to the conversation that the next model turn can see.

[The workspace reader](OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_057_SESSION_FILES_READ.md) returns bytes. A download may come from a retained delivery copy, whereas a Chat reads from its bound directory. The [record-only append](OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_042_SESSION_APPEND_MESSAGE.md) can record a user message without starting a turn. Composing a download, an independent write and a browser-issued append would leave their identity, ordering and recovery to the browser. Core owns all three.

## Wire contract

Both methods require the negotiated feature and their advertised method names. Both address an existing open session. `reference` is the exact delivered-media reference present in its committed assistant history. It selects a delivery. The server resolves the original from its own delivery provenance.

| Method | Request | Successful result |
| --- | --- | --- |
| `session/delivered_text/open` | `{session_id, reference}` | `{session_id, reference, format, revision, content_base64}` |
| `session/delivered_text/save` | `{session_id, reference, expected_revision, operation_id, content_base64}` | `{session_id, reference, operation_id, revision, message_seq}` |

- `format` is `markdown` or `csv`. An editor snapshot contains the entire original file, up to 256 KiB of valid UTF-8 before base64 encoding, including an optional BOM. Reject binary data, partial previews and oversized input and output. The base64 bound also keeps the request comfortably within the existing 1 MiB frame.
- `revision` is an opaque server equality token bound to the authenticated workspace, session, delivery, underlying file identity and exact bytes. A timestamp or size alone cannot distinguish revisions. The snapshot and token describe the same read.
- `operation_id` is a client-generated UUID. `message_seq` identifies the committed user record. An identical replay of a completed operation returns the original receipt, even after a later edit. Reusing the ID with a different session-bound request, revision or replacement is rejected. A fresh save compares the supplied revision before replacing anything.
- A typed refusal identifies an ineligible delivery (`artifact_not_editable`), missing write permission (`artifact_edit_denied`), unsupported/oversized text (`artifact_edit_invalid_content`), a busy workspace (`artifact_edit_busy`), a changed or removed original (`artifact_edit_conflict`), or an ID used for different input (`artifact_edit_operation_mismatch`). `artifact_edit_pending` identifies an admitted operation awaiting recovery. A lost transport reply is also an unknown outcome. The client can repeat the exact request with its original ID. Conflict and busy responses leave the user's draft available.

## Write authority and file identity

1. Resolve the authenticated profile, open session and authoritative workspace binding. Reuse the existing effective workspace-write policy, including a Chat's per-session file-output permission. Check the binding and permission again at commit. The initial implementation may advertise the methods only on transports which can enforce all these checks. An external, read-only or delegated connection receives no additional write authority through an edit token.
2. Identify a delivered, workspace-owned regular file with a Markdown or CSV extension. Bind the delivery to its originating workspace and relative source at delivery time. Existing records are eligible only if the server can prove that binding unambiguously. Exclude uploads, profile resources, extra allowed delivery directories, retained download copies and unresolved historical paths. Identical display names or a guessed relative path do not establish provenance. Apply hidden-folder policy and use descriptor-relative confined operations for the entire write. Preserve file permissions and refuse unsupported link or file types.
3. Serialize revision verification and replacement with competing edits and model writes in the same workspace, including other sessions sharing it. Revalidate the original under the same writer exclusion that covers publication. If a running tool, shell or background job has write access outside that exclusion, refuse as busy until Core can establish a safe editing boundary. A browser lock or a hash checked before an uncoordinated rename cannot guarantee conflict detection.

## Commit, history and recovery

Core admits the save with its scope, operation ID, source and replacement revisions in a durable, access-controlled operation record. Stage the replacement with the original's permissions, commit it atomically, then append exactly one server-authored user-role message through the canonical session manager, keyed by the operation. The message identifies the workspace-relative file as user edited. Quote its name as data. Avoid copying its contents into history. Publish the committed row to live and hydrated conversation views and fold it into the active model context through the existing record-only context path. The action starts no model turn.

When the same file is delivered again, select the newest qualifying delivery that survives in the transcript. Rolling back the repeated delivery restores the earlier receipt and its revision, subject to the same workspace and file identity checks.

Keep subsequent turn admission ordered after reconciliation. A receipt means that both the replacement and the history row are durable. On restart, distinguish an unpublished operation from a published revision awaiting its row. Finish an interrupted commit or return a typed unresolved outcome if the original has since changed. Recovery must never replace a newer revision or append the edit twice. A permission revocation prevents any new file write, including during recovery. A write already published still needs its corresponding row. Operation metadata and any staged bytes follow the session's retention, access and deletion rules.

## Client and acceptance

The right-side preview offers editing only on a confirmed writable session with both methods and an eligible source. It uses the editor snapshot for the draft. Markdown preserves unchanged bytes such as line endings and a BOM. CSV keeps values as text, including leading zeros, quoted delimiters, newlines and empty trailing cells. Editing one cell preserves the other fields and records. A malformed, truncated or unsupported file stays in preview. Saved previews must display the acknowledged current source. A retained download remains identifiable as the historical delivery where the two differ.

Verify a normal edit in both formats, the original on disk, the single user row after reload and the next turn's model input. Verify competing writes, revocation between open and save, a different session's delivery, lost replies, duplicate requests and recovery between file publication and history append. An older server continues to support preview and download with no edit control.

## Initial implementation

Unix WebSocket sessions advertise both methods when the client negotiates `session.delivered_text.edit.v1`. Opening an edit requires a committed delivery from a private Chat workspace with coordinated writers. An older delivery without recorded source identity remains available through the existing read and download paths. Launching an unmanaged workspace writer revokes edit eligibility.

After a restart, a retry with the original operation ID can finish an already published edit by recording its user row and adopting it into context. This recovery does not write the file again. If Core cannot establish that publication occurred, normal write authority and revision checks still apply.

Implementation references: [delivery persistence](../crates/octos-cli/src/api/ui_protocol_persistence.rs), [workspace and delivered readers](../crates/octos-cli/src/api/handlers.rs), [record-only append and context adoption](../crates/octos-cli/src/api/ui_protocol_transport.rs).

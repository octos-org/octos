# UPCR-2026-R7A4DF6A5 — Review and save delivered HTML source

- Status: proposed
- Target: octos-ui/v1alpha1
- Feature: `session.delivered_text.html.v1`

A user can select source in a delivered HTML document, request changes, and accept individual suggestions. The [delivered text editor](OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_R36BA863C_DELIVERED_TEXT_EDIT.md) currently defines two format values. A browser that only supports that contract must continue to receive its original format set.

## Negotiation and wire behavior

The client opts into both `session.delivered_text.edit.v1` and `session.delivered_text.html.v1`. The server acknowledges the HTML extension only on a connection where it offers both base methods and enforces their full authority and recovery contract. Without both negotiated features, opening or saving HTML follows the base method’s existing unsupported-file behavior. The client can still display the delivery through its ordinary preview.

With both features, `session/delivered_text/open` can return `format: "html"` for a delivered original with a case-insensitive `.html` or `.htm` extension. The request, revision and receipt shapes match the base contract. The returned bytes are the complete UTF-8 source, including its original BOM and line endings, subject to the same 256 KiB and NUL restrictions. The server verifies the format and provenance of the original independently on save.

`session/delivered_text/save` uses the same session-scoped write authorization, active-writer exclusion, revision comparison, idempotency and edit-history recovery as Markdown and CSV. A stale, busy or newly read-only original yields the corresponding existing error. An identical operation retry follows the base receipt rules. Serving a snapshot does not grant execution, a new HTTP route, publication, or network access.

## Review and compatibility checks

Source selection uses coordinates in the opened revision. The client presents literal source and diffs as text. Any rendered preview retains its existing opaque sandbox and content policy. Selecting, requesting suggestions and rejecting leave the original untouched. Applying a selection calls the base conditional save once.

Exercise old client/new server, new client/old server, and a connection negotiating both features. Check exact bytes after a selective edit, the edit receipt, replay of an identical save and refusal after a revision or permission change. Verify that a delivered HTML preview stays available on a server that only implements the base format set.

The local Unix WebSocket implementation negotiates the HTML flag per connection. The storage transaction checks the verified origin format before starting a publication. HTML delivered before the server recorded its workspace provenance stays preview-only. A fresh delivery establishes that provenance. Recovery uses the original transaction when completing a published edit.

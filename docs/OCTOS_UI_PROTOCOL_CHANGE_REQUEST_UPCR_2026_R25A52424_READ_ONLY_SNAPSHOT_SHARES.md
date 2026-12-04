# UPCR-2026-R25A52424 — Read-only links to immutable session and delivery snapshots

Status: proposed

Related work: N104, T-0921

A session owner can give a recipient one fixed copy of a conversation or a delivered file. Opening the link requires only the link secret. The host keeps its ordinary session URLs, credentials and signed site previews separate. Core owns publication, access checks and revocation. Clients choose how to present and copy links.

## Management methods

Advertise `share.snapshot.v1` and the methods below only on a management transport that can establish an owner, enforce source scope, and serve a configured public viewer on this installation. A session-ingress credential, an app peer or an unauthenticated management connection cannot create a public grant. A stable user identity owns grants across credential rotation. A single-owner installation can use its authenticated owner identity. Deployments without an unambiguous owner omit the capability.

| Method | Parameters | Result |
| --- | --- | --- |
| `share/create` | `operation_id` (UUID), `session_id`, `source`, optional `expires_at` (UTC instant) | `{share, url}` on first commit |
| `share/list` | optional opaque `cursor` | `{shares, next_cursor?}`, newest first, bounded and scoped to the current owner |
| `share/revoke` | `share_id` | `{share_id, state:"revoked"}`, including repeat revocation by the owner while the record is retained |

List in descending order of the immutable pair `(created_at, share_id)`, using bytewise ordering for the opaque ID. The owner-bound cursor encodes the last pair returned. Resume strictly below that pair, so concurrent inserts at the front cannot shift or duplicate rows across pages. If the referenced row has been pruned, the client can request the first page again.

A management `share` contains `share_id` (opaque management ID), `kind` (source kind), `label` (display name), `created_at`, `expires_at` (UTC instants) and `state` (`active`, `expired` or `revoked`). It contains no bearer secret. A management ID cannot open a snapshot. A list page or error never returns a copyable URL. The creator can revoke and replace a lost link. Bind an operation ID to its owner and exact request while its record is retained. An identical create retry returns `{status:"already_created", share}` with the existing metadata and no new secret. A changed request with that ID fails. Concurrent creates using one operation ID cannot create multiple grants.

- For `source: {kind:"conversation"}`, authorize the requested session and freeze its public projection at one durable read boundary. Include ordered, visible user and assistant message text. Exclude reasoning, tool calls and results, hidden/system or delegated messages, attachment links, and runtime IDs, paths or metadata. Text explicitly written in a visible message remains user content. Describe that scope before the user shares. Reject oversized or incomplete snapshots explicitly.
- For `source: {kind:"artifact", reference}`, resolve the exact delivery in this authenticated session through its retained delivery record and authorized byte reader. Capture its display filename, type and bytes at creation. Refuse an unavailable or ambiguous delivery. A filesystem path, client-supplied bytes or an external URL cannot authorize publication. Later file writes and later turns never change a published snapshot.

## Publication and revocation

Generate a fresh 256-bit cryptographically random link secret. Store only its digest, bound to the immutable copy, owner, source scope and expiry. The authenticated create response returns a URL on the operator's configured public origin, at `/share/#<secret>` (an installation path prefix is allowed). Encode the 32 secret bytes as 43 unpadded base64url characters. Build the origin from trusted server configuration. Never derive a public URL from incoming forwarding headers, and never record the secret in logs, metrics, audit rows or listings.

Publish metadata and bytes atomically before acknowledging create. Persist them across restart with owner-only storage and retention bounds. Apply configurable finite limits to the lifetime, active shares per owner, total stored bytes and individual snapshots before allocating or copying data. Omitted expiry gets the operator default. Report the effective value and reject past or excessive requested expiry. Use server time on *every* read. Retain operation IDs and metadata for a configured positive window from the earlier of expiry or revocation. Reclaim eligible records before charging the total record quota on a new create. After reclamation an old operation ID can be used again, and its earlier link remains invalid.

An administrator can disable publishing and public reads, with sharing initially off. Disabling invalidates outstanding links across restarts and re-enabling. Revoking a grant or deleting its source session or owner also closes future reads. Authorize each management call against its authenticated owner and source scope. Revalidate publication authority before committing a capture. Serialize revocation against admission of a new public read. A copy already returned to a recipient is outside the server's control.

## Recipient access

Serve the public viewer and its read endpoint on an operator-configured origin dedicated to sharing. The authenticated application must use another origin. Keep application storage, service workers, app endpoints and credentials off the viewer origin; scope application cookies so parent-domain cookies cannot reach it. An installation without an isolated viewer origin keeps publication disabled. It reads the fragment, removes it from the displayed URL and submits one same-origin `POST /api/shared/read` with `{"token":"…"}`, `credentials: "omit"` and no referrer. The public reader authenticates only the link secret and never accepts session cookies, a workspace selector or an artifact path. It returns a bounded, immutable representation. It has no management or session RPC methods. Broken, expired, revoked, disabled and unknown tokens get the same unavailable response. Restrict cross-origin reading. Apply both a per-source-IP request limit and an installation-wide request limit to all reads, including successes, before loading snapshot bytes. Use the transport peer address or an address validated by an explicitly trusted reverse proxy. Throttling is independent of token validity. The response and viewer use `Cache-Control: no-store`, `Referrer-Policy: no-referrer` and `X-Content-Type-Options: nosniff`. Keep share traffic and bodies out of service worker caches and request tracing.

| Successful public representation | Fields |
| --- | --- |
| Conversation | `{kind:"conversation", messages:[{role:"user"\|"assistant", text}]}` |
| Artifact | `{kind:"artifact", filename, media_type, content_base64}` |

Transport artifact bytes as data. Render message text as inert text. A public viewer for HTML uses sanitization plus an opaque-origin sandboxed iframe with a restrictive CSP. Disable scripts, navigations, forms and external resources. Use this iframe only for HTML. Deliver SVG, XHTML, XML, other active types and all remaining files solely as forced downloads: create an `application/octet-stream` blob and an anchor with the `download` attribute. Never navigate the viewer, a new tab or a frame to an artifact blob URL. This version has no inline image preview. A future raster preview must use an `img` element with an explicit safe image type allowlist excluding SVG. The public page must work in a browser with no Octos credentials and must never initialize the authenticated application, load a session or attach ambient credentials. Operators serve the document themselves. No public hosting service or third-party asset request is required.

## Compatibility and review

An older or disabled server keeps ordinary authenticated conversation links and exports. A consuming host gates link creation and the owner's list on the advertised capability. API clients can consume the same snapshot representation without a browser. Review the public route, capture allowlist, persistence and authorization boundary before enabling the feature.

The implementation must demonstrate that an anonymous recipient can read exactly the frozen representation, a subsequent edit cannot alter it, and a different authenticated owner cannot manage it. Exercise idempotent creation, restart, expiry, revocation, disable/re-enable, source deletion, retention and quota boundaries. In browser coverage, verify an HTML snapshot loads in the isolated frame and the viewer uses no session credential or external resource. In the management UI, check creation of both source kinds, the expiry, copying the link, listing it and revoking it from a separate recipient browser.

Existing code distinguishes the temporary [site preview grants](../crates/octos-cli/src/api/preview_tokens.rs), [delivery persistence](../crates/octos-cli/src/api/ui_protocol_persistence.rs), [authorized file access](../crates/octos-cli/src/api/handlers.rs) and [UI protocol](../api/OCTOS_UI_PROTOCOL_V1_SPEC_2026-04-24.md).

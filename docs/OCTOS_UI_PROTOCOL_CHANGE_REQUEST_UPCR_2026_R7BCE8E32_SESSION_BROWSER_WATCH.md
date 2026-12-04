# UPCR-2026-R7BCE8E32 — Watch a session's browser, read only

- Status: proposed
- Target: octos-ui/v1alpha1
- Feature: `session.browser_view.v1`
- Design: [octoscode-web ADR 0023](https://github.com/octos-org/octoscode-web/blob/main/docs/adr/0023-session-browser.md), stage 1 "Watch only"

Cite this record elsewhere as `UPCR-2026-R7BCE8E32`.

## Purpose and scope

The owner of a session can see the page that the session's browser tool is on while a task runs. This record adds discovery, an authorized read-only frame stream, its status, and how the stream ends. It adds no input, navigation, launch, control, sign-in, form submission or download. Those are ADR 0023 stages 2 and 3, each with its own record. Core stays generic: the methods describe a session's browser, not a client's panel.

## Today

- `BrowserTool` is registered once per profile runtime and carried into every session by `Arc`, so the sessions of one profile drive the same Chrome process, page and storage ([registry](../crates/octos-agent/src/tools/registry.rs), [profile runtime](../crates/octos-cli/src/runtime/profile.rs), [session rebind](../crates/octos-cli/src/runtime/session.rs)).
- Chrome runs with a temporary user-data directory and a DevTools endpoint on a loopback port that Chrome picks. The 300-second idle limit is checked only when the next tool call arrives ([browser tool](../crates/octos-agent/src/tools/browser.rs)).
- No AppUI method exposes a browser. A WebSocket connection is not re-authorized after the upgrade.

## Server behavior while viewing is enabled

The facility is off by default. An operator enables it in the server configuration (`browser_view.enabled`). While it is off, the browser tool behaves as today and `session/browser/read` reports `unavailable` with reason `disabled`.

While it is on:

1. **One browser per session.** The browser tool resolves its browser from the admitted session store binding that the tool call runs under. Each session gets its own process, its own disposable user-data directory and one page. Another session, a fork or an imported conversation starts with a fresh browser. A session never sees another session's page, cookies or site storage.
2. **Debugging stays local.** The DevTools endpoint stays on loopback inside the worker. Core never returns, logs or forwards its address. Viewers receive frames only through Core.
3. **Lifetime.** A browser stops five minutes after its last tool action. A timer enforces this; it is not checked only on the next call. Watching does not extend the lifetime. Deleting the resolved session stops its browser and ends only watches for that same store binding. A stopped browser's directory is deleted.
4. **Navigation allowlist.** Following ADR 0023's rollout rule, the session browser loads top-level documents only from the operator's `browser_view.allowed_origins`. Enabling requires a non-empty list. Core checks the target before navigating, and checks the committed main-frame origin after every navigation, including redirects. A document from any other origin is replaced with `about:blank`, and the tool call fails with a clear error. Subresources are not restricted by this record.
5. **Limits.** Core enforces the limits below and advertises their effective values. An operator may lower any of them.

| Resource | Default | When exceeded |
| --- | --- | --- |
| Live browsers per server | 2 | The tool call that would start another browser fails with an "at capacity" error; running sessions keep their browsers. |
| Viewers per session | 2 | `session/browser/watch` is refused. |
| Frame size | 1280 × 720, ≤ 192 KiB JPEG | Core lowers JPEG quality, then dimensions; a frame that still does not fit is dropped. |
| Frame rate | 2 frames/s per browser | Extra frames are not captured or not sent. |
| Idle stop | 300 s after the last tool action | The browser stops; state becomes `idle`. |
| Memory | 768 MiB for the browser's process tree, sampled at least every 5 s | The browser stops; reason `memory_limit`. |
| Profile storage | 256 MiB per browser, 1 GiB per server, sampled at least every 5 s | The browser stops; reason `storage_limit`. |

## Wire contract

`session.browser_view.v1` is a strict opt-in feature. It is excluded from the first-server slice, and a connection that did not negotiate it gets `METHOD_NOT_SUPPORTED` (-32004). The feature requires `workspace.session_refs.v1` from [UPCR-2026-060](OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_060_WORKSPACE_SESSION_REFS.md). The methods are advertised only on authenticated WebSocket connections that negotiated both features. Session-ingress and host-managed external connections are refused, and so is stdio in this record.

| Method | Request | Successful result |
| --- | --- | --- |
| `session/browser/read` | `{session_ref}` | `BrowserViewState` |
| `session/browser/watch` | `{session_ref}` | `{watch_id, state: BrowserViewState}` |
| `session/browser/unwatch` | `{watch_id}` | `{watch_id, ended}` |

```json
{
  "session_ref": "…",
  "state": "running",
  "reason": null,
  "browser_generation": 3,
  "page_generation": 7,
  "origin": "https://example.com",
  "viewport": { "width": 1280, "height": 720 },
  "updated_at": "2026-12-01T10:00:00Z",
  "limits": {
    "max_live_browsers": 2, "max_viewers_per_session": 2,
    "max_frame_width": 1280, "max_frame_height": 720,
    "max_frames_per_second": 2, "max_frame_bytes": 196608,
    "idle_stop_seconds": 300, "max_memory_bytes": 805306368,
    "max_profile_bytes": 268435456
  }
}
```

- `state` is `idle` (no browser is running for this session), `running`, or `unavailable`.
- For `unavailable`, `reason` is one of:
  - `disabled`: the operator has not enabled viewing;
  - `executable_missing`: no browser executable was found. Core detects this without launching anything;
  - `not_permitted`: the session's tool policy does not allow the browser tool;
  - `at_capacity`: the session's last launch was refused at the server limit;
  - `crashed`, `memory_limit` or `storage_limit`: the session's last browser stopped for that cause.

  A cause stays until the session's next launch. `reason` is `null` in the other states.
- `browser_generation` increases each time a browser starts for the session. `page_generation` increases with every committed main-frame navigation and every browser start. Both are `null` while `idle` and never decrease for a session while the server runs.
- `origin` is the display-safe origin, `scheme://host[:port]`, of the committed top-level document, or `null` for a non-HTTP(S) document. A URL path, query, fragment or page title never appears in a result, a notification or a log line written for this facility.

Notifications go only to the connection holding the watch. They are ephemeral: they are not written to the ledger and are not replayed.

| Notification | Params |
| --- | --- |
| `session/browser/frame` | `{watch_id, session_ref, browser_generation, page_generation, sequence, captured_at, viewport: {width, height}, origin, mime: "image/jpeg", data_base64}` |
| `session/browser/updated` | `{watch_id, state: BrowserViewState}`, sent when the state, reason, a generation or the origin changes |
| `session/browser/watch_ended` | `{watch_id, session_ref, reason}`, where `reason` is `replaced`, `access_revoked`, `session_deleted`, `disabled` or `server_stopping` |

`sequence` increases with every frame captured within a `browser_generation`. A gap means frames were dropped.

### Watching

- A watch never launches a browser, navigates, focuses, resizes, or sends input or a key to the page. On an `idle` session it waits. When a task later starts the browser, `updated` announces `running` and frames follow.
- Capture runs only while at least one watch is attached to the browser, and stops when the last one ends.
- One watch per connection. A new `session/browser/watch` ends the connection's previous watch with `replaced`, so switching sessions invalidates the old stream on the server side as well.
- On attach, Core sends the current state, then a frame from the current page generation, captured fresh if necessary. After an `updated` that announces a newer page generation, no frame from an older generation is sent.
- A watch ends on `unwatch`, replacement, disconnection, failed re-authorization, session deletion, the operator disabling viewing, or server shutdown. Every end except `unwatch` and disconnection sends `watch_ended`. No frame for a watch is sent after its end. Watch ids are not reused. Watches do not survive a reconnect: the client watches again, which re-authorizes the caller and delivers a fresh frame.
- `unwatch` of an unknown or already ended watch returns `ended: false` and is not an error.

### Frame delivery and slow viewers

- Core captures JPEG frames from the page, no larger than 1280 × 720 and 192 KiB, and at most 2 per second per browser. Encoded in base64, a frame stays under 256 KiB. That is well inside the 1 MiB protocol frame and below the size at which outbound strings are shortened, which would corrupt image data. Core never sends a shortened frame.
- Each watch holds at most one pending frame. A newer frame replaces one not yet handed to the connection. Frames use the ephemeral lane, never the lane that carries RPC replies. Core drops a frame rather than let frames crowd the connection's outbound queue. A slow viewer therefore loses intermediate frames, not its connection.
- Frames are not stored in the session history, ledger, artifacts, analytics, logs or model input.

### Authorization and revocation

- For read and watch, resolve the server-issued `session_ref` through the authorized Workspace catalog. Check the caller's access to the resolved Workspace and profile and its right to view this live session. A bare legacy session ID is insufficient. An unknown ref fails closed. Authorization for a different store with the same profile and session key grants no access.
- Use the exact catalog binding (Workspace, profile, session key, storage kind and store root) for browser lookup, frame routing, watch re-authorization and deletion. Keep that binding for the life of the watch. If it disappears, changes, or ceases to be authorized, end the watch before sending another frame; a reconnect requires a fresh resolution. A transcript share, a peer, or a delegated or read-only reader gets no live access.
- Core re-resolves the credential the connection authenticated with:
  - before a watch starts;
  - at least every 5 seconds while the watch is active, before further frames are sent.

  Any change makes the credential stop resolving or stop authorizing the session: logout, removal of the account, replacement of the admin token, or a lost sub-account binding. The watch then ends with `access_revoked`. Session deletion ends watches immediately. Core keeps that credential in memory for this check only.
- Errors:
  - unknown session: `UNKNOWN_SESSION` (-32100);
  - not authorized: `PERMISSION_DENIED` (-32120) with `data.kind: "browser_view_denied"`;
  - viewer limit: `RESOURCE_CONFLICT` (-32171) with `data.kind: "browser_viewer_limit"`.

  A denial reveals nothing about the session's browser.

On a multi-user server, the operator grants live viewing to an existing account login for an individual workspace. In the server data directory, next to `auth_sessions.json`, create `browser_workspace_owners.json` with a JSON array of records:

```json
[{"profile_id":"account-id","workspace_id":"ws_…","bearer_sha256":"<64 lowercase hex characters>"}]
```

Use the workspace ID returned by `workspace/list` and the SHA-256 of the exact login bearer bytes, without a trailing newline. Keep the file owner-writable only and replace it atomically when changing grants. Removing a record takes effect on open watches before further delivery on the next authorization check (at most two seconds on an idle connection). The account must still own the profile and its login must remain valid. These grants apply only to browser viewing. Solo instances continue to accept their authenticated operator.

## Compatibility

Nothing existing changes on the wire. A client that does not negotiate the feature never receives these notifications. An older server without the feature fails closed: the client offers no browser view. With viewing disabled, which is the default, the browser tool behaves as today.

A client that negotiated workspace references and auxiliary mutations can delete an individual project session with `session/delete {"session_ref":"sr_…"}`. Send only that selector so an older server rejects the request. The existing `session_id` selector remains available for unambiguous IDs. When the catalog contains two workspaces with the same ID, select the reference; if the server cannot distinguish their physical stores, it refuses the delete. A turn sent over a connection that opened a workspace reference uses that connection's admitted workspace.

## Acceptance for the implementation

Verify with a real browser:

- In two Workspaces of one profile, create the same legacy session ID and resolve its two distinct SessionRefs. Open the same local site with independently identifiable frames and stored data. Verify that each authorized watch sees its own session, a Workspace-scoped credential can watch only its own ref, and deleting or revoking one binding leaves the other watch and browser intact.
- Opening a watch starts no process and sends no input. Measure this with process counts and a page that records input events.
- Exercise all of these:
  - idle;
  - disabled;
  - a missing executable;
  - the live-browser limit;
  - the viewer limit;
  - a slow viewer, whose connection survives while its frame sequence shows gaps;
  - replacement by a second watch;
  - revocation of the connection's credential during a watch;
  - session deletion;
  - disconnect and reconnect;
  - a crash, the memory limit and the storage limit;
  - an older client without the feature.
- Measure process counts, frame rate, frame size and memory against the limits, and record the numbers in the implementation PR.
- Check that the DevTools address and URL paths never appear in results, notifications or logs.

Implementation references: [browser tool](../crates/octos-agent/src/tools/browser.rs), [tool registry](../crates/octos-agent/src/tools/registry.rs), [session runtime](../crates/octos-cli/src/runtime/session.rs), [AppUI transport](../crates/octos-cli/src/api/ui_protocol_transport.rs), [connection cleanup and outbound lanes](../crates/octos-cli/src/api/ui_protocol_transport.rs), [signed preview re-authorization](../crates/octos-cli/src/api/preview_tokens.rs).

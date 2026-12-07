# UPCR-2026-R9B3E5C12 — Session browser approved external effects (submit and download)

- Status: proposed | Target: `octos-ui/v1alpha1` | Feature: `session.browser_effects.v1`
- Design: `octoscode-web` ADR 0023 §2–§3 ("Approved external effects"), building on `UPCR-2026-R7BCE8E32` (`session.browser_view.v1`) and `UPCR-2026-R4F92D6A1` (`session.browser_handoff.v1`)

A session owner watching a live session browser can approve individual form submissions and file downloads initiated by the model. Both actions map onto the **existing** OUP approval flow (`approval/requested` → `approval/respond` → `approval/decided` / `approval/cancelled`) and completed downloads publish onto the **existing** artifact delivery path (`send_file` / `persist_send_file_delivery`). No parallel approval or artifact system is added.

## Server configuration

Approved effects are **off by default** (`browser_view.effects_enabled: false`) and require `browser_view.enabled: true` and `browser_view.handoff_enabled: true`.

| Setting | Default | Limit / rule |
| --- | --- | --- |
| `browser_view.effects_enabled` | `false` | Enables `submit` and `download` browser tool actions and `session.browser_effects.v1`. |
| `browser_view.effect_approval_timeout_secs` | `60` | Positive, ≤ `300`s. Pending approvals expire and cancel automatically after this window. |
| `browser_view.max_download_bytes` | `26214400` (25 MiB) | Positive, ≤ `25 MiB`. Enforced while receiving even when `Content-Length` is omitted. |
| `browser_view.max_concurrent_downloads` | `1` | Fixed at `1` active download per session browser. |

## Wire methods, typed approval details, and state

`session.browser_effects.v1` is a strict opt-in feature requiring `session.browser_view.v1`, `session.browser_handoff.v1`, and `workspace.session_refs.v1`, advertised only on authenticated non-stdio/non-ingress/non-external WebSockets when `browser_view.effects_enabled` is enabled.

- **Existing approval flow**: `approval/requested` emits `approval_kind: "browser_submit"` or `"browser_download"`, `risk: "high"`, `once_only: true`, `render_hints.default_decision: "deny"`, and `typed_details.browser_action`:
  `{action: "submit"|"download", action_id, origin, destination_origin, browser_generation, page_generation, expires_at, summary, http_method?, field_count?, button_label?, suggested_filename?, advertised_bytes?, max_bytes?, workspace_destination?}`.
  Payloads carry non-secret metadata only (never form values, passwords, cookies, headers, tokens, or raw HTML).
- **Existing cancellation flow**: `approval/cancelled` carries reason `"page_changed"`, `"control_revoked"`, `"expired"`, or `"forgotten"` when an in-flight approval is invalidated before a decision.
- **State and check method**: when `session.browser_effects.v1` is negotiated, `BrowserViewState` includes additive `effect`:
  `{available, pending_action_id, pending_kind, downloading, download_filename, download_received_bytes, download_total_bytes, outcome: "idle"|"pending"|"completed"|"denied"|"cancelled"|"failed"|"unknown", outcome_detail, unknown_outcome_origin, unknown_outcome_summary}`.

| Method | Request | Result |
| --- | --- | --- |
| `session/browser/effect/check` | `{session_ref}` | `{cleared: bool, state}` |

## Semantics and safety rules

1. **One-time approval & lock-free wait**: Every form submit (including `click` targeting a form submit control or `<a download>`) and every file download requires a fresh one-time approval (`once_only: true`); remembered tool/session/turn scopes never auto-approve them. The browser action lock is released while awaiting approval so human takeover, pause, forget, or navigation cancels the prompt immediately without deadlocking.
2. **Pre-dispatch re-verification**: Immediately before dispatching an approved action, Core re-verifies under the browser action lock that: mode is `"agent"`, `forgotten_epoch`, `browser_generation`, `page_generation`, live CDP `Document.loader` and sanitized `origin` still match, `destination_origin` is in `allowed_origins`, the approval deadline has not passed, `action_id` has not already been dispatched, and no uncleared `"unknown"` outcome exists. Any mismatch refuses execution cleanly with zero side effects.
3. **Reconnect & unknown outcome**: `approval/respond` is terminal and idempotent (`APPROVAL_ALREADY_DECIDED` on replay); per-`action_id` dispatch tracking prevents duplicate submission on lost acknowledgements or reconnects. If transport or navigation outcome is uncertain after dispatch starts, Core records `effect.outcome = "unknown"` and blocks further submit/download actions until the owner explicitly checks page state via `session/browser/effect/check`.
4. **Download containment & delivery**: Chrome launches with `Browser.setDownloadBehavior(deny)` by default. Read-only workspaces (`!allows_write()`) refuse downloads immediately before writing any bytes. Approved downloads stage into a private `0700` server temp directory using `allowAndName`; redirects outside `allowed_origins`, interrupted streams, control revocation, or bytes exceeding `max_download_bytes` (tracked from CDP progress and staged file size even without `Content-Length`) immediately invoke `Browser.cancelDownload`, restore `deny`, discard all staged bytes, write zero workspace bytes, and publish zero artifacts. Completed downloads are sanitized, canonicalized strictly inside `<workspace>/downloads/`, written non-executably, and delivered through the turn's existing `send_file` / `persist_send_file_delivery` artifact path; nothing opens or executes automatically.
5. **Auditability**: Server audit logs (`octos.browser.audit`) record only actor, session ref, action (`submit` / `download`), sanitized origin/destination origin, byte count (for downloads), timestamp, and outcome — never form contents, secrets, cookies, or downloaded file contents.

## Typed errors

`-32004` (`method_not_supported`); `-32100` (`unknown_session`); `-32120` (`browser_view_denied`); `-32171` (`effects_disabled`, `browser_not_running`).

## Acceptance

Verify with real Core, real `octoscode-web`, and real Chrome:
- Submission counter fixture stays unchanged on denial, page change, control revocation, and approval expiry; lost acknowledgement + reconnect does not double-submit; unknown outcome blocks retries until explicit page-state check; normal approved submit increments once.
- Downloads verify interrupted stream (zero workspace writes, zero artifacts), oversized response without `Content-Length` (cancelled while receiving, zero workspace writes, zero artifacts), read-only workspace (refused, zero bytes written), and normal approved download saved inside authorized workspace and published via the existing artifact delivery path without auto-opening.

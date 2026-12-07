# UPCR-2026-R4F92D6A1 — Session browser human handoff and private sign-in

- Status: proposed | Target: `octos-ui/v1alpha1` | Feature: `session.browser_handoff.v1`
- Design: `octoscode-web` ADR 0023 §2 ("Human handoff"), building on `UPCR-2026-R7BCE8E32` (`session.browser_view.v1`)

A session owner watching a live browser under `session.browser_view.v1` can pause model browser work, take an exclusive short-lived control lease to interact with the page (including private sign-in/MFA isolated from logs, model context, artifacts, workspace reads, and other viewers), optionally enable private persistent login storage, forget browser data, and explicitly return control. Form submission approvals and downloads (ADR 0023 §3) are out of scope.

## Server configuration

Handoff is **off by default** (`browser_view.handoff_enabled: false`) and requires `browser_view.enabled: true`.

| Setting | Default | Limit / rule |
| --- | --- | --- |
| `browser_view.handoff_enabled` | `false` | Enables control leases, private mode, input forwarding, and forget. |
| `browser_view.control_lease_seconds` | `60` | Positive, ≤ `60`s. Lease expires without controller heartbeat. |
| `browser_view.profile_storage_dir` | `null` | Optional private server dir (`0700`, outside all workspaces/stores/artifacts/tmp). When unset or unisolatable, remembered login stays unavailable. |
| `browser_view.remembered_login_ttl_days` | `7` | Positive, ≤ `7` days of inactivity before automatic expiry and deletion. |

## Wire methods and state

`session.browser_handoff.v1` is a strict opt-in feature requiring `session.browser_view.v1` and `workspace.session_refs.v1`, advertised only on authenticated non-stdio/non-ingress/non-external WebSockets. Connections without it receive `METHOD_NOT_SUPPORTED` (`-32004`) and byte-compatible Phase 1 `BrowserViewState`.

| Method | Request | Result |
| --- | --- | --- |
| `session/browser/control/take` | `{session_ref, private?: bool, confirmed_origin?: string}` | `{lease_id, controller_id, expires_at, state}` |
| `session/browser/control/heartbeat` | `{session_ref, lease_id}` | `{lease_id, expires_at}` |
| `session/browser/control/return` | `{session_ref, lease_id, resume?: bool, confirmed_origin?: string}` | `{returned: bool, state}` |
| `session/browser/control/resume` | `{session_ref, confirmed_origin?: string}` | `{state}` |
| `session/browser/input` | `{session_ref, lease_id, browser_generation, page_generation, viewport: {width, height}, event}` | `{accepted: true}` |
| `session/browser/login/set` | `{session_ref, remember: bool}` | `{remembered: bool, expires_at: string \| null, state}` |
| `session/browser/forget` | `{session_ref}` | `{forgotten: bool, state}` |

When `session.browser_handoff.v1` is negotiated, `BrowserViewState` includes additive `control`:
`{available, mode: "agent"|"human"|"private"|"paused", controller_id, is_self, lease_expires_at, private, resume_requires_origin_confirm, remember_login_available, remember_login, remember_login_expires_at, control_lease_seconds, remembered_login_ttl_days}`.
`session/browser/watch_ended` adds reason `"forgotten"` when `session/browser/forget` terminates the browser.

`event` in `session/browser/input` is tagged by `kind`:
- `{"kind":"click","x":number,"y":number,"button"?:"left"|"middle"|"right","click_count"?:1|2}`
- `{"kind":"move","x":number,"y":number}` | `{"kind":"wheel","x":number,"y":number,"delta_x":number,"delta_y":number}`
- `{"kind":"key","key":string,"code"?:string,"modifiers"?:number}`
- `{"kind":"text","text":string}` (committed UTF-8 text after IME composition ends; ≤ 4096 bytes)

## Semantics and safety rules

1. **Exclusive lease & pause settlement**: `take` requires a running browser (`browser_not_running` if idle), immediately blocks new `BrowserTool` calls, awaits any in-flight tool action to settle, and binds an exclusive lease to the calling WebSocket connection. Second clients fail with `control_held` / `control_not_held`. While `mode` is `"human"`, `"private"`, or `"paused"`, all `BrowserTool` actions (including reads, screenshots, evaluate, and close) fail closed without touching the page.
2. **Stale-frame input rejection**: `input` re-verifies auth, connection lease ownership, and exact `(browser_generation, page_generation, viewport)` match, rejecting mismatches with `stale_frame` (`-32171`).
3. **Private sign-in isolation**: Entering `private: true` requires `confirmed_origin` matching the current sanitized HTTP(S) origin. In `"private"` mode, Core clears and suppresses live frames for all non-controller watchers. Input payloads, passwords, MFA codes, cookies, form values, and private frames never enter server logs, transcripts, ledgers, model context, artifacts, or workspace files. Audit logs record only actor, session ref, action class, sanitized origin, timestamp, and outcome.
4. **Disconnect, expiry, and explicit resume**: Controller disconnect, credential revocation, or lease expiry transitions to `"paused"` (never auto-resuming the model). If private mode was entered, `resume_requires_origin_confirm` remains `true` until `return(resume: true)` or `resume` supplies `confirmed_origin` equal to the current sanitized origin (`origin_mismatch` otherwise).
5. **Remembered login & deletion**: When isolated `profile_storage_dir` (`0700`) is configured, `login/set {remember: true}` binds a generated opaque profile key to `(profile, session, workspace, store, owner_subject)` with `remembered_login_ttl_days` expiry. Forks, other sessions, imports, and other owners start fresh. Server restart expires all watches/leases and reopens unexpired remembered profiles only for the same owner. `forget` and `session/delete` terminate Chrome, invalidate watches/leases, and delete the profile (marking tombstoned/inaccessible and queuing cleanup if deletion fails).

## Typed errors

`-32004` (`method_not_supported`); `-32100` (`unknown_session`); `-32120` (`browser_view_denied`); `-32171` (`handoff_disabled`, `browser_not_running`, `control_held`, `control_not_held`, `stale_frame`, `origin_mismatch` with `current_origin`, `remember_login_unavailable`).

## Acceptance

Verify with real Core, real `octoscode-web`, and real Chrome: two clients competing for control (only lease holder types; private mode blanks other viewer); mobile `390 × 844` rotation fresh-frame check and post-IME text input; disconnect mid-login pauses until explicit resume; explicit return resumes model on signed-in page; `session/fork` gets fresh profile; restart expires leases and keeps remembered login only for same owner; lease expiry pauses; `forget` and `session/delete` terminate and delete; zero occurrences of synthetic login marker in logs, model context, transcripts, artifacts, and workspace reads; older Core hides controls.

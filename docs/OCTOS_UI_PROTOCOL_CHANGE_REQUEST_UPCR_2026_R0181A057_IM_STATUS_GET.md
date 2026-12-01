# UPCR-2026-R0181A057 — `im/status/get`: an authenticated, redacted, read-only IM status snapshot

Status: proposed
PR: T-0782 (N18)

## Decision record

T-0779's N18 audit showed that a serve can run `serve.im` Telegram bridges
while the protocol declares no way to read their state, so a settings page
can neither show the bot nor say "unsupported" versus "not configured"
without inventing state. This change adds ONE read-only query.

`im/status/get` returns a point-in-time snapshot the server already knows
in memory; it never triggers a poll, a probe send, a redelivery, a config
reload or any write. Unknown values are `null`, never zero/empty-string
stand-ins; an unconfigured serve answers `200` with `bots: []`.

### Result shape

- `observed_at` — when the snapshot was taken (server clock).
- `config_display_path` — a display-safe rendering of the selected config
  file's location (basename or `~`-prefixed form), or `null` when none is
  recorded. Never an absolute operator path beyond the home prefix.
- `bots[]` — per bot:
  - `platform` (e.g. `"telegram"`), `account_label` — a display alias or a
    masked platform id (`"…4821"`), never a token or env var.
  - `state` — `connecting` (no successful poll yet), `ok` (a poll succeeded
    within the reachability window), `error` (the latest poll failed but a
    success exists inside the window), `unreachable` (no successful poll for
    longer than the window: three poll cycles since the last success or
    startup, whichever the record shows). An empty successful poll proves
    transport health but updates no message timestamps. For a Feishu webhook,
    `ok` reports that its local callback listener is listening. A listener
    failure reports `unreachable` and `callback_stopped`. There is no polling
    deadline or remote reachability measurement for this transport.
  - `last_received_at` — the latest INBOUND business message the bridge
    handled, or `null`.
  - `last_sent_at` — the latest OUTBOUND delivery the channel confirmed, or
    `null`.
  - `unconfirmed_outbound_count` — logical outbound deliveries that ended
    unconfirmed since this serve started; restart resets it (documented).
  - `last_error` — `null` or `{ at, code }` with a STABLE code
    (`auth_failed`, `poll_unreachable`, `rate_limited`, `callback_stopped`,
    `delivery_unconfirmed`,
    `internal`), translated client-side. Raw API bodies, log lines and
    credentialed URLs are never transmitted.
  - `bindings[]` — `{ target_label }`: a MASKED binding target (only its
    last four characters, e.g. `…lpha`; short IDs are masked in full); the raw session/chat identifier
    never leaves the server.

### Authorization

The snapshot is scoped by the caller, never by client-supplied ids: an
admin connection gets the global view; a profile-scoped connection gets
only bots with bindings targeting its profile. Bot-wide activity fields
(`last_received_at`, `last_sent_at`, `unconfirmed_outbound_count`,
`last_error`) are ADMIN-GLOBAL ONLY — the profile-scoped view reports
connectivity (`state`, own `bindings`) with those fields zeroed, since a
bot serving several profiles cannot attribute them to one. A
profile-scoped caller MAY pass `scope: "global"`; without admin authority
that fails with `im_status_scope_forbidden` — an authorization error is
never disguised as an empty snapshot. Any `scope` value other than
`"global"` (or absent) is an `invalid_params` error.

### Privacy boundary

Only display-required fields leave the server: no tokens, no environment
variable names or values, no allowed-sender lists, no raw sender/chat ids,
no message bodies, no approval payloads. Approval availability is not
claimed in v1.

### Capability and compatibility

The method is advertised through `supported_methods`, so an older server
simply lacks it: a client then shows "this server version cannot report IM
status" — never "not configured". When serve is down no query is possible;
a startup error lives only in the operator terminal and service logs.

Cite this record elsewhere as `UPCR-2026-R0181A057`.

# UPCR-2026-R541523F1 — Subscribe an owned resource to IM notifications

Status: contract accepted in [#3467](https://github.com/octos-org/octos/pull/3467)

## Scope and capability

A person may subscribe one of their sessions or scheduled jobs to an existing
private IM binding. The runtime emits an event after an approval becomes
pending, a turn finishes, or a scheduled occurrence reaches its terminal
outcome. Closing the UI does not affect observation or delivery. The existing
IM bridge continues to reply to inbound messages. A subscription defaults to
off. The client chooses which events constitute a notification preference.

Advertise the following methods together in `supported_methods` for an
authenticated interactive caller on a server implementing this contract.
Older clients and servers continue to use the existing session and cron APIs.
If there are no eligible bindings, reading the settings still succeeds.

## Wire contract for clients

The source is either `{"kind":"session","id":"<session_ref>"}` or
`{"kind":"cron","id":"<job_id>"}`. All source reads and writes also take
`profile_id`. The server verifies the current caller, the canonical owner of
the source and its workspace where applicable. Use the server-minted session
reference from UPCR-2026-060, resolved in that profile. A reused wire session
id does not identify a workspace. Match events using the workspace captured
when the turn was admitted. Skip events whose owner is ambiguous. A profile may have several
eligible private destinations. Each destination must be explicitly bound to
the same operator identity within that profile. A shared/group chat or a
binding whose ownership cannot be established is ineligible. A client
supplies only an opaque destination id returned by this read. Core persists a random id for each owner's private binding. A TTL change preserves the subscription and applies to new approval events.

* `notification/get` takes `{profile_id,source}` and returns the current
  setting, eligible destinations, and up to 20 most recent deliveries in
  descending occurrence order. Reads have no side effects.
* `notification/set` takes `{profile_id,source,revision,subscription}` and
  returns the same shape as get. Set subscription to null to revoke; other
  values have exactly one destination and a nonempty set of supported event
  kinds. Repeating an equivalent write is idempotent. Otherwise a stale
  revision fails with `notification_conflict` and the client reads again.
  The opaque revision advances on each change, including revoke.
* `notification/resolve` takes `{event_id}`. After authenticating and checking
  current source ownership, it returns `{profile_id,source,session_id,cwd,
  approval_id,expires_at}`. Values without an applicable session, workspace
  or live approval are null. An unknown or inaccessible event returns the same
  not-found error. An expired approval event returns `notification_expired`
  to its owner. A resolved or cancelled approval returns
  `notification_settled`. Opening the link cannot respond to an approval.

Example `notification/get` result for an active subscription:

```json
{
  "revision": "2",
  "subscription": {
    "destination_id": "dest-1",
    "events": ["approval_requested", "turn_completed", "turn_failed"]
  },
  "destinations": [
    {"id": "dest-1", "platform": "telegram", "label": "Telegram …4821"}
  ],
  "deliveries": [{
    "event_id": "evt-1",
    "kind": "turn_completed",
    "occurred_at": "2026-12-01T06:00:00Z",
    "summary": "Turn completed",
    "destination_label": "Telegram …4821",
    "status": "delivered",
    "updated_at": "2026-12-01T06:00:01Z",
    "error_code": null,
    "expires_at": null,
    "open_url": "https://octos.example/?notification=evt-1"
  }]
}
```

A fresh source returns an opaque revision, null subscription and empty
deliveries. Session event kinds are `approval_requested`, `turn_completed`
and `turn_failed`. A cron subscription can select `cron_completed` and
`cron_failed`, plus `approval_requested` for approvals attributable to its
execution. Use the persisted occurrence identity through the scheduled run.
Acceptance into the scheduler's delivery queue is not a terminal run outcome.
An invalid kind or selection returns invalid params. A vanished destination
produces `notification_destination_unavailable`; the user can still revoke
or change the setting. Display names and ids carry no raw platform address.

## Delivery and authority

Use only events emitted by the runtime. There is no client RPC to publish a
summary, send a test message or nominate a URL. Suppress host-private and
connection-owned external approvals. Resolve uses the existing session and
approval authority. Recheck the original pending approval, its deadline and
current scope at action time; an already open page cannot approve through an
expired notification. An existing ordinary approval retains its independent
permission rules. For a notification-originated action, the interactive
approval response must also carry the optional `notification_event_id` field
with its event id so the server can enforce that
deadline atomically with the pending decision. Clients lacking this extension
may navigate to the session but cannot act through the notification.

The IM message consists of a fixed event-kind summary and an ordinary
authenticated deep link. Never interpolate model output, prompt text, tool
arguments, errors, chat identifiers, credentials or workspace paths. Build
the link from an operator-configured public Web URL and opaque event id.
Reject subscriptions if no usable web URL is configured. The event id is a
locator with no access rights. Use server timestamps in UTC. Approval expiry
is the earlier of the pending approval's deadline and the binding TTL.
Nonapproval links remain usable while their retained record and source exist.

Persist settings and an outbox in the source's profile. Atomically deduplicate
by the source, authoritative occurrence id, event kind and binding. Replayed
ledger entries, concurrent observers, daemon restarts and an edit/revoke/
resubscribe must not deliver the same occurrence twice. Only observe future
events after subscription. Commit a send claim before I/O and recheck current
binding, subscription and expiry when claiming. Revoke prevents further claims;
a request already sent may still be acknowledged. Keep a durable source
cursor or deduplication watermark independently of the bounded display history.

States are `queued`, `delivered`, `failed`, `unconfirmed`, `expired` and
`revoked`. Delivered requires a positive provider acknowledgement. A definite
refusal records a stable error code. A lost ACK or crash after claim becomes
unconfirmed; do not retry an ambiguous provider write. A row still queued
before any claim may resume after restart. No automatic resend follows
credentials/binding changes. Do not expose provider bodies or credentialed
URLs in results.

Send Telegram text to the bound private chat and Feishu text to the bound
chat via its proactive send API, without inventing a reply parent. A WeCom
serve binding reuses the bus bot's authenticated WebSocket and sends
`aibot_send_msg` proactively. Correlate the provider ACK by request id.
Writing a frame to the socket alone cannot advance the row to delivered.

## Rollout and verification

Review the ownership rule, TTL enforcement and ambiguous-delivery semantics
before accepting the contract. The implementation updates the spec, types,
dispatcher and method inventory together. Exercise verified private bindings
on loopback transports, including a negative ACK and lost ACK. Drive genuine
approval, terminal turn and terminal cron events with no browser connected;
repeat delivery observation across restart, revoke while queued, and open an
expired approval from a previously opened page. Verify account, profile and
workspace isolation. The Web client can exercise the request/response shapes
against fixtures while the proposal is under review. T-0928 covers integrated
browser and loopback-channel acceptance.

### Runtime coverage

The [serve implementation](https://github.com/octos-org/octos/pull/3486)
registers `notification/get`, `notification/set` and `notification/resolve`
in the [OUP dispatcher](../crates/octos-cli/src/api/ui_protocol_notifications.rs).
The [event observer](../crates/octos-cli/src/api/notification_events.rs)
uses pending approvals and terminal events from the admitted turn. For a
scheduled model turn it correlates that terminal event with the scheduler's
occurrence key. Queue admission alone cannot establish success or failure.
Failures before a turn starts and scheduled jobs that run without a model
still need the scheduler's authoritative run outcome tracked in
[#3461](https://github.com/octos-org/octos/pull/3461).

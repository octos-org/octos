# UPCR-2026-R42D607C9 — Event-triggered automation

## Scope

Use the existing `cron/create`, `cron/list`, `cron/toggle`, `cron/delete`, and `cron/runs` methods. The profile and session select the job. Event jobs bind the current workspace when created. They cannot be tried without an event or changed into timers. Pause stops new admission and deletion removes the job's accessible history. Existing timer and legacy folder clients keep their existing row fields.

## Occurrences and outcomes

- An event row with `event_history: true` supports `cron/runs` under `cron.management.v1`. Results carry `trigger: "event"`. The same source identity under the same job returns the same occurrence while retained. The execution queue keeps its original run ID across restart and delivery backoff. Admission or queue acceptance is not a terminal result.
- New folder jobs and existing folder jobs retain the N39 two-scan debounce, directly contained regular files only, and at most ten files per occurrence. The selected workspace and folder remain pinned. Accepted batches project the actual turn and terminal status. Earlier activity is not backfilled.
- Pending event admissions are stored separately from timer occurrences. A Core that lacks event support cannot admit an event already in the continuation queue. Finish or cancel outstanding events and retain a backup of the profile cron state before downgrading.
- N101 subscriptions use the existing cron job source and the durable occurrence identity. Result delivery has its own receipt and retry policy. Untrusted input can never choose a different session, workspace or notification destination.

## Webhook

- When `cron/list` reports `webhook_trigger_supported: true`, create `{kind:"Webhook",key_env:"INVOICES"}` in agent mode. The response schedule carries the relative `path` to POST and the alias. The server process reads a secret with at least 32 bytes from `OCTOS_WEBHOOK_KEY_<PROFILE>__<ALIAS>`. The profile ID is uppercase with hyphens replaced by underscores. Aliases contain 1–48 uppercase ASCII letters and digits. The secret stays in the user's server environment and in the trusted sender. It does not appear in the client request or list.
- POST one JSON value, at most 16,384 bytes. Send `X-Octos-Event-Id` (1–96 ASCII letters, digits, `_`, `-`, `.`), `X-Octos-Event-Time` (Unix seconds), and `X-Octos-Signature` (base64url without padding). Sign the UTF-8 bytes `POST\n<path>\n<time>\n<event-id>\n` followed by the exact body, with HMAC-SHA-256. The path includes the receiving job and profile. The timestamp must be within 300 seconds of the server clock when Core admits the event.
- `202 {run_id}` reports durable admission. A valid replay returns that same ID, even after restart. A full server-wide admission pool returns `429` without waiting for a file lock. A new ID within ten seconds or with ten unsettled events also returns `429`. The 100-run retained history covers the signature window at this rate. A paused or unauthenticated source does not admit a run. No callback is issued by Core.

## Dedicated mailbox

- When `cron/list` reports `email_trigger_supported: true`, create `{kind:"Email",account_env:"INVOICES",folder:"Invoices"}` in agent mode. The selected folder and account alias appear in the result. The server resolves the profile-scoped `OCTOS_IMAP_ACCOUNT_<PROFILE>__<ALIAS>` value as JSON with `host`, optional `port` (default 993), `username` and `password`. Use the same profile and alias spelling as Webhook configuration. Configure a dedicated account. Core uses verified TLS and never puts the secret into a run or returns it to Web.
- `EXAMINE` selects only the requested folder read-only. The first successful poll, a changed UIDVALIDITY, or re-enabling baselines the current mailbox. Later polls read bounded header and text prefixes for at most five new UIDs. Restart retains the cursor. A failed connection reports `mailbox_unavailable`; later polls use the same cursor. Fetching has no `Seen` or delete side effects.
- An email-triggered turn receives the bounded message as untrusted input. Its tool surface includes native workspace reads and, when installed, the `send_email` tool. Only an attached approver can authorize one invocation with the exact displayed arguments. Denying, disconnecting before answer, or having no approver leaves the sender uncalled. Remembered approval scopes do not cover later sends.

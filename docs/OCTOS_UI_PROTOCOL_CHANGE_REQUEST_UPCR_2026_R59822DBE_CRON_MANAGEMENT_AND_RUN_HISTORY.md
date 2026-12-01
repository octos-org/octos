# UPCR-2026-R59822DBE — Scheduled job management and occurrence history

Status: proposed

## Decision requested

Allow an authorized client to run a scheduled job on demand, change its configuration in place and inspect its occurrences. Today [UPCR-058](OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_058_CRON_CREATE_DELETE.md) defines list, toggle, create and delete. List returns a prompt preview (currently capped at 100 characters). A job's last accepted delivery cannot establish which turn completed, what it produced or what it cost.

## Negotiation and scope

Advertise `cron.management.v1` and each supported method. Require an authenticated management caller and apply the effective-profile, tenant and external-connection rules of UPCR-058 to every read, write and history cursor. Resolve `session_id` as the caller's scope. The stored job origin remains authoritative for dispatch. Check job access before exhibiting its existence or serving an idempotent reply. Apply the existing gateway-owner exclusion to mutations. A server that cannot durably admit a run does not advertise run-now. No new public endpoint, notification destination or delivery credential is introduced.

## Configuration

- Jobs returned by list, create, update and toggle add opaque `revision` and nullable `starts_at_ms` (inclusive) and `ends_at_ms` (exclusive). Existing fields keep their meaning. `cron/create` may accept these bounds only when the feature is negotiated. Bounds are UTC instants in the supported scheduler horizon, and start must precede end.
- `cron/update {session_id, job_id, expected_revision, patch}` returns `{job}`. A patch may replace `schedule`, `timezone`, `message`, or either bound. Omitted keys retain the stored value, null clears a bound or timezone, and an explicit message replaces the entire prompt. The list preview must never be written back as the message. Changing a schedule must preserve mode, origin and delivery settings. An unsupported or invalid field rejects the whole patch.
- Validate and recompute the next eligible fire under the scheduler's mutation lock using the same calendar and timezone rules as create. Reject an enabled edit with no eligible future occurrence. A disabled job stays disabled with no next run. Stale revision returns a conflict and the current configuration remains intact. Toggle and every configuration writer advance the revision; normal scheduler bookkeeping does not. An admitted occurrence keeps its captured configuration. Switching schedules does not replay missed occurrences.
- Weekdays and monthly recurrence already use the six-field Cron schedule, e.g. `0 0 9 * * MON-FRI` and `0 0 9 31 * *`. Missing calendar dates are skipped. Never reserve a new occurrence outside the bounds, including after restart or re-enable. On expiry retain an inspectable inactive job with no next run.

## Dispatch and outcomes

- `cron/run_now {session_id,job_id,request_id}` returns `{job_id,run_id}` after durable admission. Generate one opaque id per user intent. A repeated request with the same identity, job and request id returns its existing run, including after restart. Conflicting reuse returns an error. Persist the idempotency receipt at least as long as its run. Bound and validate input. An in-flight occurrence conflicts with a different manual request. Reject a manual request outside the active window, for a disabled job or for a file trigger requiring an actual file batch. Manual admission never advances the timer, consumes a scheduled one-shot, changes enabled state or bypasses turn approvals and budgets.
- Reserve a durable occurrence id before delivery. Automatic redelivery of the same occurrence reuses its queue key across crashes, preserving the [existing five-attempt, 15-minute delivery policy](SERVE_CRON_DELIVERY.md). Carry the id from durable queue admission to the actual terminal turn or direct notification receipt. A queue acknowledgement is not a successful agent turn.
- Retry a transient, conclusively unadmitted dispatch only. An admitted turn with side effects or an uncertain terminal outcome is never replayed automatically. After three consecutive conclusively failed automatic occurrences, pause a recurring job, retain its last error and clear its next run. An automatic success or explicit re-enable clears this streak. A manual run does not affect it. Delivery refusal still pauses at its existing attempt limit. Preserve queued records on restart and reconcile by occurrence id, rather than matching timestamps.
- The terminal occurrence change supplies a stable event identity to notification consumers (N101), e.g. `(profile, job_id, run_id, terminal)`. Notification delivery and its retries are independent of executing the job.

## History

`cron/runs {session_id,job_id,limit?,cursor?}` returns `{job_id,runs,next_cursor}` ordered by descending admission time and stable run id. The optional opaque cursor, bound to profile and job, pages strictly before the last row returned. Default 20, maximum 100, with a response byte limit. Retain at least the latest 100 finished runs per job plus all unsettled runs; history starts at rollout with no fabricated earlier occurrences. Preserve a completed one-shot's history and read authorization via an inactive job summary even after its active timer is removed. Explicit deletion removes its accessible history and configuration.

Each run carries `run_id`, `trigger` (scheduled or manual), `at_ms`, and `status` (queued, running, succeeded, failed, interrupted or unknown). Optional `ended_at_ms`, `error`, `turn_id`, `artifacts` (list of session-authorized relative artifact paths), and `cost_usd` describe only that occurrence. Missing means unavailable, including after restart or on external delivery. An empty artifact list and numeric zero cost are known observations. Use existing session artifact and turn usage records only with an exact association; never substitute profile totals. Keep direct notifications distinct from model turns, and enforce existing access checks when opening artifacts.

## Acceptance

Exercise parallel clients issuing conflicting edits, admission retries through a lost reply and restart, expired and DST-skipped schedules, one-shot retention, bounded pagination during new arrivals, partial outcomes and the failure streak. Check profile and tenant separation for every method, the gateway writer guard and old clients reading additive list fields. Review particularly the admission/terminal boundary, one-shot retention and the proposed consecutive-failure threshold before implementing and advertising the capability.

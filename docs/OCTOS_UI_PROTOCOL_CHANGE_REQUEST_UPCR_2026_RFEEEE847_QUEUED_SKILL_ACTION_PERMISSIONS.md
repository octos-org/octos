# UPCR-2026-RFEEEE847 — Session permissions for queued skill actions

Status: proposed

## Decision record

A background skill action binds to the session permission generation in effect
when the server resolves its runtime. Before starting each job, the server
checks that generation again. If it has changed, the supervisor cancels the
job and publishes its terminal state through the existing job interfaces.
Earlier jobs in the batch may already have completed. Clients can invoke the
action again under the current session permissions.

This extends [UPCR-2026-045](OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_045_SKILL_ACTION_JOBS.md).
The job schema, feature negotiation, and behavior of running jobs stay the same.

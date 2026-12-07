# UPCR-2026-R9E28B0DC — Dismiss a terminal skill-action job

Extends [UPCR-2026-045](OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_045_SKILL_ACTION_JOBS.md) for [issue #3498](https://github.com/octos-org/octos/issues/3498).

A client offers dismissal when `supported_methods` contains `skill/action/job/dismiss`.
The authenticated caller supplies `session_id`, `job_id` and optionally `profile_id`.
The first successful dismissal appends the UTC `dismissed_at` to the task projection.
The reply and job update carry the terminal job with its original outcome.
A retry returns the same record. Default lists omit dismissed jobs, while read by ID retains them for audit.
Older records without the timestamp remain visible. Parked tasks are still recoverable and cannot be dismissed.

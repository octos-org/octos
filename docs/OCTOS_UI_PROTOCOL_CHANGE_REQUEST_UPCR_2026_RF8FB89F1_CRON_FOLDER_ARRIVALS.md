# UPCR-2026-RF8FB89F1 — Run a session task when files arrive in a workspace folder

Status: proposed
Task: T-0828 (N39)

## Decision requested

A user who receives invoices can dedicate an existing inbox folder to a fixed prompt and see deliveries in the scheduled-tasks page. The server owns observation and submits a normal cron continuation to the creating session. The browser may close.

## Admission and compatibility

A session-scoped `cron/list` adds an optional boolean `folder_trigger_supported`. True means the current profile's serve scheduler is active, the supervisor store is configured and the session has an open workspace. An absent field means unavailable. `cron/create` accepts `schedule: {"kind":"Folder","path":"inbox"}` in agent mode. The path is an explicit relative subdirectory of the bound session workspace. Timezone, notify mode and external delivery destinations are invalid for this trigger. A watch stores the session, profile, initial workspace and prompt. Folder rows use the existing list shape, with no predicted next run. Session-scoped list, toggle and delete control these jobs. Older clients keep their time controls. A separate profile store leaves timed jobs readable on downgrade.

## Observation and delivery

- Capture the existing names at creation and again when re-enabled. Scan immediate regular files in that directory every five seconds. Ignore subdirectories, links, hidden entries and unrepresentable names. Require a new name on two consecutive scans. This coalesces arrivals and ignores transient files. It does not detect when a writer has closed its file.
- Each scan releases at most ten names in lexical order. Leave excess names for later scans. Limit each profile to sixteen watches and each watched folder to 512 entries. A missing, unreadable or oversized folder suspends the watch with a visible error. Re-enable it after correcting the folder.
- An unopened session after restart waits for the same session/workspace binding. A changed binding suspends the watch. Retain the checkpoint across restarts. A removed name can trigger again after a scan observes its absence. Keep output outside the watched input folder to avoid triggering on generated files.
- Reserve each batch durably before submitting the fixed prompt and JSON-encoded relative filenames to the existing session continuation queue. A failed model turn does not replay the same batch. A crash between reservation and submission can skip that batch. The scheduled-task history reports `ok` only after durable queue acceptance. A failed queue write records `last_status: error` and `last_error: cron_queue_store_io` across restarts. Users can process a missed batch manually.

## Verification and rollout

Exercise create, baseline, arrivals, overflow into a second batch, unselected paths, pause/resume and persisted checkpoints. Check browser create/pause on a supporting server and absence of the control on older servers. Roll out Core through protocol review and then the gated client.

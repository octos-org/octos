# UPCR-2026-R94F8B0DC — Durable background runs and delivery

Status: proposed
Task: N174 / T-1025 / octos#3456

## Existing boundaries

The supervisor tracks task attempts and can relaunch a registered callback under a new task ID. Its recovery keeps live workers and has a durable recovery path for staged peer handoffs. Other orphaned tasks can fail. A turn or a workflow plan lacks the independent run record and committed checkpoints needed for continuation. A cron occurrence is a schedule receipt. Existing skill-action job records are a useful producer boundary. Session delivery already persists downloadable artifacts, with no per-run publication key.

[RFC #3456](https://github.com/octos-org/octos/issues/3456) makes continuation of in-flight work a condition for moving workflow families out of Core. The N147 walk-through recovered a conversation and ZIP on a newer Core. The task list was empty, so it provided no independent run identity to recover.

## Capability and authority

Add opt-in `task.background_runs.v1` with `workspace.session_refs.v1` as a prerequisite. Advertise the methods only when both are negotiated on a transport that implements this contract. Without the pair, the existing unsupported-method response applies. Clients leave run discovery and resume unavailable when the capabilities are absent. Legacy task, turn, and cron methods keep their existing contracts.

Resolve every `session_ref` with the owning workspace registry. Scope records and delivery references to that exact session and its owning profile, workspace, and store. List and read require current session read access. Resume additionally requires current execute access and the producer's effective permissions. Check access before lookup, including idempotent replay, and again before dispatch. A foreign or missing run returns the same scoped not-found response. An unauthorized caller receives no run, checkpoint, or delivery metadata. Equal legacy session IDs in different workspaces grant no access.

## Wire contract

| Method | Parameters | Result |
| --- | --- | --- |
| `task/run/list` | `session_ref`, optional `limit` and `cursor` | `{ runs, next_cursor }`, with `next_cursor: null` at the end |
| `task/run/read` | `session_ref`, `run_id` | Current run snapshot |
| `task/run/resume` | `session_ref`, `run_id`, `expected_revision`, `request_id` | Run snapshot committed when resume was accepted |

List is ordered by immutable creation sequence, newest first (`limit` defaults to 25, maximum 100). An opaque cursor is scoped to the exact session. New runs appear on a fresh first page. Each returned snapshot reflects the record at read time.

A snapshot has `session_ref`, opaque `run_id`, integer `revision`, `state`, `attempt_task_id` (nullable until an attempt is recorded), `can_resume`, nullable `failure_code`, and `deliveries`. States are `queued`, `running`, `recoverable`, `succeeded`, `failed`, and `cancelled`. `recoverable` means no attempt is active and a committed checkpoint is available. `can_resume` applies to the caller and requires a compatible executor under current policy. A terminal state ends execution. A failure publishes a stable reason code without private inputs, host paths, or credentials.

Each delivery entry has `delivery_id`, `display_name`, and the existing session-authorized retained artifact `download_ref`. The download endpoint applies its ordinary authorization and retention behavior. This capability adds no generic tool invocation, start method, or notification.

## Persistence, resume, and delivery

- A registered producer opts in through its existing authorized launch path. Before dispatch, persist one run with a Core-assigned ID, the exact session binding, producer and checkpoint schema, and revision 1. Supervisor task IDs identify individual attempts linked to this run. Turn IDs and cron occurrences can describe origin. Neither provides a run ID.
- Disconnect and closing a client leave the same run discoverable through that `SessionRef`. Client migration against the same Core store preserves the record and its deliveries. Core restart restores the run record. Reconcile any live attempt and only resume from committed progress supported by that producer. If completion of an earlier side effect is uncertain, the producer must reconcile it or report a failure. A lost or incompatible executor cannot be resumed.
- A resume transaction checks `expected_revision`, commits the request receipt and a pending attempt reservation together, and changes the revision once. At most one attempt can be active. Any subsequent committed public-state or delivery change increments the revision. A restart reconciles pending dispatch using the reserved attempt identity before starting any worker.
- Replaying the same caller's `request_id` and payload after authorization returns its committed acceptance snapshot before checking the current revision. The receipt is scoped to the exact session, run, and authenticated principal and survives restart for the lifetime of the run. Reusing the key with another payload or submitting an outdated revision returns a conflict without dispatch. A fresh request for an unavailable or non-resumable run also fails without dispatch. Clients distinguish these cases by `error.data.kind` values `request_id_conflict`, `run_revision_conflict`, and `run_not_resumable`.
- The producer supplies a stable logical output key. A durable association keyed by the run and output key reserves one `delivery_id` before publication. Commit the retained artifact and recoverable publication state before exposing the link. The canonical session publication is keyed by that delivery ID, so a restart between publication and acknowledgement repairs the link without another artifact or transcript delivery. This guarantee covers Core session delivery. External transport retry and deduplication remain transport concerns.
- A legacy record is eligible for adoption only if authoritative persisted evidence binds its independent identity, exact session store, compatible checkpoint, and existing deliveries. A session with only ordinary turns, legacy task attempts without that evidence, or old files has no adoptable run. Clients use the existing conversation and artifact views to display those records.

Existing scope and lifecycle references are [SessionRef](OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_060_WORKSPACE_SESSION_REFS.md), [task control](OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_005_TASK_CONTROL_RPCS.md), and [artifact retention](OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_RB4AE009A_DELIVERED_ARTIFACT_RETENTION.md). The producer owns checkpoint contents and domain steps. Core owns admission, lifecycle, authority, and delivery association.

## Acceptance

- Exercise a real Core over its public UI Protocol with a controlled local provider and an authorized producer. Complete the first page, close the connection, and reopen through the migration path. Resolve the same run ID against the original `SessionRef`, observe increasing revisions, verify the first page's contents and producer invocation count, and download and open exactly one ZIP.
- Reconnect and replay resume across lost responses and restart. Race distinct resume requests at the same revision. Verify one attempt, identical replay receipts, and one retained delivery and transcript publication, including recovery after publication before acknowledgement. Exercise a real worker failure with a recorded failure code.
- Check read-only access, revoked execution, equal legacy session IDs in two workspaces, and a second profile. Check an old Core and a new connection without the opt-in. No client may derive a run from a turn or invoke a fallback write.
